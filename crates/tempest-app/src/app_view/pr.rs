//! Pull requests for the selected worktree: opening one, pushing more
//! to it, and showing it in the browser.

use std::path::PathBuf;

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Focusable, Window};
use tempest_core::config::PathResolver;
use tempest_core::pane::{PaneTab, default_worktree_tab};
use tempest_core::pr::{self, NewPr, Tools};
use tempest_core::session_state::OpenPrState;
use tempest_core::types::VcsType;
use tempest_core::vcs::git_changes::GitChanges;
use tempest_core::worktree::Worktree;

use super::AppView;
use super::dialogs::Dialog;

impl AppView {
    /// The selected worktree and how its history is kept.
    fn pr_worktree(&self) -> Option<(Worktree, VcsType)> {
        let path = self.selected.as_deref()?;
        let worktree =
            self.worktrees.values().flatten().find(|worktree| worktree.path == path)?.clone();
        let vcs = self
            .repos
            .iter()
            .find(|repo| repo.path == worktree.repo_path)
            .map_or(VcsType::Git, |repo| repo.vcs_type);
        Some((worktree, vcs))
    }

    pub(super) fn pr_tools(&self) -> Tools {
        Tools::new(&self.config, &PathResolver::default())
    }

    /// Make an existing pull request the worktree's, and show it.
    pub(super) fn link_pr(
        &mut self,
        worktree_path: &str,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pr = OpenPrState { bookmark_name: None, pr_url: url.clone() };
        self.remember_pr(worktree_path, pr, cx);
        // What was known was about another pull request, or none.
        self.pr_details.remove(worktree_path);
        self.open_in_browser_tab(&url, window, cx);
    }

