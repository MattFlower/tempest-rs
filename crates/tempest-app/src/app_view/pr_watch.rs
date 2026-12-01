//! Keeping up with pull requests: what each one in the Session panel's
//! list looks like now, and acting for the ones that are watched
//! (auto-fix, merge when ready, auto-archive).
//!
//! The selected workspace's pull requests are asked about every
//! [`SELECTED_EVERY`] while the panel is open; watched ones elsewhere
//! every [`WATCHED_EVERY`]. Each ask runs `gh` on a background thread.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use tempest_control::service::{Caller, Control};
use tempest_control::types::SendMessageParams;
use tempest_core::pr::review::{self, Detail, DetailState};
use tempest_core::pr::watch::{self, Action, Feedback, Watch, WatchStore};
use tempest_core::time::{iso8601, now_ms};

use super::AppView;
use crate::session_panel::WatchOption;

/// How often the loop looks at what is due.
const TICK: Duration = Duration::from_secs(5);
/// The selected workspace's pull requests, while the panel shows them.
const SELECTED_EVERY: Duration = Duration::from_secs(20);
/// Watched pull requests anywhere else.
const WATCHED_EVERY: Duration = Duration::from_secs(120);

impl AppView {
    pub(super) fn start_pr_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pr_watch = WatchStore::load(WatchStore::file(&self.paths));
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update_in(cx, |this, window, cx| this.poll_prs(window, cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    /// The pull requests the panel lists for the selected workspace.
    fn selected_prs(&self) -> Vec<String> {
        let Some(path) = self.selected.as_deref() else {
            return Vec::new();
        };
        let mut urls: Vec<String> = self.panel_prs.get(path).cloned().unwrap_or_default();
        if let Some(known) = self.session.as_ref().and_then(|session| session.pr_state(path))
            && !urls.contains(&known.pr_url)
        {
            urls.insert(0, known.pr_url.clone());
        }
        urls.retain(|url| !self.pr_watch.get(url).dismissed);
        urls
    }

    fn poll_prs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = if self.session_panel_visible { self.selected_prs() } else { Vec::new() };
        let watched: Vec<String> = self
            .pr_watch
            .prs
            .iter()
            .filter(|(_, watch)| watch.is_active())
            .map(|(url, _)| url.clone())
            .collect();
        let mut due: Vec<String> = Vec::new();
        for url in selected.iter().chain(&watched) {
            let every = if selected.contains(url) { SELECTED_EVERY } else { WATCHED_EVERY };
            let fresh = self.pr_statuses.get(url).is_some_and(|(at, _)| at.elapsed() < every);
            if !fresh && !due.contains(url) {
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
                // On a failure what was known stays shown; the next poll tries again.
                if let Ok((detail, feedback)) = fetched {
                    this.pr_statuses.insert(url.clone(), (Instant::now(), Some(detail.clone())));
                    this.act_on_pr(&url, &detail, feedback.as_ref(), window, cx);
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
            self.save_pr_watch();
        }
        for action in actions {
            match action {
                Action::Tell(message) => self.tell_agent(&watch, message, cx),
                Action::Merge { head_oid } => self.merge_when_ready(detail, head_oid, cx),
                Action::Archive { delete_branch } => {
                    self.auto_archive(&watch, detail, delete_branch, window, cx)
                }
            }
        }
    }

    fn save_pr_watch(&self) {
        if let Err(error) = self.pr_watch.save() {
            eprintln!("[tempest] could not save pr-watch.json: {error}");
        }
    }

    /// Type a message into the agent auto-fix works with.
    fn tell_agent(&mut self, watch: &Watch, message: String, cx: &mut Context<Self>) {
        let (Some(agent), Some(host)) = (watch.agent_id.clone(), self.host.as_ref()) else {
            self.notice =
                Some("Auto-fix has news for an agent, but no agent tab is running.".to_owned());
            return;
        };
        let (client, paths) = (host.client().clone(), self.paths.clone());
        cx.spawn(async move |this, cx| {
            let sent = cx
                .background_executor()
                .spawn(async move {
                    let mut control = Control::new(client, paths, Caller::default());
                    control.send(SendMessageParams {
                        target_id: agent,
                        message,
                        from_agent_id: None,
                        no_header: true,
                        raw: false,
                        now: false,
                        enter: None,
                    })
                })
                .await;
            if let Err(error) = sent {
                let _ = this.update(cx, |this, cx| {
                    this.notice =
                        Some(format!("Auto-fix could not tell the agent: {}", error.message));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn merge_when_ready(&mut self, detail: &Detail, head_oid: String, cx: &mut Context<Self>) {
        let tools = self.pr_tools();
        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let url = detail.url.clone();
        self.notice = Some(format!("Merging #{number}: its checks pass…"));
        cx.spawn(async move |this, cx| {
            let merged = cx
                .background_executor()
                .spawn(async move {
                    let method = watch::merge_method(&tools, &owner, &repo);
                    review::merge(&tools, &owner, &repo, number, method, &head_oid)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match merged {
                    Ok(()) => format!("Merged #{number}."),
                    Err(error) => format!("Could not merge #{number}: {error}"),
                });
                // Seen merged at the next poll.
                this.pr_statuses.remove(&url);
                cx.notify();
            });
        })
        .detach();
    }

    /// Archive the workspace a merged or closed pull request came from,
    /// unless that would lose work or stop an agent in the middle of a turn.
    fn auto_archive(
        &mut self,
        watch: &Watch,
        detail: &Detail,
        delete_branch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = watch.workspace_path.clone() else {
            return;
        };
        let Some(workspace) =
            self.workspaces.values().flatten().find(|workspace| workspace.path == path).cloned()
        else {
            return;
        };
        let said = |this: &mut Self, why: &str| {
            this.notice = Some(format!(
                "#{} is done; {} was not archived: {why}.",
                detail.number, workspace.name
            ));
        };
        // Only the workspace whose branch the pull request is.
        let branch = self.sidebar_info.get(&path).and_then(|info| info.bookmark_name.clone());
        if branch.as_deref() != Some(detail.head_ref_name.as_str()) {
            return said(self, "it is no longer on the pull request's branch");
        }
        if workspace.path == workspace.repo_path {
            return said(self, "it is the repository's own folder");
        }
        use tempest_core::attention::Activity;
        if self
            .workspace_activity(&path)
            .is_some_and(|activity| matches!(activity, Activity::Working | Activity::NeedsInput))
        {
            return said(self, "an agent in it is busy");
        }
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let tools = self.pr_tools();
        let number = detail.number;
        cx.spawn_in(window, async move |this, cx| {
            let checked = {
                let path = PathBuf::from(&workspace.path);
                let workspace_path = workspace.path.clone();
                let manager = manager.clone();
                cx.background_executor()
                    .spawn(async move {
                        let dirty = watch::has_uncommitted_work(&tools, &path);
                        let branch = delete_branch
                            .then(|| manager.lock().deletable_branch(&workspace_path))
                            .flatten();
                        (dirty, branch)
                    })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let (dirty, branch) = checked;
                if dirty {
                    this.notice = Some(format!(
                        "#{number} is done; {} was not archived: it has uncommitted changes.",
                        workspace.name
                    ));
                    cx.notify();
                    return;
                }
                this.notice = Some(format!("#{number} is done: archiving {}.", workspace.name));
                this.archive_workspace_now(workspace, branch, None, window, cx);
            });
        })
        .detach();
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
        }
        self.save_pr_watch();
        if on {
            self.poll_pr(url.to_owned(), window, cx);
        }
        cx.notify();
    }

    pub(super) fn dismiss_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        let watch = self.pr_watch.entry(url);
        watch.dismissed = true;
        // A dismissed pull request is no longer acted on either.
        watch.auto_fix = false;
        watch.merge_when_ready = false;
        watch.auto_archive = false;
        self.save_pr_watch();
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
            .get(url)
            .and_then(|(_, detail)| detail.as_ref())
            .is_some_and(|detail| matches!(detail.state, DetailState::Merged | DetailState::Closed))
    }
}
