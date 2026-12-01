//! Pull requests for the selected workspace: opening one, pushing more
//! to it, and showing it in the browser.

use std::path::PathBuf;

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::config::PathResolver;
use tempest_core::pane::{PaneTab, default_workspace_tab};
use tempest_core::pr::{self, NewPr, Tools};
use tempest_core::session_state::OpenPrState;
use tempest_core::types::VcsType;
use tempest_core::vcs::git_changes::GitChanges;
use tempest_core::workspace::Workspace;

use super::AppView;
use super::dialogs::Dialog;

impl AppView {
    /// The selected workspace and how its history is kept.
    fn pr_workspace(&self) -> Option<(Workspace, VcsType)> {
        let path = self.selected.as_deref()?;
        let workspace =
            self.workspaces.values().flatten().find(|workspace| workspace.path == path)?.clone();
        let vcs = self
            .repos
            .iter()
            .find(|repo| repo.path == workspace.repo_path)
            .map_or(VcsType::Git, |repo| repo.vcs_type);
        Some((workspace, vcs))
    }

    pub(super) fn pr_tools(&self) -> Tools {
        Tools::new(&self.config, &PathResolver::default())
    }

    /// Make an existing pull request the workspace's, and show it.
    pub(super) fn link_pr(
        &mut self,
        workspace_path: &str,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pr = OpenPrState { bookmark_name: None, pr_url: url.clone() };
        self.remember_pr(workspace_path, pr, cx);
        // What was known was about another pull request, or none.
        self.pr_details.remove(workspace_path);
        self.open_in_browser_tab(&url, window, cx);
    }