    fn remember_pr(&mut self, worktree_path: &str, pr: OpenPrState, cx: &mut Context<Self>) {
        if let Some(session) = &mut self.session {
            session.save_pr_state(worktree_path, Some(pr));
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Ask which pull request of the worktree's repository to check
    /// out for review.
    pub(super) fn open_review_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((worktree, _)) = self.pr_worktree() else {
            return;
        };
        let Some(repo_id) =
            self.repos.iter().find(|repo| repo.path == worktree.repo_path).map(|r| r.id.clone())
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
        let Some((worktree, vcs)) = self.pr_worktree() else {
            return;
        };
        let known = self
            .session
            .as_ref()
            .and_then(|session| session.pr_state(&worktree.path))
            .filter(|known| !self.pr_is_done(&known.pr_url))
            .cloned();
        let tools = self.pr_tools();
        let path = PathBuf::from(&worktree.path);
        if let Some(known) = known {
            self.notice = Some("Pushing to the pull request…".to_owned());
            cx.spawn(async move |this, cx| {
                let pushed = cx
                    .background_executor()
                    .spawn(async move {
                        pr::update_pr(&tools, &path, vcs, known.bookmark_name.as_deref())
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(match pushed {
                        Ok(()) => "Pushed to the pull request.".to_owned(),
                        Err(error) => error.0,
                    });
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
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
        let Some((worktree, vcs)) = self.pr_worktree() else {
            return;
        };
        let tools = self.pr_tools();
        let path = PathBuf::from(&worktree.path);
        let repo_path = PathBuf::from(&worktree.repo_path);
        let linked_issue = self.issue_links.get(&worktree.path).cloned();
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
            let (defaults, uncommitted) = cx
                .background_executor()
                .spawn(async move {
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
                    (defaults, uncommitted)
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
        let tools = self.pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            let bookmark_name = new.bookmark_name.clone();
            let (path, repo) = (PathBuf::from(&worktree.path), PathBuf::from(&worktree.repo_path));
            let opened = cx
                .background_executor()
                .spawn(async move { pr::open_pr(&tools, &path, &repo, vcs, &new) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match opened {
                Ok(pr_url) => {
                    this.close_dialog(window, cx);
                    this.open_in_browser_tab(&pr_url, window, cx);
                    this.pr_details.remove(&worktree.path);
                    this.remember_pr(&worktree.path, OpenPrState { bookmark_name, pr_url }, cx);
                }
                Err(error) => this.fail_dialog(error.0, cx),
            });
        })
        .detach();
    }

    /// Ask GitHub about the selected worktree's pull request, if what is
    /// known is more than a minute old.
    pub(super) fn refresh_pr_detail(&mut self, cx: &mut Context<Self>) {
        const FRESH: std::time::Duration = std::time::Duration::from_secs(60);
        let Some((worktree, vcs)) = self.pr_worktree() else {
            return;
        };
        if self.pr_details.get(&worktree.path).is_some_and(|(asked, _)| asked.elapsed() < FRESH) {
            return;
        }
        // Marked as asked now, so that painting does not ask again meanwhile.
        let known = self.pr_details.get(&worktree.path).and_then(|(_, detail)| detail.clone());
        self.pr_details.insert(worktree.path.clone(), (std::time::Instant::now(), known));
        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let (path, repo) = (PathBuf::from(&worktree.path), PathBuf::from(&worktree.repo_path));
            let detail = cx
                .background_executor()
                .spawn(async move {
                    for_head_still_there(
                        || pr::current_head(&tools, &path, vcs),
                        |head| pr::detail::fetch(&tools, &repo, head),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // The branch changed while GitHub was asked: what it said
                // is about another branch, so it is neither linked nor
                // shown, and the next paint asks again.
                let Ok(detail) = detail else {
                    this.pr_details.remove(&worktree.path);
                    cx.notify();
                    return;
                };
                // A pull request found this way is the worktree's from now
                // on, so that Update PR pushes to it.
                let known = this
                    .session
                    .as_ref()
                    .and_then(|s| s.pr_state(&worktree.path))
                    .map(|known| known.pr_url.clone());
                if let Some((detail, head)) = &detail
                    && known.as_deref() != Some(detail.url.as_str())
                    && known.as_deref().is_none_or(|url| this.pr_is_done(url))
                {
                    let bookmark_name = (vcs == VcsType::Jj).then(|| head.clone());
                    let pr = OpenPrState { bookmark_name, pr_url: detail.url.clone() };
                    this.remember_pr(&worktree.path, pr, cx);
                }
                let detail = detail.map(|(detail, _)| detail);
                this.pr_details.insert(worktree.path.clone(), (std::time::Instant::now(), detail));
                cx.notify();
            });
        })
        .detach();
    }

    /// Show the worktree's pull request: the one opened from here, or
    /// the one GitHub has for its branch.
    pub(super) fn view_pr_in_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((worktree, vcs)) = self.pr_worktree() else {
            return;
        };
        if let Some(known) =
            self.session.as_ref().and_then(|session| session.pr_state(&worktree.path))
        {
            let url = known.pr_url.clone();
            self.open_in_browser_tab(&url, window, cx);
            return;
        }
        let tools = self.pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            let (path, repo) = (PathBuf::from(&worktree.path), PathBuf::from(&worktree.repo_path));
            let found = cx
                .background_executor()
                .spawn(async move {
                    let head = pr::current_head(&tools, &path, vcs)
                        .ok_or_else(|| "This worktree is not on a branch.".to_owned())?;
                    let url = pr::lookup_pr_url(&tools, &repo, &head)?;
                    Ok::<_, String>((url, (vcs == VcsType::Jj).then_some(head)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                Ok((pr_url, bookmark_name)) => {
                    this.open_in_browser_tab(&pr_url, window, cx);
                    this.remember_pr(&worktree.path, OpenPrState { bookmark_name, pr_url }, cx);
                }
                Err(error) => {
                    this.notice = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The repositories and worktrees here, for finding where a pull
    /// request is checked out.
    fn local_repos(&self) -> Vec<pr::review::LocalRepo> {
        self.repos
            .iter()
            .map(|repo| pr::review::LocalRepo {
                id: repo.id.clone(),
                name: repo.name.clone(),
                path: repo.path.clone(),
                vcs: repo.vcs_type,
                worktrees: self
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
                    .collect(),
            })
            .collect()
    }

    /// Show Code Review over the window, or put it away and go back to
    /// the worktree's tabs.
    pub(super) fn set_code_review_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.code_review_open == open {
            return;
        }
        self.code_review_open = open;
        if open {
            self.fan_out_view = None;
            // The two cover the same place: one at a time.
            self.worktree_manager = None;
            // Out of the tab behind, which would go on taking the keys.
            self.focus.focus(window, cx);
        } else {
            if let Some(view) = &self.code_review {
                view.update(cx, |view, cx| view.closed(cx));
            }
            // On the next paint, after whatever comes next (another
            // worktree, a new tab) has been chosen.
            self.refocus = true;
        }
        cx.notify();
    }

    /// Make the Code Review view when it is shown, and keep it told about
    /// the worktrees here.
    pub(super) fn sync_code_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::code_review_view::{CodeReviewEvent, CodeReviewView};
        if !self.code_review_open {
            self.code_review_shown = false;
            return;
        }
        let repos = self.local_repos();
        let newly_shown = !std::mem::replace(&mut self.code_review_shown, true);
        let pending = self.pending_review.take();
        match &self.code_review {
            Some(view) => {
                view.update(cx, |view, cx| {
                    view.set_config(&self.config, cx);
                    view.set_lsp(self.lsp.clone());
                    view.set_repos(repos, cx);
                    if newly_shown {
                        view.shown(cx);
                    }
                    if let Some(pr) = pending {
                        view.open_changes(pr, cx);
                    }
                });
                if newly_shown {
                    view.focus_handle(cx).focus(window, cx);
                }
            }
            None => {
                let tools = self.pr_tools();
                let paths = self.paths.clone();
                let history = self.history.clone();
                let (config, lsp) = (self.config.clone(), self.lsp.clone());
                let view = cx.new(|cx| {
                    let view = CodeReviewView::new(tools, repos, window, cx)
                        .with_paths(paths)
                        .with_history(history)
                        .with_config(config);
                    match lsp {
                        Some(lsp) => view.with_lsp(lsp),
                        None => view,
                    }
                });
                cx.subscribe_in(&view, window, |this, _, event: &CodeReviewEvent, window, cx| {
                    match event {
                        // What is opened from Code Review is shown in
                        // place of it.
                        CodeReviewEvent::OpenUrl(url) => {
                            // Without a pane it opens in the default browser,
                            // and Code Review stays.
                            if this.current_pane().is_some() {
                                this.set_code_review_open(false, window, cx);
                            }
                            this.open_in_browser_tab(&url.clone(), window, cx)
                        }
                        CodeReviewEvent::ShowWorktree(path) => {
                            let path = path.clone();
                            this.set_code_review_open(false, window, cx);
                            this.select_worktree(&path, window, cx);
                        }
                        CodeReviewEvent::CheckOut { repo_id, slug, number } => {
                            let slug = Some(slug.clone());
                            this.check_out_pr(repo_id.clone(), slug, *number, window, cx)
                        }
                        CodeReviewEvent::AskAgent { worktree, kind, label, prompt } => {
                            // A new agent tab in the pull request's worktree,
                            // started with the question.
                            this.set_code_review_open(false, window, cx);
                            this.select_worktree(&worktree.clone(), window, cx);
                            let Some(pane_id) = this.current_pane().map(|pane| pane.id.clone())
                            else {
                                return;
                            };
                            let mut tab = PaneTab::new(*kind, label.clone());
                            tab.terminal_id = default_worktree_tab(Some(*kind)).terminal_id;
                            if let Some(terminal) = &tab.terminal_id {
                                this.first_prompts
                                    .insert((worktree.clone(), terminal.clone()), prompt.clone());
                            }
                            this.add_tab(&pane_id, tab, window, cx);
                        }
                        CodeReviewEvent::OpenFile { worktree, path, line } => {
                            let full = PathBuf::from(worktree).join(path);
                            let worktree = worktree.clone();
                            let line = line.map(|n| n as u32);
                            this.set_code_review_open(false, window, cx);
                            this.select_worktree(&worktree, window, cx);
                            this.open_file(&full.to_string_lossy(), line, None, window, cx);
                        }
                        CodeReviewEvent::OpenMermaid { title, diagram } => {
                            // Written off the main thread, then shown as
                            // any address from Code Review is.
                            let (paths, title, diagram) =
                                (this.paths.clone(), title.clone(), diagram.clone());
                            cx.spawn_in(window, async move |this, cx| {
                                let written = cx
                                    .background_executor()
                                    .spawn(async move {
                                        crate::code_review_view::write_mermaid_page(
                                            &paths, &title, &diagram,
                                        )
                                    })
                                    .await;
                                let _ = this.update_in(cx, |this, window, cx| match written {
                                    Ok(url) => {
                                        if this.current_pane().is_some() {
                                            this.set_code_review_open(false, window, cx);
                                        }
                                        this.open_in_browser_tab(&url, window, cx);
                                    }
                                    Err(error) => eprintln!("tempest: {error}"),
                                });
                            })
                            .detach();
                        }
                        CodeReviewEvent::SetGuidePrebuild(enabled) => {
                            this.config.pr_guide_prebuild = Some(*enabled);
                            this.save_config(cx);
                        }
                    }
                })
                .detach();
                if let Some(pr) = pending {
                    view.update(cx, |view, cx| view.open_changes(pr, cx));
                }
                if newly_shown {
                    view.focus_handle(cx).focus(window, cx);
                }
                self.code_review = Some(view);
            }
        }
    }

    /// Fetch a pull request's head and make a worktree on it, then go
    /// there. Without a `slug` (`owner/repo`) the pull request is one of
    /// the repository's `origin`.
    ///
    /// Making the worktree runs the repository's prepare script in the
    /// pull request's files, which may be anyone's: when there is such a
    /// script the user is asked first, wherever the check-out was asked
    /// for (Code Review's Check Out, or the Session panel's Review…).
    pub(super) fn check_out_pr(
        &mut self,
        repo_id: String,
        slug: Option<String>,
        number: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(manager), Some(repo)) =
            (self.manager.clone(), self.repos.iter().find(|repo| repo.id == repo_id).cloned())
        else {
            return;
        };
        // A second click while the first is at work would make a second
        // worktree, or fail and hide what the first did.
        let checking_out = (slug.clone().unwrap_or_default(), number);
        if !self.checking_out.insert(checking_out.clone()) {
            return;
        }
        let tools = self.pr_tools();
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
            let begun = this.update(cx, |this, cx| {
                if agreed {
                    this.notice = Some(format!("Checking out pull request #{number}…"));
                } else {
                    this.checking_out.remove(&checking_out);
                }
                cx.notify();
            });
            if !agreed || begun.is_err() {
                return;
            }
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
                        Ok::<_, String>((created, manager.worktrees(&repo_id)))
                    })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.checking_out.remove(&checking_out);
                this.finish_check_out(repo_id, made, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_check_out(
        &mut self,
        repo_id: String,
        made: Result<(tempest_core::worktree::CreatedWorktree, Vec<Worktree>), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = self;
        {
            match made {
                Ok((created, worktrees)) => {
                    this.worktrees.insert(repo_id, worktrees);
                    this.set_code_review_open(false, window, cx);
                    this.select_worktree(&created.worktree.path, window, cx);
                    // Do NOT store the reviewed PR as a pushable OpenPrState:
                    // review checkouts sit on synthetic `tempest/pr-N` branches
                    // (and may be fork PRs), so offering Push PR would push to
                    // the wrong remote/branch.
                    this.notice = created.notice();
                    cx.notify();
                }
                Err(error) => {
                    this.notice = Some(error);
                    cx.notify();
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui_kit::TestAppContext;

    use super::super::test_support::{app_on_repo, eventually};
    use super::*;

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
        let repo_id = view.read_with(cx, |app, _| app.repos[0].id.clone());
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
        view.read_with(cx, |app, _| {
            let state = app.dialog.as_ref().expect("the dialog stays open");
            assert_eq!(
                state.error.as_deref(),
                Some("Give a pull request's number, or its address")
            );
            assert!(app.checking_out.is_empty());
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.dialog.is_none()));
    }

    #[gpui_kit::test]
    fn code_review_covers_the_sidebar_session_panel_and_run_pane(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let worktree_id = view
            .read_with(cx, |app, _| app.worktrees.values().flatten().next().unwrap().id.clone());
        // Selectors are looked up by `&'static str`.
        let row: &'static str = format!("worktree-{worktree_id}").leak();
        view.update_in(cx, |app, window, cx| {
            // Nothing is asked of GitHub.
            app.config.gh_path = Some("/usr/bin/false".to_owned());
            app.run_command("session-panel.toggle", window, cx);
            app.run_command("run-pane.toggle", window, cx);
        });
        let shown =
            |cx: &mut gpui_kit::VisualTestContext, id: &'static str| cx.debug_bounds(id).is_some();
        eventually(cx, "the sidebar, Session panel and Run pane show", |cx| {
            shown(cx, row) && shown(cx, "session-panel") && shown(cx, "run-pane-edge")
        });
        let tabs = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| app.current_tree().unwrap().1.all_panes()[0].tabs.len())
        };
        let before = tabs(cx);

        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        cx.run_until_parked();
        for id in [row, "session-panel", "run-pane-edge"] {
            assert!(!shown(cx, id), "{id} is covered");
        }
        view.read_with(cx, |app, _| assert!(app.code_review_open && app.code_review.is_some()));
        // Not a tab.
        assert_eq!(tabs(cx), before);

        // The same key again, or another view's icon, puts it away.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        cx.run_until_parked();
        assert!(shown(cx, row) && shown(cx, "session-panel") && shown(cx, "run-pane-edge"));
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("sidebar.files", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(!app.code_review_open));
        // ⌘W puts it away, and closes no tab hidden behind it.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        view.read_with(cx, |app, _| assert!(!app.code_review_open));
        assert_eq!(tabs(cx), before);
        // A new tab is not made behind it.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("help.keymap", window, cx));
        view.read_with(cx, |app, _| assert!(!app.code_review_open));
        assert_eq!(tabs(cx), before + 1);
        // It and the Worktree Manager cover the same place: one at a time.
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.code_review_open && app.worktree_manager.is_none())
        });
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        view.read_with(cx, |app, _| {
            assert!(!app.code_review_open && app.worktree_manager.is_some())
        });
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        view.read_with(cx, |app, _| {
            assert!(!app.code_review_open);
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
        let (repo, manager) =
            view.read_with(cx, |app, _| (app.repos[0].clone(), app.manager.clone().unwrap()));
        let mut settings = manager.lock().repo_settings(&repo.path);
        settings.prepare_script = format!("touch '{}'", ran.display());
        manager.lock().save_repo_settings(&repo.path, &settings).unwrap();

        // The Session panel's Review… dialog, given a number.
        view.update_in(cx, |app, window, cx| app.open_review_pr(window, cx));
        cx.run_until_parked();
        cx.simulate_input("12");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the check-out is asked about", |cx| cx.has_pending_prompt());
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none());
            // Nothing has begun, and asking again would not ask twice.
            assert_eq!(app.notice, None);
            assert_eq!(app.checking_out.len(), 1);
        });
        let (message, detail) = cx.pending_prompt().unwrap();
        assert_eq!(message, "Check out pull request #12?");
        assert!(detail.contains("prepare script") && detail.contains("touch '"), "{detail}");

        // Declined: nothing is fetched, made or run.
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.checking_out.is_empty());
            assert_eq!(app.notice, None);
            assert_eq!(app.worktrees[&repo.id].len(), 1);
        });
        assert!(!ran.exists());
    }

    #[gpui_kit::test]
    fn code_review_ask_agent_starts_stand_in_tab_with_prompt(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        use tempest_core::types::PaneTabKind;

        let (scratch, view, cx) = app_on_repo(cx);
        let captured = scratch.config.join("standin-claude-args.txt");
        let standin = scratch.config.join("standin-claude.sh");
        std::fs::write(
            &standin,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", captured.display()),
        )
        .unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update_in(cx, |app, window, cx| {
            // Keep the test off the network.
            app.config.gh_path = Some("/usr/bin/false".to_owned());
            app.config.claude_path = Some(standin.to_string_lossy().into_owned());
            app.set_code_review_open(true, window, cx);
            app.sync_code_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.code_review.clone().expect("review view"));
        let worktree = scratch.worktree.clone();
        review.update(cx, |_, cx| {
            cx.emit(crate::code_review_view::CodeReviewEvent::AskAgent {
                worktree: worktree.clone(),
                kind: PaneTabKind::Claude,
                label: "PR #1".to_owned(),
                prompt: "Review pull request #1 carefully.".to_owned(),
            });
        });

        eventually(cx, "Code Review closed and opened PR #1 agent tab", |cx| {
            view.read_with(cx, |app, _| {
                !app.code_review_open
                    && app.current_pane().is_some_and(|pane| {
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
        eventually(cx, "config saved", |cx| view.read_with(cx, |app, _| !app.saving_config));

        let (repo, manager) =
            view.read_with(cx, |app, _| (app.repos[0].clone(), app.manager.clone().unwrap()));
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
            view.read_with(cx, |app, _| {
                app.checking_out.is_empty()
                    && app.selected.as_deref().is_some_and(|p| p.ends_with("pr-12-pr-twelve"))
            })
        });
        mutator.join().unwrap();
        assert!(
            !sentinel.exists(),
            "prepare script added during PR fetch must NOT execute without approval"
        );
        view.read_with(cx, |app, _| {
            assert!(
                app.notice.as_deref().is_some_and(|n| n.contains("changed")),
                "expected changed prepare script notice, got {:?}",
                app.notice
            );
        });
    }
}
