//! Keeping up with pull requests: what each one in the Session panel's
//! list looks like now, and acting for the ones that are watched
//! (auto-fix, merge when ready, auto-archive).
//!
//! The pull requests the panel shows for the selected workspace are asked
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
use crate::session_panel::{PRS_SHOWN, WatchOption};

/// How often the loop looks at what is due.
const TICK: Duration = Duration::from_secs(5);
/// The selected workspace's pull requests, while the panel shows them.
const SELECTED_EVERY: Duration = Duration::from_secs(20);
/// Watched pull requests anywhere else, and any `gh` could not read.
const WATCHED_EVERY: Duration = Duration::from_secs(120);
/// Merges tried at one head before giving up on it.
const MERGE_TRIES: u32 = 3;

/// What is under way for pull requests, by address, so that a poll that
/// comes round again meanwhile does not start it twice.
#[derive(Default)]
pub(super) struct PrWork {
    telling: HashSet<String>,
    archiving: HashSet<String>,
    /// The head a merge failed at, and how many times.
    merge_failures: HashMap<String, (String, u32)>,
    /// Why an archive was last put off, so that it is said once.
    archive_put_off: HashMap<String, String>,
    /// `gh` could not read these at the last ask.
    unreadable: HashSet<String>,
    saving: bool,
    save_again: bool,
}

/// The address a pull request is kept under, however it was written.
pub(super) fn pr_key(url: &str) -> String {
    review::canonical_pr_url(url).unwrap_or_else(|| url.to_owned())
}