    fn remember_pr(&mut self, workspace_path: &str, pr: OpenPrState, cx: &mut Context<Self>) {
        if let Some(session) = &mut self.session {
            session.save_pr_state(workspace_path, Some(pr));
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Ask which pull request of the workspace's repository to check
    /// out for review.
    pub(super) fn open_review_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((workspace, _)) = self.pr_workspace() else {
            return;
        };
        let Some(repo_id) =
            self.repos.iter().find(|repo| repo.path == workspace.repo_path).map(|r| r.id.clone())
        else {
            return;
        };
        let number = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 142"));
        self.open_dialog(Dialog::ReviewPr { repo_id, number }, window, cx);
    }

    /// Ask for the address of a pull request that is to be the workspace's.
    pub(super) fn open_link_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.selected.clone() else {
            return;
        };
        let url = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://github.com/owner/repo/pull/12")
        });
        self.open_dialog(Dialog::LinkPr { workspace, url }, window, cx);
    }

    /// Push to the workspace's pull request if it has one that is still
    /// open; otherwise ask what a new one should say (a draft or not).
    pub(super) fn open_or_update_pr(
        &mut self,
        draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((workspace, vcs)) = self.pr_workspace() else {
            return;
        };
        let known = self
            .session
            .as_ref()
            .and_then(|session| session.pr_state(&workspace.path))
            .filter(|known| !self.pr_is_done(&known.pr_url))
            .cloned();
        let tools = self.pr_tools();
        let path = PathBuf::from(&workspace.path);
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

    /// Ask what a new pull request for the workspace should say.
    pub(super) fn open_pr_dialog(
        &mut self,
        draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((workspace, vcs)) = self.pr_workspace() else {
            return;
        };
        let tools = self.pr_tools();
        let path = PathBuf::from(&workspace.path);
        let bookmark = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. my-feature"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("PR title"));
        let body = cx.new(|cx| TextareaState::new(window, cx).placeholder("PR description"));
        let dialog = Dialog::OpenPr {
            workspace: workspace.clone(),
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
                    let defaults =
                        pr::default_title_and_body(&tools, &path, vcs).unwrap_or_default();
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
                let Dialog::OpenPr { workspace: shown, uncommitted: count, .. } = &mut state.dialog
                else {
                    return;
                };
                if shown.path != workspace.path {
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
        workspace: Workspace,
        vcs: VcsType,
        new: NewPr,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tools = self.pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            let bookmark_name = new.bookmark_name.clone();
            let (path, repo) =
                (PathBuf::from(&workspace.path), PathBuf::from(&workspace.repo_path));
            let opened = cx
                .background_executor()
                .spawn(async move { pr::open_pr(&tools, &path, &repo, vcs, &new) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match opened {
                Ok(pr_url) => {
                    this.close_dialog(window, cx);
                    this.open_in_browser_tab(&pr_url, window, cx);
                    this.pr_details.remove(&workspace.path);
                    this.remember_pr(&workspace.path, OpenPrState { bookmark_name, pr_url }, cx);
                }
                Err(error) => this.fail_dialog(error.0, cx),
            });
        })
        .detach();
    }

    /// Ask GitHub about the selected workspace's pull request, if what is
    /// known is more than a minute old.
    pub(super) fn refresh_pr_detail(&mut self, cx: &mut Context<Self>) {
        const FRESH: std::time::Duration = std::time::Duration::from_secs(60);
        let Some((workspace, vcs)) = self.pr_workspace() else {
            return;
        };
        if self.pr_details.get(&workspace.path).is_some_and(|(asked, _)| asked.elapsed() < FRESH) {
            return;
        }
        // Marked as asked now, so that painting does not ask again meanwhile.
        let known = self.pr_details.get(&workspace.path).and_then(|(_, detail)| detail.clone());
        self.pr_details.insert(workspace.path.clone(), (std::time::Instant::now(), known));
        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let (path, repo) =
                (PathBuf::from(&workspace.path), PathBuf::from(&workspace.repo_path));
            let detail = cx
                .background_executor()
                .spawn(async move {
                    let head = pr::current_head(&tools, &path, vcs)?;
                    let detail = pr::detail::fetch(&tools, &repo, &head)?;
                    Some((detail, head))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A pull request found this way is the workspace's from now
                // on, so that Update PR pushes to it.
                let known = this
                    .session
                    .as_ref()
                    .and_then(|s| s.pr_state(&workspace.path))
                    .map(|known| known.pr_url.clone());
                if let Some((detail, head)) = &detail
                    && known.as_deref() != Some(detail.url.as_str())
                    && known.as_deref().is_none_or(|url| this.pr_is_done(url))
                {
                    let bookmark_name = (vcs == VcsType::Jj).then(|| head.clone());
                    let pr = OpenPrState { bookmark_name, pr_url: detail.url.clone() };
                    this.remember_pr(&workspace.path, pr, cx);
                }
                let detail = detail.map(|(detail, _)| detail);
                this.pr_details.insert(workspace.path.clone(), (std::time::Instant::now(), detail));
                cx.notify();
            });
        })
        .detach();
    }

    /// Show the workspace's pull request: the one opened from here, or
    /// the one GitHub has for its branch.
    pub(super) fn view_pr_in_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((workspace, vcs)) = self.pr_workspace() else {
            return;
        };
        if let Some(known) =
            self.session.as_ref().and_then(|session| session.pr_state(&workspace.path))
        {
            let url = known.pr_url.clone();
            self.open_in_browser_tab(&url, window, cx);
            return;
        }
        let tools = self.pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            let (path, repo) =
                (PathBuf::from(&workspace.path), PathBuf::from(&workspace.repo_path));
            let found = cx
                .background_executor()
                .spawn(async move {
                    let head = pr::current_head(&tools, &path, vcs)
                        .ok_or_else(|| "This workspace is not on a branch.".to_owned())?;
                    let url = pr::lookup_pr_url(&tools, &repo, &head)?;
                    Ok::<_, String>((url, (vcs == VcsType::Jj).then_some(head)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                Ok((pr_url, bookmark_name)) => {
                    this.open_in_browser_tab(&pr_url, window, cx);
                    this.remember_pr(&workspace.path, OpenPrState { bookmark_name, pr_url }, cx);
                }
                Err(error) => {
                    this.notice = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The repositories and workspaces here, for finding where a pull
    /// request is checked out.
    fn local_repos(&self) -> Vec<pr::review::LocalRepo> {
        self.repos
            .iter()
            .map(|repo| pr::review::LocalRepo {
                id: repo.id.clone(),
                name: repo.name.clone(),
                path: repo.path.clone(),
                vcs: repo.vcs_type,
                workspaces: self
                    .workspaces
                    .get(&repo.id)
                    .into_iter()
                    .flatten()
                    .map(|workspace| {
                        let branch = self
                            .sidebar_info
                            .get(&workspace.path)
                            .and_then(|info| info.bookmark_name.clone());
                        (workspace.name.clone(), workspace.path.clone(), branch)
                    })
                    .collect(),
            })
            .collect()
    }

    /// Make the Code Review view when one of its tabs is in front, and
    /// keep it told about the workspaces here.
    pub(super) fn sync_code_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::code_review_view::{CodeReviewEvent, CodeReviewView};
        use tempest_core::types::PaneTabKind;
        let in_front = self.current_tree().is_some_and(|(_, tree)| {
            tree.all_panes().into_iter().any(|pane| {
                pane.selected_tab().is_some_and(|tab| tab.kind == PaneTabKind::PrDashboard)
            })
        });
        if !in_front {
            self.code_review_shown = false;
            return;
        }
        let repos = self.local_repos();
        let newly_shown = !std::mem::replace(&mut self.code_review_shown, true);
        let pending = self.pending_review.take();
        match &self.code_review {
            Some(view) => view.update(cx, |view, cx| {
                view.set_repos(repos, cx);
                if newly_shown {
                    view.shown(cx);
                }
                if let Some(pr) = pending {
                    view.open_changes(pr, cx);
                }
            }),
            None => {
                let tools = self.pr_tools();
                let view = cx.new(|cx| CodeReviewView::new(tools, repos, window, cx));
                cx.subscribe_in(&view, window, |this, _, event: &CodeReviewEvent, window, cx| {
                    match event {
                        CodeReviewEvent::OpenUrl(url) => {
                            this.open_in_browser_tab(&url.clone(), window, cx)
                        }
                        CodeReviewEvent::ShowWorkspace(path) => {
                            let path = path.clone();
                            this.select_workspace(&path, window, cx);
                        }
                        CodeReviewEvent::CheckOut { repo_id, slug, number } => {
                            let slug = Some(slug.clone());
                            this.check_out_pr(repo_id.clone(), slug, *number, window, cx)
                        }
                        CodeReviewEvent::AskAgent { workspace, kind, label, prompt } => {
                            // A new agent tab in the pull request's workspace,
                            // started with the question.
                            this.select_workspace(&workspace.clone(), window, cx);
                            let Some(pane_id) = this.current_pane().map(|pane| pane.id.clone())
                            else {
                                return;
                            };
                            let mut tab = PaneTab::new(*kind, label.clone());
                            tab.terminal_id = default_workspace_tab(Some(*kind)).terminal_id;
                            if let Some(terminal) = &tab.terminal_id {
                                this.first_prompts.insert(terminal.clone(), prompt.clone());
                            }
                            this.add_tab(&pane_id, tab, window, cx);
                        }
                    }
                })
                .detach();
                if let Some(pr) = pending {
                    view.update(cx, |view, cx| view.open_changes(pr, cx));
                }
                self.code_review = Some(view);
            }
        }
    }

    /// Fetch a pull request's head and make a workspace on it, then go
    /// there. Without a `slug` (`owner/repo`) the pull request is one of
    /// the repository's `origin`.
    ///
    /// Making the workspace runs the repository's prepare script in the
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
        // workspace, or fail and hide what the first did.
        let checking_out = (slug.clone().unwrap_or_default(), number);
        if !self.checking_out.insert(checking_out.clone()) {
            return;
        }
        let tools = self.pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            // What would be run is asked of where it is kept, which is
            // what making the workspace reads.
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
                            .create_workspace(
                                &repo_id,
                                &review.workspace_name,
                                Some(&review.branch),
                                true,
                            )
                            .map_err(|error| error.0)?;
                        Ok::<_, String>((created, manager.workspaces(&repo_id)))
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
        made: Result<(tempest_core::workspace::CreatedWorkspace, Vec<Workspace>), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = self;
        {
            match made {
                Ok((created, workspaces)) => {
                    this.workspaces.insert(repo_id, workspaces);
                    this.select_workspace(&created.workspace.path, window, cx);
                    // The workspace exists even if its prepare script failed.
                    this.notice = created.prepare_error;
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
/// nothing to ask.
fn prepare_question(prepare: &str) -> Option<String> {
    let prepare = prepare.trim();
    if prepare.is_empty() {
        return None;
    }
    // Enough of the script to know it by.
    let mut lines = prepare.lines();
    let mut shown: String = lines.by_ref().take(6).collect::<Vec<_>>().join("\n");
    if shown.chars().count() > 400 {
        shown = shown.chars().take(400).collect::<String>() + "…";
    } else if lines.next().is_some() {
        shown.push_str("\n…");
    }
    Some(format!(
        "This repository’s prepare script will be run in the pull request’s files, which \
         may not be yours to trust:\n\n{shown}"
    ))
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;

    use super::super::test_support::{app_on_repo, eventually};
    use super::*;

    #[gpui_kit::test]
    fn the_palette_asks_which_pull_request_to_review(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        // The Session panel sums the workspace's changes up instead.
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

    #[test]
    fn a_prepare_script_is_asked_about_and_nothing_else_is() {
        assert_eq!(prepare_question(""), None);
        assert_eq!(prepare_question("  \n "), None);
        let question = prepare_question("npm install\n").unwrap();
        assert!(question.contains("prepare script will be run in the pull request’s files"));
        assert!(question.ends_with("\n\nnpm install"), "{question}");
        // A long one is known by how it begins.
        let long: String = (1..=20).map(|line| format!("step {line}\n")).collect();
        let question = prepare_question(&long).unwrap();
        assert!(question.contains("step 6\n…") && !question.contains("step 7"));
        assert!(prepare_question(&"x".repeat(5000)).unwrap().chars().count() < 600);
    }

    #[gpui_kit::test]
    fn reviewing_a_pull_request_asks_before_the_prepare_script_runs_in_it(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        // The repository prepares its workspaces with a script. Were it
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
            assert_eq!(app.workspaces[&repo.id].len(), 1);
        });
        assert!(!ran.exists());
    }
}
