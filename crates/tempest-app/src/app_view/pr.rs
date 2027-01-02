//! Pull requests for the selected worktree: opening one, pushing more
//! to it, and showing it in the browser.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, Focusable, PromptLevel, Window};
use tempest_core::change_review::CANCELLED_ERROR;
use tempest_core::config::PathResolver;
use tempest_core::hosts;
use tempest_core::pane::{PaneTab, default_worktree_tab};
use tempest_core::pr::review::{self, Mergeable, ReviewEvent};
use tempest_core::pr::review_sessions::ReviewSessions;
use tempest_core::pr::{self, AgentContext, CancellableProcessRunner, NewPr, Tools};
use tempest_core::pr_auto_review::{
    AutoReviewPrKey, AutoReviewPrMeta, AutoReviewPrRecord, AutoReviewRequestMode, AutoReviewRun,
    AutoReviewTrigger, Eligibility, PostedReviewRecord, SkipReason, build_post_payload,
    default_summary_for_selected, evaluate_eligibility, fetch_auto_review_candidates,
    fetch_auto_review_meta_batch, load_all_records as load_all_auto_review_records,
    pr_key as auto_review_pr_key, propagate_posted_across_runs, reconcile_posted_comments,
    run_pr_auto_review, save_record as save_auto_review_record, submit_auto_review_comments,
};
use tempest_core::session_state::OpenPrState;
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_core::types::PaneTabKind;
use tempest_core::types::VcsType;
use tempest_core::vcs::git_changes::GitChanges;
use tempest_core::worktree::Worktree;

use super::AppView;
use super::core::AppCore;
use super::dialogs::Dialog;
use super::diff_comments::hosted_matches_worktree_agent;
use super::host_repos::BoundHcRunner;
use super::pr_auto_review::{InProgressRun, QueuedAutoReview};
use crate::browser_view::PickAgent;
use crate::pr_review_view::{
    CheckAgentTarget, InProgressReviewInfo, PrAutoReviewSnapshot, PrReviewView,
};

/// Said instead of showing the pull request that a branch of the same name has.
const PUSHED_ELSEWHERE: &str =
    "No pull request found for this branch. Tempest found no sign that it is pushed to origin.";

/// Said when GitHub could not verify whether a same-account fork was renamed.
const UNVERIFIED_FORK: &str =
    "Could not verify this branch's fork repository on GitHub. Try again shortly.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BranchMatch {
    Matches,
    Different,
    Unresolved,
}

/// Whether a pull request into `origin` belongs to this branch, whose push
/// destination is `pushed_to`. One from a fork matches only when this branch
/// pushes to that fork (checking the full `owner/repo` when GitHub reports
/// it, and using `resolve` for same-owner forks that may have been renamed on
/// GitHub while the local remote kept its old name), and one from a different
/// remote branch name does not match.
fn is_head_of_branch(
    head_ref_name: &str,
    is_cross_repository: bool,
    head_owner: &str,
    head_repo: Option<&str>,
    origin: &str,
    pushed_to: &review::PushTarget,
    mut resolve: impl FnMut(&str) -> review::RepoSlugResolution,
) -> BranchMatch {
    match pushed_to {
        review::PushTarget::Unread => BranchMatch::Matches,
        review::PushTarget::Unknown => BranchMatch::Different,
        review::PushTarget::Known { slugs, branch } => {
            if !head_ref_name.is_empty() && branch.as_deref() != Some(head_ref_name) {
                return BranchMatch::Different;
            }
            if !is_cross_repository {
                return if slugs.iter().any(|slug| slug.eq_ignore_ascii_case(origin)) {
                    BranchMatch::Matches
                } else {
                    BranchMatch::Different
                };
            }
            if let Some(head_repo) = head_repo.and_then(review::repo_key) {
                if slugs.iter().any(|slug| slug.eq_ignore_ascii_case(&head_repo)) {
                    return BranchMatch::Matches;
                }
                let Some((head_owner, _)) = head_repo.split_once('/') else {
                    return BranchMatch::Different;
                };
                let mut saw_unavailable = false;
                for slug in slugs.iter().filter_map(|slug| review::repo_key(slug)) {
                    if slug.eq_ignore_ascii_case(origin) {
                        continue;
                    }
                    if !slug
                        .split_once('/')
                        .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(head_owner))
                    {
                        continue;
                    }
                    match resolve(&slug) {
                        review::RepoSlugResolution::Canonical(resolved) => {
                            if review::repo_key(&resolved).is_some_and(|canon| canon == head_repo) {
                                return BranchMatch::Matches;
                            }
                        }
                        review::RepoSlugResolution::Unavailable => {
                            saw_unavailable = true;
                        }
                    }
                }
                return if saw_unavailable {
                    BranchMatch::Unresolved
                } else {
                    BranchMatch::Different
                };
            }
            if !head_owner.is_empty()
                && slugs
                    .iter()
                    .filter_map(|slug| slug.split_once('/'))
                    .any(|(owner, _)| owner.eq_ignore_ascii_case(head_owner))
            {
                BranchMatch::Matches
            } else {
                BranchMatch::Different
            }
        }
    }
}

/// Whether `found`, a pull request into `origin`, belongs to this branch,
/// whose push destination is `pushed_to`. One from a fork is only when that
/// is where it goes, and one from a different remote branch name is not.
fn is_of_branch(
    found: &pr::detail::PrDetail,
    origin: &str,
    pushed_to: &review::PushTarget,
    resolve: impl FnMut(&str) -> review::RepoSlugResolution,
) -> BranchMatch {
    is_head_of_branch(
        &found.head_ref_name,
        found.is_cross_repository,
        &found.head_owner,
        found.head_repo.as_deref(),
        origin,
        pushed_to,
        resolve,
    )
}

fn is_looked_up_of_branch(
    found: &pr::LookedUpPr,
    origin: &str,
    pushed_to: &review::PushTarget,
    resolve: impl FnMut(&str) -> review::RepoSlugResolution,
) -> BranchMatch {
    is_head_of_branch(
        &found.head_ref_name,
        found.is_cross_repository,
        &found.head_owner,
        found.head_repo.as_deref(),
        origin,
        pushed_to,
        resolve,
    )
}

/// Where a worktree's own git is asked about its pull request: here, or
/// on the host its folder is on. `gh` always runs here, told which
/// repository: see `tempest_core::pr::host`.
pub(super) enum PrPlace {
    Here,
    Host { runner: BoundHcRunner, folder: String },
}

/// Where `gh` runs for a folder on another machine. Any directory here
/// will do: it is told the repository, and the folder is not here.
pub(super) fn gh_cwd_here() -> PathBuf {
    std::env::temp_dir()
}

impl AppCore {
    pub(super) fn pr_tools(&self) -> Tools {
        Tools::new(&self.config, &PathResolver::default())
    }

    /// Where the pull request work of the worktree at `path` is done.
    pub(super) fn pr_place(&self, path: &str) -> Result<PrPlace, String> {
        let Some((machine, folder)) = hosts::parse_host_path(path) else {
            return Ok(PrPlace::Here);
        };
        let runner = self.bound_host_runner(machine)?;
        Ok(PrPlace::Host { runner, folder: folder.to_owned() })
    }

    pub(super) fn worktree_pr_state(&self, worktree_path: &str) -> Option<&OpenPrState> {
        self.session
            .as_ref()
            .and_then(|session| session.pr_state(worktree_path))
            .or_else(|| self.discovered_pr_states.get(worktree_path))
    }

    pub(super) fn remember_pr(
        &mut self,
        worktree_path: &str,
        pr: OpenPrState,
        cx: &mut Context<Self>,
    ) {
        self.discovered_pr_states.insert(worktree_path.to_owned(), pr.clone());
        if let Some(session) = &mut self.session {
            session.save_pr_state(worktree_path, Some(pr));
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// The repositories and worktrees here, for finding where a pull
    /// request is checked out.
    pub(super) fn local_repos(&self) -> Vec<pr::review::LocalRepo> {
        self.repos
            .iter()
            .map(|repo| {
                let worktrees: Vec<(String, String, Option<String>)> = self
                    .worktrees
                    .get(&repo.id)
                    .into_iter()
                    .flatten()
                    .map(|worktree| {
                        let branch = self
                            .sidebar_info
                            .get(&worktree.path)
                            .and_then(|info| info.bookmark_name.clone());
                        (worktree.name.clone(), worktree.path.clone(), branch)
                    })
                    .collect();
                let pr_checkouts = worktrees
                    .iter()
                    .filter_map(|(_, path, _)| {
                        self.pr_checkouts
                            .get(path)
                            .filter(|link| {
                                link.number > 0 && pr::is_valid_repo_slug(&link.repo_slug)
                            })
                            .map(|link| {
                                (
                                    path.clone(),
                                    pr::review::LocalPrCheckout {
                                        repo_slug: link.repo_slug.clone(),
                                        number: link.number,
                                        branch: link.branch.clone(),
                                        head_oid: link.head_oid.clone(),
                                    },
                                )
                            })
                    })
                    .collect();
                pr::review::LocalRepo {
                    id: repo.id.clone(),
                    name: repo.name.clone(),
                    path: repo.path.clone(),
                    vcs: repo.vcs_type,
                    worktrees,
                    pr_checkouts,
                }
            })
            .collect()
    }

    /// Write `review-sessions.json` off the main thread, a later state
    /// never overwritten by an earlier one, and tell every open PR Review.
    pub(super) fn save_review_sessions(&mut self, cx: &mut Context<Self>) {
        let sessions = self.review_sessions.clone();
        let sessions_for_views = sessions.clone();
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                if let Some(review) = review {
                    let sessions = sessions_for_views.clone();
                    review.update(cx, |view, cx| view.set_review_sessions(sessions, cx));
                }
            }
        });
        if !self.review_sessions_loaded {
            self.review_sessions_dirty = true;
            return;
        }
        self.review_sessions_saves += 1;
        let number = self.review_sessions_saves;
        let written = self.review_sessions_written.clone();
        let path = ReviewSessions::file(&self.paths);
        cx.background_executor()
            .spawn(async move {
                let mut written = written.lock();
                if *written > number {
                    return;
                }
                if let Err(error) = sessions.save(&path) {
                    eprintln!("tempest: could not save {}: {error}", path.display());
                }
                *written = number;
            })
            .detach();
    }
}

impl AppView {
    /// The selected worktree and how its history is kept. A folder on a
    /// host stands as a worktree of itself, kept with git (its git runs
    /// there: see [`PrPlace`]).
    fn pr_worktree(&self, cx: &gpui_kit::App) -> Option<(Worktree, VcsType)> {
        let path = self.selected.as_deref()?;
        if let Some((_, folder)) = hosts::parse_host_path(path) {
            let name = folder.trim_end_matches('/').rsplit('/').next().unwrap_or(folder);
            let worktree = Worktree {
                id: path.to_owned(),
                name: name.to_owned(),
                path: path.to_owned(),
                repo_path: path.to_owned(),
                title: None,
            };
            return Some((worktree, VcsType::Git));
        }
        let core = self.core.read(cx);
        let worktree =
            core.worktrees.values().flatten().find(|worktree| worktree.path == path)?.clone();
        let vcs = core
            .repos
            .iter()
            .find(|repo| repo.path == worktree.repo_path)
            .map_or(VcsType::Git, |repo| repo.vcs_type);
        Some((worktree, vcs))
    }

    pub(super) fn pr_tools(&self, cx: &gpui_kit::App) -> Tools {
        self.core.read(cx).pr_tools()
    }

    /// Make an existing pull request the worktree's, and show it.
    pub(super) fn link_pr(
        &mut self,
        worktree_path: &str,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pr = OpenPrState { bookmark_name: None, pr_url: url.clone(), linked: true };
        let key = super::pr_watch::pr_key(&url);
        self.core.update(cx, |core, cx| {
            core.remember_pr(worktree_path, pr, cx);
            // What was known was about another pull request, or none.
            core.pr_details.remove(worktree_path);
            core.poll_pr_or_queue(key, cx);
        });
        self.open_in_browser_tab(&url, window, cx);
    }

