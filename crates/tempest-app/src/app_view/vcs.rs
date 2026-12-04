//! The VCS view: a worktree's changes, shown in place of its panes.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Window, div};
use tempest_core::config::PathResolver;
use tempest_core::hosts;
use tempest_core::types::VcsType;
use tempest_core::vcs::Tool;

use super::AppView;
use crate::diff_comments_ui::SessionScopeSource;
use crate::host_fs::RemoteGit;
use crate::jj_view::{JjView, JjViewEvent};
use crate::vcs_view::{GitView, GitViewEvent};

impl AppView {
    /// Which tool keeps a worktree's history.
    pub(super) fn worktree_vcs(&self, worktree_path: &str) -> VcsType {
        self.worktrees
            .values()
            .flatten()
            .find(|worktree| worktree.path == worktree_path)
            .and_then(|worktree| self.repos.iter().find(|repo| repo.path == worktree.repo_path))
            .map_or(VcsType::Git, |repo| repo.vcs_type)
    }

    pub(super) fn toggle_vcs_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if self.vcs_mode.remove(&path) {
            if self.file_trees.contains_key(&path) {
                self.read_file_badges(&path, cx);
            }
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.show_vcs_view(&path, window, cx);
    }

    /// Leave the VCS view to show a file from it in the editor.
    fn open_from_vcs(&mut self, file: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected.clone() {
            self.vcs_mode.remove(&path);
        }
        self.open_file(file, None, None, window, cx);
    }