impl AppView {
    pub(super) fn start_pr_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = WatchStore::file(&self.paths);
        self.pr_watch = WatchStore::empty(path.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut store =
                cx.background_executor().spawn(async move { WatchStore::load(path) }).await;
            let loaded = this.update(cx, |this, cx| {
                // Whatever was set while it was being read wins.
                store.prs.extend(std::mem::take(&mut this.pr_watch.prs));
                this.pr_watch = store;
                cx.notify();
            });
            if loaded.is_err() {
                return;
            }
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update_in(cx, |this, window, cx| this.poll_prs(window, cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    /// The pull requests the panel lists for the selected workspace, as
    /// it orders them: those it shows, then those behind "Show more".
    fn selected_prs(&self) -> (Vec<String>, Vec<String>) {
        let Some(path) = self.selected.as_deref() else {
            return Default::default();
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
        let rest = urls.split_off(urls.len().min(PRS_SHOWN));
        (urls, rest)
    }

    fn poll_prs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (shown, rest) =
            if self.session_panel_visible { self.selected_prs() } else { Default::default() };
        let watched: Vec<String> = self
            .pr_watch
            .prs
            .iter()
            .filter(|(_, watch)| watch.is_active())
            .map(|(url, _)| url.clone())
            .collect();
        let mut due: Vec<String> = Vec::new();
        for url in shown.iter().chain(&rest).chain(&watched) {
            if due.contains(url) {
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
            self.poll_pr(url, window, cx);
        }
    }

    /// Ask GitHub about one pull request now, and act on the answer.
    pub(super) fn poll_pr(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some((owner, repo, number)) = review::parse_pr_reference(&url) else {
            return;
        };
        // Marked as asked, so that the next tick does not ask again meanwhile.
        let known = self.pr_statuses.get(&url).and_then(|(_, detail)| detail.clone());
        self.pr_statuses.insert(url.clone(), (Instant::now(), known));
        let with_feedback = self.pr_watch.get(&url).auto_fix;
        let viewer = self.pr_viewer.clone();
        let tools = self.pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    // Who is signed in is asked once, not at every poll.
                    let viewer = viewer.or_else(|| review::viewer_login(&tools));
                    let fetched = watch::fetch(&tools, &owner, &repo, number, with_feedback);
                    (viewer, fetched)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let (viewer, fetched) = fetched;
                if viewer.is_some() {
                    this.pr_viewer = viewer;
                }
                // On a failure what was known stays shown, and it is asked
                // about less often.
                match fetched {
                    Ok((detail, feedback)) => {
                        this.pr_work.unreadable.remove(&url);
                        this.pr_statuses
                            .insert(url.clone(), (Instant::now(), Some(detail.clone())));
                        this.act_on_pr(&url, &detail, feedback.as_ref(), window, cx);
                    }
                    Err(_) => {
                        this.pr_work.unreadable.insert(url.clone());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn act_on_pr(
        &mut self,
        url: &str,
        detail: &Detail,
        feedback: Option<&Feedback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pr_watch.prs.get(url).is_some_and(Watch::is_active) {
            return;
        }
        let viewer = self.pr_viewer.clone();
        let watch = self.pr_watch.entry(url);
        let before = watch.clone();
        let actions = watch::decide(watch, detail, feedback, viewer.as_deref());
        let watch = watch.clone();
        if watch != before {
            self.save_pr_watch(cx);
        }
        let mut tells = Vec::new();
        for action in actions {
            match action {
                Action::Tell { message, delivery } => tells.push((message, delivery)),
                Action::Merge { head_oid } => {
                    self.merge_when_ready(url, detail, head_oid, window, cx)
                }
                Action::Archive { delete_branch } => {
                    if self.pr_work.archiving.insert(url.to_owned()) {
                        self.auto_archive(url, &watch, detail, delete_branch, window, cx)
                    }
                }
            }
        }
        // While a message is on its way, the same news is not sent again.
        if !tells.is_empty() && self.pr_work.telling.insert(url.to_owned()) {
            self.tell_agent(url, &watch, tells, cx);
        }
    }

    /// Write `pr-watch.json` on a background thread, one write at a time.
    pub(super) fn save_pr_watch(&mut self, cx: &mut Context<Self>) {
        if self.pr_work.saving {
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
        tells: Vec<(String, Delivery)>,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        let (Some(agent), Some(host)) = (watch.agent_id.clone(), self.host.as_ref()) else {
            self.pr_work.telling.remove(&url);
            self.notice =
                Some("Auto-fix has news for an agent, but no agent tab is running.".to_owned());
            return;
        };
        let (client, paths) = (host.client().clone(), self.paths.clone());
        cx.spawn(async move |this, cx| {
            let (delivered, error) = cx
                .background_executor()
                .spawn(async move {
                    let mut control = Control::new(client, paths, Caller::default());
                    let mut delivered = Vec::new();
                    for (message, delivery) in tells {
                        let sent = control.send(SendMessageParams {
                            target_id: agent.clone(),
                            message,
                            from_agent_id: None,
                            no_header: true,
                            raw: false,
                            now: false,
                            enter: None,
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
                this.pr_work.telling.remove(&url);
                if !delivered.is_empty() {
                    let watch = this.pr_watch.entry(&url);
                    for delivery in &delivered {
                        watch.delivered(delivery);
                    }
                    this.save_pr_watch(cx);
                }
                if let Some(error) = error {
                    this.notice = Some(format!(
                        "Auto-fix could not tell the agent (it will try again): {error}"
                    ));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn merge_when_ready(
        &mut self,
        url: &str,
        detail: &Detail,
        head_oid: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tools = self.pr_tools();
        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let url = url.to_owned();
        self.notice = Some(format!("Merging #{number}: its checks pass…"));
        cx.spawn_in(window, async move |this, cx| {
            let merged = {
                let head_oid = head_oid.clone();
                cx.background_executor()
                    .spawn(async move {
                        let method = watch::merge_method(&tools, &owner, &repo);
                        review::merge(&tools, &owner, &repo, number, method, &head_oid)
                    })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| {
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
                this.poll_pr(url, window, cx);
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

    /// Archive the workspace a merged or closed pull request came from,
    /// unless that would lose work or stop an agent in the middle of a
    /// turn. What may pass (a busy agent, unsaved work) is tried again at
    /// later polls; what cannot ends the watch.
    fn auto_archive(
        &mut self,
        url: &str,
        watch: &Watch,
        detail: &Detail,
        delete_branch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        let number = detail.number;
        let workspace = watch.workspace_path.as_ref().and_then(|path| {
            self.workspaces.values().flatten().find(|workspace| &workspace.path == path).cloned()
        });
        let (Some(workspace), Some(manager)) = (workspace, self.manager.clone()) else {
            self.pr_work.archiving.remove(&url);
            return self.finish_pr(&url, cx);
        };
        let never = |this: &mut Self, why: &str, cx: &mut Context<Self>| {
            this.pr_work.archiving.remove(&url);
            this.notice =
                Some(format!("#{number} is done; {} was not archived: {why}.", workspace.name));
            this.finish_pr(&url, cx);
        };
        // Only the workspace whose branch the pull request is.
        let path = workspace.path.clone();
        let branch = self.sidebar_info.get(&path).and_then(|info| info.bookmark_name.clone());
        if branch.as_deref() != Some(detail.head_ref_name.as_str()) {
            return never(self, "it is no longer on the pull request's branch", cx);
        }
        if workspace.path == workspace.repo_path {
            return never(self, "it is the repository's own folder", cx);
        }
        // Any one agent at work is enough to wait.
        let busy = self.hosted.values().filter(|hosted| hosted.workspace == path).any(|hosted| {
            matches!(hosted.activity(), Some(Activity::Working | Activity::NeedsInput))
        });
        if busy {
            return self.put_off_archive(
                &url,
                number,
                &workspace.name,
                "an agent in it is busy",
                cx,
            );
        }
        let tools = self.pr_tools();
        let vcs = self.workspace_vcs(&path);
        let head_oid = detail.head_ref_oid.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (blocker, branch) = {
                let folder = PathBuf::from(&path);
                cx.background_executor()
                    .spawn(async move {
                        let blocker = watch::archive_blocker(&tools, &folder, vcs, &head_oid);
                        let branch =
                            delete_branch.then(|| manager.lock().deletable_branch(&path)).flatten();
                        (blocker, branch)
                    })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(why) = blocker {
                    return this.put_off_archive(&url, number, &workspace.name, why, cx);
                }
                this.pr_work.archiving.remove(&url);
                this.finish_pr(&url, cx);
                this.notice = Some(format!("#{number} is done: archiving {}.", workspace.name));
                this.archive_workspace_now(workspace, branch, None, window, cx);
            });
        })
        .detach();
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

    // --- What the panel's menus do ---

    pub(super) fn set_pr_watch_option(
        &mut self,
        url: &str,
        option: WatchOption,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = &pr_key(url);
        // Who auto-fix tells, and which workspace is archived: the panel's.
        let agent = self.session_panel_agent_terminal();
        let workspace = self.selected.clone();
        let watch = self.pr_watch.entry(url);
        match option {
            WatchOption::AutoFix => {
                watch.auto_fix = on;
                if on {
                    watch.agent_id = agent.or(watch.agent_id.take());
                    watch.fix_since = Some(iso8601(now_ms()));
                    // Failures already seen are news to the agent.
                    watch.reported_failures = None;
                }
            }
            WatchOption::MergeWhenReady => {
                watch.merge_when_ready = on;
                watch.merge_tried = None;
            }
            WatchOption::AutoArchive => watch.auto_archive = on,
        }
        if watch.workspace_path.is_none() {
            watch.workspace_path = workspace;
        }
        if on {
            watch.finished = false;
            self.pr_work.archive_put_off.remove(url);
            self.pr_work.merge_failures.remove(url);
        }
        self.save_pr_watch(cx);
        if on {
            self.poll_pr(url.to_owned(), window, cx);
        }
        cx.notify();
    }

    pub(super) fn dismiss_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        let watch = self.pr_watch.entry(&pr_key(url));
        watch.dismissed = true;
        // A dismissed pull request is no longer acted on either.
        watch.auto_fix = false;
        watch.merge_when_ready = false;
        watch.auto_archive = false;
        self.save_pr_watch(cx);
        cx.notify();
    }

    /// Convert to draft, or mark ready for review.
    pub(super) fn set_pr_draft(
        &mut self,
        url: &str,
        draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((owner, repo, number)) = review::parse_pr_reference(url) else {
            return;
        };
        let tools = self.pr_tools();
        let url = url.to_owned();
        cx.spawn_in(window, async move |this, cx| {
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
            let _ = this.update_in(cx, |this, window, cx| {
                this.notice = Some(match done {
                    Ok(()) if draft => format!("#{number} is a draft."),
                    Ok(()) => format!("#{number} is ready for review."),
                    Err(error) => error,
                });
                this.poll_pr(url, window, cx);
            });
        })
        .detach();
    }

    /// Show a pull request's changes in Code Review.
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
        if let Some(path) = &self.selected {
            self.vcs_mode.remove(path);
        }
        self.show_single_tab(tempest_core::types::PaneTabKind::PrDashboard, window, cx);
        cx.notify();
    }

    /// Whether a pull request is known to be merged or closed.
    pub(super) fn pr_is_done(&self, url: &str) -> bool {
        self.pr_statuses
            .get(&pr_key(url))
            .and_then(|(_, detail)| detail.as_ref())
            .is_some_and(|detail| matches!(detail.state, DetailState::Merged | DetailState::Closed))
    }
}