    /// Ask which pull request of the worktree's repository to check
    /// out for review.
    pub(super) fn open_review_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((worktree, _)) = self.pr_worktree(cx) else {
            return;
        };
        let Some(repo_id) = self
            .core
            .read(cx)
            .repos
            .iter()
            .find(|repo| repo.path == worktree.repo_path)
            .map(|r| r.id.clone())
        else {
            return;
        };
        let number = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 142"));
        self.open_dialog(Dialog::ReviewPr { repo_id, number }, window, cx);
    }

    /// Ask for the address of a pull request that is to be the worktree's.
    pub(super) fn open_link_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected.clone() else {
            return;
        };
        let url = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://github.com/owner/repo/pull/12")
        });
        self.open_dialog(Dialog::LinkPr { worktree, url }, window, cx);
    }

    /// Push to the worktree's pull request if it has one that is still
    /// open; otherwise ask what a new one should say (a draft or not).
    pub(super) fn open_or_update_pr(
        &mut self,
        draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((worktree, vcs)) = self.pr_worktree(cx) else {
            return;
        };
        let (known, tools, place) = {
            let core = self.core.read(cx);
            let known = core
                .worktree_pr_state(&worktree.path)
                .filter(|known| !core.pr_is_done(&known.pr_url))
                .cloned();
            (known, core.pr_tools(), core.pr_place(&worktree.path))
        };
        let path = PathBuf::from(&worktree.path);
        if let Some(known) = known {
            self.core.update(cx, |core, cx| {
                core.notice.set("Pushing to the pull request…".to_owned());
                cx.notify();
            });
            let core = self.core.clone();
            cx.spawn(async move |_this, cx| {
                let pushed = cx
                    .background_executor()
                    .spawn(async move {
                        match place? {
                            PrPlace::Here => pr::update_pr(
                                &tools,
                                &path,
                                vcs,
                                known.bookmark_name.as_deref(),
                                Some(known.pr_url.as_str()),
                            )
                            .map_err(|error| error.0),
                            PrPlace::Host { runner, folder } => pr::host::update_pr(
                                &tools,
                                &runner,
                                &folder,
                                &known.pr_url,
                                &gh_cwd_here(),
                            ),
                        }
                    })
                    .await;
                core.update(cx, |core, cx| {
                    core.notice.set(match pushed {
                        Ok(()) => "Pushed to the pull request.".to_owned(),
                        Err(error) => error,
                    });
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        self.open_pr_dialog(draft, window, cx);
    }

    /// Ask what a new pull request for the worktree should say.
    pub(super) fn open_pr_dialog(
        &mut self,
        draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((worktree, vcs)) = self.pr_worktree(cx) else {
            return;
        };
        let (tools, linked_issue, place) = {
            let core = self.core.read(cx);
            (
                core.pr_tools(),
                core.issue_links.get(&worktree.path).cloned(),
                core.pr_place(&worktree.path),
            )
        };
        let path = PathBuf::from(&worktree.path);
        let repo_path = PathBuf::from(&worktree.repo_path);
        let bookmark = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. my-feature"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("PR title"));
        let body = cx.new(|cx| TextareaState::new(window, cx).placeholder("PR description"));
        let dialog = Dialog::OpenPr {
            worktree: worktree.clone(),
            vcs,
            bookmark: bookmark.clone(),
            title: title.clone(),
            body: body.clone(),
            draft,
            uncommitted: 0,
        };
        self.open_dialog(dialog, window, cx);
        // Fill the form in from the work itself when the tools answer.
        cx.spawn_in(window, async move |this, cx| {
            let (defaults, uncommitted, warning) = cx
                .background_executor()
                .spawn(async move {
                    // A folder on a host: its git is asked there. What
                    // cannot be read is said, not taken for "clean".
                    let place = match place {
                        Ok(place) => place,
                        Err(error) => return (Default::default(), 0, Some(error)),
                    };
                    if let PrPlace::Host { runner, folder } = &place {
                        let mut defaults =
                            pr::host::default_title_and_body(runner, folder).unwrap_or_default();
                        if let Some(issue) = linked_issue {
                            let origin_slug = pr::host::origin_slug(runner, folder).ok();
                            defaults.body = tempest_core::issue::prefill_pr_body(
                                &defaults.body,
                                &issue,
                                origin_slug.as_deref(),
                            );
                        }
                        return match pr::host::uncommitted_files(runner, folder) {
                            Ok(count) => (defaults, count, None),
                            Err(error) => (
                                defaults,
                                0,
                                Some(format!(
                                    "Could not tell whether the host has uncommitted changes: {error}"
                                )),
                            ),
                        };
                    }
                    let mut defaults =
                        pr::default_title_and_body(&tools, &path, vcs).unwrap_or_default();
                    if let Some(issue) = linked_issue {
                        let origin_slug = pr::origin_slug(&tools, &repo_path);
                        defaults.body = tempest_core::issue::prefill_pr_body(
                            &defaults.body,
                            &issue,
                            origin_slug.as_deref(),
                        );
                    }
                    // jj commits as it goes; only git can leave work behind.
                    let uncommitted = match vcs {
                        VcsType::Git => {
                            GitChanges::new(&tools.git, &path).status().map_or(0, |s| {
                                let mut files: Vec<&str> =
                                    s.files.iter().map(|f| f.path.as_str()).collect();
                                files.sort_unstable();
                                files.dedup();
                                files.len()
                            })
                        }
                        VcsType::Jj => 0,
                    };
                    (defaults, uncommitted, None)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(state) = &mut this.dialog else {
                    return;
                };
                let Dialog::OpenPr { worktree: shown, uncommitted: count, .. } = &mut state.dialog
                else {
                    return;
                };
                if shown.path != worktree.path {
                    return;
                }
                *count = uncommitted;
                if let Some(warning) = warning
                    && state.error.is_none()
                {
                    state.error = Some(warning);
                }
                // What was typed while waiting is kept.
                if title.read(cx).value().is_empty() {
                    title.update(cx, |input, cx| input.set_value(defaults.title, window, cx));
                }
                if body.read(cx).value().is_empty() {
                    body.update(cx, |input, cx| input.set_value(defaults.body, window, cx));
                }
                if let Some(name) = defaults.bookmark_name
                    && bookmark.read(cx).value().is_empty()
                {
                    bookmark.update(cx, |input, cx| input.set_value(name, window, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Push the work and open the pull request the dialog describes.
    pub(super) fn create_pr(
        &mut self,
        worktree: Worktree,
        vcs: VcsType,
        new: NewPr,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tools = self.pr_tools(cx);
        let place = self.core.read(cx).pr_place(&worktree.path);
        cx.spawn_in(window, async move |this, cx| {
            let bookmark_name = new.bookmark_name.clone();
            let pr_title = new.title.clone();
            let pr_draft = new.draft;
            let (path, repo) = (PathBuf::from(&worktree.path), PathBuf::from(&worktree.repo_path));
            let opened =
                cx.background_executor()
                    .spawn(async move {
                        match place? {
                            PrPlace::Here => pr::open_pr(&tools, &path, &repo, vcs, &new)
                                .map_err(|error| error.0),
                            PrPlace::Host { runner, folder } => {
                                pr::host::open_pr(&tools, &runner, &folder, &new, &gh_cwd_here())
                            }
                        }
                    })
                    .await;
            let _ = this.update_in(cx, |this, window, cx| match opened {
                Ok(pr_url) => {
                    this.close_dialog(window, cx);
                    this.open_in_browser_tab(&pr_url, window, cx);
                    let url = super::pr_watch::pr_key(&pr_url);
                    this.core.update(cx, |core, cx| {
                        core.pr_details.remove(&worktree.path);
                        if let Some((_, _, number)) = pr::review::parse_pr_reference(&url) {
                            let head = bookmark_name.clone().or_else(|| {
                                core.sidebar_info
                                    .get(&worktree.path)
                                    .and_then(|info| info.bookmark_name.clone())
                            });
                            let entry = core
                                .discovered_branch_prs
                                .entry(worktree.path.clone())
                                .or_insert_with(|| super::pr_watch::DiscoveredBranchPrs {
                                    head: head.clone(),
                                    scanned_at: std::time::Instant::now(),
                                    prs: Vec::new(),
                                    is_review_checkout: false,
                                });
                            if entry.head != head || entry.is_review_checkout {
                                entry.head = head;
                                entry.prs.clear();
                                entry.is_review_checkout = false;
                            }
                            entry.scanned_at = std::time::Instant::now();
                            entry
                                .prs
                                .retain(|existing| super::pr_watch::pr_key(&existing.url) != url);
                            entry.prs.insert(
                                0,
                                pr::detail::BranchPr {
                                    number,
                                    url: url.clone(),
                                    title: pr_title,
                                    state: if pr_draft {
                                        pr::detail::PrState::Draft
                                    } else {
                                        pr::detail::PrState::Open
                                    },
                                },
                            );
                        }
                        core.remember_pr(
                            &worktree.path,
                            OpenPrState { bookmark_name, pr_url, linked: true },
                            cx,
                        );
                        // Asked about now, so that what Settings has new pull
                        // requests watched for starts at once.
                        core.poll_pr_or_queue(url, cx);
                    });
                }
                Err(error) => this.fail_dialog(error, cx),
            });
        })
        .detach();
    }

    /// Ask GitHub about the selected worktree's pull request, if what is
    /// known is more than a minute old.
    pub(super) fn refresh_pr_detail(&mut self, cx: &mut Context<Self>) {
        const FRESH: std::time::Duration = std::time::Duration::from_secs(60);
        let Some((worktree, vcs)) = self.pr_worktree(cx) else {
            return;
        };
        let tools = self.core.update(cx, |core, _| {
            if core.pr_details.get(&worktree.path).is_some_and(|(asked, _)| asked.elapsed() < FRESH)
            {
                return None;
            }
            // Marked as asked now, so that painting does not ask again meanwhile.
            let known = core.pr_details.get(&worktree.path).and_then(|(_, detail)| detail.clone());
            core.pr_details.insert(worktree.path.clone(), (std::time::Instant::now(), known));
            Some((core.pr_tools(), core.pr_place(&worktree.path)))
        });
        let Some((tools, place)) = tools else {
            return;
        };
        enum RefreshPr {
            Found(Box<pr::detail::PrDetail>),
            Unresolved(Box<pr::detail::PrDetail>),
        }
        let core = self.core.clone();
        cx.spawn(async move |_this, cx| {
            let (path, repo) = (PathBuf::from(&worktree.path), PathBuf::from(&worktree.repo_path));
            let detail = cx
                .background_executor()
                .spawn(async move {
                    match place {
                        Ok(PrPlace::Host { runner, folder }) => for_head_and_target_still_there(
                            || {
                                let head = pr::host::current_branch(&runner, &folder)?;
                                let target = pr::host::push_target(&runner, &folder, &head);
                                Some((head, target))
                            },
                            |head, target| {
                                let slug = pr::host::origin_slug(&runner, &folder).ok()?;
                                let lookup_head = match target {
                                    review::PushTarget::Known { branch: Some(name), .. } => {
                                        name.as_str()
                                    }
                                    review::PushTarget::Known { branch: None, .. }
                                    | review::PushTarget::Unknown => return None,
                                    review::PushTarget::Unread => head,
                                };
                                let found = pr::detail::fetch_in(
                                    &tools,
                                    &slug,
                                    lookup_head,
                                    &gh_cwd_here(),
                                )?;
                                match is_of_branch(&found, &slug, target, |repo_slug| {
                                    review::resolve_repo_slug(&tools, repo_slug)
                                }) {
                                    BranchMatch::Matches => Some(RefreshPr::Found(Box::new(found))),
                                    BranchMatch::Different => None,
                                    BranchMatch::Unresolved => {
                                        Some(RefreshPr::Unresolved(Box::new(found)))
                                    }
                                }
                            },
                        ),
                        Ok(PrPlace::Here) => for_head_and_target_still_there(
                            || {
                                let head = pr::current_head(&tools, &path, vcs)?;
                                let target = review::push_target(&tools, &path, &head);
                                Some((head, target))
                            },
                            |head, target| {
                                let slug = pr::origin_slug(&tools, &repo)?;
                                let lookup_head = match target {
                                    review::PushTarget::Known { branch: Some(name), .. } => {
                                        name.as_str()
                                    }
                                    review::PushTarget::Known { branch: None, .. }
                                    | review::PushTarget::Unknown => return None,
                                    review::PushTarget::Unread => head,
                                };
                                let found =
                                    pr::detail::fetch_in(&tools, &slug, lookup_head, &repo)?;
                                match is_of_branch(&found, &slug, target, |repo_slug| {
                                    review::resolve_repo_slug(&tools, repo_slug)
                                }) {
                                    BranchMatch::Matches => Some(RefreshPr::Found(Box::new(found))),
                                    BranchMatch::Different => None,
                                    BranchMatch::Unresolved => {
                                        Some(RefreshPr::Unresolved(Box::new(found)))
                                    }
                                }
                            },
                        ),
                        Err(_) => Ok(None),
                    }
                })
                .await;
            core.update(cx, |core, cx| {
                // The branch changed while GitHub was asked: what it said
                // is about another branch, so it is neither linked nor
                // shown, and the next paint asks again.
                let Ok(detail) = detail else {
                    core.pr_details.remove(&worktree.path);
                    cx.notify();
                    return;
                };
                if let Some((RefreshPr::Unresolved(found), head)) = detail {
                    // Only keep a cached detail if it was already verified for this exact
                    // branch and PR, replacing it with the freshly fetched state so a
                    // stale Open snapshot can never override a newer Merged/Closed poll.
                    let target_head = if found.head_ref_name.is_empty() {
                        head.as_str()
                    } else {
                        found.head_ref_name.as_str()
                    };
                    let same_pr = core
                        .pr_details
                        .get(&worktree.path)
                        .and_then(|(_, d)| d.as_ref())
                        .is_some_and(|prev| {
                            prev.head_ref_name == target_head
                                && super::pr_watch::pr_key(&prev.url)
                                    == super::pr_watch::pr_key(&found.url)
                        });
                    let next = same_pr.then_some(*found);
                    core.pr_details
                        .insert(worktree.path.clone(), (std::time::Instant::now(), next));
                    cx.notify();
                    return;
                }
                let detail = detail.and_then(|(found, head)| match found {
                    RefreshPr::Found(detail) => Some((*detail, head)),
                    RefreshPr::Unresolved(_) => None,
                });
                // A pull request found this way is the worktree's from now
                // on, so that Update PR pushes to it.
                let known = core
                    .worktree_pr_state(&worktree.path)
                    .map(|known| super::pr_watch::pr_key(&known.pr_url));
                if let Some((detail, head)) = &detail {
                    let key = super::pr_watch::pr_key(&detail.url);
                    if known.as_deref() != Some(key.as_str())
                        && known.as_deref().is_none_or(|url| core.pr_is_done(url))
                    {
                        let bookmark_name = (vcs == VcsType::Jj).then(|| head.clone());
                        let pr = OpenPrState {
                            bookmark_name,
                            pr_url: detail.url.clone(),
                            linked: false,
                        };
                        core.remember_pr(&worktree.path, pr, cx);
                    }
                    if !core.pr_watch.get(&key).dismissed
                        && !core.pr_statuses.contains_key(&key)
                        && !core.pr_work.is_polling(&key)
                    {
                        core.poll_pr_or_queue(key, cx);
                    }
                }
                let detail = detail.map(|(detail, _)| detail);
                core.pr_details.insert(worktree.path.clone(), (std::time::Instant::now(), detail));
                cx.notify();
            });
        })
        .detach();
    }

    /// Show the worktree's pull request: the one opened from here, or
    /// the one GitHub has for its branch.
    pub(super) fn view_pr_in_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((worktree, vcs)) = self.pr_worktree(cx) else {
            return;
        };
        let (trusted_url, unlinked_remembered_key) = {
            let core = self.core.read(cx);
            match core.worktree_pr_state(&worktree.path) {
                Some(known) => {
                    let key = super::pr_watch::pr_key(&known.pr_url);
                    let opened_by_session =
                        core.panel_prs.get(&worktree.path).is_some_and(|urls| {
                            urls.iter().any(|listed| super::pr_watch::pr_key(listed) == key)
                        }) || core
                            .pr_work
                            .pr_origin_agent
                            .get(&key)
                            .is_some_and(|(wt, _)| wt == &worktree.path);
                    if known.linked || opened_by_session {
                        (Some(known.pr_url.clone()), None)
                    } else {
                        (None, Some(key))
                    }
                }
                None => (None, None),
            }
        };
        if let Some(url) = trusted_url {
            self.open_in_browser_tab(&url, window, cx);
            return;
        }
        let tools = self.pr_tools(cx);
        let place = self.core.read(cx).pr_place(&worktree.path);
        cx.spawn_in(window, async move |this, cx| {
            let (path, repo) = (PathBuf::from(&worktree.path), PathBuf::from(&worktree.repo_path));
            let found = cx
                .background_executor()
                .spawn(async move {
                    if let PrPlace::Host { runner, folder } = place? {
                        let cwd = gh_cwd_here();
                        let slug = pr::host::origin_slug(&runner, &folder)?;
                        let head = pr::host::current_branch_checked(&runner, &folder)?
                            .ok_or_else(|| "This worktree is not on a branch.".to_owned())?;
                        let target = pr::host::push_target(&runner, &folder, &head);
                        let lookup_head = match &target {
                            review::PushTarget::Known { branch: Some(name), .. } => name.as_str(),
                            review::PushTarget::Known { branch: None, .. } => {
                                return Err(PUSHED_ELSEWHERE.to_owned());
                            }
                            review::PushTarget::Unknown | review::PushTarget::Unread => {
                                head.as_str()
                            }
                        };
                        let resolved_slugs =
                            std::cell::RefCell::new(
                                HashMap::<String, review::RepoSlugResolution>::new(),
                            );
                        let resolve_slug = |repo_slug: &str| {
                            let key = repo_slug.to_ascii_lowercase();
                            if let Some(cached) = resolved_slugs.borrow().get(&key) {
                                return cached.clone();
                            }
                            let resolved = review::resolve_repo_slug(&tools, repo_slug);
                            resolved_slugs.borrow_mut().insert(key, resolved.clone());
                            resolved
                        };
                        let found = pr::lookup_pr_matching_in(
                            &tools,
                            &slug,
                            lookup_head,
                            &cwd,
                            |candidate| {
                                is_looked_up_of_branch(candidate, &slug, &target, &resolve_slug)
                                    == BranchMatch::Matches
                            },
                        )?;
                        match is_looked_up_of_branch(&found, &slug, &target, &resolve_slug) {
                            BranchMatch::Matches => {}
                            BranchMatch::Different => return Err(PUSHED_ELSEWHERE.to_owned()),
                            BranchMatch::Unresolved => return Err(UNVERIFIED_FORK.to_owned()),
                        }
                        let url = pr::checks::safe_http_url(&found.url)
                            .map(str::to_owned)
                            .ok_or("Could not read this branch's pull request from GitHub.")?;
                        return Ok((url, None));
                    }
                    let head = pr::current_head(&tools, &path, vcs)
                        .ok_or_else(|| "This worktree is not on a branch.".to_owned())?;
                    let target = review::push_target(&tools, &path, &head);
                    let lookup_head = match &target {
                        review::PushTarget::Known { branch: Some(name), .. } => name.as_str(),
                        review::PushTarget::Known { branch: None, .. } => {
                            return Err(PUSHED_ELSEWHERE.to_owned());
                        }
                        review::PushTarget::Unknown | review::PushTarget::Unread => head.as_str(),
                    };
                    let resolved_slugs = std::cell::RefCell::new(HashMap::<
                        String,
                        review::RepoSlugResolution,
                    >::new());
                    let resolve_slug = |repo_slug: &str| {
                        let key = repo_slug.to_ascii_lowercase();
                        if let Some(cached) = resolved_slugs.borrow().get(&key) {
                            return cached.clone();
                        }
                        let resolved = review::resolve_repo_slug(&tools, repo_slug);
                        resolved_slugs.borrow_mut().insert(key, resolved.clone());
                        resolved
                    };
                    let (slug, found) =
                        pr::lookup_pr_matching(&tools, &repo, lookup_head, |slug, candidate| {
                            is_looked_up_of_branch(candidate, slug, &target, &resolve_slug)
                                == BranchMatch::Matches
                        })?;
                    match is_looked_up_of_branch(&found, &slug, &target, &resolve_slug) {
                        BranchMatch::Matches => {}
                        BranchMatch::Different => return Err(PUSHED_ELSEWHERE.to_owned()),
                        BranchMatch::Unresolved => return Err(UNVERIFIED_FORK.to_owned()),
                    }
                    let url = pr::checks::safe_http_url(&found.url)
                        .map(str::to_owned)
                        .ok_or("Could not read this branch's pull request from GitHub.")?;
                    Ok::<_, String>((url, (vcs == VcsType::Jj).then_some(head)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                Ok((pr_url, bookmark_name)) => {
                    this.open_in_browser_tab(&pr_url, window, cx);
                    let key = super::pr_watch::pr_key(&pr_url);
                    this.core.update(cx, |core, cx| {
                        core.remember_pr(
                            &worktree.path,
                            OpenPrState { bookmark_name, pr_url, linked: false },
                            cx,
                        );
                        if !core.pr_statuses.contains_key(&key) && !core.pr_work.is_polling(&key) {
                            core.poll_pr_or_queue(key, cx);
                        }
                    });
                }
                Err(error) => {
                    this.core.update(cx, |core, cx| {
                        // If an automatically remembered (unlinked) PR fails
                        // push-target validation, drop it so stale persisted
                        // associations cannot keep overriding lookups.
                        if error == PUSHED_ELSEWHERE
                            && let Some(stale_key) = unlinked_remembered_key.as_deref()
                            && core.worktree_pr_state(&worktree.path).is_some_and(|saved| {
                                !saved.linked && super::pr_watch::pr_key(&saved.pr_url) == stale_key
                            })
                        {
                            core.discovered_pr_states.remove(&worktree.path);
                            if let Some(session) = &mut core.session {
                                session.save_pr_state(&worktree.path, None);
                            }
                            core.pr_details.remove(&worktree.path);
                            core.schedule_save(cx);
                        }
                        core.notice.set(error);
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    /// Show PR Review over the window, or put it away and go back to
    /// the worktree's tabs.
    pub(super) fn set_pr_review_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pr_review_open == open {
            return;
        }
        self.pr_review_open = open;
        if open {
            // These cover the same place: one at a time.
            self.pr_triage_open = false;
            self.fan_out_view = None;
            self.managing = None;
            self.scheduled_work = None;
            self.claude_cloud = None;
            self.change_reviews = None;
            self.architecture = None;
            // Out of the tab behind, which would go on taking the keys.
            self.focus.focus(window, cx);
        } else {
            if let Some(view) = &self.pr_review {
                view.update(cx, |view, cx| view.closed(cx));
            }
            // On the next paint, after whatever comes next (another
            // worktree, a new tab) has been chosen.
            self.refocus = true;
        }
        cx.notify();
    }

    /// Make the PR Review view when it is shown, and keep it told about
    /// the worktrees here.
    pub(super) fn sync_pr_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::pr_review_view::{PrReviewEvent, PrReviewView};
        if !self.pr_review_open {
            self.pr_review_shown = false;
            return;
        }
        let repos = self.core.read(cx).local_repos();
        let newly_shown = !std::mem::replace(&mut self.pr_review_shown, true);
        let pending = self.pending_review.take();
        let pending_summary = self.pending_review_summary.take();
        match &self.pr_review {
            Some(view) => {
                let (config, lsp) = {
                    let core = self.core.read(cx);
                    (core.config.clone(), core.lsp.clone())
                };
                view.update(cx, |view, cx| {
                    view.set_config(&config, cx);
                    view.set_lsp(lsp);
                    view.set_repos(repos, cx);
                    if newly_shown {
                        view.shown(cx);
                    }
                    if let Some(pr) = pending {
                        view.open_changes(pr, cx);
                    } else if let Some(pr) = pending_summary {
                        view.open_pr(pr, cx);
                    }
                });
                if newly_shown {
                    view.focus_handle(cx).focus(window, cx);
                }
                self.sync_pr_review_checks_context(cx);
            }
            None => {
                let (tools, paths, history, config, lsp, sessions) = {
                    let core = self.core.read(cx);
                    (
                        core.pr_tools(),
                        core.paths.clone(),
                        core.history.clone(),
                        core.config.clone(),
                        core.lsp.clone(),
                        core.review_sessions.clone(),
                    )
                };
                let view = cx.new(|cx| {
                    let view = PrReviewView::new(tools, repos, window, cx)
                        .with_paths(paths)
                        .with_history(history)
                        .with_config(config);
                    match lsp {
                        Some(lsp) => view.with_lsp(lsp),
                        None => view,
                    }
                });
                cx.subscribe_in(&view, window, |this, _, event: &PrReviewEvent, window, cx| {
                    match event {
                        // What is opened from PR Review is shown in
                        // place of it.
                        PrReviewEvent::OpenUrl(url) => {
                            // Without a pane it opens in the default browser,
                            // and PR Review stays.
                            if this.current_pane(cx).is_some() {
                                this.set_pr_review_open(false, window, cx);
                            }
                            this.open_in_browser_tab(&url.clone(), window, cx)
                        }
                        PrReviewEvent::OpenExternally(url) => {
                            if let Some(safe) = tempest_core::pr::checks::safe_http_url(url) {
                                cx.open_url(safe);
                            }
                        }
                        PrReviewEvent::ShowWorktree(path) => {
                            let path = path.clone();
                            this.set_pr_review_open(false, window, cx);
                            this.select_worktree(&path, window, cx);
                        }
                        PrReviewEvent::CheckOut { repo_id, slug, number, stay_in_review } => {
                            let slug = Some(slug.clone());
                            this.check_out_pr_with_options(
                                repo_id.clone(),
                                slug,
                                *number,
                                *stay_in_review,
                                window,
                                cx,
                            )
                        }
                        PrReviewEvent::SendCheckFix {
                            worktree,
                            target,
                            pr_url,
                            pr_number,
                            head_oid,
                            check_run_keys,
                            message,
                            submission_id,
                            draft_rev,
                        } => {
                            this.send_check_fix(
                                CheckFixSend {
                                    worktree: worktree.clone(),
                                    target: target.clone(),
                                    pr_url: pr_url.clone(),
                                    pr_number: *pr_number,
                                    head_oid: head_oid.clone(),
                                    check_run_keys: check_run_keys.clone(),
                                    message: message.clone(),
                                    submission_id: *submission_id,
                                    draft_rev: *draft_rev,
                                },
                                window,
                                cx,
                            );
                        }
                        PrReviewEvent::ConfirmCheckFixLaunch { terminal_id } => {
                            let terminal_id = terminal_id.clone();
                            this.core.update(cx, |core, cx| {
                                core.confirm_pending_check_fix_launch_by_user(&terminal_id, cx);
                            });
                        }
                        PrReviewEvent::DismissCheckFixLaunch { terminal_id } => {
                            let terminal_id = terminal_id.clone();
                            this.core.update(cx, |core, cx| {
                                core.dismiss_pending_check_fix_launch(&terminal_id, cx);
                            });
                        }
                        PrReviewEvent::RerunFailedChecks {
                            owner,
                            repo,
                            number,
                            head_oid,
                            selected_checks,
                            run_ids,
                        } => {
                            let (owner, repo, number, head_oid, selected_checks, run_ids) = (
                                owner.clone(),
                                repo.clone(),
                                *number,
                                head_oid.clone(),
                                selected_checks.clone(),
                                run_ids.clone(),
                            );
                            this.core.update(cx, |core, cx| {
                                core.rerun_failed_checks(
                                    owner,
                                    repo,
                                    number,
                                    head_oid,
                                    selected_checks,
                                    run_ids,
                                    cx,
                                );
                            });
                        }
                        PrReviewEvent::SyncCheckContext => {
                            this.sync_pr_review_checks_context(cx);
                        }
                        PrReviewEvent::AskAgent {
                            worktree,
                            kind,
                            label,
                            pr,
                            prompt,
                            follow_up,
                            fresh,
                            link_session,
                        } => {
                            let ask = ReviewAsk {
                                worktree: worktree.clone(),
                                kind: *kind,
                                label: label.clone(),
                                pr: pr.clone(),
                                prompt: prompt.clone(),
                                follow_up: follow_up.clone(),
                                fresh: *fresh,
                                link_session: *link_session,
                            };
                            this.ask_about_pr(ask, window, cx);
                        }
                        PrReviewEvent::OpenFile { worktree, path, line, builtin_only } => {
                            let worktree = worktree.clone();
                            let raw_path = path.clone();
                            let line = line.map(|n| n as u32);
                            let builtin_only = *builtin_only;
                            let file_ref = tempest_core::file_links::FileRef::new(raw_path.clone(), line);
                            cx.spawn_in(window, async move |this, cx| {
                                let resolved = cx
                                    .background_executor()
                                    .spawn({
                                        let wt = worktree.clone();
                                        async move {
                                            use tempest_core::file_links::{ResolvedFile, resolve_local_file};
                                            match resolve_local_file(&file_ref, std::slice::from_ref(&wt), false) {
                                                ResolvedFile::Found(found) => {
                                                    let valid = std::fs::canonicalize(&wt)
                                                        .ok()
                                                        .zip(std::fs::canonicalize(&found).ok())
                                                        .and_then(|(canon_wt, canon_file)| {
                                                            let rel = canon_file
                                                                .strip_prefix(&canon_wt)
                                                                .ok()?;
                                                            let enters_vcs_meta = rel
                                                                .components()
                                                                .any(|c| {
                                                                    let s = c
                                                                        .as_os_str()
                                                                        .to_string_lossy();
                                                                    s.eq_ignore_ascii_case(".git")
                                                                        || s.eq_ignore_ascii_case(
                                                                            ".jj",
                                                                        )
                                                                });
                                                            (!enters_vcs_meta).then_some(())
                                                        })
                                                        .is_some();
                                                    if valid {
                                                        Ok(found)
                                                    } else {
                                                        Err("Refused to open file outside the checked-out worktree or inside VCS metadata.".to_owned())
                                                    }
                                                }
                                                ResolvedFile::Directory(dir) => {
                                                    Err(format!("“{dir}” is a folder, not a file."))
                                                }
                                                ResolvedFile::Ambiguous { name, count } => Err(format!(
                                                    "“{name}” matches {count} files in this worktree; use Go to File (⌘P) to choose one."
                                                )),
                                                ResolvedFile::NotFound(_) => {
                                                    Err(format!("File not found: {raw_path}"))
                                                }
                                                ResolvedFile::Error(msg) => Err(msg),
                                            }
                                        }
                                    })
                                    .await;
                                let _ = this.update_in(cx, |this, window, cx| match resolved {
                                    Ok(full_path) => {
                                        let editor = builtin_only
                                            .then_some(tempest_core::pane::EditorType::BuiltIn);
                                        this.set_pr_review_open(false, window, cx);
                                        this.select_worktree(&worktree, window, cx);
                                        this.open_file(&full_path, line, editor, window, cx);
                                    }
                                    Err(msg) => {
                                        this.notice.set(msg);
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        }
                        PrReviewEvent::OpenMermaid { title, diagram } => {
                            // Written off the main thread, then shown as
                            // any address from PR Review is.
                            let (paths, title, diagram) =
                                (this.core.read(cx).paths.clone(), title.clone(), diagram.clone());
                            cx.spawn_in(window, async move |this, cx| {
                                let written = cx
                                    .background_executor()
                                    .spawn(async move {
                                        crate::pr_review_view::write_mermaid_page(
                                            &paths, &title, &diagram,
                                        )
                                    })
                                    .await;
                                let _ = this.update_in(cx, |this, window, cx| match written {
                                    Ok(url) => {
                                        if this.current_pane(cx).is_some() {
                                            this.set_pr_review_open(false, window, cx);
                                        }
                                        this.open_in_browser_tab(&url, window, cx);
                                    }
                                    Err(error) => eprintln!("tempest: {error}"),
                                });
                            })
                            .detach();
                        }
                        PrReviewEvent::SetGuidePrebuild(enabled) => {
                            this.core.update(cx, |core, cx| {
                                core.config.pr_guide_prebuild = Some(*enabled);
                                core.save_config(cx);
                            });
                        }
                        PrReviewEvent::SetReviewTelemetryEnabled(enabled) => {
                            let enabled = *enabled;
                            this.change_config(
                                |config| config.set_review_telemetry_enabled(enabled),
                                cx,
                            );
                        }
                        PrReviewEvent::ExportReviewStats => {
                            this.export_review_stats(cx);
                        }
                        PrReviewEvent::SetListScope { ignored_repos, recent_only } => {
                            this.core.update(cx, |core, cx| {
                                core.config.pr_review_ignored_repos =
                                    (!ignored_repos.is_empty()).then(|| ignored_repos.clone());
                                core.config.pr_review_recent_only = recent_only.then_some(true);
                                core.save_config(cx);
                            });
                        }
                        PrReviewEvent::TogglePrMonitor {
                            worktree,
                            owner,
                            repo,
                            number,
                            url,
                            enable,
                        } => {
                            let (worktree, owner, repo, number, url, enable) = (
                                worktree.clone(),
                                owner.clone(),
                                repo.clone(),
                                *number,
                                url.clone(),
                                *enable,
                            );
                            this.core.update(cx, |core, cx| {
                                if enable {
                                    core.start_pr_monitor(
                                        tempest_core::pr::monitor::PrMonitorConfig {
                                            worktree_path: worktree,
                                            pr_number: number,
                                            pr_url: url,
                                            owner,
                                            repo,
                                        },
                                        cx,
                                    );
                                } else {
                                    core.stop_pr_monitor(&worktree, cx);
                                }
                            });
                        }
                        PrReviewEvent::PollPrMonitorNow { worktree } => {
                            let worktree = worktree.clone();
                            this.core.update(cx, |core, cx| {
                                core.poll_pr_monitor_now(&worktree, cx);
                            });
                        }
                        PrReviewEvent::ApprovePrDraft { draft_id } => {
                            let draft_id = draft_id.clone();
                            this.core.update(cx, |core, cx| {
                                core.approve_pr_monitor_draft(draft_id, cx);
                            });
                        }
                        PrReviewEvent::UpdatePrDraftText { draft_id, text } => {
                            let (draft_id, text) = (draft_id.clone(), text.clone());
                            this.core.update(cx, |core, cx| {
                                core.update_pr_monitor_draft_text(draft_id, text, cx);
                            });
                        }
                        PrReviewEvent::DismissPrDraft { draft_id, abandon } => {
                            let (draft_id, abandon) = (draft_id.clone(), *abandon);
                            this.core.update(cx, |core, cx| {
                                core.dismiss_pr_monitor_draft(draft_id, abandon, cx);
                            });
                        }
                        PrReviewEvent::DetailLoaded(detail) => {
                            let detail = (**detail).clone();
                            this.core.update(cx, |core, cx| {
                                core.on_pr_detail_observed(detail, cx);
                            });
                        }
                        PrReviewEvent::PrMerged { owner, repo, number } => {
                            let (owner, repo, number) = (owner.clone(), repo.clone(), *number);
                            this.core.update(cx, |core, cx| {
                                core.on_pr_merge_requested(&owner, &repo, number, cx);
                            });
                        }
                        PrReviewEvent::MergeConflict { owner, repo, number } => {
                            let (owner, repo, number) = (owner.clone(), repo.clone(), *number);
                            this.core.update(cx, |core, cx| {
                                core.on_pr_merge_conflict(&owner, &repo, number, cx);
                            });
                        }
                        PrReviewEvent::OpenTriage => {
                            this.set_pr_triage_open(true, window, cx);
                        }
                        PrReviewEvent::StartAutoReview { owner, repo, number, mode, head_oid } => {
                            let (owner, repo, number, mode, head_oid) =
                                (owner.clone(), repo.clone(), *number, *mode, head_oid.clone());
                            let trigger = match mode {
                                AutoReviewRequestMode::Fresh => AutoReviewTrigger::ManualFresh,
                                AutoReviewRequestMode::Rereview => {
                                    AutoReviewTrigger::ManualRereview
                                }
                            };
                            this.core.update(cx, |core, cx| {
                                core.start_pr_auto_review_run(
                                    owner,
                                    repo,
                                    number,
                                    String::new(),
                                    trigger,
                                    mode,
                                    head_oid,
                                    None,
                                    cx,
                                );
                            });
                        }
                        PrReviewEvent::CancelAutoReview { owner, repo, number } => {
                            let (owner, repo, number) = (owner.clone(), repo.clone(), *number);
                            this.core.update(cx, |core, cx| {
                                core.cancel_pr_auto_review_run(&owner, &repo, number, cx);
                            });
                        }
                        PrReviewEvent::ToggleAutoReviewFinding {
                            owner,
                            repo,
                            number,
                            run_id,
                            finding_id,
                            selected,
                        } => {
                            let (owner, repo, number, run_id, finding_id, selected) = (
                                owner.clone(),
                                repo.clone(),
                                *number,
                                run_id.clone(),
                                finding_id.clone(),
                                *selected,
                            );
                            this.core.update(cx, |core, cx| {
                                core.toggle_auto_review_finding(
                                    &owner,
                                    &repo,
                                    number,
                                    &run_id,
                                    &finding_id,
                                    selected,
                                    cx,
                                );
                            });
                        }
                        PrReviewEvent::SelectAutoReviewFindings {
                            owner,
                            repo,
                            number,
                            run_id,
                            include_ask,
                            select,
                        } => {
                            let (owner, repo, number, run_id, include_ask, select) = (
                                owner.clone(),
                                repo.clone(),
                                *number,
                                run_id.clone(),
                                *include_ask,
                                *select,
                            );
                            this.core.update(cx, |core, cx| {
                                core.select_auto_review_findings(
                                    &owner,
                                    &repo,
                                    number,
                                    &run_id,
                                    include_ask,
                                    select,
                                    cx,
                                );
                            });
                        }
                        PrReviewEvent::UpdateAutoReviewCommentBody {
                            owner,
                            repo,
                            number,
                            run_id,
                            finding_id,
                            body,
                        } => {
                            let (owner, repo, number, run_id, finding_id, body) = (
                                owner.clone(),
                                repo.clone(),
                                *number,
                                run_id.clone(),
                                finding_id.clone(),
                                body.clone(),
                            );
                            this.core.update(cx, |core, cx| {
                                core.update_auto_review_comment_body(
                                    &owner,
                                    &repo,
                                    number,
                                    &run_id,
                                    &finding_id,
                                    body,
                                    cx,
                                );
                            });
                        }
                        PrReviewEvent::PostAutoReview {
                            owner,
                            repo,
                            number,
                            run_id,
                            event,
                            summary_body,
                        } => {
                            let (owner, repo, number, run_id, event, summary_body) = (
                                owner.clone(),
                                repo.clone(),
                                *number,
                                run_id.clone(),
                                *event,
                                summary_body.clone(),
                            );
                            this.core.update(cx, |core, cx| {
                                core.post_auto_review_comments(
                                    owner,
                                    repo,
                                    number,
                                    run_id,
                                    event,
                                    summary_body,
                                    cx,
                                );
                            });
                        }
                        PrReviewEvent::OpenAutoReviewSettings => {
                            this.open_settings_on_page("pr-auto-review", window, cx);
                        }
                    }
                })
                .detach();
                view.update(cx, |view, cx| view.set_review_sessions(sessions, cx));
                if let Some(pr) = pending {
                    view.update(cx, |view, cx| view.open_changes(pr, cx));
                } else if let Some(pr) = pending_summary {
                    view.update(cx, |view, cx| view.open_pr(pr, cx));
                }
                if newly_shown {
                    view.focus_handle(cx).focus(window, cx);
                }
                self.pr_review = Some(view);
                self.sync_pr_review_checks_context(cx);
            }
        }
    }

    /// Push fresh process-wide `pr_watch`, sending locks, and live worktree
    /// agents into this window's PR Review view so every open window sees
    /// Auto-fix and manual send status immediately.
    pub(super) fn sync_pr_review_checks_context(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.pr_review.clone() else {
            return;
        };
        let (pr_url, worktree) = {
            let v = view.read(cx);
            (v.selected_pr_url(), v.local_worktree_path())
        };
        let (pr_watch, sending_keys, rerunning_runs, unconfirmed_launches) = {
            let core = self.core.read(cx);
            let rerunning = core.pr_checks_rerunning.clone();
            match pr_url.as_deref().map(super::pr_watch::pr_key) {
                Some(key) => {
                    let prefix = format!("{key}\0");
                    let sending: HashSet<String> = core
                        .pr_checks_sending
                        .iter()
                        .filter_map(|k| k.strip_prefix(&prefix).map(str::to_owned))
                        .collect();
                    let mut unconfirmed: Vec<crate::pr_review_view::UnconfirmedCheckLaunch> = core
                        .pending_check_fix_launches
                        .iter()
                        .filter(|(_, p)| p.started && p.pr_key == key)
                        .map(|(tid, p)| crate::pr_review_view::UnconfirmedCheckLaunch {
                            terminal_id: tid.clone(),
                            label: p.label.clone(),
                        })
                        .collect();
                    unconfirmed.sort_by(|a, b| a.terminal_id.cmp(&b.terminal_id));
                    (core.effective_pr_watch(&key), sending, rerunning, unconfirmed)
                }
                None => (
                    tempest_core::pr::watch::Watch::default(),
                    HashSet::new(),
                    rerunning,
                    Vec::new(),
                ),
            }
        };
        let (worktree_agents, default_agent_id, default_new_agent) = match worktree.as_deref() {
            Some(wt) => self.resolve_worktree_agents(wt, cx),
            None => {
                let default_new = self
                    .core
                    .read(cx)
                    .config
                    .default_pane_kind
                    .filter(|k| k.is_agent())
                    .unwrap_or(PaneTabKind::Claude);
                (Vec::new(), None, default_new)
            }
        };
        view.update(cx, |view, cx| {
            view.sync_checks_context(
                pr_watch,
                worktree_agents,
                default_agent_id,
                default_new_agent,
                sending_keys,
                rerunning_runs,
                unconfirmed_launches,
                cx,
            );
        });
        self.sync_pr_review_monitor_context(cx);
        let auto_snapshot = self.core.read(cx).pr_auto_review_snapshot();
        view.update(cx, |view, cx| view.set_auto_review_snapshot(auto_snapshot, cx));
    }

    /// Push the current process-wide PR review-comment monitor state into the
    /// open PR Review view (if any).
    pub(super) fn sync_pr_review_monitor_context(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.pr_review.clone() else {
            return;
        };
        let (worktree, pr_number) = {
            let v = view.read(cx);
            (v.local_worktree_path(), v.selected_pr_number())
        };
        let monitor_ctx = match (worktree.as_deref(), pr_number) {
            (Some(wt), Some(num)) => Some(self.core.read(cx).pr_monitor_context_for(wt, num)),
            _ => None,
        };
        view.update(cx, |view, cx| {
            view.sync_monitor_context(monitor_ctx, cx);
        });
    }

    /// Fetch a pull request's head and make a worktree on it, then go
    /// there. Without a `slug` (`owner/repo`) the pull request is one of
    /// the repository's `origin`.
    ///
    /// Making the worktree runs the repository's prepare script in the
    /// pull request's files, which may be anyone's: when there is such a
    /// script the user is asked first, wherever the check-out was asked
    /// for (PR Review's Check Out, or the Session panel's Review…).
    pub(super) fn check_out_pr(
        &mut self,
        repo_id: String,
        slug: Option<String>,
        number: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.check_out_pr_with_options(repo_id, slug, number, false, window, cx);
    }

    pub(super) fn check_out_pr_with_options(
        &mut self,
        repo_id: String,
        slug: Option<String>,
        number: u64,
        stay_in_review: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let checking_out = (slug.clone().unwrap_or_default(), number);
        let started = self.core.update(cx, |core, _| {
            let (Some(manager), Some(repo)) =
                (core.manager.clone(), core.repos.iter().find(|repo| repo.id == repo_id).cloned())
            else {
                return None;
            };
            // A second click while the first is at work would make a second
            // worktree, or fail and hide what the first did.
            if !core.checking_out.insert(checking_out.clone()) {
                return None;
            }
            Some((manager, repo, core.pr_tools()))
        });
        let Some((manager, repo, tools)) = started else {
            return;
        };
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            // What would be run is asked of where it is kept, which is
            // what making the worktree reads.
            let prepare = {
                let (manager, path) = (manager.clone(), repo.path.clone());
                cx.background_executor()
                    .spawn(async move { manager.lock().repo_settings(&path).prepare_script })
                    .await
            };
            let agreed = match prepare_question(&prepare) {
                None => true,
                Some(question) => {
                    let answer = this.update_in(cx, |_, window, cx| {
                        window.prompt(
                            gpui_kit::PromptLevel::Warning,
                            &format!("Check out pull request #{number}?"),
                            Some(&question),
                            &["Check Out", "Cancel"],
                            cx,
                        )
                    });
                    match answer {
                        Ok(answer) => answer.await == Ok(0),
                        Err(_) => false,
                    }
                }
            };
            // Always clean up or announce in AppCore even if the initiating window closed.
            core.update(cx, |core, cx| {
                if agreed {
                    core.notice.set(format!("Checking out pull request #{number}…"));
                } else {
                    core.checking_out.remove(&checking_out);
                }
                cx.notify();
            });
            if !agreed {
                return;
            }
            let vcs_type = repo.vcs_type;
            let made = {
                let repo_id = repo_id.clone();
                let approved_prepare = prepare;
                cx.background_executor()
                    .spawn(async move {
                        let review = pr::review::fetch_review_branch(
                            &tools,
                            &PathBuf::from(&repo.path),
                            slug.as_deref(),
                            number,
                        )?;
                        let mut manager = manager.lock();
                        let created = manager
                            .create_worktree_from_pr(
                                &repo_id,
                                None,
                                &review,
                                tempest_core::worktree::CreateWorktreeOptions {
                                    prepare: tempest_core::worktree::PreparePolicy::RunIfExact(
                                        approved_prepare,
                                    ),
                                },
                            )
                            .map_err(|error| error.0)?;
                        Ok::<_, String>((created, manager.worktrees(&repo_id), review))
                    })
                    .await
            };
            // Publish newly created worktree and release reservation in AppCore
            // regardless of whether the initiating window is still open.
            let nav_path = core.update(cx, |core, cx| {
                core.checking_out.remove(&checking_out);
                match made {
                    Ok((created, worktrees, review)) => {
                        let path = created.worktree.path.clone();
                        let notice = created.notice().or_else(|| {
                            stay_in_review.then(|| format!("Checked out pull request #{number}."))
                        });
                        core.worktrees.insert(repo_id, worktrees);
                        core.refresh_sidebar_info(cx);
                        // Do NOT store the reviewed PR as a pushable OpenPrState:
                        // review checkouts sit on synthetic `tempest/pr-N` branches
                        // (and may be fork PRs), so offering Push PR would push to
                        // the wrong remote/branch.
                        let checkout_head =
                            (vcs_type == VcsType::Git).then(|| review.branch.clone());
                        if let Some(at) = created.pr_checkout_at {
                            core.pr_checkouts.set_as_of(path.clone(), created.pr_checkout, at);
                        }
                        let initial_state = match review.state {
                            Some(pr::review::DetailState::Open) => Some(pr::detail::PrState::Open),
                            Some(pr::review::DetailState::Draft) => {
                                Some(pr::detail::PrState::Draft)
                            }
                            _ => None,
                        };
                        if let Some(state) = initial_state
                            && !review.url.is_empty()
                        {
                            core.record_review_checkout_pr(
                                &path,
                                checkout_head,
                                pr::detail::BranchPr {
                                    number: review.number,
                                    url: review.url,
                                    title: review.title,
                                    state,
                                },
                                cx,
                            );
                        } else if review.state.is_none() {
                            core.nudge_branch_pr_discovery();
                        }
                        core.notice.set_opt(notice);
                        cx.notify();
                        Some(path)
                    }
                    Err(error) => {
                        core.notice.set(error);
                        cx.notify();
                        None
                    }
                }
            });
            if let Some(path) = nav_path
                && !stay_in_review
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.set_pr_review_open(false, window, cx);
                    this.select_worktree(&path, window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
}

/// Pending new-agent tab launch for a manual check-fix send; receipts are
/// recorded ONLY after positive hook readiness, clean exit (`0`), or explicit
/// user confirmation in the Checks panel.
pub(super) struct PendingCheckFixLaunch {
    pub worktree: String,
    pub pr_key: String,
    pub label: String,
    pub check_run_keys: Vec<String>,
    pub lock_keys: Vec<String>,
    pub initiating_review: Option<gpui_kit::WeakEntity<PrReviewView>>,
    pub submission_id: u64,
    pub draft_rev: u64,
    pub started: bool,
}

impl AppCore {
    /// Re-run failed GitHub Actions workflow runs for a PR, deduplicated across
    /// windows in `AppCore::pr_checks_rerunning`, and refresh all open PR Review
    /// views showing that PR once any run triggers or after a mutation error/timeout.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rerun_failed_checks(
        &mut self,
        owner: String,
        repo: String,
        number: u64,
        head_oid: String,
        selected_checks: Vec<tempest_core::pr::review::Check>,
        run_ids: Vec<u64>,
        cx: &mut Context<Self>,
    ) {
        let to_run: Vec<u64> = run_ids
            .into_iter()
            .filter(|id| *id > 0 && self.pr_checks_rerunning.insert(*id))
            .collect();
        if to_run.is_empty() {
            self.notice.set("Already re-running failed checks for this pull request…".to_owned());
            cx.notify();
            return;
        }
        let tools = self.pr_tools();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = {
                let (owner, repo, head_oid, run_ids) =
                    (owner.clone(), repo.clone(), head_oid, to_run.clone());
                cx.background_executor()
                    .spawn(async move {
                        pr::checks::rerun_failed_runs(
                            &tools,
                            &owner,
                            &repo,
                            &head_oid,
                            &selected_checks,
                            &run_ids,
                        )
                    })
                    .await
            };
            let _ = this.update(cx, |core, cx| {
                for id in &to_run {
                    core.pr_checks_rerunning.remove(id);
                }
                let should_refresh = match result {
                    Ok(outcome) => {
                        core.notice.set(if outcome.errors.is_empty() {
                            format!(
                                "Re-running failed jobs ({} workflow run{}).",
                                outcome.triggered,
                                if outcome.triggered == 1 { "" } else { "s" }
                            )
                        } else {
                            format!(
                                "Re-ran {} workflow run{}, with errors: {}",
                                outcome.triggered,
                                if outcome.triggered == 1 { "" } else { "s" },
                                outcome.errors.join("; ")
                            )
                        });
                        outcome.triggered > 0 || !outcome.errors.is_empty()
                    }
                    Err(err) => {
                        // Refresh PR state after errors/timeouts before offering retry so
                        // a timed-out mutation that succeeded on GitHub is reflected.
                        core.notice.set(err);
                        true
                    }
                };
                if should_refresh {
                    let views: Vec<_> = core.windows.iter().map(|w| w.view.clone()).collect();
                    let (owner, repo) = (owner.clone(), repo.clone());
                    cx.defer(move |cx| {
                        for view in views {
                            let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                            if let Some(review) = review {
                                review.update(cx, |r, cx| {
                                    r.refresh_pr_checks_if_selected(&owner, &repo, number, cx);
                                });
                            }
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn on_check_fix_terminal_started(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self
            .pending_check_fix_launches
            .get_mut(terminal_id)
            .filter(|p| p.worktree == worktree_path)
        else {
            return;
        };
        pending.started = true;
        let label = pending.label.clone();
        // Do NOT guess readiness with a timer: hosted agents with hooks auto-confirm
        // via `confirm_check_fix_launch_ready`, clean exit (`0`) confirms via
        // `on_check_fix_terminal_exited`, and local PTY / hookless agents surface an
        // explicit Mark Sent / Dismiss banner in the Checks panel.
        self.notice.set(format!(
            "Started {label} — delivery unconfirmed. Resolve in the Checks panel once ready."
        ));
        cx.notify();
    }

    pub(super) fn confirm_check_fix_launch_ready(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self
            .pending_check_fix_launches
            .get(terminal_id)
            .is_some_and(|p| p.worktree == worktree_path)
        {
            self.succeed_pending_check_fix_launch(terminal_id, cx);
        }
    }

    /// Explicit user confirmation from the Checks panel's unconfirmed-launch banner.
    pub(super) fn confirm_pending_check_fix_launch_by_user(
        &mut self,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.succeed_pending_check_fix_launch(terminal_id, cx);
    }

    /// Explicit user dismissal from the Checks panel's unconfirmed-launch banner:
    /// releases claims without recording a receipt so the user or Auto-fix can retry.
    pub(super) fn dismiss_pending_check_fix_launch(
        &mut self,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.fail_pending_check_fix_launch(
            terminal_id,
            "Kept failing checks unsent so you can edit or retry.".to_owned(),
            cx,
        );
    }

    pub(super) fn on_check_fix_terminal_exited(
        &mut self,
        terminal_id: &str,
        code: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        if !self.pending_check_fix_launches.contains_key(terminal_id) {
            return;
        }
        if code == Some(0) {
            self.succeed_pending_check_fix_launch(terminal_id, cx);
        } else {
            let reason = match code {
                Some(c) => format!("Agent failed to start (exited with status {c})."),
                None => "Agent terminated before starting.".to_owned(),
            };
            self.fail_pending_check_fix_launch(terminal_id, reason, cx);
        }
    }

    fn succeed_pending_check_fix_launch(&mut self, terminal_id: &str, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_check_fix_launches.remove(terminal_id) else {
            return;
        };
        // Record receipt BEFORE releasing `pr_checks_sending` so Auto-fix or a
        // second window cannot slip in between release and persistence.
        self.record_manual_check_runs(&pending.pr_key, &pending.check_run_keys, cx);
        for k in &pending.lock_keys {
            self.pr_checks_sending.remove(k);
        }
        self.notice.set(format!("Sent failing check details to {}.", pending.label));
        if let Some(review) = pending.initiating_review {
            let (submission_id, draft_rev) = (pending.submission_id, pending.draft_rev);
            cx.defer(move |cx| {
                let _ = review.update(cx, |r, cx| {
                    r.on_check_send_accepted(submission_id, draft_rev, cx);
                });
            });
        }
        cx.notify();
    }

    pub(super) fn fail_pending_check_fix_launch(
        &mut self,
        terminal_id: &str,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_check_fix_launches.remove(terminal_id) else {
            return;
        };
        self.first_prompts.remove(&(pending.worktree, terminal_id.to_owned()));
        for k in &pending.lock_keys {
            self.pr_checks_sending.remove(k);
        }
        self.notice.set(reason);
        if let Some(review) = pending.initiating_review {
            let submission_id = pending.submission_id;
            cx.defer(move |cx| {
                let _ = review.update(cx, |r, cx| r.on_check_send_failed(submission_id, cx));
            });
        }
        cx.notify();
    }
}

/// A manual failing-check message being sent from PR Review to an agent.
pub(super) struct CheckFixSend {
    pub worktree: String,
    pub target: CheckAgentTarget,
    pub pr_url: String,
    pub pr_number: u64,
    pub head_oid: String,
    pub check_run_keys: Vec<String>,
    pub message: String,
    pub submission_id: u64,
    pub draft_rev: u64,
}

impl AppView {
    /// Deliver a manual failing-check message to either a running agent or a
    /// new agent tab in the PR's worktree, recording the check runs in
    /// `pr-watch.json` only once delivery/launch succeeds so Auto-fix will not
    /// double up and failed launches leave no false receipt.
    pub(super) fn send_check_fix(
        &mut self,
        send: CheckFixSend,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initiating_review = self.pr_review.as_ref().map(Entity::downgrade);
        let pr_key = super::pr_watch::pr_key(&send.pr_url);
        let lock_keys: Vec<String> = if send.check_run_keys.is_empty() {
            vec![super::pr_watch::check_send_lock_key(&pr_key, &send.head_oid)]
        } else {
            send.check_run_keys
                .iter()
                .map(|k| super::pr_watch::check_send_lock_key(&pr_key, k))
                .collect()
        };
        let claimed = self.core.update(cx, |core, cx| {
            if lock_keys.iter().any(|k| core.pr_checks_sending.contains(k)) {
                core.notice.set("Already sending this failing check to an agent…".to_owned());
                cx.notify();
                return false;
            }
            for k in &lock_keys {
                core.pr_checks_sending.insert(k.clone());
            }
            cx.notify();
            true
        });
        if !claimed {
            if let Some(review) = initiating_review.and_then(|r| r.upgrade()) {
                review.update(cx, |r, cx| r.on_check_send_failed(send.submission_id, cx));
            }
            return;
        }

        match send.target {
            CheckAgentTarget::Running(agent) => {
                self.send_check_fix_running_agent(
                    *agent,
                    send.worktree,
                    pr_key,
                    send.check_run_keys,
                    send.message,
                    lock_keys,
                    initiating_review,
                    send.submission_id,
                    send.draft_rev,
                    window,
                    cx,
                );
            }
            CheckAgentTarget::New(kind) => {
                if !kind.is_agent() {
                    self.release_check_send_locks(
                        &lock_keys,
                        Some("Invalid agent kind.".to_owned()),
                        initiating_review,
                        send.submission_id,
                        cx,
                    );
                    return;
                }
                let owner = self
                    .core
                    .read(cx)
                    .primary_window_for(&send.worktree)
                    .filter(|w| w.id != self.window_id)
                    .map(|w| (w.handle, w.view.clone()));
                if let Some((handle, view)) = owner {
                    // Do NOT clear the initiating composer or touch the destination
                    // window's composer here: `PendingCheckFixLaunch` carries
                    // `(initiating_review, submission_id, draft_rev)` and clears
                    // ONLY the matching draft once launch confirms.
                    let core = self.core.clone();
                    let sub_id = send.submission_id;
                    let draft_rev = send.draft_rev;
                    let init_for_err = initiating_review.clone();
                    cx.defer(move |cx| {
                        let delegated = handle.update(cx, |_, window, cx| {
                            window.activate_window();
                            view.update(cx, |app, cx| {
                                app.send_check_fix_new_agent_here(
                                    kind,
                                    send.worktree,
                                    pr_key,
                                    send.pr_number,
                                    send.check_run_keys,
                                    send.message,
                                    lock_keys.clone(),
                                    initiating_review,
                                    sub_id,
                                    draft_rev,
                                    window,
                                    cx,
                                );
                            })
                        });
                        if delegated.is_err() {
                            core.update(cx, |core, cx| {
                                for k in &lock_keys {
                                    core.pr_checks_sending.remove(k);
                                }
                                cx.notify();
                            });
                            if let Some(r) = init_for_err.and_then(|r| r.upgrade()) {
                                r.update(cx, |r, cx| r.on_check_send_failed(sub_id, cx));
                            }
                        }
                    });
                    return;
                }
                self.send_check_fix_new_agent_here(
                    kind,
                    send.worktree,
                    pr_key,
                    send.pr_number,
                    send.check_run_keys,
                    send.message,
                    lock_keys,
                    initiating_review,
                    send.submission_id,
                    send.draft_rev,
                    window,
                    cx,
                );
            }
        }
    }

    fn release_check_send_locks(
        &mut self,
        lock_keys: &[String],
        notice: Option<String>,
        initiating_review: Option<gpui_kit::WeakEntity<PrReviewView>>,
        submission_id: u64,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| {
            for k in lock_keys {
                core.pr_checks_sending.remove(k);
            }
            if let Some(notice) = notice {
                core.notice.set(notice);
            }
            cx.notify();
        });
        if let Some(review) = initiating_review.and_then(|r| r.upgrade()) {
            review.update(cx, |r, cx| r.on_check_send_failed(submission_id, cx));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_check_fix_running_agent(
        &mut self,
        agent: PickAgent,
        worktree: String,
        pr_key: String,
        check_run_keys: Vec<String>,
        message: String,
        lock_keys: Vec<String>,
        initiating_review: Option<gpui_kit::WeakEntity<PrReviewView>>,
        submission_id: u64,
        draft_rev: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if agent.worktree.as_deref().is_some_and(|wt| wt != worktree) {
            self.release_check_send_locks(
                &lock_keys,
                Some(format!("{} belongs to another worktree.", agent.label)),
                initiating_review,
                submission_id,
                cx,
            );
            return;
        }
        let Some(post) = self.core.read(cx).agent_post() else {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(message));
            self.release_check_send_locks(
                &lock_keys,
                Some(format!(
                    "Terminals are not hosted by herdr-core here, so the message for {} was copied to the clipboard.",
                    agent.label
                )),
                initiating_review,
                submission_id,
                cx,
            );
            return;
        };
        let still_running = self.core.read(cx).hosted.get(&agent.id).is_some_and(|running| {
            hosted_matches_worktree_agent(
                running,
                &worktree,
                agent.kind.as_deref(),
                agent.address.as_deref(),
            ) && agent
                .instance
                .as_deref()
                .is_none_or(|inst| running.instance.as_deref() == Some(inst))
                && agent.created_ms.is_none_or(|ts| running.created_ms == ts)
        });
        if !still_running {
            self.release_check_send_locks(
                &lock_keys,
                Some(format!("{} is no longer running.", agent.label)),
                initiating_review,
                submission_id,
                cx,
            );
            return;
        }
        let agent_id = agent.id.clone();
        self.core.update(cx, |core, cx| {
            core.notice.set(format!("Sending failing check details to {}…", agent.label));
            cx.notify();
        });
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let label = agent.label.clone();
            let posted = cx
                .background_executor()
                .spawn(async move { post.post_agent(&agent, &message, true) })
                .await;
            let delivered = core.update(cx, |core, cx| {
                let ok = match posted {
                    Ok(()) => {
                        // Record receipt BEFORE releasing `pr_checks_sending`.
                        core.record_manual_check_runs(&pr_key, &check_run_keys, cx);
                        core.notice.set(format!("Sent failing check details to {label}."));
                        true
                    }
                    Err(why) => {
                        core.notice.set(why);
                        false
                    }
                };
                for k in &lock_keys {
                    core.pr_checks_sending.remove(k);
                }
                cx.notify();
                ok
            });
            if delivered {
                let matched =
                    initiating_review.as_ref().and_then(|r| r.upgrade()).is_some_and(|review| {
                        review.update(cx, |r, cx| {
                            r.on_check_send_accepted(submission_id, draft_rev, cx)
                        })
                    });
                // Focus the agent terminal and close PR Review ONLY if the user is
                // still on the exact draft that was submitted (never yank them away
                // from a different PR or newer edited draft).
                if matched {
                    core.update(cx, |core, cx| {
                        core.focus_terminal_from_notification(Some(agent_id), cx);
                    });
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.set_pr_review_open(false, window, cx);
                    });
                }
            } else if let Some(review) = initiating_review.and_then(|r| r.upgrade()) {
                review.update(cx, |r, cx| r.on_check_send_failed(submission_id, cx));
            }
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn send_check_fix_new_agent_here(
        &mut self,
        kind: PaneTabKind,
        worktree: String,
        pr_key: String,
        pr_number: u64,
        check_run_keys: Vec<String>,
        message: String,
        lock_keys: Vec<String>,
        initiating_review: Option<gpui_kit::WeakEntity<PrReviewView>>,
        submission_id: u64,
        draft_rev: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_worktree(&worktree, window, cx);
        if self.selected.as_deref() != Some(worktree.as_str()) {
            self.release_check_send_locks(
                &lock_keys,
                Some(
                    "Could not open the pull request's worktree here because it is open in another window."
                        .to_owned(),
                ),
                initiating_review,
                submission_id,
                cx,
            );
            return;
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            self.release_check_send_locks(&lock_keys, None, initiating_review, submission_id, cx);
            return;
        };
        let label = format!("PR #{pr_number} checks");
        let mut tab = PaneTab::new(kind, label.clone());
        tab.terminal_id = default_worktree_tab(Some(kind)).terminal_id;
        let Some(terminal) = tab.terminal_id.clone() else {
            self.release_check_send_locks(&lock_keys, None, initiating_review, submission_id, cx);
            return;
        };
        // Never touch `self.pr_review`'s composer here: the initiating view's
        // composer stays intact until launch confirms (and if delegated from
        // another window, this destination window's composer is untouched).
        self.set_pr_review_open(false, window, cx);
        self.core.update(cx, |core, cx| {
            core.first_prompts.insert((worktree.clone(), terminal.clone()), message);
            core.pending_check_fix_launches.insert(
                terminal,
                PendingCheckFixLaunch {
                    worktree: worktree.clone(),
                    pr_key,
                    label: label.clone(),
                    check_run_keys,
                    lock_keys,
                    initiating_review,
                    submission_id,
                    draft_rev,
                    started: false,
                },
            );
            core.notice.set(format!("Starting {label}…"));
            cx.notify();
        });
        self.add_tab(&pane_id, tab, window, cx);
    }
}

/// A question for an agent about a pull request, from PR Review.
pub(super) struct ReviewAsk {
    pub worktree: String,
    pub kind: PaneTabKind,
    pub label: String,
    /// `owner/repo#number`.
    pub pr: String,
    /// For a new session: the pull request, then the question.
    pub prompt: String,
    /// For the session already asked about it: the question alone.
    pub follow_up: String,
    /// Start a new session even if there is one.
    pub fresh: bool,
    /// Link this session as the pull request's review session so later Ask
    /// questions continue it; `false` for one-off sessions such as fixing a
    /// critique finding.
    pub link_session: bool,
}

impl AppView {
    /// Ask an agent about a pull request in its worktree. When
    /// `ask.link_session` is set, the session PR Review started for it
    /// before is sent the question while it runs, or resumed with it once
    /// its tab has gone; otherwise a new session starts, and is remembered
    /// for the next question only when `ask.link_session` is set.
    /// When another window shows that worktree, the question is asked there.
    pub(super) fn ask_about_pr(
        &mut self,
        ask: ReviewAsk,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_pr_review_open(false, window, cx);
        let owner = self
            .core
            .read(cx)
            .primary_window_for(&ask.worktree)
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = owner {
            // This window cannot show that worktree (one owner each): the
            // window that does starts the session, in its own panes.
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = view.update(cx, |app, cx| app.ask_about_pr_here(ask, window, cx));
                });
            });
            return;
        }
        self.ask_about_pr_here(ask, window, cx);
    }

    /// `ask_about_pr` in this window, which shows (or can show) the
    /// pull request's worktree.
    fn ask_about_pr_here(&mut self, ask: ReviewAsk, window: &mut Window, cx: &mut Context<Self>) {
        self.select_worktree(&ask.worktree, window, cx);
        if self.selected.as_deref() != Some(ask.worktree.as_str()) {
            // Another window took the worktree meanwhile: never start the
            // agent in whatever this window shows instead.
            self.core.update(cx, |core, cx| {
                core.notice.set(format!(
                    "{} was not asked: its worktree is open in another window. Ask again from there.",
                    ask.label
                ));
                cx.notify();
            });
            return;
        }
        let link = (!ask.fresh && ask.link_session)
            .then(|| {
                self.core.read(cx).review_sessions.find(&ask.pr, ask.kind, &ask.worktree).cloned()
            })
            .flatten();
        if let Some(link) = &link {
            let (running, _, _) = self.resolve_worktree_agents(&ask.worktree, cx);
            if let Some(agent) = running.into_iter().find(|agent| agent.id == link.terminal_id) {
                self.send_to_review_session(agent, ask, window, cx);
                return;
            }
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            return;
        };
        let mut tab = PaneTab::new(ask.kind, ask.label.clone());
        tab.terminal_id = default_worktree_tab(Some(ask.kind)).terminal_id;
        let Some(terminal) = tab.terminal_id.clone() else {
            return;
        };
        // Its tab is gone but its session is not: picked up again, and
        // told only what is asked now.
        let resumed = link.and_then(|link| link.session_id);
        let first = if resumed.is_some() { ask.follow_up } else { ask.prompt };
        tab.session_id = resumed.clone();
        self.core.update(cx, |core, cx| {
            core.first_prompts.insert((ask.worktree.clone(), terminal.clone()), first);
            if ask.link_session {
                core.review_sessions.link(
                    &ask.pr,
                    ask.kind,
                    &ask.worktree,
                    &terminal,
                    resumed,
                    now_ms(),
                );
                core.save_review_sessions(cx);
            }
        });
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Type the question into the review session that is running, and
    /// bring its tab forward.
    fn send_to_review_session(
        &mut self,
        agent: PickAgent,
        ask: ReviewAsk,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_agent_tab(&agent.id, window, cx);
        if self.core.read(cx).review_asks_waiting.contains(&agent.id) {
            // One question at a time: a second would be typed in after the
            // first, as a copy or out of order.
            self.core.update(cx, |core, cx| {
                core.notice.set(format!(
                    "Still waiting to ask {} the last question. Send or clear what you are typing in its prompt, then ask again.",
                    agent.label
                ));
                cx.notify();
            });
            return;
        }
        let Some(post) = self.core.read(cx).agent_post() else {
            // Not hosted by herdr-core: nothing can type into it from here.
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(ask.follow_up));
            self.core.update(cx, |core, cx| {
                core.notice.set(format!(
                    "Terminals are not hosted by herdr-core here, so the question for {} was copied to the clipboard.",
                    agent.label
                ));
                cx.notify();
            });
            return;
        };
        // herdr-core holds the question while something is typed in the
        // agent's prompt (up to a minute after the last key): said now, so
        // that the wait does not look like nothing happening.
        self.core.update(cx, |core, cx| {
            core.review_asks_waiting.insert(agent.id.clone());
            core.notice.set(format!(
                "Asking {}… If you are typing in its prompt, the question goes in once you send or clear it.",
                agent.label
            ));
            cx.notify();
        });
        let (pr, kind, worktree) = (ask.pr, ask.kind, ask.worktree);
        let core = self.core.clone();
        cx.spawn(async move |_this, cx| {
            let (id, label) = (agent.id.clone(), agent.label.clone());
            let text = ask.follow_up;
            let posted = cx
                .background_executor()
                .spawn(async move { post.post_agent(&agent, &text, true) })
                .await;
            core.update(cx, |core, cx| {
                core.review_asks_waiting.remove(&id);
                match posted {
                    Ok(()) => {
                        // Used now, so kept longest.
                        let session = core
                            .review_sessions
                            .find(&pr, kind, &worktree)
                            .and_then(|link| link.session_id.clone());
                        core.review_sessions.link(&pr, kind, &worktree, &id, session, now_ms());
                        core.save_review_sessions(cx);
                        core.notice.set(format!("Asked {label}."));
                    }
                    Err(why) => core.notice.set(why),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// What to ask before a pull request is checked out in a repository
/// with this prepare script; `None` when there is nothing to run and so
/// nothing to ask. Shows the complete script so nothing is hidden behind a
/// truncation before approval.
fn prepare_question(prepare: &str) -> Option<String> {
    let prepare = prepare.trim();
    if prepare.is_empty() {
        return None;
    }
    Some(format!(
        "This repository’s prepare script will be run in the pull request’s files, which \
         may not be yours to trust:\n\n{prepare}"
    ))
}

/// The head moved while it was being asked about.
#[derive(Debug, PartialEq)]
struct HeadMoved;

/// What `fetch` finds for the head a worktree is on, with that head; but
/// only if the head is still that once `fetch` has answered. Finding
/// nothing counts too: kept, it would hide the next branch's pull request
/// until it is asked about again.
fn for_head_and_target_still_there<T>(
    read: impl Fn() -> Option<(String, review::PushTarget)>,
    fetch: impl FnOnce(&str, &review::PushTarget) -> Option<T>,
) -> Result<Option<(T, String)>, HeadMoved> {
    let Some((before_head, before_target)) = read() else {
        return Ok(None);
    };
    let found = fetch(&before_head, &before_target);
    if read() != Some((before_head.clone(), before_target)) {
        return Err(HeadMoved);
    }
    Ok(found.map(|found| (found, before_head)))
}

#[cfg(test)]
fn for_head_still_there<T>(
    head: impl Fn() -> Option<String>,
    fetch: impl FnOnce(&str) -> Option<T>,
) -> Result<Option<(T, String)>, HeadMoved> {
    let Some(before) = head() else {
        return Ok(None);
    };
    let found = fetch(&before);
    if head().as_deref() != Some(before.as_str()) {
        return Err(HeadMoved);
    }
    Ok(found.map(|found| (found, before)))
}

// --- PR Auto-Reviewer Orchestration ---

/// How often the background loop wakes up to check whether a poll is due.
const AUTO_REVIEW_TICK: Duration = Duration::from_secs(10);
/// Minimum interval between automatic GitHub candidate polls.
const AUTO_REVIEW_POLL_INTERVAL: Duration = Duration::from_secs(90);
/// Backoff before retrying a failed automatic review on the same commit.
const AUTO_REVIEW_FAILURE_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// Stage label shown while a PR review is waiting for a free concurrency slot.
const QUEUED_REVIEW_STAGE: &str = "Queued (waiting for review slot)";

impl AppCore {
    /// Start loading saved PR auto-review records and, in live runs, start the
    /// background candidate polling loop.
    pub(super) fn start_pr_auto_review(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { load_all_auto_review_records(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                for (key, record) in loaded {
                    if let Some(cancelled) = record.cancelled_head_oid.clone() {
                        this.pr_auto_review.cancelled_heads.entry(key.clone()).or_insert(cancelled);
                    }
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
                cx.background_executor().timer(AUTO_REVIEW_TICK).await;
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

    /// Cancel every in-flight auto-review task. When `mark_cancelled` is true
    /// (explicit user Cancel All / Cancel In-Progress), persists the cancelled
    /// head SHA so automatic polling will not restart that commit even after restart.
    pub(super) fn cancel_all_pr_auto_reviews(
        &mut self,
        mark_cancelled: bool,
        cx: &mut Context<Self>,
    ) {
        let cancelled = !self.pr_auto_review.in_progress.is_empty()
            || !self.pr_auto_review.pending_queue.is_empty();
        self.pr_auto_review.pending_queue.clear();
        let mut to_save = Vec::new();
        for (key, run) in self.pr_auto_review.in_progress.drain() {
            run.cancel.store(true, Ordering::SeqCst);
            let live_head = run
                .head_oid
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|s| !s.is_empty());
            if mark_cancelled && let Some(head_oid) = live_head {
                self.pr_auto_review.cancelled_heads.insert(key.clone(), head_oid.clone());
                self.pr_auto_review
                    .eligibility
                    .insert(key.clone(), Eligibility::Ineligible(SkipReason::CancelledForHead));
                let record = self
                    .pr_auto_review
                    .records
                    .entry(key.clone())
                    .or_insert_with(|| AutoReviewPrRecord::new(&key.0, &key.1, key.2));
                record.cancelled_head_oid = Some(head_oid);
                record.updated_at_ms = now_ms();
                to_save.push(record.clone());
            }
        }
        for record in to_save {
            self.save_auto_review_record_ordered(record, cx);
        }
        if cancelled {
            self.sync_pr_auto_review_to_views(cx);
            cx.notify();
        }
    }

    /// Snapshot any PR auto-review records with in-flight detached disk writes
    /// so the quit handler flushes them synchronously before the process exits.
    pub(super) fn auto_review_records_for_quit(&self) -> impl FnOnce() + Send + 'static {
        let paths = self.paths.clone();
        let written_lock = self.pr_auto_review.record_written_seq.clone();
        let pending: Vec<(AutoReviewPrKey, u64, AutoReviewPrRecord)> = self
            .pr_auto_review
            .record_save_seq
            .iter()
            .filter_map(|(key, &seq)| {
                let record = self.pr_auto_review.records.get(key)?.clone();
                Some((key.clone(), seq, record))
            })
            .collect();
        move || {
            let mut written = written_lock.lock().unwrap_or_else(|e| e.into_inner());
            for (key, seq, record) in pending {
                if written.get(&key).copied().unwrap_or(0) >= seq {
                    continue;
                }
                if let Err(err) = save_auto_review_record(&paths, &record) {
                    eprintln!("tempest: could not flush PR auto-review record on quit: {err}");
                } else {
                    written.insert(key, seq);
                }
            }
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
            head_seen_at: self.pr_auto_review.head_seen_at.clone(),
            last_errors: self.pr_auto_review.last_errors.clone(),
            last_post_errors: self.pr_auto_review.last_post_errors.clone(),
            posting: self.pr_auto_review.posting.clone(),
            last_poll_error: self.pr_auto_review.last_poll_error.clone(),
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
            self.cancel_all_pr_auto_reviews(true, cx);
        }
        if enabled {
            self.pr_auto_review.poll_due_now = true;
        }
        self.sync_pr_auto_review_to_views(cx);
        cx.notify();
    }

    /// Poll GitHub for directly assigned / direct review-requested PRs and kick
    /// off eligible automatic reviews up to the configured concurrency limit.
    pub(super) fn poll_pr_auto_review_if_due(&mut self, cx: &mut Context<Self>) {
        if !self.pr_auto_review.records_loaded || self.pr_auto_review.polling {
            return;
        }
        let cfg = self.config.pr_auto_review_config();
        if !cfg.is_active() {
            return;
        }
        let due = self.pr_auto_review.poll_due_now
            || self
                .pr_auto_review
                .last_poll
                .is_none_or(|at| at.elapsed() >= AUTO_REVIEW_POLL_INTERVAL);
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
                    let (candidates, viewer) = fetch_auto_review_candidates(&tools, &cfg)?;
                    let pr_refs: Vec<(String, String, u64)> = candidates
                        .iter()
                        .map(|p| (p.owner.clone(), p.repo.clone(), p.number))
                        .collect();
                    let mut metas =
                        fetch_auto_review_meta_batch(&tools, &pr_refs, viewer.as_deref())?;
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
                match fetched {
                    Ok((candidates, metas, viewer)) => {
                        this.pr_auto_review.last_poll_error = None;
                        this.process_auto_review_poll(candidates, metas, viewer.as_deref(), cx);
                    }
                    Err(err) => {
                        this.pr_auto_review.last_poll_error = Some(err);
                        this.sync_pr_auto_review_to_views(cx);
                        cx.notify();
                    }
                }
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
        let now_instant = Instant::now();
        let cfg = self.config.pr_auto_review_config();
        let mut eligible_queue: Vec<AutoReviewPrMeta> = Vec::new();
        let mut fresh_eligibility: HashMap<AutoReviewPrKey, Eligibility> = HashMap::new();

        for pr in candidates {
            let key = auto_review_pr_key(&pr.owner, &pr.repo, pr.number);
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
                    // First time seeing this PR in this session: anchor cooldown at
                    // `updated_at` so a push that happened while Tempest was closed
                    // still respects the cooldown without later unrelated comments
                    // resetting it.
                    let first_seen_anchor = parse_iso8601(&meta.updated_at)
                        .filter(|&ms| ms > 0)
                        .map(|ms| ms as u64)
                        .unwrap_or(0);
                    self.pr_auto_review
                        .head_seen_at
                        .insert(key.clone(), (meta.head_ref_oid.clone(), first_seen_anchor));
                    (first_seen_anchor > 0).then_some(first_seen_anchor)
                }
            }
            .filter(|&ts| ts > 0);

            // Clear cancellation / failure backoff if a new commit was pushed.
            if self
                .pr_auto_review
                .cancelled_heads
                .get(&key)
                .is_some_and(|oid| !oid.eq_ignore_ascii_case(&meta.head_ref_oid))
            {
                self.pr_auto_review.cancelled_heads.remove(&key);
            }
            if self.pr_auto_review.auto_retry_after.get(&key).is_some_and(|(oid, until)| {
                !oid.eq_ignore_ascii_case(&meta.head_ref_oid) || now_instant >= *until
            }) {
                self.pr_auto_review.auto_retry_after.remove(&key);
            }

            let record = self.pr_auto_review.records.get(&key);
            let is_running = self.pr_auto_review.in_progress.contains_key(&key);
            let mut eligibility = evaluate_eligibility(
                &cfg,
                meta,
                record,
                is_running,
                observed_head_at_ms,
                viewer_login,
                now,
            );
            if eligibility == Eligibility::Eligible {
                if self
                    .pr_auto_review
                    .cancelled_heads
                    .get(&key)
                    .is_some_and(|oid| oid.eq_ignore_ascii_case(&meta.head_ref_oid))
                {
                    eligibility = Eligibility::Ineligible(SkipReason::CancelledForHead);
                } else if let Some((_, until)) = self.pr_auto_review.auto_retry_after.get(&key)
                    && now_instant < *until
                {
                    eligibility = Eligibility::Ineligible(SkipReason::RetryBackoff {
                        remaining_ms: until.saturating_duration_since(now_instant).as_millis()
                            as u64,
                    });
                }
            }

            let is_eligible = eligibility == Eligibility::Eligible;
            fresh_eligibility.insert(key, eligibility);
            if is_eligible {
                eligible_queue.push(meta.clone());
            }
        }
        self.pr_auto_review.eligibility = fresh_eligibility;

        let limit = cfg.effective_max_concurrent_reviews();
        let slots = limit.saturating_sub(self.pr_auto_review.in_progress.len());
        for meta in eligible_queue.into_iter().take(slots) {
            let key = auto_review_pr_key(&meta.owner, &meta.repo, meta.number);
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
                Some(meta.head_ref_oid),
                viewer_login.map(str::to_owned),
                cx,
            );
        }

        self.sync_pr_auto_review_to_views(cx);
        cx.notify();
    }

    /// Enqueue one PR auto-review (automatic or manual fresh / re-review) and
    /// immediately start it if a concurrency slot is available.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_pr_auto_review_run(
        &mut self,
        owner: String,
        repo: String,
        number: u64,
        pr_title: String,
        trigger: AutoReviewTrigger,
        mode: AutoReviewRequestMode,
        expected_head_oid: Option<String>,
        viewer_login_hint: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review_pr_key(&owner, &repo, number);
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
            stage: QUEUED_REVIEW_STAGE.to_owned(),
        };
        let resolved_head_oid = expected_head_oid
            .clone()
            .or_else(|| self.pr_auto_review.head_seen_at.get(&key).map(|(oid, _)| oid.clone()));
        let head_oid_slot = Arc::new(std::sync::Mutex::new(resolved_head_oid));
        self.pr_auto_review.in_progress.insert(
            key.clone(),
            InProgressRun { info, cancel, seq, active: false, head_oid: head_oid_slot },
        );
        self.pr_auto_review.pending_queue.push_back(QueuedAutoReview {
            key: key.clone(),
            owner,
            repo,
            number,
            trigger,
            mode,
            expected_head_oid,
            viewer_login_hint,
            seq,
        });
        self.pr_auto_review.last_errors.remove(&key);
        self.pr_auto_review.eligibility.remove(&key);
        if trigger != AutoReviewTrigger::Automatic {
            self.pr_auto_review.cancelled_heads.remove(&key);
            self.pr_auto_review.auto_retry_after.remove(&key);
            if let Some(record) = self.pr_auto_review.records.get_mut(&key)
                && record.cancelled_head_oid.take().is_some()
            {
                record.updated_at_ms = now_ms();
                let to_save = record.clone();
                self.save_auto_review_record_ordered(to_save, cx);
            }
        }
        self.pump_pr_auto_review_queue(cx);
        self.sync_pr_auto_review_to_views(cx);
        cx.notify();
    }

    /// Promote queued PR reviews to active background tasks up to the
    /// configured concurrent review limit.
    pub(super) fn pump_pr_auto_review_queue(&mut self, cx: &mut Context<Self>) {
        let limit = self.config.pr_auto_review_config().effective_max_concurrent_reviews();
        let mut active_count =
            self.pr_auto_review.in_progress.values().filter(|run| run.active).count();
        while active_count < limit {
            let Some(queued) = self.pr_auto_review.pending_queue.pop_front() else {
                break;
            };
            let Some((cancel, head_oid_slot)) = self
                .pr_auto_review
                .in_progress
                .get_mut(&queued.key)
                .filter(|entry| entry.seq == queued.seq && !entry.active)
                .map(|entry| {
                    entry.active = true;
                    entry.info.started_at_ms = now_ms();
                    entry.info.stage = "Starting".to_owned();
                    (entry.cancel.clone(), entry.head_oid.clone())
                })
            else {
                continue;
            };
            active_count += 1;
            self.spawn_pr_auto_review_task(queued, cancel, head_oid_slot, cx);
        }
    }

    fn spawn_pr_auto_review_task(
        &mut self,
        queued: QueuedAutoReview,
        cancel: Arc<AtomicBool>,
        head_oid_slot: Arc<std::sync::Mutex<Option<String>>>,
        cx: &mut Context<Self>,
    ) {
        let QueuedAutoReview {
            key,
            owner,
            repo,
            number,
            trigger,
            mode,
            expected_head_oid,
            viewer_login_hint,
            seq,
        } = queued;

        let prior_runs: Vec<AutoReviewRun> =
            self.pr_auto_review.records.get(&key).map(|r| r.runs.clone()).unwrap_or_default();
        let next_run_number = prior_runs.len() as u32 + 1;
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
        let expected_head_bg = expected_head_oid.clone();
        let viewer_hint_bg = viewer_login_hint.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let resolver = PathResolver::default();
                    let runner = CancellableProcessRunner { cancel: cancel_bg.clone() };
                    let on_stage = |label: &str| {
                        let _ = stage_tx.unbounded_send(label.to_owned());
                    };
                    let head_oid_bg = head_oid_slot.clone();
                    let on_head = |oid: &str| {
                        let mut guard = head_oid_bg.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some(oid.to_owned());
                    };
                    let run = AppCore::with_env_keychain_secrets(|secrets| {
                        let agent_context = AgentContext {
                            config: &config,
                            resolver: &resolver,
                            secrets,
                            runner: &runner,
                        };
                        run_pr_auto_review(
                            &tools,
                            &paths_bg,
                            &agent_context,
                            &local_repos,
                            &owner_bg,
                            &repo_bg,
                            number,
                            trigger,
                            mode,
                            expected_head_bg.as_deref(),
                            viewer_hint_bg.as_deref(),
                            &prior_runs,
                            next_run_number,
                            &auto_config,
                            cancel_bg,
                            &on_head,
                            &on_stage,
                        )
                    })?;
                    Ok::<AutoReviewRun, String>(run)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let still_mine =
                    this.pr_auto_review.in_progress.get(&key).is_some_and(|r| r.seq == seq);
                if still_mine {
                    this.pr_auto_review.in_progress.remove(&key);
                }
                this.pr_auto_review.eligibility.remove(&key);
                match result {
                    Ok(mut run) => {
                        if cancel.load(Ordering::Relaxed) {
                            this.pump_pr_auto_review_queue(cx);
                            this.sync_pr_auto_review_to_views(cx);
                            cx.notify();
                            return;
                        }
                        let record = this
                            .pr_auto_review
                            .records
                            .entry(key.clone())
                            .or_insert_with(|| AutoReviewPrRecord::new(&owner, &repo, number));
                        // F3: Reconcile against the live record runs in case the user posted
                        // comments from an earlier run while this review was executing.
                        reconcile_posted_comments(&mut run, &record.runs);
                        record.cancelled_head_oid = None;
                        record.runs.push(run);
                        record.updated_at_ms = now_ms();
                        let to_save = record.clone();
                        this.pr_auto_review.cancelled_heads.remove(&key);
                        this.pr_auto_review.last_errors.remove(&key);
                        this.pr_auto_review.auto_retry_after.remove(&key);
                        this.save_auto_review_record_ordered(to_save, cx);
                        this.pump_pr_auto_review_queue(cx);
                        this.sync_pr_auto_review_to_views(cx);
                        cx.notify();
                    }
                    Err(err) => {
                        if err != CANCELLED_ERROR && !cancel.load(Ordering::Relaxed) {
                            this.pr_auto_review.last_errors.insert(key.clone(), err);
                            if trigger == AutoReviewTrigger::Automatic {
                                let head = expected_head_oid.unwrap_or_default();
                                let until = Instant::now() + AUTO_REVIEW_FAILURE_BACKOFF;
                                this.pr_auto_review
                                    .auto_retry_after
                                    .insert(key.clone(), (head, until));
                            }
                        }
                        this.pump_pr_auto_review_queue(cx);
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
        let key = auto_review_pr_key(owner, repo, number);
        self.pr_auto_review.pending_queue.retain(|q| q.key != key);
        if let Some(run) = self.pr_auto_review.in_progress.remove(&key) {
            run.cancel.store(true, Ordering::SeqCst);
            let live_head = run
                .head_oid
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|s| !s.is_empty());
            if let Some(head_oid) = live_head {
                self.pr_auto_review.cancelled_heads.insert(key.clone(), head_oid.clone());
                self.pr_auto_review
                    .eligibility
                    .insert(key.clone(), Eligibility::Ineligible(SkipReason::CancelledForHead));
                let record = self
                    .pr_auto_review
                    .records
                    .entry(key)
                    .or_insert_with(|| AutoReviewPrRecord::new(owner, repo, number));
                record.cancelled_head_oid = Some(head_oid);
                record.updated_at_ms = now_ms();
                let to_save = record.clone();
                self.save_auto_review_record_ordered(to_save, cx);
            }
            self.pump_pr_auto_review_queue(cx);
            self.sync_pr_auto_review_to_views(cx);
            cx.notify();
        }
    }

    /// Persist a PR auto-review record in strict monotonic order per PR so an
    /// earlier background write can never overwrite a newer edit or posted state.
    fn save_auto_review_record_ordered(
        &mut self,
        record: AutoReviewPrRecord,
        cx: &mut Context<Self>,
    ) {
        let key = record.key();
        let entry = self.pr_auto_review.record_save_seq.entry(key.clone()).or_insert(0);
        *entry += 1;
        let seq = *entry;
        let written_lock = self.pr_auto_review.record_written_seq.clone();
        let paths = self.paths.clone();
        cx.background_executor()
            .spawn(async move {
                let mut written = written_lock.lock().unwrap_or_else(|e| e.into_inner());
                if written.get(&key).copied().unwrap_or(0) > seq {
                    return;
                }
                if let Err(err) = save_auto_review_record(&paths, &record) {
                    eprintln!("tempest: could not save PR auto-review record: {err}");
                } else {
                    written.insert(key, seq);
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
        let key = auto_review_pr_key(owner, repo, number);
        if self.pr_auto_review.posting.contains(&key) {
            return;
        }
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
        run.summary = default_summary_for_selected(&run.draft_comments);
        record.updated_at_ms = now_ms();
        let to_save = record.clone();
        self.save_auto_review_record_ordered(to_save, cx);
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
        let key = auto_review_pr_key(owner, repo, number);
        if self.pr_auto_review.posting.contains(&key) {
            return;
        }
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
        run.summary = default_summary_for_selected(&run.draft_comments);
        record.updated_at_ms = now_ms();
        let to_save = record.clone();
        self.save_auto_review_record_ordered(to_save, cx);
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
        if body.trim().is_empty() {
            return;
        }
        let key = auto_review_pr_key(owner, repo, number);
        if self.pr_auto_review.posting.contains(&key) {
            return;
        }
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
        self.save_auto_review_record_ordered(to_save, cx);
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
        let key = auto_review_pr_key(&owner, &repo, number);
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

        let payload = build_post_payload(&run, &[], &summary_body);
        if event != ReviewEvent::Approve
            && payload.inline_comments.is_empty()
            && payload.body.trim().is_empty()
        {
            self.notify_pr_review_toast(
                &owner,
                &repo,
                number,
                "Select at least one comment or enter a review summary.".to_owned(),
                true,
                cx,
            );
            return;
        }

        self.pr_auto_review.posting.insert(key.clone());
        self.pr_auto_review.last_post_errors.remove(&key);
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
                    submit_auto_review_comments(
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
                        this.pr_auto_review.last_post_errors.remove(&key);
                        let event_label = match event {
                            ReviewEvent::Approve => "Approved",
                            ReviewEvent::RequestChanges => "Changes requested",
                            ReviewEvent::Comment => "Commented",
                        };
                        let posted_ids: HashSet<String> =
                            payload.finding_ids.iter().cloned().collect();
                        if let Some(record) = this.pr_auto_review.records.get_mut(&key)
                            && let Some(posted_idx) =
                                record.runs.iter().position(|r| r.id == run_id)
                        {
                            {
                                let r = &mut record.runs[posted_idx];
                                for c in &mut r.draft_comments {
                                    if posted_ids.contains(&c.finding_id) {
                                        c.posted = true;
                                        c.selected = false;
                                    }
                                }
                                r.summary = default_summary_for_selected(&r.draft_comments);
                                r.posted_reviews.push(PostedReviewRecord {
                                    posted_at_ms: now_ms(),
                                    event: event_label.to_owned(),
                                    comment_count: payload.finding_ids.len(),
                                    finding_ids: payload.finding_ids.clone(),
                                });
                            }
                            // F1 & F3: Propagate posted markers to both earlier and later runs.
                            propagate_posted_across_runs(&mut record.runs, posted_idx);
                            record.updated_at_ms = now_ms();
                            let to_save = record.clone();
                            this.save_auto_review_record_ordered(to_save, cx);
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
                        this.notify_pr_review_toast(&owner, &repo, number, msg, false, cx);
                        this.refresh_pr_views_after_auto_review_post(
                            &owner,
                            &repo,
                            number,
                            &run_id,
                            &summary_body,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.pr_auto_review.last_post_errors.insert(key.clone(), err.clone());
                        this.sync_pr_auto_review_to_views(cx);
                        this.notify_pr_review_toast(&owner, &repo, number, err, true, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn notify_pr_review_toast(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        message: String,
        error: bool,
        cx: &mut Context<Self>,
    ) {
        let owner = owner.to_owned();
        let repo = repo.to_owned();
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                if let Some(review) = review {
                    let (o, r, msg) = (owner.clone(), repo.clone(), message.clone());
                    review.update(cx, |v, cx| {
                        v.show_auto_review_toast_for_pr(&o, &r, number, msg, error, cx);
                    });
                }
            }
        });
    }

    fn refresh_pr_views_after_auto_review_post(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        run_id: &str,
        submitted_summary: &str,
        cx: &mut Context<Self>,
    ) {
        let owner = owner.to_owned();
        let repo = repo.to_owned();
        let run_id = run_id.to_owned();
        let submitted_summary = submitted_summary.to_owned();
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                if let Some(review) = review {
                    let (o, r, rid, sum) =
                        (owner.clone(), repo.clone(), run_id.clone(), submitted_summary.clone());
                    review.update(cx, |v, cx| {
                        v.refresh_after_auto_review_post(&o, &r, number, &rid, &sum, cx);
                    });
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
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;

    use gpui_kit::TestAppContext;

    use super::super::test_support::{app_on_repo, eventually, git};
    use super::*;

    #[test]
    fn a_pull_request_from_a_fork_is_the_branchs_only_when_it_goes_there() {
        let found = |is_cross_repository: bool, owner: &str, repo: Option<&str>, head_ref: &str| {
            let mut raw = serde_json::json!({
                "headRefName": head_ref,
                "headRepositoryOwner": { "login": owner },
                "isCrossRepository": is_cross_repository,
            });
            if let Some(repo) = repo {
                raw["headRepository"] = serde_json::json!({
                    "name": repo,
                    "nameWithOwner": format!("{owner}/{repo}"),
                });
            }
            pr::detail::transform(&raw, Default::default())
        };
        let to = |slug: &str, branch: &str| review::PushTarget::Known {
            slugs: vec![slug.to_owned()],
            branch: Some(branch.to_owned()),
        };
        let is_its = |found, slug: &str| {
            is_of_branch(&found, "Acme/Demo", &to(slug, "topic"), |slug| {
                review::RepoSlugResolution::Canonical(slug.to_owned())
            })
        };
        assert_eq!(
            is_its(found(false, "Acme", Some("Demo"), "topic"), "acme/demo"),
            BranchMatch::Matches
        );
        assert_eq!(
            is_its(found(false, "Acme", Some("Demo"), "other"), "acme/demo"),
            BranchMatch::Different
        );
        assert_eq!(
            is_its(found(false, "Acme", Some("Demo"), "topic"), "me/demo"),
            BranchMatch::Different
        );
        assert_eq!(
            is_its(found(true, "Me", Some("demo"), "topic"), "me/demo"),
            BranchMatch::Matches
        );
        assert_eq!(
            is_its(found(true, "Me", Some("my-fork"), "topic"), "me/my-fork"),
            BranchMatch::Matches,
            "fork with a different name than origin"
        );
        assert_eq!(
            is_its(found(true, "Me", Some("other-repo"), "topic"), "me/demo"),
            BranchMatch::Different,
            "another repository of the same account"
        );
        assert_eq!(
            is_its(found(true, "Me", Some("demo"), "other"), "me/demo"),
            BranchMatch::Different
        );
        assert_eq!(
            is_its(found(true, "Alice", Some("demo"), "topic"), "me/demo"),
            BranchMatch::Different
        );
        assert_eq!(
            is_its(found(true, "Alice", Some("demo"), "topic"), "acme/demo"),
            BranchMatch::Different,
            "into it, not from it"
        );
        assert_eq!(
            is_its(found(true, "Acme", Some("demo-fork"), "topic"), "acme/demo"),
            BranchMatch::Different,
            "same-owner fork does not match origin"
        );
        // Deleted fork where GitHub omits `headRepository`: falls back to owner.
        assert_eq!(is_its(found(true, "Me", None, "topic"), "me/demo"), BranchMatch::Matches);
        assert_eq!(is_its(found(true, "Alice", None, "topic"), "me/demo"), BranchMatch::Different);
        assert_eq!(
            is_its(found(true, "", None, "topic"), "me/demo"),
            BranchMatch::Different,
            "unknown fork"
        );
        assert_eq!(
            is_of_branch(
                &found(true, "Me", Some("demo"), "topic"),
                "acme/demo",
                &review::PushTarget::Unknown,
                |_| review::RepoSlugResolution::Unavailable,
            ),
            BranchMatch::Different,
            "not known"
        );
        assert_eq!(
            is_of_branch(
                &found(true, "Me", Some("demo"), "topic"),
                "acme/demo",
                &review::PushTarget::Unread,
                |_| review::RepoSlugResolution::Unavailable,
            ),
            BranchMatch::Matches,
            "could not be read"
        );

        // Fork renamed on GitHub while the local remote kept its old name.
        let renamed = found(true, "Me", Some("demo-renamed"), "topic");
        assert_eq!(
            is_of_branch(&renamed, "Acme/Demo", &to("me/demo", "topic"), |slug| {
                if slug == "me/demo" {
                    review::RepoSlugResolution::Canonical("me/demo-renamed".into())
                } else {
                    review::RepoSlugResolution::Unavailable
                }
            }),
            BranchMatch::Matches
        );
        assert_eq!(
            is_of_branch(&renamed, "Acme/Demo", &to("me/other", "topic"), |slug| {
                review::RepoSlugResolution::Canonical(slug.to_owned())
            }),
            BranchMatch::Different
        );
        // Transient lookup failure reports Unresolved rather than Different.
        assert_eq!(
            is_of_branch(&renamed, "Acme/Demo", &to("me/demo", "topic"), |_| {
                review::RepoSlugResolution::Unavailable
            }),
            BranchMatch::Unresolved
        );
        // Invalid slug is not queried as a rename candidate.
        let mut asked = false;
        assert_eq!(
            is_of_branch(&renamed, "Acme/Demo", &to("me/old/extra", "topic"), |_| {
                asked = true;
                review::RepoSlugResolution::Canonical("me/demo-renamed".into())
            }),
            BranchMatch::Different
        );
        assert!(!asked, "invalid slug must not be resolved as a renamed fork");
        // Origin itself is never queried as a renamed fork.
        let same_owner_fork = found(true, "Acme", Some("demo-fork"), "topic");
        assert_eq!(
            is_of_branch(&same_owner_fork, "Acme/Demo", &to("acme/demo", "topic"), |_| {
                asked = true;
                review::RepoSlugResolution::Canonical("acme/demo-fork".into())
            }),
            BranchMatch::Different
        );
        assert!(!asked, "origin must not be resolved as a renamed fork");
    }

    #[test]
    fn a_pull_request_found_for_a_branch_left_meanwhile_is_dropped() {
        // Still on the branch: what was found is kept, with the branch.
        let found = for_head_still_there(|| Some("topic".to_owned()), |head| Some(head.len()));
        assert_eq!(found, Ok(Some((5, "topic".to_owned()))));
        // Moved to another while GitHub was asked: dropped.
        let head = RefCell::new("topic");
        let found = for_head_still_there(
            || Some(head.borrow().to_string()),
            |_| {
                *head.borrow_mut() = "other";
                Some(1)
            },
        );
        assert_eq!(found, Err(HeadMoved));
        // Nothing found for a branch left meanwhile is not kept either.
        let found = for_head_still_there(
            || Some(head.borrow().to_string()),
            |_| {
                *head.borrow_mut() = "third";
                None::<u8>
            },
        );
        assert_eq!(found, Err(HeadMoved));
        // On no branch, or nothing found for the one it is still on: nothing.
        assert_eq!(for_head_still_there(|| None, |_| Some(1)), Ok(None));
        assert_eq!(for_head_still_there(|| Some("x".into()), |_| None::<u8>), Ok(None));

        // Changing the push target while the local branch stays the same also drops the lookup.
        let target = RefCell::new(review::PushTarget::Known {
            slugs: vec!["acme/demo".into()],
            branch: Some("old-name".into()),
        });
        let found = for_head_and_target_still_there(
            || Some(("topic".to_owned(), target.borrow().clone())),
            |_, _| {
                *target.borrow_mut() = review::PushTarget::Known {
                    slugs: vec!["acme/demo".into()],
                    branch: Some("new-name".into()),
                };
                Some(1)
            },
        );
        assert_eq!(found, Err(HeadMoved));
    }

    /// The branch of a fork is not looked up in `origin`, where one of the same
    /// name has a pull request.
    #[gpui_kit::test]
    fn a_branch_pushed_to_a_fork_is_not_looked_up_in_origin(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        git(&scratch.repo, &["checkout", "-q", "-b", "topic"]);
        for (name, url) in [
            ("origin", "https://github.com/acme/demo.git"),
            ("fork", "https://github.com/me/demo.git"),
        ] {
            git(&scratch.repo, &["remote", "add", name, url]);
        }
        let gh = scratch.config.join("gh-same-name");
        let answer = r#"{"number": 7, "url": "https://github.com/acme/demo/pull/7", "state": "OPEN", "title": "Theirs", "headRefName": "topic", "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": false}"#;
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n'pr view '*) echo '{answer}' ;;\n*) exit 1 ;;\nesac\n"
        );
        std::fs::write(&gh, &script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
        });
        let known = |cx: &mut gpui_kit::VisualTestContext| {
            core.read_with(cx, |core, _| {
                core.worktree_pr_state(&scratch.worktree).map(|known| known.pr_url.clone())
            })
        };

        git(&scratch.repo, &["config", "branch.topic.pushRemote", "fork"]);
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "it says why there is none", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(PUSHED_ELSEWHERE))
        });
        let ask = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| core.pr_details.remove(&scratch.worktree));
            view.update(cx, |app, cx| app.refresh_pr_detail(cx));
            // Noted as it is asked, and again with the answer.
            let noted = |core: &AppCore| core.pr_details.get(&scratch.worktree).map(|(at, _)| *at);
            let asked = core.read_with(cx, |core, _| noted(core));
            assert!(asked.is_some());
            eventually(cx, "the lookup is done", |cx| {
                core.read_with(cx, |core, _| noted(core) != asked)
            });
        };
        ask(cx);
        assert_eq!(known(cx), None);

        git(&scratch.repo, &["config", "branch.topic.pushRemote", "origin"]);
        ask(cx);
        assert_eq!(known(cx).as_deref(), Some("https://github.com/acme/demo/pull/7"));

        // One from the fork's branch into `origin` is this branch's.
        git(&scratch.repo, &["config", "branch.topic.pushRemote", "fork"]);
        let from_fork = std::fs::read_to_string(&gh).unwrap().replace(": false}", ": true}");
        std::fs::write(&gh, from_fork.replace("Me", "Another")).unwrap();
        let forget = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                core.discovered_pr_states.remove(&scratch.worktree);
                if let Some(session) = &mut core.session {
                    session.save_pr_state(&scratch.worktree, None);
                }
            });
            assert_eq!(known(cx), None);
        };
        forget(cx);
        ask(cx);
        assert_eq!(known(cx), None, "from somebody else's fork");
        std::fs::write(&gh, &from_fork).unwrap();
        ask(cx);
        assert_eq!(known(cx).as_deref(), Some("https://github.com/acme/demo/pull/7"));
        forget(cx);
        // GitHub not answering is not the same as there being none.
        std::fs::write(&gh, "#!/bin/sh\necho 'HTTP 401: Bad credentials' >&2\nexit 1\n").unwrap();
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "it says what went wrong", |cx| {
            core.read_with(cx, |core, _| {
                core.notice.as_deref().is_some_and(|text| text.contains("Bad credentials"))
            })
        });
        std::fs::write(&gh, &from_fork).unwrap();
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "it is opened from the menu too", |cx| known(cx).is_some());

        // Another repository of the same account is rejected; a renamed fork is accepted.
        forget(cx);
        let same_account_other = r#"#!/bin/sh
case "$*" in
'pr view '*) echo '{"number": 7, "url": "https://github.com/acme/demo/pull/7", "state": "OPEN", "title": "Other Repo", "headRefName": "topic", "headRepository": {"name": "other-demo", "nameWithOwner": "Me/other-demo"}, "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": true}' ;;
'repo view me/demo '*) echo '{"nameWithOwner": "Me/demo"}' ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh, same_account_other).unwrap();
        ask(cx);
        assert_eq!(known(cx), None, "another repository of the same account is not a match");
        core.update(cx, |core, _| core.notice.clear());
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "same-account other repo is rejected from menu", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(PUSHED_ELSEWHERE))
        });

        let renamed_fork = r#"#!/bin/sh
case "$*" in
'pr view '*) echo '{"number": 7, "url": "https://github.com/acme/demo/pull/7", "state": "OPEN", "title": "Renamed Fork", "headRefName": "topic", "headRepository": {"name": "demo-renamed", "nameWithOwner": "Me/demo-renamed"}, "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": true}' ;;
'repo view me/demo '*) echo '{"nameWithOwner": "Me/demo-renamed"}' ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh, renamed_fork).unwrap();
        ask(cx);
        assert_eq!(
            known(cx).as_deref(),
            Some("https://github.com/acme/demo/pull/7"),
            "a fork renamed on GitHub still matches"
        );
        forget(cx);
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "renamed fork opens from menu", |cx| {
            known(cx).as_deref() == Some("https://github.com/acme/demo/pull/7")
        });

        // A temporary rename lookup failure reports an unverified-fork error rather than
        // claiming the branch is pushed elsewhere, and refresh updates a same-branch PR
        // with its freshly fetched state while clearing a cached PR after a branch switch.
        let lookup_failed_merged = r#"#!/bin/sh
case "$*" in
'pr view '*) echo '{"number": 7, "url": "https://github.com/acme/demo/pull/7", "state": "MERGED", "title": "Renamed Fork", "headRefName": "topic", "headRepository": {"name": "demo-renamed", "nameWithOwner": "Me/demo-renamed"}, "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": true}' ;;
'repo view '*) echo "HTTP 503: Service Unavailable" >&2; exit 1 ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh, lookup_failed_merged).unwrap();
        let refresh_keeping_cached = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                if let Some((asked, _)) = core.pr_details.get_mut(&scratch.worktree) {
                    *asked = std::time::Instant::now() - std::time::Duration::from_secs(120);
                }
            });
            view.update(cx, |app, cx| app.refresh_pr_detail(cx));
            let asked_before = core
                .read_with(cx, |core, _| core.pr_details.get(&scratch.worktree).map(|(at, _)| *at));
            eventually(cx, "refresh with lookup failure completes", |cx| {
                core.read_with(cx, |core, _| {
                    core.pr_details.get(&scratch.worktree).map(|(at, _)| *at) != asked_before
                })
            });
        };
        refresh_keeping_cached(cx);
        core.read_with(cx, |core, _| {
            let detail = core.pr_details.get(&scratch.worktree).and_then(|(_, d)| d.as_ref());
            assert_eq!(
                detail.map(|d| d.state),
                Some(pr::detail::PrState::Merged),
                "same-branch unresolved refresh keeps the PR with freshly fetched state"
            );
        });

        // Switching to another branch whose rename lookup fails clears the old branch's PR.
        git(&scratch.repo, &["checkout", "-q", "-b", "other-topic"]);
        git(&scratch.repo, &["config", "branch.other-topic.pushRemote", "fork"]);
        let other_branch_unresolved = r#"#!/bin/sh
case "$*" in
'pr view '*) echo '{"number": 8, "url": "https://github.com/acme/demo/pull/8", "state": "OPEN", "title": "Other Topic", "headRefName": "other-topic", "headRepository": {"name": "demo-renamed", "nameWithOwner": "Me/demo-renamed"}, "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": true}' ;;
'repo view '*) echo "HTTP 503: Service Unavailable" >&2; exit 1 ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh, other_branch_unresolved).unwrap();
        refresh_keeping_cached(cx);
        core.read_with(cx, |core, _| {
            assert!(
                core.pr_details.get(&scratch.worktree).and_then(|(_, d)| d.as_ref()).is_none(),
                "unresolved refresh on a new branch must not retain the previous branch's PR"
            );
        });

        git(&scratch.repo, &["checkout", "-q", "topic"]);
        std::fs::write(&gh, lookup_failed_merged).unwrap();
        forget(cx);
        core.update(cx, |core, _| core.notice.clear());
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "lookup failure explains fork could not be verified", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(UNVERIFIED_FORK))
        });
        assert_eq!(known(cx), None);

        // A branch pushed under another name looks up that remote name, not the local one.
        let gh_renamed = scratch.config.join("gh-renamed");
        let renamed_script = r#"#!/bin/sh
case "$*" in
'pr view topic '*)
  echo '{"number": 7, "url": "https://github.com/acme/demo/pull/7", "state": "OPEN", "title": "Theirs", "headRefName": "topic", "headRepositoryOwner": {"login": "Acme"}, "isCrossRepository": false}'
  ;;
'pr view alice-topic '*)
  echo '{"number": 8, "url": "https://github.com/acme/demo/pull/8", "state": "OPEN", "title": "Mine", "headRefName": "alice-topic", "headRepositoryOwner": {"login": "Acme"}, "isCrossRepository": false}'
  ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh_renamed, renamed_script).unwrap();
        std::fs::set_permissions(&gh_renamed, std::fs::Permissions::from_mode(0o755)).unwrap();
        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh_renamed.to_string_lossy().into_owned());
        });
        forget(cx);
        git(&scratch.repo, &["config", "branch.topic.pushRemote", "origin"]);
        git(
            &scratch.repo,
            &["config", "remote.origin.push", "refs/heads/topic:refs/heads/alice-topic"],
        );
        ask(cx);
        assert_eq!(known(cx).as_deref(), Some("https://github.com/acme/demo/pull/8"));
        forget(cx);
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "view PR opens the pushed branch name's PR", |cx| {
            known(cx).as_deref() == Some("https://github.com/acme/demo/pull/8")
        });

        // Numeric pushed branch name (`123`) uses `gh pr list --head=123`; a fork PR
        // into `origin` from another user's `123` branch must still be rejected, while
        // a matching same-repo PR behind a newer fork PR is still found and opened.
        let gh_numeric = scratch.config.join("gh-numeric-fork");
        let numeric_script = r#"#!/bin/sh