    pub(super) fn show_vcs_view(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((machine, remote_path)) = hosts::parse_host_path(path) {
            let Some(host) = self.host.clone() else {
                self.notice = Some(
                    "Git on another machine needs herdr-core (hc), which is not running here."
                        .to_owned(),
                );
                cx.notify();
                return;
            };
            self.vcs_mode.insert(path.to_owned());
            match self.git_views.get(path) {
                Some(view) => view.update(cx, |view, cx| view.refresh(cx)),
                None => {
                    let width = self.git_list_width;
                    let remote_git = Arc::new(RemoteGit::new(
                        host.client().clone(),
                        machine.to_owned(),
                        remote_path.to_owned(),
                    ));
                    let worktree = path.to_owned();
                    let view = cx.new(|cx| {
                        let mut view = GitView::new_on_host(worktree, remote_git, window, cx);
                        if let Some(width) = width {
                            view.set_list_width(width);
                        }
                        view
                    });
                    let wt_for_events = path.to_owned();
                    cx.subscribe_in(
                        &view,
                        window,
                        move |this, _, event: &GitViewEvent, window, cx| match event {
                            GitViewEvent::OpenFile(file) => this.open_from_vcs(file, window, cx),
                            GitViewEvent::ListWidth(width) => {
                                this.git_list_width = Some(*width);
                                this.save_layout(cx);
                            }
                            GitViewEvent::AiPanelRatio(ratio) => {
                                this.ai_panel_ratio = Some(*ratio);
                                this.save_layout(cx);
                            }
                            GitViewEvent::Comment(action) => this.handle_diff_comment_action(
                                wt_for_events.clone(),
                                action.clone(),
                                window,
                                cx,
                            ),
                        },
                    )
                    .detach();
                    self.git_views.insert(path.to_owned(), view);
                }
            }
            self.sync_vcs_comments(path, cx);
            cx.notify();
            return;
        }
        self.vcs_mode.insert(path.to_owned());
        let worktree = PathBuf::from(path);
        let resolver = PathResolver::default();
        let history = self.history.clone();
        let ratio = self.ai_panel_ratio;
        // A directory that changed hands between git and jj keeps no view
        // of what it was.
        match self.worktree_vcs(path) {
            VcsType::Git => self.jj_views.remove(path).map(drop),
            VcsType::Jj => self.git_views.remove(path).map(drop),
        };
        // Coming back to a view, what it shows may be stale.
        match self.worktree_vcs(path) {
            VcsType::Git => match self.git_views.get(path) {
                Some(view) => view.update(cx, |view, cx| view.refresh(cx)),
                None => {
                    let tool = Tool::new("git", self.config.git_path.clone(), resolver);
                    let width = self.git_list_width;
                    let session_source = SessionScopeSource {
                        history: history.clone(),
                        service: self.insights_service.clone(),
                        config: self.config.clone(),
                    };
                    let view = cx.new(|cx| {
                        let mut view = GitView::new(worktree, tool, Some(history), window, cx);
                        view.set_session_source(session_source);
                        if let Some(width) = width {
                            view.set_list_width(width);
                        }
                        if let Some(ratio) = ratio {
                            view.set_ai_panel_ratio(ratio);
                        }
                        view
                    });
                    let wt_for_events = path.to_owned();
                    cx.subscribe_in(
                        &view,
                        window,
                        move |this, _, event: &GitViewEvent, window, cx| match event {
                            GitViewEvent::OpenFile(file) => this.open_from_vcs(file, window, cx),
                            GitViewEvent::ListWidth(width) => {
                                this.git_list_width = Some(*width);
                                this.save_layout(cx);
                            }
                            GitViewEvent::AiPanelRatio(ratio) => {
                                this.ai_panel_ratio = Some(*ratio);
                                this.save_layout(cx);
                            }
                            GitViewEvent::Comment(action) => this.handle_diff_comment_action(
                                wt_for_events.clone(),
                                action.clone(),
                                window,
                                cx,
                            ),
                        },
                    )
                    .detach();
                    self.git_views.insert(path.to_owned(), view);
                }
            },
            VcsType::Jj => match self.jj_views.get(path) {
                Some(view) => view.update(cx, |view, cx| view.refresh(cx)),
                None => {
                    let tool = Tool::new("jj", self.config.jj_path.clone(), resolver);
                    let width = self.jj_list_width;
                    let session_source = SessionScopeSource {
                        history: history.clone(),
                        service: self.insights_service.clone(),
                        config: self.config.clone(),
                    };
                    let view = cx.new(|cx| {
                        let mut view = JjView::new(worktree, tool, Some(history), window, cx);
                        view.set_session_source(session_source);
                        if let Some(width) = width {
                            view.set_list_width(width);
                        }
                        if let Some(ratio) = ratio {
                            view.set_ai_panel_ratio(ratio);
                        }
                        view
                    });
                    let wt_for_events = path.to_owned();
                    cx.subscribe_in(
                        &view,
                        window,
                        move |this, _, event: &JjViewEvent, window, cx| match event {
                            JjViewEvent::OpenFile(file) => this.open_from_vcs(file, window, cx),
                            JjViewEvent::ListWidth(width) => {
                                this.jj_list_width = Some(*width);
                                this.save_layout(cx);
                            }
                            JjViewEvent::AiPanelRatio(ratio) => {
                                this.ai_panel_ratio = Some(*ratio);
                                this.save_layout(cx);
                            }
                            JjViewEvent::Comment(action) => this.handle_diff_comment_action(
                                wt_for_events.clone(),
                                action.clone(),
                                window,
                                cx,
                            ),
                        },
                    )
                    .detach();
                    self.jj_views.insert(path.to_owned(), view);
                }
            },
        }
        self.sync_vcs_comments(path, cx);
        cx.notify();
    }

    /// Show the VCS view for `path` and, for Git worktrees, switch it to the
    /// Since Trunk diff scope (used by the Compare Agent Runs view).
    pub(super) fn show_vcs_since_trunk(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_vcs_view(path, window, cx);
        if let Some(view) = self.git_views.get(path).cloned() {
            view.update(cx, |view, cx| {
                view.set_scope(tempest_core::pane::DiffScope::SinceTrunk, cx);
            });
        }
    }

    pub(super) fn refresh_vcs_view(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if let Some(view) = self.git_views.get(&path).cloned() {
            view.update(cx, |view, cx| view.refresh(cx));
        }
        if let Some(view) = self.jj_views.get(&path).cloned() {
            view.update(cx, |view, cx| view.refresh(cx));
        }
    }

    pub(super) fn render_vcs_view(&self, path: &str) -> AnyElement {
        match self.worktree_vcs(path) {
            VcsType::Git => self.git_views.get(path).cloned().map(IntoElement::into_any_element),
            VcsType::Jj => self.jj_views.get(path).cloned().map(IntoElement::into_any_element),
        }
        .unwrap_or_else(|| div().into_any_element())
    }
}
