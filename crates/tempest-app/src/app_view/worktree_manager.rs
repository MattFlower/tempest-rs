//! The Worktree Manager, shown in place of the worktree's panes: opening
//! it on a repository, keeping it on that repository's worktrees, and
//! acting on what is clicked in it.

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::worktree::SourceRepo;

use super::AppView;
use crate::worktree_manager_view::{WorktreeManagerEvent, WorktreeManagerView};

/// Commands that leave the Worktree Manager open: those that do not show
/// anything in the worktree's place.
pub(super) fn keeps_worktree_manager(command_id: &str) -> bool {
    matches!(
        command_id,
        "worktree-manager"
            | "palette.toggle"
            | "palette.files"
            | "palette.recent-files"
            | "find-in-files"
            | "sidebar.workspaces"
            | "sidebar.attention"
            | "sidebar.files"
            | "toggle-sidebar"
            | "session-panel.toggle"
            | "open-settings"
            | "notifications.toggle-silence"
            | "run-pane.toggle"
            | "run-script"
            | "add-repo"
            | "clone-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

impl AppView {
    /// Open the manager on the selected worktree's repository, or close it.
    pub(super) fn toggle_worktree_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.worktree_manager.is_some() {
            self.close_worktree_manager(window, cx);
            return;
        }
        let selected_repo = self.selected.as_ref().and_then(|path| {
            let worktree = self.worktrees.values().flatten().find(|ws| ws.path == *path)?;
            self.repos.iter().find(|repo| repo.path == worktree.repo_path)
        });
        if let Some(repo) = selected_repo.or(self.repos.first()).cloned() {
            self.open_worktree_manager(repo, window, cx);
        }
    }

    /// Show the manager for `repo`, in place of what it showed before.
    pub(super) fn open_worktree_manager(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        if self.worktree_manager.as_ref().is_some_and(|view| view.read(cx).repo_id() == repo.id) {
            return;
        }
        let worktrees = self.worktrees.get(&repo.id).cloned().unwrap_or_default();
        let tools = self.pr_tools();
        let view = cx.new(|cx| WorktreeManagerView::new(repo, worktrees, manager, tools, cx));
        cx.subscribe_in(&view, window, |this, _, event: &WorktreeManagerEvent, window, cx| {
            match event {
                WorktreeManagerEvent::Delete(worktree) => {
                    this.open_delete_worktree(worktree.clone(), window, cx)
                }
                // Selecting the worktree closes the manager.
                WorktreeManagerEvent::Open(path) => this.select_worktree(&path.clone(), window, cx),
                WorktreeManagerEvent::Close => this.close_worktree_manager(window, cx),
            }
        })
        .detach();
        self.worktree_manager = Some(view);
        // Keys go nowhere hidden, such as a terminal behind the manager.
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_worktree_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.worktree_manager.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    /// Keep the manager on its repository's worktrees as they change: one
    /// deleted from it, or added or removed outside Tempest. It closes when
    /// the repository is removed.
    pub(super) fn sync_worktree_manager(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.worktree_manager.clone() else {
            return;
        };
        let repo_id = view.read(cx).repo_id().to_owned();
        if !self.repos.iter().any(|repo| repo.id == repo_id) {
            self.worktree_manager = None;
            return;
        }
        let worktrees = self.worktrees.get(&repo_id).cloned().unwrap_or_default();
        view.update(cx, |view, cx| view.set_worktrees(worktrees, cx));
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
        let repo_id = view.read_with(cx, |app, _| app.repos[0].id.clone());
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        let worktrees = manager.lock().refresh_worktrees(&repo_id);
        view.update(cx, |app, _| {
            app.worktrees.insert(repo_id.clone(), worktrees);
        });

        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        eventually(cx, "both worktrees are measured", |cx| {
            view.read_with(cx, |app, cx| {
                let manager = app.worktree_manager.as_ref().expect("the manager is open");
                manager.read(cx).measured_count() == 2
            })
        });
        let extra_size = view.read_with(cx, |app, cx| {
            let manager = app.worktree_manager.as_ref().unwrap().read(cx);
            manager.size_of(extra.to_str().unwrap())
        });
        assert!(extra_size.is_some_and(|size| size >= 300_000), "{extra_size:?}");

        // Delete asks first, then removes the worktree from git and Tempest.
        let target = view.read_with(cx, |app, _| {
            app.worktrees[&repo_id].iter().find(|ws| ws.name != "default").cloned().unwrap()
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
                app.worktrees[&repo_id].len() == 1
                    && app.worktree_manager.as_ref().unwrap().read(cx).row_count() == 1
            })
        });
        assert!(!extra.exists(), "the directory is removed");

        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        assert!(view.read_with(cx, |app, _| app.worktree_manager.is_none()), "toggled closed");
    }

    #[gpui_kit::test]
    fn the_panes_behind_the_manager_are_left_alone(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let tabs = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                app.current_tree().map_or(0, |(_, tree)| {
                    tree.all_panes().iter().map(|pane| pane.tabs.len()).sum::<usize>()
                })
            })
        };
        let before = tabs(cx);
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        assert!(view.read_with(cx, |app, _| app.worktree_manager.is_some()));

        // ⌘W closes the manager, not the tab behind it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        assert!(view.read_with(cx, |app, _| app.worktree_manager.is_none()));
        assert_eq!(tabs(cx), before, "no tab was closed");

        // Going to a worktree, however it is asked for, shows it.
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        let path = scratch.worktree.clone();
        view.update_in(cx, |app, window, cx| app.select_worktree(&path, window, cx));
        assert!(view.read_with(cx, |app, _| app.worktree_manager.is_none()));
    }

    #[gpui_kit::test]
    fn a_worktree_holding_another_is_not_deleted(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = scratch.repo.clone();
        let outer = repo.with_file_name("outer-wt");
        git(&repo, &["worktree", "add", "-b", "outer", outer.to_str().unwrap()]);
        let inner = outer.join(".claude/worktrees/inner");
        git(&repo, &["worktree", "add", "-b", "inner", inner.to_str().unwrap()]);
        let repo_id = view.read_with(cx, |app, _| app.repos[0].id.clone());
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        let worktrees = manager.lock().refresh_worktrees(&repo_id);
        let target = worktrees.iter().find(|ws| ws.path == outer.to_str().unwrap()).cloned();
        view.update(cx, |app, _| {
            app.worktrees.insert(repo_id.clone(), worktrees);
        });

        view.update_in(cx, |app, window, cx| {
            app.open_delete_worktree(target.expect("outer is listed"), window, cx)
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "nothing is offered to confirm");
            let notice = app.notice.clone().unwrap_or_default();
            assert!(notice.contains("inner"), "{notice}");
        });
        assert!(inner.exists());
    }
}