case "$*" in
'pr list --head=123 '*)
  echo '[{"number": 9, "url": "https://github.com/acme/demo/pull/9", "state": "OPEN", "title": "Bob fork", "headRefName": "123", "headRepositoryOwner": {"login": "Bob"}, "isCrossRepository": true}]'
  ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh_numeric, numeric_script).unwrap();
        std::fs::set_permissions(&gh_numeric, std::fs::Permissions::from_mode(0o755)).unwrap();
        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh_numeric.to_string_lossy().into_owned());
            core.notice.clear();
        });
        forget(cx);
        git(&scratch.repo, &["config", "remote.origin.push", "refs/heads/topic:refs/heads/123"]);
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "fork PR for numeric pushed branch rejected", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(PUSHED_ELSEWHERE))
        });
        let numeric_both = r#"#!/bin/sh
case "$*" in
'pr list --head=123 '*)
  echo '[{"number": 9, "url": "https://github.com/acme/demo/pull/9", "state": "OPEN", "title": "Bob fork", "headRefName": "123", "headRepositoryOwner": {"login": "Bob"}, "isCrossRepository": true}, {"number": 8, "url": "https://github.com/acme/demo/pull/8", "state": "OPEN", "title": "Mine", "headRefName": "123", "headRepositoryOwner": {"login": "Acme"}, "isCrossRepository": false}]'
  ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&gh_numeric, numeric_both).unwrap();
        core.update(cx, |core, _| core.notice.clear());
        forget(cx);
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "matching same-repo numeric PR opened behind newer fork PR", |cx| {
            known(cx).as_deref() == Some("https://github.com/acme/demo/pull/8")
        });
        // An empty or credential-bearing detail URL is refused rather than falling back
        // to an unvalidated URL or saving credentials into session state.
        for bad_url_json in ["null", "\"https://user:secret@github.com/acme/demo/pull/8\""] {
            let bad_script = format!(
                "#!/bin/sh\ncase \"$*\" in\n\
                 'pr view alice-topic --repo acme/demo --json url') echo '{{\"url\":\"https://github.com/acme/demo/pull/9\"}}' ;;\n\
                 'pr view alice-topic '*) echo '{{\"number\":8,\"url\":{bad_url_json},\"state\":\"OPEN\",\"title\":\"Mine\",\"headRefName\":\"alice-topic\",\"headRepositoryOwner\":{{\"login\":\"Acme\"}},\"isCrossRepository\":false}}' ;;\n\
                 *) exit 1 ;;\nesac\n"
            );
            std::fs::write(&gh_numeric, bad_script).unwrap();
            core.update(cx, |core, _| core.notice.clear());
            forget(cx);
            git(
                &scratch.repo,
                &["config", "remote.origin.push", "refs/heads/topic:refs/heads/alice-topic"],
            );
            view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
            eventually(cx, "unsafe or missing detail URL refused", |cx| {
                core.read_with(cx, |core, _| {
                    core.notice.as_deref()
                        == Some("Could not read this branch's pull request from GitHub.")
                })
            });
            assert_eq!(known(cx), None);
        }
    }

    #[gpui_kit::test]
    fn a_pull_request_for_a_host_folder_is_pushed_there_and_opened_here(cx: &mut TestAppContext) {
        use crate::host_fs::test_support::ScratchHost;
        use std::os::unix::fs::PermissionsExt;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("pr") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        // A checkout standing in for one on the host: its origin says
        // GitHub, and pushes go to a bare repository beside it.
        let far = tempfile::tempdir().unwrap();
        let far_dir = far.path().canonicalize().unwrap();
        let bare = far_dir.join("origin.git");
        let work = far_dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&far_dir, &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()]);
        git(&work, &["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&work, &["config", key, value]);
        }
        git(&work, &["remote", "add", "origin", "git@github.com:owner/repo.git"]);
        git(&work, &["remote", "set-url", "--push", "origin", &bare.to_string_lossy()]);
        let commit = |file: &str, message: &str| {
            std::fs::write(work.join(file), message).unwrap();
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-q", "-m", message]);
        };
        commit("a.txt", "base");
        git(&work, &["checkout", "-q", "-b", "feature/far"]);
        commit("b.txt", "Do it there\n\nBecause.");
        std::fs::write(work.join("loose.txt"), "uncommitted").unwrap();
        let there = work.to_string_lossy().into_owned();

        // `gh` here, noting its calls one to a line, and answering each
        // as GitHub would for this repository.
        let gh_dir = tempfile::tempdir().unwrap();
        let gh = gh_dir.path().join("gh");
        let log = gh_dir.path().join("gh.log");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
printf '%s|' "$@" >> '{0}'
echo >> '{0}'
case "$1 $2" in
"repo view") echo main ;;
"pr list") ;;
"pr view") echo '{{"headRefName": "feature/far", "isCrossRepository": false}}' ;;
"pr create") echo https://github.com/owner/repo/pull/5 ;;
esac
"#,
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
                core.host_folders.add(&host.machine, &there).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            worktree
        });

        // No longer refused on a host; the form is filled in from there.
        view.update_in(cx, |app, window, cx| app.run_command("pr.create", window, cx));
        eventually(cx, "the form is filled in from the host", |cx| {
            view.read_with(cx, |app, cx| match app.dialog.as_ref().map(|state| &state.dialog) {
                Some(Dialog::OpenPr { title, uncommitted, .. }) => {
                    title.read(cx).value() == "Do it there" && *uncommitted == 1
                }
                _ => false,
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the pull request is the folder's", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .session
                    .as_ref()
                    .and_then(|session| session.pr_state(&worktree))
                    .is_some_and(|known| known.pr_url == "https://github.com/owner/repo/pull/5")
            })
        });
        let gh_calls = std::fs::read_to_string(&log).unwrap();
        let created: Vec<&str> =
            gh_calls.lines().filter(|call| call.starts_with("pr|create|")).collect();
        assert_eq!(
            created,
            [
                "pr|create|--repo|owner/repo|--base|main|--head|feature/far|--title|Do it there|--body|Because.|"
            ]
        );
        let rev = |dir: &std::path::Path, what: &str| {
            let out = std::process::Command::new("git")
                .args(["rev-parse", what])
                .current_dir(dir)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        assert_eq!(rev(&bare, "feature/far"), rev(&work, "HEAD"), "pushed from the host");

        // More work: Create Pull Request again pushes it to the same
        // pull request from there, once GitHub says it is this branch's.
        commit("c.txt", "More");
        view.update_in(cx, |app, window, cx| app.run_command("pr.create", window, cx));
        eventually(cx, "pushed again", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).notice.as_deref() == Some("Pushed to the pull request.")
            })
        });
        assert_eq!(rev(&bare, "feature/far"), rev(&work, "HEAD"));

        // Checking a pull request out for review still makes a worktree
        // here, so it is still refused on a host.
        view.update_in(cx, |app, window, cx| app.run_command("pr.review", window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none());
            assert!(app.notice.as_deref().unwrap_or("").starts_with("Not available"));
        });
    }

    /// A host branch pushed to a fork is not matched to a same-named branch's
    /// pull request in `origin` by either the Session panel or View PR in Browser.
    #[gpui_kit::test]
    fn a_host_branch_pushed_to_a_fork_is_not_looked_up_in_origin(cx: &mut TestAppContext) {
        use crate::host_fs::test_support::ScratchHost;
        use std::os::unix::fs::PermissionsExt;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("pr-fork") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far = tempfile::tempdir().unwrap();
        let work = far.path().canonicalize().unwrap().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "topic"]);
        git(
            &work,
            &[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        for (name, url) in [
            ("origin", "https://github.com/acme/demo.git"),
            ("fork", "https://github.com/me/demo.git"),
        ] {
            git(&work, &["remote", "add", name, url]);
        }
        let there = work.to_string_lossy().into_owned();

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let gh = scratch.config.join("gh-host-same-name");
        let answer = r#"{"number": 7, "url": "https://github.com/acme/demo/pull/7", "state": "OPEN", "title": "Theirs", "headRefName": "topic", "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": false}"#;
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n'pr view '*) echo '{answer}' ;;\n*) exit 1 ;;\nesac\n"
        );
        std::fs::write(&gh, &script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let machines = host.client.machines().unwrap();
        let host_wt = view.update_in(cx, |app, window, cx| {
            let wt = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
                core.host_folders.add(&host.machine, &there).unwrap()
            });
            app.select_worktree(&wt, window, cx);
            wt
        });
        let known = |cx: &mut gpui_kit::VisualTestContext| {
            core.read_with(cx, |core, _| {
                core.worktree_pr_state(&host_wt).map(|known| known.pr_url.clone())
            })
        };
        let ask = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| core.pr_details.remove(&host_wt));
            view.update(cx, |app, cx| app.refresh_pr_detail(cx));
            let noted = |core: &AppCore| core.pr_details.get(&host_wt).map(|(at, _)| *at);
            let asked = core.read_with(cx, |core, _| noted(core));
            assert!(asked.is_some());
            eventually(cx, "the host lookup is done", |cx| {
                core.read_with(cx, |core, _| noted(core) != asked)
            });
        };
        let forget = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                core.discovered_pr_states.remove(&host_wt);
                if let Some(session) = &mut core.session {
                    session.save_pr_state(&host_wt, None);
                }
            });
            assert_eq!(known(cx), None);
        };

        // Pushed to fork: same-repo PR in `origin` is rejected by both paths.
        git(&work, &["config", "branch.topic.pushRemote", "fork"]);
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "it says why there is none", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(PUSHED_ELSEWHERE))
        });
        ask(cx);
        assert_eq!(known(cx), None);

        // Pushed to origin: same-repo PR in `origin` is accepted.
        git(&work, &["config", "branch.topic.pushRemote", "origin"]);
        ask(cx);
        assert_eq!(known(cx).as_deref(), Some("https://github.com/acme/demo/pull/7"));

        // Pushed to fork: cross-repo PR is accepted only when from our fork.
        git(&work, &["config", "branch.topic.pushRemote", "fork"]);
        let from_fork = std::fs::read_to_string(&gh).unwrap().replace(": false}", ": true}");
        std::fs::write(&gh, from_fork.replace("Me", "Another")).unwrap();
        forget(cx);
        ask(cx);
        assert_eq!(known(cx), None, "from somebody else's fork");
        std::fs::write(&gh, &from_fork).unwrap();
        ask(cx);
        assert_eq!(known(cx).as_deref(), Some("https://github.com/acme/demo/pull/7"));
        forget(cx);

        // GitHub error is surfaced directly instead of misreporting PUSHED_ELSEWHERE.
        std::fs::write(&gh, "#!/bin/sh\necho 'HTTP 401: Bad credentials' >&2\nexit 1\n").unwrap();
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "it says what went wrong", |cx| {
            core.read_with(cx, |core, _| {
                core.notice.as_deref().is_some_and(|text| text.contains("Bad credentials"))
            })
        });

        // View PR in Browser accepts the PR from our fork.
        std::fs::write(&gh, &from_fork).unwrap();
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "it is opened from the menu too", |cx| known(cx).is_some());

        // Even when pushed to `origin`, View PR in Browser rejects another contributor's fork PR.
        forget(cx);
        git(&work, &["config", "branch.topic.pushRemote", "origin"]);
        std::fs::write(&gh, from_fork.replace("Me", "Another")).unwrap();
        core.update(cx, |core, _| core.notice.clear());
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "origin-pushed branch rejects another contributor's fork PR", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(PUSHED_ELSEWHERE))
        });
        assert_eq!(known(cx), None);

        // An automatically remembered (unlinked) PR from an older version must
        // not bypass validation when multiple remotes leave push target Unknown.
        git(&work, &["config", "--unset", "branch.topic.pushRemote"]);
        std::fs::write(&gh, script).unwrap();
        core.update(cx, |core, cx| {
            core.notice.clear();
            core.remember_pr(
                &host_wt,
                OpenPrState {
                    bookmark_name: None,
                    pr_url: "https://github.com/acme/demo/pull/7".into(),
                    linked: false,
                },
                cx,
            );
        });
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        eventually(cx, "stale unlinked remembered PR is rejected and cleared", |cx| {
            core.read_with(cx, |core, _| core.notice.as_deref() == Some(PUSHED_ELSEWHERE))
        });
        assert_eq!(known(cx), None);

        // An explicitly linked PR still opens directly without failing validation.
        core.update(cx, |core, cx| {
            core.notice.clear();
            core.remember_pr(
                &host_wt,
                OpenPrState {
                    bookmark_name: None,
                    pr_url: "https://github.com/acme/demo/pull/7".into(),
                    linked: true,
                },
                cx,
            );
        });
        view.update_in(cx, |app, window, cx| app.view_pr_in_browser(window, cx));
        assert_eq!(core.read_with(cx, |core, _| core.notice.as_deref().map(str::to_owned)), None);
        assert_eq!(known(cx).as_deref(), Some("https://github.com/acme/demo/pull/7"));
    }

    #[gpui_kit::test]
    fn the_palette_asks_which_pull_request_to_review(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        // The Session panel sums the worktree's changes up instead.
        view.update_in(cx, |app, window, cx| app.run_command("session-panel.toggle", window, cx));
        eventually(cx, "the panel sums up the changes", |cx| {
            cx.debug_bounds("panel-changes-summary").is_some()
        });
        view.update_in(cx, |app, window, cx| app.run_command("pr.review", window, cx));
        cx.run_until_parked();
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());
        view.read_with(cx, |app, _| {
            let state = app.dialog.as_ref().expect("a dialog is open");
            assert!(
                matches!(&state.dialog, Dialog::ReviewPr { repo_id: id, .. } if *id == repo_id)
            );
        });

        // Something that names no pull request is refused, and nothing
        // is fetched.
        cx.simulate_input("o/r");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let state = app.dialog.as_ref().expect("the dialog stays open");
            assert_eq!(
                state.error.as_deref(),
                Some("Give a pull request's number, or its address")
            );
            assert!(app.core.read(cx).checking_out.is_empty());
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.dialog.is_none()));
    }

    #[gpui_kit::test]
    fn pr_review_covers_the_sidebar_session_panel_and_run_pane(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let worktree_id = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees.values().flatten().next().unwrap().id.clone()
        });
        // Selectors are looked up by `&'static str`.
        let row: &'static str = format!("worktree-{worktree_id}").leak();
        view.update_in(cx, |app, window, cx| {
            // Nothing is asked of GitHub.
            app.core.update(cx, |core, _| core.config.gh_path = Some("/usr/bin/false".to_owned()));
            app.run_command("session-panel.toggle", window, cx);
            app.run_command("run-pane.toggle", window, cx);
        });
        let shown =
            |cx: &mut gpui_kit::VisualTestContext, id: &'static str| cx.debug_bounds(id).is_some();
        eventually(cx, "the sidebar, Session panel and Run pane show", |cx| {
            shown(cx, row) && shown(cx, "session-panel") && shown(cx, "run-pane-edge")
        });
        let tabs = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| app.current_tree(cx).unwrap().1.all_panes()[0].tabs.len())
        };
        let before = tabs(cx);

        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        cx.run_until_parked();
        for id in [row, "session-panel", "run-pane-edge"] {
            assert!(!shown(cx, id), "{id} is covered");
        }
        view.read_with(cx, |app, _| assert!(app.pr_review_open && app.pr_review.is_some()));
        // Not a tab.
        assert_eq!(tabs(cx), before);

        // The same key again, or another view's icon, puts it away.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        cx.run_until_parked();
        assert!(shown(cx, row) && shown(cx, "session-panel") && shown(cx, "run-pane-edge"));
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("sidebar.files", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(!app.pr_review_open));
        // ⌘W puts it away, and closes no tab hidden behind it.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        view.read_with(cx, |app, _| assert!(!app.pr_review_open));
        assert_eq!(tabs(cx), before);
        // A new tab is not made behind it.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("help.keymap", window, cx));
        view.read_with(cx, |app, _| assert!(!app.pr_review_open));
        assert_eq!(tabs(cx), before + 1);
        // It and the Worktree Manager cover the same place: one at a time.
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.read_with(cx, |app, _| assert!(app.pr_review_open && app.managing.is_none()));
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        view.read_with(cx, |app, _| assert!(!app.pr_review_open && app.managing.is_some()));
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        view.read_with(cx, |app, _| {
            assert!(!app.pr_review_open);
            assert!(app.vcs_mode.contains(app.selected.as_ref().unwrap()));
        });
    }

    #[test]
    fn a_prepare_script_is_asked_about_and_nothing_else_is() {
        assert_eq!(prepare_question(""), None);
        assert_eq!(prepare_question("  \n "), None);
        let question = prepare_question("npm install\n").unwrap();
        assert!(question.contains("prepare script will be run in the pull request’s files"));
        assert!(question.ends_with("\n\nnpm install"), "{question}");
        // Long scripts are shown in full so nothing is hidden before approval.
        let long: String = (1..=20).map(|line| format!("step {line}\n")).collect();
        let question = prepare_question(&long).unwrap();
        assert!(question.contains("step 1") && question.contains("step 20"), "{question}");
    }

    #[gpui_kit::test]
    fn reviewing_a_pull_request_asks_before_the_prepare_script_runs_in_it(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        // The repository prepares its worktrees with a script. Were it
        // run, it would leave this file.
        let ran = scratch.config.join("prepare-ran");
        let (repo, manager) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            (core.repos[0].clone(), core.manager.clone().unwrap())
        });
        let mut settings = manager.lock().repo_settings(&repo.path);
        settings.prepare_script = format!("touch '{}'", ran.display());
        manager.lock().save_repo_settings(&repo.path, &settings).unwrap();

        // The Session panel's Review… dialog, given a number.
        view.update_in(cx, |app, window, cx| app.open_review_pr(window, cx));
        cx.run_until_parked();
        cx.simulate_input("12");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the check-out is asked about", |cx| cx.has_pending_prompt());
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(app.dialog.is_none());
            // Nothing has begun, and asking again would not ask twice.
            assert!(core.notice.is_none());
            assert_eq!(core.checking_out.len(), 1);
        });
        let (message, detail) = cx.pending_prompt().unwrap();
        assert_eq!(message, "Check out pull request #12?");
        assert!(detail.contains("prepare script") && detail.contains("touch '"), "{detail}");

        // Declined: nothing is fetched, made or run.
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.checking_out.is_empty());
            assert!(core.notice.is_none());
            assert_eq!(core.worktrees[&repo.id].len(), 1);
        });
        assert!(!ran.exists());
    }

    #[gpui_kit::test]
    fn pr_review_ask_agent_starts_stand_in_tab_with_prompt(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        use tempest_core::types::PaneTabKind;

        let (scratch, view, cx) = app_on_repo(cx);
        let captured = scratch.config.join("standin-claude-args.txt");
        let standin = scratch.config.join("standin-claude.sh");
        std::fs::write(
            &standin,
            // Written whole, then moved in place: the test reads it once it exists.
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.part' && mv '{0}.part' '{0}'\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update_in(cx, |app, window, cx| {
            // Keep the test off the network.
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.config.claude_path = Some(standin.to_string_lossy().into_owned());
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review view"));
        let worktree = scratch.worktree.clone();
        review.update(cx, |_, cx| {
            cx.emit(crate::pr_review_view::PrReviewEvent::AskAgent {
                worktree: worktree.clone(),
                kind: PaneTabKind::Claude,
                label: "PR #1".to_owned(),
                pr: "me/project#1".to_owned(),
                prompt: "Review pull request #1 carefully.".to_owned(),
                follow_up: "Review pull request #1 carefully.".to_owned(),
                fresh: false,
                link_session: true,
            });
        });

        eventually(cx, "PR Review closed and opened PR #1 agent tab", |cx| {
            view.read_with(cx, |app, cx| {
                !app.pr_review_open
                    && app.current_pane(cx).is_some_and(|pane| {
                        pane.tabs
                            .iter()
                            .any(|tab| tab.kind == PaneTabKind::Claude && tab.label == "PR #1")
                    })
            })
        });
        eventually(cx, "stand-in claude received the review prompt", |_| {
            std::fs::read_to_string(&captured)
                .is_ok_and(|text| text.contains("Review pull request #1 carefully."))
        });

        // The new session is the pull request's, and keeps the id it reports.
        let terminal = view.read_with(cx, |app, cx| {
            let link = app
                .core
                .read(cx)
                .review_sessions
                .find("me/project#1", PaneTabKind::Claude, &worktree)
                .expect("the session is linked to the pull request");
            assert_eq!(link.session_id, None);
            link.terminal_id.clone()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.remember_session(&terminal, &worktree, "claude", "sess-review", cx)
            });
        });
        view.read_with(cx, |app, cx| {
            let link = app.core.read(cx).review_sessions.find(
                "me/project#1",
                PaneTabKind::Claude,
                &worktree,
            );
            assert_eq!(link.and_then(|link| link.session_id.as_deref()), Some("sess-review"));
        });
        eventually(cx, "the link is saved", |_| {
            std::fs::read_to_string(scratch.config.join("review-sessions.json"))
                .is_ok_and(|text| text.contains("sess-review"))
        });
    }

    #[gpui_kit::test]
    fn unlinked_critique_fix_session_does_not_replace_pr_review_session(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let (claude, captured) = standin_claude(&scratch.config);

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.config.claude_path = Some(claude);
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review view"));

        // With no existing Ask link: starting a fix session leaves the PR unlinked.
        review.update(cx, |_, cx| {
            cx.emit(crate::pr_review_view::PrReviewEvent::AskAgent {
                worktree: worktree.clone(),
                kind: PaneTabKind::Claude,
                label: "PR #1 fix".to_owned(),
                pr: "me/project#1".to_owned(),
                prompt: "Fix finding on PR #1.".to_owned(),
                follow_up: String::new(),
                fresh: true,
                link_session: false,
            });
        });
        eventually(cx, "fix tab opened with its prompt", |_| {
            std::fs::read_to_string(&captured)
                .is_ok_and(|text| text.contains("Fix finding on PR #1."))
        });
        view.read_with(cx, |app, cx| {
            assert!(
                app.core
                    .read(cx)
                    .review_sessions
                    .find("me/project#1", PaneTabKind::Claude, &worktree)
                    .is_none(),
                "a fix session must not create a PR review-session link"
            );
        });

        // With an existing Ask link: starting a fix session leaves the PR's
        // review-session link intact so later Ask questions still go there.
        let recorder = Arc::new(Recorder::default());
        running_review_session(&view, &worktree, &recorder, cx);
        std::fs::remove_file(&captured).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.ask_about_pr(
                ReviewAsk {
                    worktree: worktree.clone(),
                    kind: PaneTabKind::Claude,
                    label: "PR #7 fix".to_owned(),
                    pr: "me/project#7".to_owned(),
                    prompt: "Fix finding on PR #7.".to_owned(),
                    follow_up: String::new(),
                    fresh: true,
                    link_session: false,
                },
                window,
                cx,
            );
        });
        eventually(cx, "PR #7 fix tab started with its prompt", |_| {
            std::fs::read_to_string(&captured)
                .is_ok_and(|text| text.contains("Fix finding on PR #7."))
        });
        view.read_with(cx, |app, cx| {
            let link = app
                .core
                .read(cx)
                .review_sessions
                .find("me/project#7", PaneTabKind::Claude, &worktree)
                .expect("existing PR review link is preserved");
            assert_eq!(link.terminal_id, "review-claude");
            assert_eq!(link.session_id.as_deref(), Some("sess-7"));
        });

        // A later non-fresh Ask question still goes to the original review session.
        view.update_in(cx, |app, window, cx| app.ask_about_pr(ask(&worktree, false), window, cx));
        eventually(cx, "later Ask still went to the original review session", |_| {
            recorder.posted.lock().clone()
                == vec![("review-claude".to_owned(), "Please merge main.".to_owned(), true)]
        });
    }

    #[derive(Default)]
    struct Recorder {
        posted: parking_lot::Mutex<Vec<(String, String, bool)>>,
        /// Holds sends back, as herdr-core does while a draft is typed.
        held: std::sync::atomic::AtomicBool,
    }

    impl super::super::browser::AgentPost for Recorder {
        fn post(&self, id: &str, _: &str, text: &str, submit: bool) -> Result<(), String> {
            while self.held.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.posted.lock().push((id.to_owned(), text.to_owned(), submit));
            Ok(())
        }
    }

    fn ask(worktree: &str, fresh: bool) -> ReviewAsk {
        ReviewAsk {
            worktree: worktree.to_owned(),
            kind: PaneTabKind::Claude,
            label: "PR #7".to_owned(),
            pr: "me/project#7".to_owned(),
            prompt: "You are looking at pull request me/project#7. Please merge main.".to_owned(),
            follow_up: "Please merge main.".to_owned(),
            fresh,
            link_session: true,
        }
    }

    fn claude_tabs(app: &AppView, worktree: &str, cx: &gpui_kit::App) -> Vec<PaneTab> {
        app.core.read(cx).trees[worktree]
            .all_panes()
            .into_iter()
            .flat_map(|pane| pane.tabs.clone())
            .filter(|tab| tab.kind == PaneTabKind::Claude)
            .collect()
    }

    /// A stand-in `claude` that writes its arguments to a file.
    fn standin_claude(dir: &std::path::Path) -> (String, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let captured = dir.join("standin-claude-args.txt");
        let standin = dir.join("standin-claude.sh");
        std::fs::write(
            &standin,
            // Written whole, then moved in place: the test reads it once it exists.
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.part' && mv '{0}.part' '{0}'\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();
        (standin.to_string_lossy().into_owned(), captured)
    }

    /// A running Claude tab that PR Review started for me/project#7, with
    /// `recorder` standing in for herdr-core.
    fn running_review_session(
        view: &gpui_kit::Entity<AppView>,
        worktree: &str,
        recorder: &Arc<Recorder>,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        let worktree = worktree.to_owned();
        view.update(cx, |app, cx| {
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            app.core.update(cx, |core, _| {
                let post: Arc<dyn super::super::browser::AgentPost> = recorder.clone();
                core.pick_post = Some(post);
                // The session PR Review started earlier, still running.
                let tree = core.trees[&worktree].updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "PR #7");
                    tab.terminal_id = Some("review-claude".to_owned());
                    pane.tabs.insert(0, tab);
                    pane
                });
                core.trees.insert(worktree.clone(), tree);
                core.hosted.insert(
                    "review-claude".to_owned(),
                    super::super::agents::Hosted {
                        address: "t-review".to_owned(),
                        worktree: worktree.clone(),
                        kind: "claude".to_owned(),
                        pid: None,
                        state: Some("idle".to_owned()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: Some("sess-7".to_owned()),
                        instance: None,
                        created_ms: 1,
                        notify_on_complete: true,
                    },
                );
                core.review_sessions.link(
                    "me/project#7",
                    PaneTabKind::Claude,
                    &worktree,
                    "review-claude",
                    Some("sess-7".to_owned()),
                    1,
                );
            });
        });
    }

    #[gpui_kit::test]
    fn asking_again_types_the_question_into_the_running_review_session(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let recorder = Arc::new(Recorder::default());
        running_review_session(&view, &worktree, &recorder, cx);

        view.update_in(cx, |app, window, cx| app.ask_about_pr(ask(&worktree, false), window, cx));
        eventually(cx, "the question went to the running session", |_| {
            recorder.posted.lock().clone()
                == vec![("review-claude".to_owned(), "Please merge main.".to_owned(), true)]
        });
        view.read_with(cx, |app, cx| {
            // No second session, and the one asked is in front.
            let tabs = claude_tabs(app, &worktree, cx);
            assert_eq!(tabs.len(), 1);
            let front = app.current_pane(cx).and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(front.terminal_id.as_deref(), Some("review-claude"));
        });

        // Asked for a new session: one starts, with the whole prompt, and
        // becomes the pull request's.
        let (claude, captured) = standin_claude(&scratch.config);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.config.claude_path = Some(claude));
            app.ask_about_pr(ask(&worktree, true), window, cx)
        });
        eventually(cx, "a new session got the whole prompt", |_| {
            std::fs::read_to_string(&captured)
                .is_ok_and(|text| text.contains("You are looking at pull request me/project#7"))
        });
        view.read_with(cx, |app, cx| {
            assert_eq!(claude_tabs(app, &worktree, cx).len(), 2);
            let link = app.core.read(cx).review_sessions.find(
                "me/project#7",
                PaneTabKind::Claude,
                &worktree,
            );
            let link = link.unwrap();
            assert_ne!(link.terminal_id, "review-claude");
            assert_eq!(link.session_id, None);
        });
        assert_eq!(recorder.posted.lock().len(), 1);
    }

    #[gpui_kit::test]
    fn a_question_held_back_by_a_draft_says_so_and_is_not_asked_twice(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let recorder = Arc::new(Recorder::default());
        running_review_session(&view, &worktree, &recorder, cx);
        recorder.held.store(true, Ordering::SeqCst);

        view.update_in(cx, |app, window, cx| app.ask_about_pr(ask(&worktree, false), window, cx));
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.clone_text().unwrap_or_default();
            assert!(notice.starts_with("Asking PR #7"), "{notice}");
            assert!(notice.contains("send or clear it"), "{notice}");
        });
        // Asked again while the first is held: not queued behind it.
        view.update_in(cx, |app, window, cx| app.ask_about_pr(ask(&worktree, false), window, cx));
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.clone_text().unwrap_or_default();
            assert!(notice.starts_with("Still waiting to ask PR #7"), "{notice}");
        });

        recorder.held.store(false, Ordering::SeqCst);
        eventually(cx, "the question went in once", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).notice.as_deref() == Some("Asked PR #7.")
            })
        });
        assert_eq!(recorder.posted.lock().len(), 1);
        // And the next question can be asked.
        view.update_in(cx, |app, window, cx| app.ask_about_pr(ask(&worktree, false), window, cx));
        eventually(cx, "the next question went in", |_| recorder.posted.lock().len() == 2);
    }

    #[gpui_kit::test]
    fn asking_after_the_tab_closed_resumes_the_review_session(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let (claude, captured) = standin_claude(&scratch.config);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.claude_path = Some(claude);
                // Started before, its tab since closed.
                core.review_sessions.link(
                    "me/project#7",
                    PaneTabKind::Claude,
                    &worktree,
                    "closed-terminal",
                    Some("sess-7".to_owned()),
                    1,
                );
            });
        });

        view.update_in(cx, |app, window, cx| app.ask_about_pr(ask(&worktree, false), window, cx));
        eventually(cx, "the resumed session was told only the question", |_| {
            std::fs::read_to_string(&captured).is_ok_and(|text| {
                text.contains("Please merge main.") && !text.contains("You are looking at")
            })
        });
        view.read_with(cx, |app, cx| {
            let tabs = claude_tabs(app, &worktree, cx);
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[0].session_id.as_deref(), Some("sess-7"));
            let link = app
                .core
                .read(cx)
                .review_sessions
                .find("me/project#7", PaneTabKind::Claude, &worktree)
                .unwrap();
            assert_eq!(link.terminal_id.as_str(), tabs[0].terminal_id.as_deref().unwrap());
            assert_eq!(link.session_id.as_deref(), Some("sess-7"));
        });
    }

    /// A second window, opened with `window.new` on a worktree of its own,
    /// with the handle to update it through.
    fn second_window(
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<AppView>) {
        view.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "a second window opened", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        core.read_with(cx, |core, _| {
            let second = &core.windows[1];
            (second.handle, second.view.upgrade().unwrap())
        })
    }

    #[gpui_kit::test]
    fn asking_from_another_window_starts_the_session_in_the_window_showing_the_worktree(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view1, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let other = super::super::test_support::add_second_worktree(&scratch, "b", &view1, cx);
        let (claude, captured) = standin_claude(&scratch.config);
        view1.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.config.claude_path = Some(claude))
        });
        let (handle2, view2) = second_window(&view1, cx);
        assert_eq!(view2.read_with(cx, |app, _| app.selected.clone()), Some(other.clone()));

        // PR Review in Window 2, about the worktree Window 1 shows.
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.ask_about_pr(ask(&worktree, false), window, cx))
        });
        eventually(cx, "the session got its prompt", |_| {
            std::fs::read_to_string(&captured)
                .is_ok_and(|text| text.contains("You are looking at pull request me/project#7"))
        });
        // Its tab is in the pull request's worktree, in front in Window 1;
        // Window 2 still shows its own worktree, with no agent in it.
        view1.read_with(cx, |app, cx| {
            let tabs = claude_tabs(app, &worktree, cx);
            assert_eq!(tabs.len(), 1);
            let front = app.current_pane(cx).and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(front.terminal_id, tabs[0].terminal_id);
            assert!(claude_tabs(app, &other, cx).is_empty());
        });
        assert_eq!(view2.read_with(cx, |app, _| app.selected.clone()), Some(other));
    }

    #[gpui_kit::test]
    fn asking_again_from_another_window_reaches_the_running_review_session(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view1, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let other = super::super::test_support::add_second_worktree(&scratch, "b", &view1, cx);
        let recorder = Arc::new(Recorder::default());
        running_review_session(&view1, &worktree, &recorder, cx);
        // Something else in front of it in Window 1.
        view1.update_in(cx, |app, window, cx| {
            let pane = app.current_pane(cx).unwrap();
            let (pane_id, shell) = (pane.id.clone(), pane.tabs[1].id.clone());
            app.select_tab(&pane_id, &shell, window, cx);
        });
        let (handle2, view2) = second_window(&view1, cx);

        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.ask_about_pr(ask(&worktree, false), window, cx))
        });
        eventually(cx, "the question went to the running session", |_| {
            recorder.posted.lock().clone()
                == vec![("review-claude".to_owned(), "Please merge main.".to_owned(), true)]
        });
        view1.read_with(cx, |app, cx| {
            assert_eq!(claude_tabs(app, &worktree, cx).len(), 1);
            let front = app.current_pane(cx).and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(front.terminal_id.as_deref(), Some("review-claude"));
        });
        view2.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(other.as_str()));
            assert!(claude_tabs(app, &other, cx).is_empty());
        });
    }

    #[gpui_kit::test]
    fn pr_checkout_skips_prepare_script_added_during_fetch(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.config.parent().unwrap().to_path_buf();
        let wt_root = root.join("worktrees");
        let bare = root.join("origin.git");

        crate::app_view::test_support::git(
            &root,
            &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()],
        );
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "add", "origin", &bare.to_string_lossy()],
        );
        crate::app_view::test_support::git(&scratch.repo, &["push", "-q", "-u", "origin", "main"]);
        crate::app_view::test_support::git(&scratch.repo, &["checkout", "-q", "-b", "pr-12"]);
        std::fs::write(scratch.repo.join("pr12.txt"), "pr12\n").unwrap();
        crate::app_view::test_support::git(&scratch.repo, &["add", "pr12.txt"]);
        crate::app_view::test_support::git(&scratch.repo, &["commit", "-q", "-m", "pr 12"]);
        let pr_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&scratch.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        crate::app_view::test_support::git(
            &scratch.repo,
            &["push", "-q", "origin", "HEAD:refs/pull/12/head"],
        );
        crate::app_view::test_support::git(&scratch.repo, &["checkout", "-q", "main"]);
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "set-url", "origin", "https://github.com/owner/repo.git"],
        );

        let real_git = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
        let git_shim = root.join("git-shim");
        std::fs::write(
            &git_shim,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  exec '{}' -c 'url.{}.insteadOf=https://github.com/owner/repo.git' \"$@\"\nelse\n  exec '{}' \"$@\"\nfi\n",
                real_git.display(),
                bare.display(),
                real_git.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        // `gh` notifies us via `started` when fetch begins, then waits on `gate`
        // so the test can mutate `prepare_script` while the fetch is in flight.
        let started = root.join("gh-started");
        let gate = root.join("gh-gate");
        let gh = root.join("gh");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
touch '{started}'
i=0
while [ ! -f '{gate}' ] && [ "$i" -lt 250 ]; do sleep 0.02; i=$((i + 1)); done
echo '{{"title":"PR Twelve","headRefName":"pr-12","headRefOid":"{pr_oid}","url":"https://github.com/owner/repo/pull/12","isCrossRepository":false}}'
"#,
                started = started.display(),
                gate = gate.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update(cx, |app, cx| {
            app.change_config(
                |c| {
                    c.worktree_root = wt_root.to_string_lossy().into_owned();
                    c.git_path = Some(git_shim.to_string_lossy().into_owned());
                    c.gh_path = Some(gh.to_string_lossy().into_owned());
                },
                cx,
            );
        });
        eventually(cx, "config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });

        let (repo, manager) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            (core.repos[0].clone(), core.manager.clone().unwrap())
        });
        // Background helper waits until `gh` is actually in flight (after
        // `check_out_pr` captured its empty prepare-script snapshot), adds a
        // prepare script, and releases `gh` so checkout sees the mutation.
        let sentinel = root.join("sneaky-prepare-ran");
        let mutator = {
            let manager = manager.clone();
            let repo_path = repo.path.clone();
            let started = started.clone();
            let gate = gate.clone();
            let sentinel = sentinel.clone();
            std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !started.exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert!(started.exists(), "gh did not start");
                let mut settings = manager.lock().repo_settings(&repo_path);
                settings.prepare_script = format!("touch '{}'", sentinel.display());
                manager.lock().save_repo_settings(&repo_path, &settings).unwrap();
                std::fs::write(&gate, "go").unwrap();
            })
        };

        // Repo starts with NO prepare script, so check_out_pr does not prompt.
        view.update_in(cx, |app, window, cx| {
            app.check_out_pr(repo.id.clone(), None, 12, window, cx);
        });
        eventually(cx, "PR #12 worktree checked out", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).checking_out.is_empty()
                    && app.selected.as_deref().is_some_and(|p| p.ends_with("pr-12-pr-twelve"))
            })
        });
        mutator.join().unwrap();
        assert!(
            !sentinel.exists(),
            "prepare script added during PR fetch must NOT execute without approval"
        );
        view.read_with(cx, |app, cx| {
            let notice = &app.core.read(cx).notice;
            assert!(
                notice.as_deref().is_some_and(|n| n.contains("changed")),
                "expected changed prepare script notice, got {:?}",
                notice
            );
        });
    }

    struct RecordingAgentPost {
        sent: parking_lot::Mutex<Vec<(String, String)>>,
    }

    impl super::super::browser::AgentPost for RecordingAgentPost {
        fn post(&self, id: &str, _label: &str, text: &str, _submit: bool) -> Result<(), String> {
            self.sent.lock().push((id.to_owned(), text.to_owned()));
            Ok(())
        }
    }

    fn checks_test_detail(
        worktree: Option<String>,
        up_to_date: Option<bool>,
        author: &str,
        viewer: &str,
    ) -> tempest_core::pr::review::Detail {
        use tempest_core::pr::review::{Check, CheckState, Detail, DetailState, Local, Mergeable};
        Detail {
            owner: "acme".into(),
            repo: "web".into(),
            number: 42,
            title: "Fix checks".into(),
            body: String::new(),
            url: "https://github.com/acme/web/pull/42".into(),
            state: DetailState::Open,
            author: author.into(),
            created_at: "2026-12-06T00:00:00Z".into(),
            updated_at: "2026-12-06T00:05:00Z".into(),
            head_ref_name: "fix-checks".into(),
            base_ref_name: "main".into(),
            head_ref_oid: "abcdef1234567890".into(),
            is_cross_repository: false,
            head_owner: String::new(),
            head_repo: None,
            additions: 12,
            deletions: 3,
            changed_files: 2,
            mergeable: Mergeable::Mergeable,
            review_decision: None,
            reviewers: Vec::new(),
            checks: vec![
                Check {
                    name: "cargo test".into(),
                    workflow: Some("CI".into()),
                    state: CheckState::Failure,
                    url: Some("https://github.com/acme/web/actions/runs/100/job/201".into()),
                    started_at: Some("2026-12-06T00:01:00Z".into()),
                    completed_at: Some("2026-12-06T00:02:15Z".into()),
                    kind: tempest_core::pr::review::CheckKind::CheckRun,
                    database_id: Some(201),
                    app_slug: None,
                },
                Check {
                    name: "lint".into(),
                    workflow: Some("CI".into()),
                    state: CheckState::Failure,
                    url: Some("https://github.com/acme/web/actions/runs/100/job/202".into()),
                    started_at: Some("2026-12-06T00:01:00Z".into()),
                    completed_at: Some("2026-12-06T00:01:20Z".into()),
                    kind: tempest_core::pr::review::CheckKind::CheckRun,
                    database_id: Some(202),
                    app_slug: None,
                },
                Check {
                    name: "build".into(),
                    workflow: Some("CI".into()),
                    state: CheckState::Success,
                    url: Some("https://github.com/acme/web/actions/runs/100/job/203".into()),
                    started_at: Some("2026-12-06T00:01:00Z".into()),
                    completed_at: Some("2026-12-06T00:01:40Z".into()),
                    kind: tempest_core::pr::review::CheckKind::CheckRun,
                    database_id: Some(203),
                    app_slug: None,
                },
            ],
            labels: Vec::new(),
            viewer_login: Some(viewer.into()),
            local: Some(Local {
                repo_id: "r1".into(),
                repo_name: "web".into(),
                worktree_path: worktree,
                up_to_date,
            }),
        }
    }

    #[gpui_kit::test]
    fn checks_panel_loads_trimmed_log_expands_handles_errors_cancels_and_reruns(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let calls_file = scratch.config.join("gh-calls.txt");
        let fail_202 = scratch.config.join("fail-202");
        let gh_script = scratch.config.join("stub-gh.sh");
        std::fs::write(
            &gh_script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{calls}'\n\
                 case \"$*\" in\n\
                   *'run view --job 201'*)\n\
                     i=1\n\
                     while [ \"$i\" -le 100 ]; do\n\
                       printf 'cargo test\\tRun tests\\t2026-12-06T00:02:00Z \\033[31mline %d [link](javascript:alert(1))\\033[0m\\n' \"$i\"\n\
                       i=$((i + 1))\n\
                     done\n\
                     exit 0\n\
                     ;;\n\
                   *'run view --job 202'*)\n\
                     if [ -f '{fail}' ]; then\n\
                       printf 'lint failed on demand\\n' >&2\n\
                       exit 1\n\
                     fi\n\
                     sleep 0.1\n\
                     printf 'lint\\tClippy\\t2026-12-06T00:02:00Z stale slow log\\n'\n\
                     exit 0\n\
                     ;;\n\
                   *'api repos/acme/web/commits/abcdef1234567890/check-runs?per_page=100'*)\n\
                     printf '{{\"check_runs\":[{{\"id\":201,\"name\":\"cargo test\",\"conclusion\":\"failure\",\"app\":{{\"slug\":\"github-actions\"}},\"details_url\":\"https://github.com/acme/web/actions/runs/100/job/201\"}}]}}\\n'\n\
                     exit 0\n\
                     ;;\n\
                   *'run view 100 --repo acme/web --json headSha,workflowName,jobs'*)\n\
                     printf '{{\"headSha\":\"abcdef1234567890\",\"workflowName\":\"CI\",\"jobs\":[{{\"databaseId\":201,\"name\":\"cargo test\",\"conclusion\":\"failure\"}}]}}\\n'\n\
                     exit 0\n\
                     ;;\n\
                   *'run rerun 100 --failed'*)\n\
                     exit 0\n\
                     ;;\n\
                 esac\n\
                 exit 1\n",
                calls = calls_file.display(),
                fail = fail_202.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some(gh_script.to_string_lossy().into_owned());
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review view"));
        let detail = checks_test_detail(Some(scratch.worktree.clone()), Some(true), "me", "me");
        let check_0 = detail.checks[0].clone();
        let check_1 = detail.checks[1].clone();
        let key_0 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &check_0);
        let key_1 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &check_1);
        review.update(cx, |r, cx| r.inject_detail_for_test(detail, cx));
        cx.run_until_parked();

        // Clicking the header checks pill opens the checks panel and auto-loads
        // the first failing check (`cargo test`).
        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill");
        cx.simulate_click(pill.center(), Modifiers::default());
        eventually(cx, "first failing check log loaded", |cx| {
            review.read_with(cx, |r, _| r.checks_log_is_loaded_for_test())
        });

        let trimmed = review.read_with(cx, |r, cx| r.checks_log_text_for_test(cx));
        assert!(trimmed.contains("line 100"), "{trimmed}");
        assert!(!trimmed.contains("line 1 "), "trimmed tail should omit early lines: {trimmed}");
        assert!(!trimmed.contains('\x1b'), "ANSI escapes must be stripped");

        // Clicking "Show more" expands to all 100 lines.
        let show_more = cx.debug_bounds("checks-log-show-more").expect("Show more button");
        cx.simulate_click(show_more.center(), Modifiers::default());
        cx.run_until_parked();
        let expanded = review.read_with(cx, |r, cx| r.checks_log_text_for_test(cx));
        assert!(expanded.contains("line 1 "), "{expanded}");
        assert!(expanded.contains("line 100"), "{expanded}");
        assert!(cx.debug_bounds("checks-log-show-trimmed").is_some());

        // Switching to slow check 202 enters Loading state; switching back to 201
        // before 202 finishes cancels 202's load so its stale output never lands
        // or gets cached. (Use `select_check_row` directly so `simulate_click`
        // does not park and wait for `gh` before we switch back.)
        review.update_in(cx, |r, window, cx| {
            r.select_check_row_for_test(key_1.clone(), check_1.clone(), window, cx);
        });
        assert!(review.read_with(cx, |r, _| r.checks_log_is_loading_for_test()));
        let _ = cx.refresh();
        assert!(cx.debug_bounds("checks-log-loading").is_some());
        review.update_in(cx, |r, window, cx| {
            r.select_check_row_for_test(key_0.clone(), check_0.clone(), window, cx);
        });
        cx.run_until_parked();
        let still_201 = review.read_with(cx, |r, cx| r.checks_log_text_for_test(cx));
        assert!(still_201.contains("line 100"), "{still_201}");
        assert!(!still_201.contains("stale slow log"), "{still_201}");

        // Because 202 was cancelled, it was not cached: now make 202 return an
        // error and click its row -> shows error state + Retry.
        std::fs::write(&fail_202, "fail").unwrap();
        let row_1 = cx.debug_bounds("review-header-check-1").expect("lint row");
        cx.simulate_click(row_1.center(), Modifiers::default());
        eventually(cx, "lint log shows error state", |cx| {
            review.read_with(cx, |r, _| r.checks_log_is_error_for_test())
        });
        assert!(cx.debug_bounds("checks-log-error").is_some());
        assert!(cx.debug_bounds("checks-log-retry").is_some());

        // Re-run failed checks prompts for confirmation and invokes `gh run rerun`.
        let rerun = cx.debug_bounds("checks-rerun-failed").expect("Re-run failed button");
        cx.simulate_click(rerun.center(), Modifiers::default());
        eventually(cx, "rerun confirmation shown", |cx| cx.has_pending_prompt());
        let (title, _) = cx.pending_prompt().unwrap();
        assert_eq!(title, "Re-run failed checks?");
        cx.simulate_prompt_answer("Re-run Failed");
        eventually(cx, "gh run rerun called", |_| {
            std::fs::read_to_string(&calls_file)
                .is_ok_and(|c| c.contains("run rerun 100 --failed --repo acme/web"))
        });
    }

    #[gpui_kit::test]
    fn checks_panel_manual_send_shows_warnings_allows_edit_and_prevents_autofix_duplicate(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        let (scratch, view, cx) = app_on_repo(cx);
        let (claude, captured) = standin_claude(&scratch.config);
        let detail = checks_test_detail(
            Some(scratch.worktree.clone()),
            Some(false), // worktree is behind PR head
            "other-dev", // someone else's PR
            "me",
        );
        let check0_key =
            tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[0]);
        let pr_key = super::super::pr_watch::pr_key(&detail.url);

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.config.claude_path = Some(claude);
                // Auto-fix is on and already sent check 0 (`cargo test`).
                let w = core.pr_watch.entry(&pr_key);
                w.auto_fix = true;
                w.reported_check_runs.insert(check0_key.clone());
                cx.notify();
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review view"));
        review.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        cx.run_until_parked();

        // Open checks panel and click "Send to agent" on check 0 (`cargo test`).
        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill");
        cx.simulate_click(pill.center(), Modifiers::default());
        cx.run_until_parked();
        let send_one = cx.debug_bounds("checks-send-one").expect("Send to agent button");
        cx.simulate_click(send_one.center(), Modifiers::default());
        cx.run_until_parked();

        // All three warnings are surfaced: behind head, other author, Auto-fix duplicate.
        assert!(cx.debug_bounds("checks-warn-behind").is_some());
        assert!(cx.debug_bounds("checks-warn-other-author").is_some());
        assert!(cx.debug_bounds("checks-warn-autofix-dup").is_some());

        // Draft message is visible and editable before sending.
        let initial_draft = review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx));
        assert!(initial_draft.contains("cargo test"), "{initial_draft}");
        assert!(initial_draft.contains("authored by other-dev"), "{initial_draft}");
        assert!(
            initial_draft.contains("doesn't contain the PR's latest commit"),
            "{initial_draft}"
        );

        let edited = format!("{initial_draft}\n\nFocus specifically on test_login.");
        review.update_in(cx, |r, window, cx| {
            r.set_checks_composer_text_for_test(edited.clone(), window, cx);
        });
        cx.run_until_parked();

        // Select New Claude and submit.
        let claude_pill = cx.debug_bounds("checks-target-new-claude").expect("New Claude target");
        cx.simulate_click(claude_pill.center(), Modifiers::default());
        cx.run_until_parked();
        let submit = cx.debug_bounds("checks-send-submit").expect("Send button");
        cx.simulate_click(submit.center(), Modifiers::default());

        eventually(cx, "stand-in claude launched with edited message", |_| {
            std::fs::read_to_string(&captured)
                .is_ok_and(|text| text.contains("Focus specifically on test_login."))
        });

        // Manual send is recorded on AppCore::pr_watch once the agent exits
        // cleanly (or confirms startup) so Auto-fix will not resend it.
        eventually(cx, "manual receipt recorded after stand-in claude exits cleanly", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .effective_pr_watch(&pr_key)
                    .was_manually_sent(&detail.head_ref_oid, &detail.checks[0])
            })
        });
        view.read_with(cx, |app, cx| {
            let mut w = app.core.read(cx).effective_pr_watch(&pr_key);
            assert!(w.was_manually_sent(&detail.head_ref_oid, &detail.checks[0]));
            // Even if Auto-fix is freshly enabled, it must skip manually sent check 0
            // and only report check 1 (`lint`).
            w.enable_auto_fix(Some("agent-1".into()), "2026-12-06T00:10:00Z".into());
            let actions =
                tempest_core::pr::watch::decide(&mut w, &detail, None, Some("me"), 10_000);
            assert_eq!(actions.len(), 1);
            let tempest_core::pr::watch::Action::Tell { message, .. } = &actions[0] else {
                panic!("expected Tell");
            };
            assert!(message.contains("- lint"), "{message}");
            assert!(!message.contains("- cargo test"), "{message}");
        });
    }

    #[gpui_kit::test]
    fn checks_panel_send_to_running_agent_syncs_across_two_windows(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;

        let (scratch, view1, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let detail = checks_test_detail(Some(worktree.clone()), Some(true), "me", "me");
        let pr_key = super::super::pr_watch::pr_key(&detail.url);

        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        let core = view1.read_with(cx, |app, _| app.core.clone());

        // Plant a running hosted agent in the worktree (behind the active shell tab so
        // no real process is spawned) and wire our recording AgentPost.
        let running_id = "agent-live-1".to_owned();
        view1.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.pick_post = Some(recorder.clone());
                core.hosted.insert(
                    running_id.clone(),
                    super::super::agents::Hosted {
                        address: running_id.clone(),
                        worktree: worktree.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: Some("inst-1".into()),
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
                // Put the agent tab behind the active shell tab in the worktree's pane.
                if let Some(tree) = core.trees.get(&worktree).cloned()
                    && let Some(pane_id) = tree.all_panes().first().map(|p| p.id.clone())
                {
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                    tab.terminal_id = Some(running_id.clone());
                    let updated = tree.updating_pane(&pane_id, &|pane| {
                        let mut pane = pane.clone();
                        pane.tabs.push(tab.clone());
                        pane
                    });
                    core.trees.insert(worktree.clone(), updated);
                }
                cx.notify();
            });
            app.run_command("window.new", window, cx);
        });
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.len() == 2)
        });
        let (handle2, view2) = core.read_with(cx, |c, _| {
            let w2 = &c.windows[1];
            (w2.handle, w2.view.upgrade().expect("window 2"))
        });

        // Open PR Review on the SAME pull request in both Window 1 and Window 2.
        view1.update_in(cx, |app, window, cx| {
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review1 = view1.read_with(cx, |app, _| app.pr_review.clone().expect("review1"));
        review1.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));

        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                app.set_pr_review_open(true, window, cx);
                app.sync_pr_review(window, cx);
            });
        });
        let review2 = view2.read_with(cx, |app, _| app.pr_review.clone().expect("review2"));
        review2.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        cx.run_until_parked();

        // In Window 1, open Checks panel -> Send all failed -> submits to the
        // default running agent.
        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill in window 1");
        cx.simulate_click(pill.center(), Modifiers::default());
        cx.run_until_parked();
        let send_all = cx.debug_bounds("checks-send-all-failed").expect("Send all failed");
        cx.simulate_click(send_all.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-target-running-0").is_some());

        let submit = cx.debug_bounds("checks-send-submit").expect("Send button");
        cx.simulate_click(submit.center(), Modifiers::default());

        eventually(cx, "running agent received all failed checks", |_| {
            !recorder.sent.lock().is_empty()
        });
        {
            let sent = recorder.sent.lock();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, running_id);
            assert!(sent[0].1.contains("2 checks failed"), "{}", sent[0].1);
            assert!(sent[0].1.contains("- cargo test"), "{}", sent[0].1);
            assert!(sent[0].1.contains("- lint"), "{}", sent[0].1);
        }

        // Window 2 immediately syncs from AppCore and sees both checks marked sent.
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| app.sync_pr_review(window, cx));
        });
        cx.run_until_parked();
        review2.read_with(cx, |r2, _| {
            let w2 = r2.checks_pr_watch_for_test();
            assert!(w2.was_manually_sent(&detail.head_ref_oid, &detail.checks[0]));
            assert!(w2.was_manually_sent(&detail.head_ref_oid, &detail.checks[1]));
        });
        assert!(core.read_with(cx, |c, _| {
            c.pr_watch.get(&pr_key).was_manually_sent(&detail.head_ref_oid, &detail.checks[0])
        }));
    }

    #[gpui_kit::test]
    fn checks_panel_offers_checkout_when_pr_is_not_checked_out(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;

        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some("/usr/bin/false".to_owned());
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review view"));
        let detail = checks_test_detail(None, None, "me", "me");
        review.update(cx, |r, cx| r.inject_detail_for_test(detail, cx));
        cx.run_until_parked();

        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill");
        cx.simulate_click(pill.center(), Modifiers::default());
        cx.run_until_parked();
        let send_one = cx.debug_bounds("checks-send-one").expect("Send to agent");
        cx.simulate_click(send_one.center(), Modifiers::default());
        cx.run_until_parked();

        assert!(cx.debug_bounds("checks-send-checkout").is_some());
    }

    #[gpui_kit::test]
    fn checks_panel_preload_manual_receipt_preserves_saved_watch_and_defaults(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pr::watch::{Watch, WatchStore};

        let (scratch, view, cx) = app_on_repo(cx);
        let detail = checks_test_detail(Some(scratch.worktree.clone()), Some(true), "me", "me");
        let pr_key = super::super::pr_watch::pr_key(&detail.url);
        let run_key =
            tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[0]);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // 1. Manual receipt + concurrent option toggle recorded BEFORE pr-watch.json
        // finishes loading must NOT wipe untouched saved flags (`merge_when_ready`,
        // `auto_archive`) when the file loads.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.pr_work.loaded = false;
                core.pr_watch = WatchStore::empty(scratch.config.join("pr-watch.json"));
                core.record_manual_check_runs(&pr_key, std::slice::from_ref(&run_key), cx);
                assert!(
                    core.effective_pr_watch(&pr_key)
                        .was_manually_sent(&detail.head_ref_oid, &detail.checks[0])
                );
            });
            app.set_pr_watch_option(
                &detail.url,
                crate::session_panel::WatchOption::AutoFix,
                true,
                window,
                cx,
            );
            app.core.update(cx, |core, cx| {
                let mut saved = WatchStore::empty(scratch.config.join("pr-watch.json"));
                saved.prs.insert(
                    pr_key.clone(),
                    Watch {
                        auto_fix: false,
                        merge_when_ready: true,
                        auto_archive: true,
                        agent_id: Some("saved-agent".into()),
                        ..Default::default()
                    },
                );
                core.merge_loaded_pr_watch(saved, cx);
            });
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(&pr_key);
            assert!(w.auto_fix, "pre-load AutoFix toggle must take effect");
            assert!(w.merge_when_ready, "saved merge_when_ready must be preserved");
            assert!(w.auto_archive, "saved auto_archive must be preserved");
            assert_eq!(w.agent_id.as_deref(), Some("saved-agent"));
            assert!(
                w.was_manually_sent(&detail.head_ref_oid, &detail.checks[0]),
                "pre-load manual receipt must survive merge"
            );
        });

        // 2. A receipt-only Watch entry (manual send before repo defaults ran) must
        // still allow `apply_pr_defaults` to turn on defaults while keeping the receipt.
        let mut detail2 = detail.clone();
        detail2.url = "https://github.com/acme/web/pull/99".into();
        let pr_key2 = super::super::pr_watch::pr_key(&detail2.url);
        core.update(cx, |core, cx| {
            core.pr_viewer = Some("me".into());
            core.panel_prs.insert(scratch.worktree.clone(), vec![pr_key2.clone()]);
            core.config.pr_defaults = Some(tempest_core::config::PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: None,
                auto_archive: Some(true),
                since: Some("2026-12-05T00:00:00Z".into()),
            });
            core.record_manual_check_runs(&pr_key2, std::slice::from_ref(&run_key), cx);
            assert!(core.pr_watch.prs.get(&pr_key2).is_some_and(Watch::is_receipt_only));
            core.apply_pr_defaults(&pr_key2, &detail2, cx);
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(&pr_key2);
            assert!(w.auto_fix, "repo default auto_fix should apply to receipt-only watch");
            assert!(w.auto_archive, "repo default auto_archive should apply to receipt-only watch");
            assert!(
                w.was_manually_sent(&detail.head_ref_oid, &detail.checks[0]),
                "manual receipt must survive apply_pr_defaults"
            );
        });

        // 3. Automated actions & pre-load polls are gated until `pr-watch.json`
        // finishes loading: enabling AutoFix before load does NOT dispatch while
        // `!loaded` (so a saved manual receipt on disk cannot be missed and no
        // automatic delivery can be lost to the load swap).
        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        let agent_id = "agent-preload-gate".to_owned();
        let mut detail3 = detail.clone();
        detail3.url = "https://github.com/acme/web/pull/101".into();
        let pr_key3 = super::super::pr_watch::pr_key(&detail3.url);
        let check0_key =
            tempest_core::pr::checks::check_run_key(&detail3.head_ref_oid, &detail3.checks[0]);

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.pr_work.loaded = false;
                core.pr_work.poll_after_load.clear();
                core.pr_watch = WatchStore::empty(scratch.config.join("pr-watch.json"));
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.pick_post = Some(recorder.clone());
                core.hosted.insert(
                    agent_id.clone(),
                    super::super::agents::Hosted {
                        address: agent_id.clone(),
                        worktree: scratch.worktree.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: Some("inst-1".into()),
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
            });
            // User turns AutoFix on BEFORE disk load finishes.
            app.set_pr_watch_option(
                &detail3.url,
                crate::session_panel::WatchOption::AutoFix,
                true,
                window,
                cx,
            );
            // Calling `act_on_pr` before load finishes must NOT post anything.
            app.core.update(cx, |core, cx| {
                core.act_on_pr(&pr_key3, &detail3, None, cx);
                assert!(core.pr_work.poll_after_load.contains(&pr_key3));
            });
        });
        cx.run_until_parked();
        assert!(
            recorder.sent.lock().is_empty(),
            "Auto-fix must not send before pr-watch.json finishes loading"
        );

        // Now disk load completes with a saved manual receipt for check 0 (`cargo test`)
        // and saved `agent_id`. After load, `act_on_pr` sends ONLY check 1 (`lint`),
        // records its automatic receipt in the loaded store, and never resends either!
        core.update(cx, |core, cx| {
            let mut saved = WatchStore::empty(scratch.config.join("pr-watch.json"));
            let mut w = Watch { agent_id: Some(agent_id.clone()), ..Default::default() };
            w.record_manual_check_runs(std::slice::from_ref(&check0_key));
            saved.prs.insert(pr_key3.clone(), w);
            core.merge_loaded_pr_watch(saved, cx);
            assert!(core.pr_work.poll_after_load.is_empty());
            core.act_on_pr(&pr_key3, &detail3, None, cx);
        });
        eventually(cx, "post-load Auto-fix sends only non-manually-sent check 1", |_| {
            !recorder.sent.lock().is_empty()
        });
        {
            let sent = recorder.sent.lock();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].1.contains("- lint"), "{}", sent[0].1);
            assert!(!sent[0].1.contains("- cargo test"), "{}", sent[0].1);
        }
        // Automatic receipt stays persisted in `pr_watch` -> subsequent poll sends nothing.
        core.update(cx, |core, cx| {
            core.act_on_pr(&pr_key3, &detail3, None, cx);
        });
        cx.run_until_parked();
        assert_eq!(recorder.sent.lock().len(), 1);
    }

    struct DelayedAgentPost {
        delay: std::time::Duration,
        sent: parking_lot::Mutex<Vec<(String, String)>>,
    }

    impl super::super::browser::AgentPost for DelayedAgentPost {
        fn post(&self, id: &str, _label: &str, text: &str, _submit: bool) -> Result<(), String> {
            std::thread::sleep(self.delay);
            self.sent.lock().push((id.to_owned(), text.to_owned()));
            Ok(())
        }
    }

    #[gpui_kit::test]
    fn checks_panel_autofix_and_manual_send_share_inflight_lock_and_block_both_interleavings(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view1, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let detail = checks_test_detail(Some(worktree.clone()), Some(true), "me", "me");
        let pr_key = super::super::pr_watch::pr_key(&detail.url);
        let key0 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[0]);
        let key1 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[1]);

        let poster = Arc::new(DelayedAgentPost {
            delay: std::time::Duration::from_millis(50),
            sent: parking_lot::Mutex::new(Vec::new()),
        });
        let running_id = "agent-live-lock".to_owned();
        let picked = PickAgent {
            id: running_id.clone(),
            label: "Claude".into(),
            kind: Some("claude".into()),
            worktree: Some(worktree.clone()),
            address: Some(running_id.clone()),
            instance: Some("inst-1".into()),
            created_ms: Some(1000),
            remote: false,
            machine_id: None,
            machine_target: None,
        };
        let core = view1.read_with(cx, |app, _| app.core.clone());

        view1.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.pr_work.loaded = true;
                core.pr_viewer = Some("me".into());
                core.pick_post = Some(poster.clone());
                core.hosted.insert(
                    running_id.clone(),
                    super::super::agents::Hosted {
                        address: running_id.clone(),
                        worktree: worktree.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: Some("inst-1".into()),
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
                let w = core.pr_watch.entry(&pr_key);
                w.enable_auto_fix(Some(running_id.clone()), "2026-12-06T00:00:00Z".into());
                w.worktree_path = Some(worktree.clone());
                cx.notify();
            });
            app.run_command("window.new", window, cx);
        });
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.len() == 2)
        });
        let (handle2, view2) = core.read_with(cx, |c, _| {
            let w2 = &c.windows[1];
            (w2.handle, w2.view.upgrade().expect("window 2"))
        });

        // Interleaving A: Window 1 starts a manual send on check 0 (claiming
        // `pr_checks_sending` before the background post completes).
        view1.update_in(cx, |app, window, cx| {
            app.send_check_fix(
                CheckFixSend {
                    worktree: worktree.clone(),
                    target: CheckAgentTarget::Running(Box::new(picked.clone())),
                    pr_url: detail.url.clone(),
                    pr_number: detail.number,
                    head_oid: detail.head_ref_oid.clone(),
                    check_run_keys: vec![key0.clone()],
                    message: "manual check 0".into(),
                    submission_id: 1,
                    draft_rev: 0,
                },
                window,
                cx,
            );
        });
        assert!(core.read_with(cx, |c, _| !c.pr_checks_sending.is_empty()));

        // While manual send is in flight, Auto-fix poll AND a concurrent manual send
        // from Window 2 on the same check must both be blocked.
        core.update(cx, |core, cx| {
            core.act_on_pr(&pr_key, &detail, None, cx);
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                app.send_check_fix(
                    CheckFixSend {
                        worktree: worktree.clone(),
                        target: CheckAgentTarget::Running(Box::new(picked.clone())),
                        pr_url: detail.url.clone(),
                        pr_number: detail.number,
                        head_oid: detail.head_ref_oid.clone(),
                        check_run_keys: vec![key0.clone()],
                        message: "duplicate manual check 0 from window 2".into(),
                        submission_id: 2,
                        draft_rev: 0,
                    },
                    window,
                    cx,
                );
            });
        });
        core.read_with(cx, |c, _| {
            assert!(
                c.notice.as_deref().is_some_and(|n| n.contains("Already sending")),
                "expected window-2 duplicate refusal notice, got {:?}",
                c.notice
            );
        });

        // Drain the in-flight manual send -> records receipt & releases lock.
        eventually(cx, "manual send completed and recorded receipt", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_checks_sending.is_empty()
                    && c.pr_watch
                        .get(&pr_key)
                        .was_manually_sent(&detail.head_ref_oid, &detail.checks[0])
            })
        });
        assert_eq!(poster.sent.lock().len(), 1);
        assert!(poster.sent.lock()[0].1.contains("manual check 0"));

        // Interleaving B: Auto-fix now runs for the remaining check 1 (`lint`) and
        // claims `pr_checks_sending`; a concurrent manual send for check 1 from
        // Window 2 must be refused before the background post finishes.
        core.update(cx, |core, cx| {
            core.act_on_pr(&pr_key, &detail, None, cx);
        });
        assert!(core.read_with(cx, |c, _| !c.pr_checks_sending.is_empty()));
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                app.send_check_fix(
                    CheckFixSend {
                        worktree: worktree.clone(),
                        target: CheckAgentTarget::Running(Box::new(picked.clone())),
                        pr_url: detail.url.clone(),
                        pr_number: detail.number,
                        head_oid: detail.head_ref_oid.clone(),
                        check_run_keys: vec![key1.clone()],
                        message: "manual check 1 while autofix running".into(),
                        submission_id: 3,
                        draft_rev: 0,
                    },
                    window,
                    cx,
                );
            });
        });
        core.read_with(cx, |c, _| {
            assert!(
                c.notice.as_deref().is_some_and(|n| n.contains("Already sending")),
                "expected refusal notice while autofix in flight, got {:?}",
                c.notice
            );
        });
        eventually(cx, "auto-fix finished check 1", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_checks_sending.is_empty()
                    && c.pr_watch
                        .get(&pr_key)
                        .was_auto_fix_reported(&detail.head_ref_oid, &detail.checks[1])
            })
        });
        assert_eq!(poster.sent.lock().len(), 2);
        assert!(poster.sent.lock()[1].1.contains("- lint"));
        assert!(!poster.sent.lock()[1].1.contains("- cargo test"));
    }

    #[gpui_kit::test]
    fn checks_panel_failed_new_agent_launch_releases_lock_without_recording_receipt(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let failing_claude = scratch.config.join("failing-claude.sh");
        std::fs::write(&failing_claude, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&failing_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let detail = checks_test_detail(Some(scratch.worktree.clone()), Some(true), "me", "me");
        let pr_key = super::super::pr_watch::pr_key(&detail.url);
        let key0 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[0]);
        let core = view.read_with(cx, |app, _| app.core.clone());

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.pr_work.loaded = true;
                core.config.claude_path = Some(failing_claude.to_string_lossy().into_owned());
            });
            app.send_check_fix(
                CheckFixSend {
                    worktree: scratch.worktree.clone(),
                    target: CheckAgentTarget::New(PaneTabKind::Claude),
                    pr_url: detail.url.clone(),
                    pr_number: detail.number,
                    head_oid: detail.head_ref_oid.clone(),
                    check_run_keys: vec![key0.clone()],
                    message: "fix cargo test".into(),
                    submission_id: 1,
                    draft_rev: 0,
                },
                window,
                cx,
            );
        });

        eventually(cx, "failing launch clears lock and pending map", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_checks_sending.is_empty() && c.pending_check_fix_launches.is_empty()
            })
        });
        core.read_with(cx, |c, _| {
            assert!(
                !c.effective_pr_watch(&pr_key)
                    .was_manually_sent(&detail.head_ref_oid, &detail.checks[0]),
                "a failed new-agent launch must NOT record a manual receipt"
            );
        });
    }

    #[gpui_kit::test]
    fn checks_panel_composer_detects_stale_refresh_keeps_edits_and_flags_exited_agent(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let detail = checks_test_detail(Some(worktree.clone()), Some(true), "me", "me");
        let running_id = "agent-live-stale".to_owned();

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.hosted.insert(
                    running_id.clone(),
                    super::super::agents::Hosted {
                        address: running_id.clone(),
                        worktree: worktree.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: Some("inst-1".into()),
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
                if let Some(tree) = core.trees.get(&worktree).cloned()
                    && let Some(pane_id) = tree.all_panes().first().map(|p| p.id.clone())
                {
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                    tab.terminal_id = Some(running_id.clone());
                    let updated = tree.updating_pane(&pane_id, &|pane| {
                        let mut pane = pane.clone();
                        pane.tabs.push(tab.clone());
                        pane
                    });
                    core.trees.insert(worktree.clone(), updated);
                }
                cx.notify();
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review view"));
        review.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        cx.run_until_parked();

        // Open checks panel -> Send to agent -> edit the draft text.
        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill");
        cx.simulate_click(pill.center(), Modifiers::default());
        cx.run_until_parked();
        let send_one = cx.debug_bounds("checks-send-one").expect("Send to agent");
        cx.simulate_click(send_one.center(), Modifiers::default());
        cx.run_until_parked();

        let custom_note = "Custom user edit that must survive refresh";
        review.update_in(cx, |r, window, cx| {
            r.set_checks_composer_text_for_test(custom_note.to_owned(), window, cx);
        });
        cx.run_until_parked();

        // PR pushes a new commit (`head_ref_oid` changes) -> composer marks stale
        // WITHOUT discarding edits, and Send is refused while keeping composer open.
        let mut updated_detail = detail.clone();
        updated_detail.head_ref_oid = "fedcba9876543210".into();
        review.update(cx, |r, cx| r.inject_detail_for_test(updated_detail, cx));
        cx.run_until_parked();

        assert!(cx.debug_bounds("checks-warn-stale").is_some());
        assert_eq!(review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)), custom_note);
        let submit = cx.debug_bounds("checks-send-submit").expect("Send button");
        cx.simulate_click(submit.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-send-composer").is_some(), "refused submit keeps composer");
        assert_eq!(review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)), custom_note);

        // Clicking "Keep edits" updates target head_oid while preserving the custom text.
        let keep = cx.debug_bounds("checks-keep-edits").expect("Keep edits button");
        cx.simulate_click(keep.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-warn-stale").is_none());
        assert_eq!(review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)), custom_note);

        // Now the running agent is replaced by a new process with the same logical ID
        // (different instance/created_ms) -> composer flags target exited and refuses Send.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                if let Some(h) = core.hosted.get_mut(&running_id) {
                    h.instance = Some("inst-2-replaced".into());
                    h.created_ms = 2000;
                }
                cx.notify();
            });
            app.sync_pr_review(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-warn-target-exited").is_some());
        assert!(cx.debug_bounds("checks-target-exited").is_some());
        let submit = cx.debug_bounds("checks-send-submit").expect("Send button");
        cx.simulate_click(submit.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-send-composer").is_some());

        // Single check vanishes (passes while `lint` still fails): composer must NOT
        // silently widen to `AllFailed` (`checks-keep-edits` is absent) and preserves edits.
        let mut vanished = detail.clone();
        vanished.head_ref_oid = "fedcba9876543210".into();
        vanished.checks[0].state = tempest_core::pr::review::CheckState::Success;
        review.update(cx, |r, cx| r.inject_detail_for_test(vanished, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-warn-stale").is_some());
        assert!(cx.debug_bounds("checks-keep-edits").is_none());
        assert_eq!(review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)), custom_note);

        // Open `AllFailed` untouched -> a context change (`viewer_login = None`)
        // automatically regenerates the untouched draft (removing "and push"), and a
        // newly failing job on the same head invalidates an edited `AllFailed` draft!
        let mut all_detail = detail.clone();
        all_detail.checks[1].state = tempest_core::pr::review::CheckState::Pending;
        review.update(cx, |r, cx| r.inject_detail_for_test(all_detail.clone(), cx));
        cx.run_until_parked();
        let send_all = cx.debug_bounds("checks-send-all-failed").expect("Send all failed");
        cx.simulate_click(send_all.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(
            review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)).contains("and push.")
        );

        let mut unverified_viewer = all_detail.clone();
        unverified_viewer.viewer_login = None;
        review.update(cx, |r, cx| r.inject_detail_for_test(unverified_viewer.clone(), cx));
        cx.run_until_parked();
        let regenerated = review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx));
        assert!(
            regenerated.contains("Do not push or post anything to GitHub without asking."),
            "untouched draft must regenerate when ownership verification changes: {regenerated}"
        );

        // Edit the `AllFailed` draft, then have the pending `lint` check fail on the same head
        // -> set equality check flags `checks-warn-stale` while preserving edits.
        let edited_all = "Edited all-failed draft";
        review.update_in(cx, |r, window, cx| {
            r.set_checks_composer_text_for_test(edited_all.to_owned(), window, cx);
        });
        cx.run_until_parked();
        let mut newly_failed = unverified_viewer;
        newly_failed.checks[1].state = tempest_core::pr::review::CheckState::Failure;
        review.update(cx, |r, cx| r.inject_detail_for_test(newly_failed, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-warn-stale").is_some());
        assert_eq!(review.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)), edited_all);
    }

    #[gpui_kit::test]
    fn checks_panel_delayed_send_and_delegated_launch_never_clear_other_drafts(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        let (scratch, view1, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let detail = checks_test_detail(Some(worktree.clone()), Some(true), "me", "me");
        let poster = Arc::new(DelayedAgentPost {
            delay: std::time::Duration::from_millis(60),
            sent: parking_lot::Mutex::new(Vec::new()),
        });
        let running_id = "agent-live-delayed".to_owned();
        let core = view1.read_with(cx, |app, _| app.core.clone());

        view1.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.pr_work.loaded = true;
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.pick_post = Some(poster.clone());
                core.hosted.insert(
                    running_id.clone(),
                    super::super::agents::Hosted {
                        address: running_id.clone(),
                        worktree: worktree.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: Some("inst-1".into()),
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
                if let Some(tree) = core.trees.get(&worktree).cloned()
                    && let Some(pane_id) = tree.all_panes().first().map(|p| p.id.clone())
                {
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                    tab.terminal_id = Some(running_id.clone());
                    let updated = tree.updating_pane(&pane_id, &|pane| {
                        let mut pane = pane.clone();
                        pane.tabs.push(tab.clone());
                        pane
                    });
                    core.trees.insert(worktree.clone(), updated);
                }
                cx.notify();
            });
            app.run_command("window.new", window, cx);
        });
        eventually(cx, "second window opened", |cx| {
            core.read_with(cx, |c, _| c.windows.len() == 2)
        });
        let (handle2, view2) = core.read_with(cx, |c, _| {
            let w2 = &c.windows[1];
            (w2.handle, w2.view.upgrade().expect("window 2"))
        });

        // Open PR Review + Checks composer with distinct edited drafts in BOTH windows.
        view1.update_in(cx, |app, window, cx| {
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review1 = view1.read_with(cx, |app, _| app.pr_review.clone().expect("review1"));
        review1.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                app.set_pr_review_open(true, window, cx);
                app.sync_pr_review(window, cx);
            });
        });
        let review2 = view2.read_with(cx, |app, _| app.pr_review.clone().expect("review2"));
        review2.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        cx.run_until_parked();

        // Window 1 opens single-check composer, edits it, submits -> while the delayed
        // post is in flight, Window 1 edits the draft further (bumping `draft_rev`).
        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill");
        cx.simulate_click(pill.center(), Modifiers::default());
        cx.run_until_parked();
        let send_one = cx.debug_bounds("checks-send-one").expect("Send to agent");
        cx.simulate_click(send_one.center(), Modifiers::default());
        cx.run_until_parked();

        review1.update_in(cx, |r, window, cx| {
            r.set_checks_composer_text_for_test("Window 1 first edit".into(), window, cx);
            r.submit_check_send_for_test(cx);
            // User edits draft again while post is still in flight.
            r.set_checks_composer_text_for_test("Window 1 newer unsent edit".into(), window, cx);
        });
        eventually(cx, "delayed post finished", |_| !poster.sent.lock().is_empty());
        // Window 1's newer unsent edit must NOT be cleared and PR Review stays open!
        assert!(view1.read_with(cx, |app, _| app.pr_review_open));
        assert_eq!(
            review1.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)),
            "Window 1 newer unsent edit"
        );

        // Now Window 2 delegates a new-agent launch to owner Window 1: Window 1's
        // unrelated edited composer must remain completely intact!
        let (claude, _captured) = standin_claude(&scratch.config);
        core.update(cx, |core, _| {
            core.config.claude_path = Some(claude);
        });
        let key1 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[1]);
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                app.send_check_fix(
                    CheckFixSend {
                        worktree: worktree.clone(),
                        target: CheckAgentTarget::New(PaneTabKind::Claude),
                        pr_url: detail.url.clone(),
                        pr_number: detail.number,
                        head_oid: detail.head_ref_oid.clone(),
                        check_run_keys: vec![key1],
                        message: "Window 2 delegated launch".into(),
                        submission_id: 99,
                        draft_rev: 0,
                    },
                    window,
                    cx,
                );
            });
        });
        eventually(cx, "delegated launch settled", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_checks_sending.is_empty() && c.pending_check_fix_launches.is_empty()
            })
        });
        assert_eq!(
            review1.read_with(cx, |r, cx| r.checks_composer_text_for_test(cx)),
            "Window 1 newer unsent edit",
            "delegating from Window 2 into owner Window 1 must never clear Window 1's draft"
        );
    }

    #[gpui_kit::test]
    fn checks_panel_unconfirmed_new_agent_launch_can_be_dismissed_or_confirmed(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let slow_claude = scratch.config.join("slow-claude.sh");
        // Stays alive long enough to remain unconfirmed in local PTY mode.
        std::fs::write(&slow_claude, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&slow_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let detail = checks_test_detail(Some(scratch.worktree.clone()), Some(true), "me", "me");
        let pr_key = super::super::pr_watch::pr_key(&detail.url);
        let key0 = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, &detail.checks[0]);
        let core = view.read_with(cx, |app, _| app.core.clone());

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.pr_work.loaded = true;
                core.config.gh_path = Some("/usr/bin/false".to_owned());
                core.config.claude_path = Some(slow_claude.to_string_lossy().into_owned());
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review"));
        review.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        cx.run_until_parked();

        // Start a new long-lived agent tab for check 0.
        view.update_in(cx, |app, window, cx| {
            app.send_check_fix(
                CheckFixSend {
                    worktree: scratch.worktree.clone(),
                    target: CheckAgentTarget::New(PaneTabKind::Claude),
                    pr_url: detail.url.clone(),
                    pr_number: detail.number,
                    head_oid: detail.head_ref_oid.clone(),
                    check_run_keys: vec![key0.clone()],
                    message: "fix cargo test".into(),
                    submission_id: 1,
                    draft_rev: 0,
                },
                window,
                cx,
            );
        });
        eventually(cx, "launch marked started and still unconfirmed", |cx| {
            core.read_with(cx, |c, _| c.pending_check_fix_launches.values().any(|p| p.started))
        });
        // No heuristic timer auto-confirms it: receipt is NOT recorded yet.
        assert!(!core.read_with(cx, |c, _| {
            c.effective_pr_watch(&pr_key).was_manually_sent(&detail.head_ref_oid, &detail.checks[0])
        }));

        // Re-open PR Review and Checks panel: unconfirmed-launch banner is visible!
        view.update_in(cx, |app, window, cx| {
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        cx.run_until_parked();
        let pill = cx.debug_bounds("review-triage-checks").expect("checks pill");
        cx.simulate_click(pill.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("checks-unconfirmed-launch-0").is_some());

        // Clicking "Dismiss / Retry" releases lock WITHOUT recording a receipt.
        let dismiss = cx.debug_bounds("checks-launch-dismiss-0").expect("Dismiss button");
        cx.simulate_click(dismiss.center(), Modifiers::default());
        cx.run_until_parked();
        core.read_with(cx, |c, _| {
            assert!(c.pr_checks_sending.is_empty());
            assert!(c.pending_check_fix_launches.is_empty());
            assert!(
                !c.effective_pr_watch(&pr_key)
                    .was_manually_sent(&detail.head_ref_oid, &detail.checks[0])
            );
        });

        // Clean up the spawned `sleep 30` terminal before dropping scratch.
        core.update(cx, |c, _| c.terminals.clear());
    }

    fn make_auto_review_stub_gh(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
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
        use tempest_core::change_review::{Severity, Tier};
        use tempest_core::pr::review::DiffSide;
        use tempest_core::pr_auto_review::{
            AutoReviewMode, DraftReviewComment, ExistingCommentRef,
        };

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
    fn disabling_auto_review_with_in_progress_prompts_let_finish_cancel_or_keep(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_core::config::{AutoReviewRepoPolicy, PrAutoReviewConfig};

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
                auto_review_pr_key("acme", "web", 42),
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
                    active: true,
                    head_oid: Arc::new(std::sync::Mutex::new(Some(
                        "1111111111111111111111111111111111111111".to_owned(),
                    ))),
                },
            );
            cx.notify();
        });
        cx.run_until_parked();

        let auto_bounds =
            cx.debug_bounds("title-pr-auto-review").expect("auto-review toggle is drawn");

        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Keep Enabled");
        cx.run_until_parked();
        assert!(
            core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(!cancel_flag.load(Ordering::SeqCst));
        assert_eq!(core.read_with(cx, |core, _| core.in_progress_auto_review_count()), 1);

        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Let Finish");
        cx.run_until_parked();
        assert!(
            !core
                .read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(!cancel_flag.load(Ordering::SeqCst));
        assert_eq!(core.read_with(cx, |core, _| core.in_progress_auto_review_count()), 1);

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
        // F4: cancelled head is remembered so polling won't restart on the same head.
        assert_eq!(
            core.read_with(cx, |core, _| core
                .pr_auto_review
                .cancelled_heads
                .get(&auto_review_pr_key("acme", "web", 42))
                .cloned()),
            Some("1111111111111111111111111111111111111111".to_owned()),
        );
    }

    #[gpui_kit::test]
    fn pr_review_auto_review_tab_shows_indicators_allows_selecting_ask_human_and_posts(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        let (scratch, view, cx) = app_on_repo(cx);
        let (gh, log) = make_auto_review_stub_gh(scratch._dir.path());
        let core = view.read_with(cx, |app, _| app.core.clone());

        core.update(cx, |core, cx| {
            core.change_config(|c| c.gh_path = Some(gh.to_string_lossy().into_owned()), cx);
            let rec = seed_auto_review_record();
            core.pr_auto_review.records.insert(rec.key(), rec);
            core.pr_auto_review.records_loaded = true;
            core.sync_pr_auto_review_to_views(cx);
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("pr-dashboard", window, cx);
        });
        eventually(cx, "sidebar auto-review pill rendered", |cx| {
            cx.debug_bounds("review-pr-auto-acme/web#42").is_some()
        });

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

        assert!(cx.debug_bounds("auto-review-rereview").is_some());
        assert!(cx.debug_bounds("auto-review-fresh").is_some());

        let key = auto_review_pr_key("acme", "web", 42);
        let initial_sel = core.read_with(cx, |core, _| {
            let run = core.pr_auto_review.records[&key].latest_run().unwrap();
            (run.draft_comments[0].selected, run.draft_comments[1].selected)
        });
        assert_eq!(initial_sel, (true, false));

        // F29: blank body updates are ignored.
        core.update(cx, |core, cx| {
            core.update_auto_review_comment_body(
                "acme",
                "web",
                42,
                "cr-run-1",
                "F1",
                "   ".to_owned(),
                cx,
            );
        });
        assert!(core.read_with(cx, |core, _| {
            !core.pr_auto_review.records[&key].latest_run().unwrap().draft_comments[0]
                .body
                .trim()
                .is_empty()
        }));

        core.update(cx, |core, cx| {
            core.toggle_auto_review_finding("acme", "web", 42, "cr-run-1", "F2", true, cx);
        });
        cx.run_until_parked();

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

    #[gpui_kit::test]
    fn auto_review_concurrency_limit_queues_excess_reviews_and_promotes_on_cancel_or_limit_increase(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt;
        use tempest_core::config::{AutoReviewRepoPolicy, PrAutoReviewConfig};

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // Slow `gh` stub so active review tasks stay in flight until cancelled.
        // `exec` ensures cancelling kills `sleep` directly without waiting 30s.
        let slow_gh = scratch._dir.path().join("slow-gh");
        std::fs::write(&slow_gh, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&slow_gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let key1 = auto_review_pr_key("acme", "web", 1);
        let key2 = auto_review_pr_key("acme", "web", 2);
        let key3 = auto_review_pr_key("acme", "web", 3);

        core.update(cx, |core, cx| {
            core.change_config(
                |c| {
                    c.gh_path = Some(slow_gh.to_string_lossy().into_owned());
                    c.pr_auto_review = PrAutoReviewConfig {
                        policy: AutoReviewRepoPolicy::AllExceptBlocked,
                        // Default concurrency limit is 1.
                        ..Default::default()
                    }
                    .normalized();
                },
                cx,
            );
            assert_eq!(core.config.pr_auto_review_config().effective_max_concurrent_reviews(), 1);

            for (num, title) in [(1, "First PR"), (2, "Second PR"), (3, "Third PR")] {
                core.start_pr_auto_review_run(
                    "acme".to_owned(),
                    "web".to_owned(),
                    num,
                    title.to_owned(),
                    AutoReviewTrigger::ManualFresh,
                    AutoReviewRequestMode::Fresh,
                    Some(format!("{num:040x}")),
                    None,
                    cx,
                );
            }
        });

        // Only PR #1 is active; PR #2 and PR #3 wait in the FIFO queue.
        core.read_with(cx, |core, _| {
            assert_eq!(core.pr_auto_review.in_progress.len(), 3);
            assert!(core.pr_auto_review.in_progress[&key1].active);
            assert!(!core.pr_auto_review.in_progress[&key2].active);
            assert_eq!(core.pr_auto_review.in_progress[&key2].info.stage, QUEUED_REVIEW_STAGE);
            assert!(!core.pr_auto_review.in_progress[&key3].active);
            assert_eq!(core.pr_auto_review.in_progress[&key3].info.stage, QUEUED_REVIEW_STAGE);
            assert_eq!(core.pr_auto_review.pending_queue.len(), 2);
        });

        // Cancelling PR #1 immediately promotes PR #2, while PR #3 remains queued.
        core.update(cx, |core, cx| {
            core.cancel_pr_auto_review_run("acme", "web", 1, cx);
        });

        core.read_with(cx, |core, _| {
            assert!(!core.pr_auto_review.in_progress.contains_key(&key1));
            assert!(core.pr_auto_review.in_progress[&key2].active);
            assert!(!core.pr_auto_review.in_progress[&key3].active);
            assert_eq!(core.pr_auto_review.pending_queue.len(), 1);
        });

        // Raising max_concurrent_reviews to 2 immediately promotes PR #3.
        core.update(cx, |core, cx| {
            core.change_config(
                |c| {
                    let mut auto = c.pr_auto_review_config();
                    auto.max_concurrent_reviews = Some(2);
                    c.pr_auto_review = auto.normalized();
                },
                cx,
            );
        });

        core.read_with(cx, |core, _| {
            assert!(core.pr_auto_review.in_progress[&key2].active);
            assert!(core.pr_auto_review.in_progress[&key3].active);
            assert!(core.pr_auto_review.pending_queue.is_empty());
        });

        // Clean up active background tasks before dropping scratch.
        core.update(cx, |core, cx| {
            core.cancel_all_pr_auto_reviews(false, cx);
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn a_refresh_that_comes_in_late_undoes_no_pr_checkout(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        use crate::app_view::worktree_links::PrCheckoutsOnDisk;

        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch._dir.path().to_path_buf();
        let wt_root = root.join("worktrees");
        let bare = root.join("origin.git");

        crate::app_view::test_support::git(
            &root,
            &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()],
        );
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "add", "origin", &bare.to_string_lossy()],
        );
        crate::app_view::test_support::git(&scratch.repo, &["push", "-q", "-u", "origin", "main"]);
        crate::app_view::test_support::git(&scratch.repo, &["checkout", "-q", "-b", "pr-12"]);
        std::fs::write(scratch.repo.join("pr12.txt"), "pr12\n").unwrap();
        crate::app_view::test_support::git(&scratch.repo, &["add", "pr12.txt"]);
        crate::app_view::test_support::git(&scratch.repo, &["commit", "-q", "-m", "pr 12"]);
        let pr_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&scratch.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        crate::app_view::test_support::git(
            &scratch.repo,
            &["push", "-q", "origin", "HEAD:refs/pull/12/head"],
        );
        crate::app_view::test_support::git(&scratch.repo, &["checkout", "-q", "main"]);
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "set-url", "origin", "https://github.com/owner/repo.git"],
        );

        let sh_quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
        let real_git = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
        let real_git_q = sh_quote(&real_git.to_string_lossy());
        let instead_of_q = sh_quote(&format!(
            "url.{}.insteadOf=https://github.com/owner/repo.git",
            bare.display()
        ));
        let git_shim = root.join("git-shim");
        std::fs::write(
            &git_shim,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  exec {real_git_q} -c {instead_of_q} \"$@\"\nelse\n  exec {real_git_q} \"$@\"\nfi\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gh = root.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\necho '{{\"title\":\"PR Twelve\",\"headRefName\":\"pr-12\",\"headRefOid\":\"{pr_oid}\",\"url\":\"https://github.com/owner/repo/pull/12\",\"state\":\"OPEN\",\"isCrossRepository\":false}}'\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update(cx, |app, cx| {
            app.change_config(
                |c| {
                    c.worktree_root = wt_root.to_string_lossy().into_owned();
                    c.git_path = Some(git_shim.to_string_lossy().into_owned());
                    c.gh_path = Some(gh.to_string_lossy().into_owned());
                },
                cx,
            );
        });
        eventually(cx, "config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });

        let core = view.read_with(cx, |app, _| app.core.clone());
        let (repo, paths) =
            core.read_with(cx, |core, _| (core.repos[0].clone(), core.paths.clone()));

        // 1. A refresh that began before checking out a PR leaves the new link in place.
        let before_checkout = PrCheckoutsOnDisk::read(&paths);
        view.update_in(cx, |app, window, cx| {
            app.check_out_pr(repo.id.clone(), None, 12, window, cx);
        });
        eventually(cx, "PR #12 worktree checked out", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).checking_out.is_empty()
                    && app.selected.as_deref().is_some_and(|p| p.ends_with("pr-12-pr-twelve"))
            })
        });
        let checked_out_path = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        core.update(cx, |core, _| {
            assert_eq!(core.pr_checkouts.get(&checked_out_path).map(|l| l.number), Some(12));
            assert!(!core.pr_checkouts.show(before_checkout));
            assert_eq!(core.pr_checkouts.get(&checked_out_path).map(|l| l.number), Some(12));
        });

        // 2. A refresh that began before renaming does not bring the old path back
        //    or drop the new path.
        let before_rename = PrCheckoutsOnDisk::read(&paths);
        let worktree = core.read_with(cx, |core, _| {
            core.worktrees[&repo.id].iter().find(|wt| wt.path == checked_out_path).unwrap().clone()
        });
        view.update_in(cx, |app, window, cx| {
            app.open_rename_worktree(worktree, window, cx);
            if let Some(state) = &app.dialog
                && let Dialog::Rename { name, .. } = &state.dialog
            {
                name.update(cx, |input, cx| input.set_value("pr-12-renamed", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "PR worktree renamed", |cx| {
            core.read_with(cx, |core, _| {
                core.worktrees[&repo.id].iter().any(|wt| wt.name == "pr-12-renamed")
            })
        });
        let renamed_path = core.read_with(cx, |core, _| {
            core.worktrees[&repo.id]
                .iter()
                .find(|wt| wt.name == "pr-12-renamed")
                .unwrap()
                .path
                .clone()
        });
        core.update(cx, |core, _| {
            assert!(!core.pr_checkouts.contains_key(&checked_out_path));
            assert_eq!(core.pr_checkouts.get(&renamed_path).map(|l| l.number), Some(12));
            assert!(!core.pr_checkouts.show(before_rename));
            assert!(!core.pr_checkouts.contains_key(&checked_out_path));
            assert_eq!(core.pr_checkouts.get(&renamed_path).map(|l| l.number), Some(12));
        });

        // 3. Renaming a worktree whose PR checkout was written on disk by another
        //    process (not yet in memory) shows the moved link at the new path.
        let disk_only_wt = core.read_with(cx, |core, _| {
            core.worktrees[&repo.id].iter().find(|wt| wt.path == renamed_path).unwrap().clone()
        });
        core.update(cx, |core, _| {
            core.pr_checkouts = Default::default();
            core.pr_work.clear_discovery_nudge_for_test();
        });
        let before_disk_rename = PrCheckoutsOnDisk::read(&paths);
        view.update_in(cx, |app, window, cx| {
            app.open_rename_worktree(disk_only_wt, window, cx);
            if let Some(state) = &app.dialog
                && let Dialog::Rename { name, .. } = &state.dialog
            {
                name.update(cx, |input, cx| input.set_value("pr-12-renamed-again", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "PR worktree renamed second time", |cx| {
            core.read_with(cx, |core, _| {
                core.worktrees[&repo.id].iter().any(|wt| wt.name == "pr-12-renamed-again")
            })
        });
        let renamed_again_path = core.read_with(cx, |core, _| {
            core.worktrees[&repo.id]
                .iter()
                .find(|wt| wt.name == "pr-12-renamed-again")
                .unwrap()
                .path
                .clone()
        });
        core.update(cx, |core, _| {
            assert!(!core.pr_checkouts.contains_key(&renamed_path));
            assert_eq!(core.pr_checkouts.get(&renamed_again_path).map(|l| l.number), Some(12));
            assert!(
                core.pr_work.discovery_nudged(),
                "renaming a worktree with a previously unseen disk PR checkout must nudge discovery"
            );
            assert!(!core.pr_checkouts.show(before_disk_rename));
            assert!(!core.pr_checkouts.contains_key(&renamed_path));
            assert_eq!(core.pr_checkouts.get(&renamed_again_path).map(|l| l.number), Some(12));
        });

        // 4. A refresh that began while archiving does not bring the link back.
        let (between_archive, archive_wt) = core.update(cx, |core, cx| {
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| wt.path == renamed_again_path)
                .unwrap()
                .clone();
            core.archive_worktree_now(wt.clone(), None, Default::default(), cx);
            (PrCheckoutsOnDisk::read(&core.paths), wt)
        });
        eventually(cx, "PR worktree archived", |cx| {
            core.read_with(cx, |core, _| {
                core.worktrees[&repo.id].iter().all(|wt| wt.path != archive_wt.path)
            })
        });
        core.update(cx, |core, _| {
            assert!(!core.pr_checkouts.contains_key(&renamed_again_path));
            assert!(!core.pr_checkouts.show(between_archive));
            assert!(!core.pr_checkouts.contains_key(&renamed_again_path));
        });

        // 5. When saving to `pr-checkouts.json` fails, memory does not claim it was saved.
        std::fs::write(paths.pr_checkouts_file(), "{corrupt").unwrap();
        view.update_in(cx, |app, window, cx| {
            app.check_out_pr(repo.id.clone(), None, 12, window, cx);
        });
        eventually(cx, "corrupt PR #12 checkout completes", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).checking_out.is_empty()
                    && app.core.read(cx).worktrees[&repo.id]
                        .iter()
                        .any(|wt| wt.name == "pr-12-pr-twelve")
            })
        });
        core.read_with(cx, |core, _| {
            assert!(!core.pr_checkouts.contains_key(&checked_out_path));
        });
        std::fs::remove_file(paths.pr_checkouts_file()).unwrap();
    }

    #[gpui_kit::test]
    fn local_repos_includes_valid_pr_checkouts_for_pr_review(cx: &mut TestAppContext) {
        use tempest_core::worktree::PrCheckoutLink;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        let valid_link = PrCheckoutLink {
            repo_slug: "org/upstream".into(),
            number: 7,
            url: "https://github.com/org/upstream/pull/7".into(),
            branch: Some("tempest/pr-upstream-7".into()),
            head_oid: "0123456789abcdef0123456789abcdef01234567".into(),
        };
        core.update(cx, |core, _| {
            core.pr_checkouts.insert(scratch.worktree.clone(), valid_link.clone());
            core.pr_checkouts.insert(
                "/some/other/worktree".into(),
                PrCheckoutLink {
                    repo_slug: "not a slug".into(),
                    number: 7,
                    url: String::new(),
                    branch: None,
                    head_oid: String::new(),
                },
            );
        });

        core.read_with(cx, |core, _| {
            let repos = core.local_repos();
            assert_eq!(repos.len(), 1);
            assert_eq!(repos[0].pr_checkouts.len(), 1);
            assert_eq!(
                repos[0].pr_checkouts.get(&scratch.worktree),
                Some(&pr::review::LocalPrCheckout {
                    repo_slug: valid_link.repo_slug.clone(),
                    number: valid_link.number,
                    branch: valid_link.branch.clone(),
                    head_oid: valid_link.head_oid.clone(),
                })
            );
        });
    }
}
