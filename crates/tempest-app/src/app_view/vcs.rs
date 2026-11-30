//! The VCS view: a workspace's changes, shown in place of its panes.

use std::path::PathBuf;

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Window, div};
use tempest_core::config::PathResolver;
use tempest_core::types::VcsType;
use tempest_core::vcs::Tool;

use super::AppView;
use crate::theme;
use crate::vcs_view::{GitView, GitViewEvent};

impl AppView {
    /// Which tool keeps the selected workspace's history.
    fn workspace_vcs(&self, workspace_path: &str) -> VcsType {
        self.workspaces
            .values()
            .flatten()
            .find(|workspace| workspace.path == workspace_path)
            .and_then(|workspace| self.repos.iter().find(|repo| repo.path == workspace.repo_path))
            .map_or(VcsType::Git, |repo| repo.vcs_type)
    }

    pub(super) fn toggle_vcs_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if self.vcs_mode.remove(&path) {
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.show_vcs_view(&path, window, cx);
    }

    pub(super) fn show_vcs_view(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vcs_mode.insert(path.to_owned());
        if self.workspace_vcs(path) == VcsType::Git {
            match self.git_views.get(path) {
                // Coming back to it: what it shows may be stale.
                Some(view) => view.update(cx, |view, cx| view.refresh(cx)),
                None => {
                    let tool =
                        Tool::new("git", self.config.git_path.clone(), PathResolver::default());
                    let workspace = PathBuf::from(path);
                    let view = cx.new(|cx| GitView::new(workspace, tool, window, cx));
                    cx.subscribe_in(&view, window, |this, _, event: &GitViewEvent, window, cx| {
                        let GitViewEvent::OpenFile(file) = event;
                        if let Some(path) = this.selected.clone() {
                            this.vcs_mode.remove(&path);
                        }
                        this.open_file(file, None, None, window, cx);
                    })
                    .detach();
                    self.git_views.insert(path.to_owned(), view);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn refresh_vcs_view(&mut self, cx: &mut Context<Self>) {
        let view = self.selected.as_ref().and_then(|path| self.git_views.get(path)).cloned();
        if let Some(view) = view {
            view.update(cx, |view, cx| view.refresh(cx));
        }
    }

    pub(super) fn render_vcs_view(&self, path: &str) -> AnyElement {
        match self.git_views.get(path) {
            Some(view) if self.workspace_vcs(path) == VcsType::Git => {
                view.clone().into_any_element()
            }
            _ => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::overlay())
                .child("The Jujutsu view is not available in this build yet.")
                .into_any_element(),
        }
    }
}
