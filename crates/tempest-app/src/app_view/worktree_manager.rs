//! The Worktree Manager and the Session Manager, which cover all but the
//! activity bar as PR Review does, one at a time: opening the Worktree
//! Manager on every repository, keeping it on their worktrees, and acting on
//! what is clicked in it. The Session Manager's own part is in
//! `session_manager.rs`.

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Entity, Window};

use super::AppView;
use crate::session_manager_view::SessionManagerView;
use crate::worktree_manager_view::{WorktreeManagerEvent, WorktreeManagerView};

/// The manager covering the window.
pub(super) enum Managing {
    Worktrees(Entity<WorktreeManagerView>),
    Sessions(Entity<SessionManagerView>),
}

impl Managing {
    pub(super) fn element(&self) -> AnyElement {
        match self {
            Managing::Worktrees(view) => view.clone().into_any_element(),
            Managing::Sessions(view) => view.clone().into_any_element(),
        }
    }
}

/// Commands that leave a manager open: those that do not show anything it
/// covers (the worktree, the sidebar, the Session panel or the Run pane).
/// Each manager's own command toggles it, the other's swaps it for that one.
pub(super) fn keeps_worktree_manager(command_id: &str) -> bool {
    matches!(
        command_id,
        "worktree-manager"
            | "session-manager"
            | "palette.toggle"
            | "palette.files"
            | "palette.worktrees"
            | "palette.recent-files"
            | "find-in-files"
            | "replace-in-files"
            | "open-settings"
            | "console-log"
            | "notifications.toggle-silence"
            | "pr-auto-review.toggle"
            | "ticket-pickup.toggle"
            | "add-repo"
            | "clone-repo"
            | "create-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

impl AppView {
    /// Whether PR Review, a manager, Compare Agent Runs, or Scheduled Work
    /// covers the sidebar, the worktree, the Session panel and the Run pane.
    pub(super) fn is_window_covered(&self) -> bool {
        self.pr_review_open
            || self.pr_triage_open
            || self.managing.is_some()
            || self.fan_out_view.is_some()
            || self.scheduled_work.is_some()
            || self.claude_cloud.is_some()
            || self.change_reviews.is_some()
            || self.architecture.is_some()
    }

    /// The Worktree Manager, if it is the one open.
    pub(super) fn worktree_manager_view(&self) -> Option<Entity<WorktreeManagerView>> {
        match &self.managing {
            Some(Managing::Worktrees(view)) => Some(view.clone()),
            _ => None,
        }
    }

    /// The Session Manager, if it is the one open.
    pub(super) fn session_manager_view(&self) -> Option<Entity<SessionManagerView>> {
        match &self.managing {
            Some(Managing::Sessions(view)) => Some(view.clone()),
            _ => None,
        }
    }

    /// ⌘R in a manager: look again.
    pub(super) fn refresh_managing(&mut self, cx: &mut Context<Self>) {
        match &self.managing {
            Some(Managing::Worktrees(view)) => view.update(cx, |view, cx| view.refresh(cx)),
            Some(Managing::Sessions(view)) => view.update(cx, |view, cx| view.refresh(cx)),
            None => {}
        }
    }

    /// Put away whichever manager is open.
    pub(super) fn close_managing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.managing.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    /// Open the manager, or close it.
    pub(super) fn toggle_worktree_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.worktree_manager_view().is_some() {
            self.close_managing(window, cx);
        } else if !self.core.read(cx).repos.is_empty() {
            self.open_worktree_manager(window, cx);
        }
    }

    /// Show the manager in place of what the window showed before.
    pub(super) fn open_worktree_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manager) = self.core.read(cx).manager.clone() else {
            return;
        };
        if self.worktree_manager_view().is_some() {
            return;
        }
        self.pr_triage_open = false;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        let tools = self.pr_tools(cx);
        let (repos, worktrees) = {
            let core = self.core.read(cx);
            (core.repos.clone(), core.worktrees.clone())
        };
        let view = cx.new(|cx| WorktreeManagerView::new(&repos, &worktrees, manager, tools, cx));
        cx.subscribe_in(&view, window, |this, _, event: &WorktreeManagerEvent, window, cx| {
            match event {
                WorktreeManagerEvent::Delete(worktree) => {
                    this.open_delete_worktree(worktree.clone(), window, cx)
                }
                // Selecting the worktree closes the manager.
                WorktreeManagerEvent::Open(path) => this.select_worktree(&path.clone(), window, cx),
                WorktreeManagerEvent::Close => this.close_managing(window, cx),
            }
        })
        .detach();
        self.managing = Some(Managing::Worktrees(view));
        // Keys go nowhere hidden, such as a terminal behind the manager.
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Keep the manager on the repositories and their worktrees as they
    /// change: one deleted from it, added or removed outside Tempest, a
    /// repository added or removed.
    pub(super) fn sync_worktree_manager(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.worktree_manager_view() {
            let (repos, worktrees) = {
                let core = self.core.read(cx);
                (core.repos.clone(), core.worktrees.clone())
            };
            view.update(cx, |view, cx| view.set_repos(&repos, &worktrees, cx));
        }
        self.sync_session_manager(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::super::dialogs::{ArchiveBranchState, Dialog, DialogState};
    use super::super::test_support::{app_on_repo, eventually, git};
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn the_manager_lists_measures_and_deletes_a_repositorys_worktrees(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = scratch.repo.clone();
        // Beside the repository, in the scratch directory.
        let extra = repo.with_file_name("extra-wt");
        git(&repo, &["worktree", "add", "-b", "extra", extra.to_str().unwrap()]);
        std::fs::write(extra.join("big.bin"), vec![b'x'; 300_000]).unwrap();
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        let worktrees = manager.lock().refresh_worktrees(&repo_id);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.worktrees.insert(repo_id.clone(), worktrees);
            });
        });

        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        eventually(cx, "both worktrees are measured", |cx| {
            view.read_with(cx, |app, cx| {
                let manager = app.worktree_manager_view().expect("the manager is open");
                manager.read(cx).measured_count() == 2
            })
        });
        let extra_size = view.read_with(cx, |app, cx| {
            let manager = app.worktree_manager_view().unwrap().read(cx);
            manager.size_of(extra.to_str().unwrap())
        });
        assert!(extra_size.is_some_and(|size| size >= 300_000), "{extra_size:?}");

        // When each was made and last committed to: just now, in a scratch repository.
        eventually(cx, "the dates are read", |cx| {
            view.read_with(cx, |app, cx| {
                let manager = app.worktree_manager_view().unwrap().read(cx);
                manager.dates_of(extra.to_str().unwrap()).is_some()
            })
        });
        let (created, committed) = view.read_with(cx, |app, cx| {
            let manager = app.worktree_manager_view().unwrap().read(cx);
            manager.dates_of(extra.to_str().unwrap()).unwrap()
        });
        let now = (tempest_core::time::now_ms() / 1000) as i64;
        let recent =
            |time: Option<i64>| time.is_some_and(|time| (now - 600..=now + 60).contains(&time));
        assert!(recent(created), "{created:?} vs {now}");
        assert!(recent(committed), "{committed:?} vs {now}");

        // Delete asks first, then removes the worktree from git and Tempest.
        let target = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo_id]
                .iter()
                .find(|ws| ws.name != "default")
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_delete_worktree(target, window, cx));
        eventually(cx, "the branch is looked up", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(_)),
                            deleting: true,
                            ..
                        },
                        ..
                    })
                )
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the worktree is gone", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).worktrees[&repo_id].len() == 1
                    && app.worktree_manager_view().unwrap().read(cx).row_count() == 1
            })
        });
        assert!(!extra.exists(), "the directory is removed");

        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        assert!(view.read_with(cx, |app, _| app.managing.is_none()), "toggled closed");
    }

    #[gpui_kit::test]
    fn the_panes_behind_the_manager_are_left_alone(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let tabs = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.current_tree(cx).map_or(0, |(_, tree)| {
                    tree.all_panes().iter().map(|pane| pane.tabs.len()).sum::<usize>()
                })
            })
        };
        let before = tabs(cx);
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        assert!(view.read_with(cx, |app, _| app.managing.is_some()));

        // ⌘W closes the manager, not the tab behind it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        assert!(view.read_with(cx, |app, _| app.managing.is_none()));
        assert_eq!(tabs(cx), before, "no tab was closed");

        // Going to a worktree, however it is asked for, shows it.
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        let path = scratch.worktree.clone();
        view.update_in(cx, |app, window, cx| app.select_worktree(&path, window, cx));
        assert!(view.read_with(cx, |app, _| app.managing.is_none()));
    }

    #[gpui_kit::test]
    fn a_worktree_holding_another_is_not_deleted(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = scratch.repo.clone();
        let outer = repo.with_file_name("outer-wt");
        git(&repo, &["worktree", "add", "-b", "outer", outer.to_str().unwrap()]);
        let inner = outer.join(".claude/worktrees/inner");
        git(&repo, &["worktree", "add", "-b", "inner", inner.to_str().unwrap()]);
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        let worktrees = manager.lock().refresh_worktrees(&repo_id);
        let target = worktrees.iter().find(|ws| ws.path == outer.to_str().unwrap()).cloned();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.worktrees.insert(repo_id.clone(), worktrees);
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.open_delete_worktree(target.expect("outer is listed"), window, cx)
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "nothing is offered to confirm");
            let notice = app.notice.clone_text().unwrap_or_default();
            assert!(notice.contains("inner"), "{notice}");
        });
        assert!(inner.exists());
    }

    #[gpui_kit::test]
    fn the_manager_shows_every_repository_and_covers_the_sidebar(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        // A second repository, beside the first.
        let other = scratch.repo.with_file_name("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        git(
            &other,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "first",
            ],
        );
        let manager = view.read_with(cx, |app, cx| app.core.read(cx).manager.clone().unwrap());
        let added = manager.lock().add_repo(other.to_str().unwrap()).unwrap();
        let worktrees = manager.lock().worktrees(&added.id);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.repos.push(added.clone());
                core.worktrees.insert(added.id.clone(), worktrees);
            });
        });

        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let manager = app.worktree_manager_view().unwrap().read(cx);
            assert_eq!(manager.repo_count(), 2);
            assert_eq!(manager.row_count(), 2, "each repository's own checkout");
        });

        // A repository removed while it is open goes from it.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.repos.retain(|repo| repo.id != added.id);
                cx.notify();
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let manager = app.worktree_manager_view().expect("still open").read(cx);
            assert_eq!(manager.repo_count(), 1);
        });

        // The sidebar is behind it: showing the sidebar puts it away.
        view.update_in(cx, |app, window, cx| app.run_command("sidebar.files", window, cx));
        assert!(view.read_with(cx, |app, _| app.managing.is_none()));
    }

    #[gpui_kit::test]
    fn showing_a_panel_the_manager_covers_shows_it(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let run = |command: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.run_command(command, window, cx));
        };
        let manager = |cx: &mut gpui_kit::VisualTestContext| {
            run("worktree-manager", cx);
            assert!(view.read_with(cx, |app, _| app.managing.is_some()));
        };
        run("run-pane.toggle", cx);
        run("session-panel.toggle", cx);
        run("sidebar.attention", cx);
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).run_pane_visible(&worktree) && app.session_panel_visible);
            assert!(
                app.sidebar_visible && app.sidebar_mode == super::super::SidebarMode::Attention
            );
        });

        // Each closes the manager and leaves its panel showing, as it was
        // behind it, rather than hiding it or switching away.
        for command in
            ["run-pane.toggle", "session-panel.toggle", "sidebar.attention", "toggle-sidebar"]
        {
            manager(cx);
            run(command, cx);
            view.read_with(cx, |app, cx| {
                assert!(app.managing.is_none(), "{command}");
                assert!(app.core.read(cx).run_pane_visible(&worktree), "{command}");
                assert!(app.session_panel_visible, "{command}");
                assert!(app.sidebar_visible, "{command}");
                assert!(app.sidebar_mode == super::super::SidebarMode::Attention, "{command}");
            });
        }

        // Behind the manager the Run pane's terminal is not on screen.
        manager(cx);
        assert!(view.read_with(cx, |app, cx| app.visible_run_terminal(cx).is_none()));
    }
}
