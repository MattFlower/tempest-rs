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
use super::core::AppCore;
use crate::diff_comments_ui::SessionScopeSource;
use crate::host_fs::RemoteGit;
use crate::jj_view::{JjView, JjViewEvent};
use crate::vcs_view::{GitView, GitViewEvent};

impl AppCore {
    /// Which tool keeps a worktree's history.
    pub(super) fn worktree_vcs(&self, worktree_path: &str) -> VcsType {
        self.worktrees
            .values()
            .flatten()
            .find(|worktree| worktree.path == worktree_path)
            .and_then(|worktree| self.repos.iter().find(|repo| repo.path == worktree.repo_path))
            .map_or(VcsType::Git, |repo| repo.vcs_type)
    }
}

impl AppView {
    /// Which tool keeps a worktree's history.
    pub(super) fn worktree_vcs(&self, worktree_path: &str, cx: &gpui_kit::App) -> VcsType {
        self.core.read(cx).worktree_vcs(worktree_path)
    }

    pub(super) fn toggle_vcs_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if self.vcs_mode.remove(&path) {
            if self.core.read(cx).file_trees.contains_key(&path) {
                self.core.update(cx, |core, cx| core.read_file_badges(&path, cx));
            }
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.show_vcs_view(&path, window, cx);
    }

    /// Open a web URL or file link/path clicked in the AI Context panel inside
    /// a Git or jj view, leaving VCS mode first when opening in-app.
    pub(super) fn open_chat_link_from_vcs(
        &mut self,
        worktree: &str,
        link: tempest_core::file_links::ChatLink,
        open_externally: bool,
        builtin_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match link {
            tempest_core::file_links::ChatLink::Web(url) => {
                let Some(safe) = tempest_core::pr::checks::safe_http_url(&url) else {
                    return;
                };
                if open_externally {
                    cx.open_url(safe);
                } else {
                    if let Some(path) = self.selected.clone() {
                        self.vcs_mode.remove(&path);
                    }
                    self.open_in_browser_tab(safe, window, cx);
                }
            }
            tempest_core::file_links::ChatLink::File(file) => {
                self.open_clicked_file(
                    file,
                    vec![worktree.to_owned()],
                    None,
                    None,
                    false,
                    true,
                    builtin_only,
                    false,
                    window,
                    cx,
                );
            }
        }
    }

    /// Leave the VCS view to show a file from it in the editor.
    fn open_from_vcs(&mut self, file: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected.clone() {
            self.vcs_mode.remove(&path);
        }
        self.open_file(file, None, None, window, cx);
    }

    /// Leave the VCS view to show a local discard backup `.patch` file in the
    /// built-in editor (works for both local worktrees and SSH host folders).
    fn open_patch_from_vcs(
        &mut self,
        file: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.selected.clone() {
            self.vcs_mode.remove(&path);
        }
        let path_str = file.to_string_lossy().into_owned();
        self.open_file(&path_str, None, Some(tempest_core::pane::EditorType::BuiltIn), window, cx);
    }

    pub(super) fn show_vcs_view(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((machine, remote_path)) = hosts::parse_host_path(path) {
            let (host, width) = {
                let core = self.core.read(cx);
                (core.host.clone(), core.git_list_width)
            };
            let Some(host) = host else {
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
                    let remote_git = Arc::new(RemoteGit::new(
                        host.client().clone(),
                        machine.to_owned(),
                        remote_path.to_owned(),
                    ));
                    let worktree = path.to_owned();
                    let backups_dir = self.core.read(cx).paths.discard_backups_dir();
                    let view = cx.new(|cx| {
                        let mut view = GitView::new_on_host(worktree, remote_git, window, cx);
                        view.set_discard_backups_dir(backups_dir);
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
                            GitViewEvent::OpenChatLink { link, open_externally, builtin_only } => {
                                this.open_chat_link_from_vcs(
                                    &wt_for_events,
                                    link.clone(),
                                    *open_externally,
                                    *builtin_only,
                                    window,
                                    cx,
                                );
                            }
                            GitViewEvent::OpenPatchFile(file) => {
                                this.open_patch_from_vcs(file, window, cx)
                            }
                            GitViewEvent::ListWidth(width) => {
                                let w = *width;
                                this.core.update(cx, |core, cx| {
                                    core.git_list_width = Some(w);
                                    core.save_layout(cx);
                                });
                            }
                            GitViewEvent::AiPanelRatio(ratio) => {
                                let r = *ratio;
                                this.core.update(cx, |core, cx| {
                                    core.ai_panel_ratio = Some(r);
                                    core.save_layout(cx);
                                });
                            }
                            GitViewEvent::Comment(action) => this.handle_diff_comment_action(
                                wt_for_events.clone(),
                                action.clone(),
                                window,
                                cx,
                            ),
                            GitViewEvent::FilesChanged { paths, working_tree_modified } => {
                                this.on_git_files_changed(
                                    &wt_for_events,
                                    paths,
                                    *working_tree_modified,
                                    window,
                                    cx,
                                );
                            }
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
        let (history, ratio, config, git_list_width, jj_list_width, insights_service, vcs_type) = {
            let core = self.core.read(cx);
            (
                core.history.clone(),
                core.ai_panel_ratio,
                core.config.clone(),
                core.git_list_width,
                core.jj_list_width,
                core.insights_service.clone(),
                core.worktree_vcs(path),
            )
        };
        // A directory that changed hands between git and jj keeps no view
        // of what it was.
        match vcs_type {
            VcsType::Git => self.jj_views.remove(path).map(drop),
            VcsType::Jj => self.git_views.remove(path).map(drop),
        };
        // Coming back to a view, what it shows may be stale.
        match vcs_type {
            VcsType::Git => match self.git_views.get(path) {
                Some(view) => view.update(cx, |view, cx| view.refresh(cx)),
                None => {
                    let tool = Tool::new("git", config.git_path.clone(), resolver);
                    let width = git_list_width;
                    let session_source = SessionScopeSource {
                        history: history.clone(),
                        service: insights_service,
                        config,
                    };
                    let backups_dir = self.core.read(cx).paths.discard_backups_dir();
                    let view = cx.new(|cx| {
                        let mut view = GitView::new(worktree, tool, Some(history), window, cx);
                        view.set_session_source(session_source);
                        view.set_discard_backups_dir(backups_dir);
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
                            GitViewEvent::OpenChatLink { link, open_externally, builtin_only } => {
                                this.open_chat_link_from_vcs(
                                    &wt_for_events,
                                    link.clone(),
                                    *open_externally,
                                    *builtin_only,
                                    window,
                                    cx,
                                );
                            }
                            GitViewEvent::OpenPatchFile(file) => {
                                this.open_patch_from_vcs(file, window, cx)
                            }
                            GitViewEvent::ListWidth(width) => {
                                let w = *width;
                                this.core.update(cx, |core, cx| {
                                    core.git_list_width = Some(w);
                                    core.save_layout(cx);
                                });
                            }
                            GitViewEvent::AiPanelRatio(ratio) => {
                                let r = *ratio;
                                this.core.update(cx, |core, cx| {
                                    core.ai_panel_ratio = Some(r);
                                    core.save_layout(cx);
                                });
                            }
                            GitViewEvent::Comment(action) => this.handle_diff_comment_action(
                                wt_for_events.clone(),
                                action.clone(),
                                window,
                                cx,
                            ),
                            GitViewEvent::FilesChanged { paths, working_tree_modified } => {
                                this.on_git_files_changed(
                                    &wt_for_events,
                                    paths,
                                    *working_tree_modified,
                                    window,
                                    cx,
                                );
                            }
                        },
                    )
                    .detach();
                    self.git_views.insert(path.to_owned(), view);
                }
            },
            VcsType::Jj => match self.jj_views.get(path) {
                Some(view) => view.update(cx, |view, cx| view.refresh(cx)),
                None => {
                    let tool = Tool::new("jj", config.jj_path.clone(), resolver);
                    let width = jj_list_width;
                    let session_source = SessionScopeSource {
                        history: history.clone(),
                        service: insights_service,
                        config,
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
                            JjViewEvent::OpenChatLink { link, open_externally, builtin_only } => {
                                this.open_chat_link_from_vcs(
                                    &wt_for_events,
                                    link.clone(),
                                    *open_externally,
                                    *builtin_only,
                                    window,
                                    cx,
                                );
                            }
                            JjViewEvent::ListWidth(width) => {
                                let w = *width;
                                this.core.update(cx, |core, cx| {
                                    core.jj_list_width = Some(w);
                                    core.save_layout(cx);
                                });
                            }
                            JjViewEvent::AiPanelRatio(ratio) => {
                                let r = *ratio;
                                this.core.update(cx, |core, cx| {
                                    core.ai_panel_ratio = Some(r);
                                    core.save_layout(cx);
                                });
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

    pub(super) fn render_vcs_view(&self, path: &str, cx: &gpui_kit::App) -> AnyElement {
        match self.worktree_vcs(path, cx) {
            VcsType::Git => self.git_views.get(path).cloned().map(IntoElement::into_any_element),
            VcsType::Jj => self.jj_views.get(path).cloned().map(IntoElement::into_any_element),
        }
        .unwrap_or_else(|| div().into_any_element())
    }

    fn on_git_files_changed(
        &mut self,
        worktree: &str,
        rel_paths: &[String],
        working_tree_modified: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.core.read(cx).file_trees.contains_key(worktree) {
            self.core.update(cx, |core, cx| core.read_file_badges(worktree, cx));
        }
        let is_host = hosts::is_host_path(worktree);
        let full_targets: Vec<String> = rel_paths
            .iter()
            .map(|rel| {
                if is_host {
                    hosts::join_host_path(worktree, rel)
                } else {
                    PathBuf::from(worktree).join(rel).to_string_lossy().into_owned()
                }
            })
            .collect();
        let wt_prefix = format!("{}/", worktree.trim_end_matches('/'));
        let editors: Vec<_> = self.core.read(cx).editors.values().cloned().collect();
        for editor in editors {
            let editor_path = editor.read(cx).path().to_string_lossy().into_owned();
            let matches = if full_targets.is_empty() {
                editor_path.starts_with(&wt_prefix)
            } else {
                full_targets.iter().any(|target| target == &editor_path)
            };
            if matches {
                editor.update(cx, |editor, cx| {
                    editor.refresh_after_vcs_change(working_tree_modified, window, cx);
                });
            }
        }
    }

    pub(super) fn command_vcs_restore_discarded(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.selected.clone() else {
            self.notice =
                Some("Select a Git worktree first to restore discarded changes.".to_owned());
            cx.notify();
            return;
        };
        if !hosts::is_host_path(&path) && self.worktree_vcs(&path, cx) == VcsType::Jj {
            self.notice =
                Some("Restore Discarded Changes is only available in Git repositories.".to_owned());
            cx.notify();
            return;
        }
        self.show_vcs_view(&path, window, cx);
        if let Some(view) = self.git_views.get(&path).cloned() {
            view.update(cx, |view, cx| view.open_restore_backups(cx));
        }
    }

    pub(super) fn command_vcs_hunk(
        &mut self,
        command_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if !hosts::is_host_path(&path) && self.worktree_vcs(&path, cx) == VcsType::Jj {
            self.notice =
                Some("Per-hunk staging is only available in Git repositories.".to_owned());
            cx.notify();
            return;
        }
        let was_visible = self.vcs_mode.contains(&path);
        if !was_visible {
            self.show_vcs_view(&path, window, cx);
            // Never stage, unstage, or discard a stale cached hunk while the
            // Git view was hidden; bring the Git view into focus first so the
            // user can see the refreshed diff before mutating it.
            if !matches!(command_id, "vcs.next-hunk" | "vcs.prev-hunk") {
                return;
            }
        }
        let Some(view) = self.git_views.get(&path).cloned() else {
            return;
        };
        view.update(cx, |view, cx| match command_id {
            "vcs.stage-hunk" => view.stage_hunk_command(window, cx),
            "vcs.unstage-hunk" => view.unstage_hunk_command(window, cx),
            "vcs.discard-hunk" => view.discard_hunk_command(window, cx),
            "vcs.stage-lines" => view.stage_lines_command(window, cx),
            "vcs.unstage-lines" => view.unstage_lines_command(window, cx),
            "vcs.discard-lines" => view.discard_lines_command(window, cx),
            "vcs.next-hunk" => view.step_hunk_command(1, cx),
            "vcs.prev-hunk" => view.step_hunk_command(-1, cx),
            _ => {}
        });
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use tempest_core::commands::{KeyOutcome, KeybindingOverrides, Keymap, get_command};

    use super::AppView;
    use crate::app_view::AVAILABLE_COMMANDS;
    use crate::app_view::test_support::{app_on_repo, eventually, git};
    use crate::vcs_view::GitView;

    fn click(cx: &mut VisualTestContext, selector: &'static str, modifiers: Modifiers) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("expected element {selector:?} to be rendered"));
        cx.simulate_click(bounds.center(), modifiers);
    }

    fn open_git_view(
        view: &Entity<AppView>,
        worktree: &str,
        cx: &mut VisualTestContext,
    ) -> Entity<GitView> {
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| app.git_views.get(worktree).unwrap().clone())
    }

    fn numbered(count: usize) -> String {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    #[test]
    fn hunk_commands_are_registered_available_and_rebindable() {
        let defaults = [
            ("vcs.stage-hunk", "cmd+alt+s"),
            ("vcs.unstage-hunk", "cmd+alt+u"),
            ("vcs.discard-hunk", "cmd+alt+backspace"),
            ("vcs.stage-lines", "cmd+alt+shift+s"),
            ("vcs.unstage-lines", "cmd+alt+shift+u"),
            ("vcs.discard-lines", "cmd+alt+shift+backspace"),
            ("vcs.next-hunk", "cmd+alt+down"),
            ("vcs.prev-hunk", "cmd+alt+up"),
        ];
        let mut keymap = Keymap::new(None);
        for (id, stroke) in defaults {
            let cmd = get_command(id).unwrap_or_else(|| panic!("missing command {id}"));
            assert_eq!(cmd.default_keybinding, Some(stroke));
            assert!(AVAILABLE_COMMANDS.contains(&id), "{id} not in AVAILABLE_COMMANDS");
            assert_eq!(keymap.press(stroke), KeyOutcome::Run(id));
        }
        let mut overrides = KeybindingOverrides::new();
        overrides.insert("vcs.stage-hunk".into(), Some("cmd+shift+y".into()));
        let mut custom = Keymap::new(Some(&overrides));
        assert_eq!(custom.press("cmd+alt+s"), KeyOutcome::Unbound);
        assert_eq!(custom.press("cmd+shift+y"), KeyOutcome::Run("vcs.stage-hunk"));
    }

    #[gpui_kit::test]
    fn hunk_buttons_work_in_unified_and_split_layouts_and_commands_act_on_active_hunk(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let base = numbered(25);
        std::fs::write(scratch.repo.join("notes.txt"), &base).unwrap();
        git(&scratch.repo, &["add", "notes.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "numbered"]);

        let edited =
            base.replace("line 2\n", "line TWO\n").replace("line 22\n", "line TWENTY-TWO\n");
        std::fs::write(scratch.repo.join("notes.txt"), &edited).unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed in working changes", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });

        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "two hunks loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_loaded_path_for_test() == Some("notes.txt") && gv.hunk_count_for_test() == 2
            })
        });

        // Unified mode shows Stage Hunk and Discard Hunk buttons on both hunk headers.
        assert!(cx.debug_bounds("hunk-stage-0").is_some());
        assert!(cx.debug_bounds("hunk-discard-0").is_some());
        assert!(cx.debug_bounds("hunk-stage-1").is_some());
        assert!(cx.debug_bounds("hunk-discard-1").is_some());

        // Step to hunk 1 via `vcs.next-hunk` command and stage it via `vcs.stage-hunk`!
        view.update_in(cx, |app, window, cx| app.run_command("vcs.next-hunk", window, cx));
        cx.run_until_parked();
        assert_eq!(git_view.read_with(cx, |gv, _| gv.active_hunk_for_test()), 1);

        view.update_in(cx, |app, window, cx| app.run_command("vcs.stage-hunk", window, cx));
        eventually(cx, "hunk 1 staged leaving 1 unstaged hunk and 1 staged entry", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("notes.txt", true)
                    && gv.has_status_file_for_test("notes.txt", false)
                    && gv.hunk_count_for_test() == 1
            })
        });
        // Active hunk clamped cleanly to the remaining hunk (0).
        assert_eq!(git_view.read_with(cx, |gv, _| gv.active_hunk_for_test()), 0);

        // Switch to Split layout: buttons must render on the hunk header there too!
        git_view.update(cx, |gv, cx| gv.set_side_by_side_for_test(true, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("hunk-stage-0").is_some());
        assert!(cx.debug_bounds("hunk-discard-0").is_some());

        // Select the staged entry in Split mode and click Unstage Hunk!
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", true, cx));
        eventually(cx, "staged diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_loaded_path_for_test() == Some("notes.txt")
                    && gv.diff_scope_key_for_test() == "staged"
                    && gv.hunk_count_for_test() == 1
            })
        });
        assert!(cx.debug_bounds("hunk-unstage-0").is_some());
        assert!(cx.debug_bounds("hunk-stage-0").is_none());
        click(cx, "hunk-unstage-0", Modifiers::none());

        eventually(cx, "staged entry cleared after unstaging its only hunk", |cx| {
            git_view.read_with(cx, |gv, _| {
                !gv.has_status_file_for_test("notes.txt", true)
                    && gv.has_status_file_for_test("notes.txt", false)
            })
        });
    }

    #[gpui_kit::test]
    fn line_selection_discard_prompt_backup_stale_refusal_binary_and_editor_markers(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "ctx1\nold1\nold2\nctx2\n").unwrap();
        git(&scratch.repo, &["add", "notes.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(scratch.repo.join("notes.txt"), "ctx1\nnew1\nnew2\nctx2\n").unwrap();

        // Open notes.txt in a built-in editor tab first so we can verify its
        // buffer and line-change markers follow a discard in the Git view.
        let notes_full = scratch.repo.join("notes.txt").to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.open_file(&notes_full, None, None, window, cx);
        });
        eventually(cx, "editor loaded with line-change markers", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .values()
                    .any(|ed| ed.read(cx).is_ready() && !ed.read(cx).line_changes().is_empty())
            })
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.hunk_count_for_test() == 1)
        });

        // Select ONLY line_index 1 (-old1) and line_index 3 (+new1) via Cmd-click.
        click(cx, "hunk-line-0-1", Modifiers::none());
        cx.run_until_parked();
        click(cx, "hunk-line-0-3", Modifiers::command());
        cx.run_until_parked();
        assert_eq!(
            git_view.read_with(cx, |gv, _| gv
                .selected_lines_for_test()
                .iter()
                .copied()
                .collect::<Vec<_>>()),
            vec![1, 3]
        );
        assert!(cx.debug_bounds("hunk-stage-lines-0").is_some());
        assert!(cx.debug_bounds("hunk-discard-lines-0").is_some());

        // Cancel discard prompt first -> file stays untouched and no backup is written.
        click(cx, "hunk-discard-lines-0", Modifiers::none());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(scratch.repo.join("notes.txt")).unwrap(),
            "ctx1\nnew1\nnew2\nctx2\n"
        );

        // Confirm discard of selected lines -> disk reverts old1/new1, backup saved,
        // and open editor reloads & updates its line-change markers!
        click(cx, "hunk-discard-lines-0", Modifiers::none());
        cx.simulate_prompt_answer("Discard");
        eventually(cx, "discard applied and backup reported in toast", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.toast_for_test().is_some_and(|(t, err)| !err && t.contains("Backup saved to"))
            })
        });
        assert_eq!(
            std::fs::read_to_string(scratch.repo.join("notes.txt")).unwrap(),
            "ctx1\nold1\nnew2\nctx2\n"
        );
        let backups_dir = scratch.config.join("discard-backups");
        let backup_count = std::fs::read_dir(&backups_dir).unwrap().count();
        assert_eq!(backup_count, 1);

        // Verify the open editor picked up the discarded text and refreshed markers!
        eventually(cx, "open editor reloaded discarded content", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).editors.values().any(|ed| {
                    ed.read(cx).text(cx) == "ctx1\nold1\nnew2\nctx2\n"
                        && ed.read(cx).line_changes().len() == 1
                })
            })
        });

        // Stale-diff refusal: modify notes.txt externally, then try vcs.stage-hunk.
        std::fs::write(scratch.repo.join("notes.txt"), "ctx1\nEXTERNAL\nnew2\nctx2\n").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("vcs.stage-hunk", window, cx));
        eventually(cx, "stale diff refused with toast", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.toast_for_test()
                    .is_some_and(|(t, err)| err && t.contains("changed since this diff"))
            })
        });
        assert!(!git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", true)));

        // Binary file: whole-file only notice and refusal on hunk command.
        std::fs::write(scratch.repo.join("bin.dat"), [0u8, 1, 2, 255, 0, 3]).unwrap();
        git_view.update(cx, |gv, cx| gv.refresh(cx));
        eventually(cx, "bin.dat listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("bin.dat", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("bin.dat", false, cx));
        eventually(cx, "bin.dat loaded as binary", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().and_then(|d| d.patch.as_ref()).is_some_and(|p| p.is_binary)
            })
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.stage-hunk", window, cx));
        cx.run_until_parked();
        assert!(git_view.read_with(cx, |gv, _| {
            gv.toast_for_test().is_some_and(|(t, err)| err && t.contains("Binary files"))
        }));
    }

    #[gpui_kit::test]
    fn split_mode_line_selection_commands_and_comments_coexist(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "ctx1\nold1\nold2\nctx2\n").unwrap();
        git(&scratch.repo, &["add", "notes.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(scratch.repo.join("notes.txt"), "ctx1\nnew1\nnew2\nctx2\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| {
            gv.set_side_by_side_for_test(true, cx);
            gv.select_file_for_test("notes.txt", false, cx);
        });
        eventually(cx, "notes.txt split diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.hunk_count_for_test() == 1)
        });

        // Click left (Removed old1) and Cmd-click right (Added new1) on split row 1,
        // then run `vcs.stage-lines` command.
        click(cx, "hunk-split-left-0-1", Modifiers::none());
        cx.run_until_parked();
        click(cx, "hunk-split-right-0-1", Modifiers::command());
        cx.run_until_parked();
        assert_eq!(git_view.read_with(cx, |gv, _| gv.selected_lines_for_test().len()), 2);

        view.update_in(cx, |app, window, cx| app.run_command("vcs.stage-lines", window, cx));
        eventually(cx, "selected split lines staged", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", true))
        });

        // Clicking the `+` comment gutter still opens a diff comment composer without interference.
        click(cx, "local-add-1-RIGHT", Modifiers::none());
        cx.run_until_parked();
        assert!(
            git_view.read_with(cx, |gv, _| {
                gv.comments_for_test().active_composer_range().is_some()
            })
        );

        // Switch to staged view, select lines in split mode, and run `vcs.unstage-lines`.
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", true, cx));
        eventually(cx, "staged split diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_scope_key_for_test() == "staged" && gv.hunk_count_for_test() == 1
            })
        });
        click(cx, "hunk-split-right-0-1", Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("hunk-unstage-lines-0").is_some());
        view.update_in(cx, |app, window, cx| app.run_command("vcs.unstage-lines", window, cx));
        eventually(cx, "selected staged line unstaged", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.toast_for_test().is_some_and(|(t, err)| !err && t.contains("Unstaged 1 line"))
            })
        });
    }

    #[gpui_kit::test]
    fn hunk_selection_resets_on_file_switch_and_preserves_on_identical_refresh(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let base_a: String = (1..=30).map(|i| format!("a{i}\n")).collect();
        let base_b: String = (1..=30).map(|i| format!("b{i}\n")).collect();
        std::fs::write(scratch.repo.join("a.txt"), &base_a).unwrap();
        std::fs::write(scratch.repo.join("b.txt"), &base_b).unwrap();
        git(&scratch.repo, &["add", "a.txt", "b.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "base"]);

        let mod_a = base_a.replace("a2\n", "A2\n").replace("a28\n", "A28\n");
        let mod_b = base_b.replace("b2\n", "B2\n").replace("b28\n", "B28\n");
        std::fs::write(scratch.repo.join("a.txt"), mod_a).unwrap();
        std::fs::write(scratch.repo.join("b.txt"), mod_b).unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "a.txt and b.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("a.txt", false)
                    && gv.has_status_file_for_test("b.txt", false)
            })
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("a.txt", false, cx));
        eventually(cx, "a.txt 2 hunks loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.hunk_count_for_test() == 2)
        });

        // Advance to hunk 1 and select a line in hunk 1.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.next-hunk", window, cx));
        cx.run_until_parked();
        assert_eq!(git_view.read_with(cx, |gv, _| gv.active_hunk_for_test()), 1);
        click(cx, "hunk-line-1-3", Modifiers::none());
        cx.run_until_parked();
        assert_eq!(git_view.read_with(cx, |gv, _| gv.selected_lines_for_test().len()), 1);

        // Identical refresh preserves active_hunk AND selected_lines.
        git_view.update(cx, |gv, cx| gv.refresh(cx));
        cx.run_until_parked();
        assert_eq!(git_view.read_with(cx, |gv, _| gv.active_hunk_for_test()), 1);
        assert_eq!(git_view.read_with(cx, |gv, _| gv.selected_lines_for_test().len()), 1);

        // Switching to b.txt resets active_hunk to 0 and clears selected_lines.
        git_view.update(cx, |gv, cx| gv.select_file_for_test("b.txt", false, cx));
        eventually(cx, "b.txt loaded with reset hunk", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_some_and(|d| d.path == "b.txt")
                    && gv.hunk_count_for_test() == 2
            })
        });
        assert_eq!(git_view.read_with(cx, |gv, _| gv.active_hunk_for_test()), 0);
        assert!(git_view.read_with(cx, |gv, _| gv.selected_lines_for_test().is_empty()));

        // Open an untracked file in an editor, discard it wholesale in Git view,
        // and confirm the clean editor flags `changed_on_disk` + `dirty` instead
        // of silently showing stale clean text.
        let unt_path = scratch.repo.join("scratch.txt");
        std::fs::write(&unt_path, "draft line 1\ndraft line 2\n").unwrap();
        let unt_str = unt_path.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| app.open_file(&unt_str, None, None, window, cx));
        eventually(cx, "editor ready on untracked file", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .values()
                    .any(|ed| ed.read(cx).text(cx) == "draft line 1\ndraft line 2\n")
            })
        });
        git_view.update(cx, |gv, cx| gv.refresh(cx));
        eventually(cx, "scratch.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("scratch.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("scratch.txt", false, cx));
        eventually(cx, "scratch.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_some_and(|d| d.path == "scratch.txt")
                    && gv.hunk_count_for_test() == 1
            })
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.discard-hunk", window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Discard");
        eventually(cx, "untracked file discarded on disk", |cx| {
            !unt_path.exists()
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).editors.values().any(|ed| {
                        let e = ed.read(cx);
                        e.path() == unt_path && e.has_conflict_for_test() && e.is_dirty()
                    })
                })
        });

        // Also cover a dirty editor open on a second untracked file discarded wholesale:
        // its unsaved edits stay intact and `changed_on_disk` is flagged.
        let dirty_path = scratch.repo.join("dirty_scratch.txt");
        std::fs::write(&dirty_path, "initial\n").unwrap();
        let dirty_str = dirty_path.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| app.open_file(&dirty_str, None, None, window, cx));
        eventually(cx, "editor ready on dirty_scratch.txt", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .values()
                    .any(|ed| ed.read(cx).path() == dirty_path && ed.read(cx).is_ready())
            })
        });
        let dirty_ed = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .editors
                .values()
                .find(|ed| ed.read(cx).path() == dirty_path)
                .cloned()
                .unwrap()
        });
        dirty_ed.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("unsaved local edits\n", window, cx);
        });
        git_view.update(cx, |gv, cx| gv.refresh(cx));
        eventually(cx, "dirty_scratch.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("dirty_scratch.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("dirty_scratch.txt", false, cx));
        eventually(cx, "dirty_scratch.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_some_and(|d| d.path == "dirty_scratch.txt")
                    && gv.hunk_count_for_test() == 1
            })
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.discard-hunk", window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Discard");
        eventually(cx, "dirty untracked file discarded while preserving unsaved edits", |cx| {
            !dirty_path.exists()
                && dirty_ed.read_with(cx, |ed, cx| {
                    ed.has_conflict_for_test()
                        && ed.is_dirty()
                        && ed.text(cx) == "unsaved local edits\n"
                })
        });
    }

    #[gpui_kit::test]
    fn hunk_mutation_command_while_git_view_hidden_opens_view_without_mutating(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("a.txt"), "one\ntwo\n").unwrap();
        git(&scratch.repo, &["add", "a.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(scratch.repo.join("a.txt"), "one\nTWO\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "a.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("a.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("a.txt", false, cx));
        eventually(cx, "a.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.hunk_count_for_test() == 1)
        });

        // Leave Git view so it is hidden behind the workspace pane.
        view.update_in(cx, |app, window, cx| app.run_command("terminal-view", window, cx));
        cx.run_until_parked();

        // First `vcs.stage-hunk` while hidden only opens Git view — must NOT stage!
        view.update_in(cx, |app, window, cx| app.run_command("vcs.stage-hunk", window, cx));
        cx.run_until_parked();
        assert!(!git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("a.txt", true)));

        // Second `vcs.stage-hunk` once Git view is visible stages the hunk.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.stage-hunk", window, cx));
        eventually(cx, "a.txt staged once visible", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("a.txt", true))
        });
    }

    #[gpui_kit::test]
    fn discard_undo_toast_and_restore_modal_round_trip_and_stale_refusal(cx: &mut TestAppContext) {
        assert!(get_command("vcs.restore-discarded").is_some());
        assert!(AVAILABLE_COMMANDS.contains(&"vcs.restore-discarded"));

        let (scratch, view, cx) = app_on_repo(cx);
        let file_path = scratch.repo.join("notes.txt");
        std::fs::write(&file_path, "one\ntwo\nthree\nfour\n").unwrap();
        git(&scratch.repo, &["add", "notes.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(&file_path, "one\nTWO_EDIT\nthree\nfour\n").unwrap();

        // Open notes.txt in the built-in editor so we verify reload on restore.
        let file_str = file_path.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.open_file(
                &file_str,
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        eventually(cx, "editor ready on notes.txt", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .values()
                    .any(|ed| ed.read(cx).path() == file_path && ed.read(cx).is_ready())
            })
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.hunk_count_for_test() == 1)
        });

        // 1. Discard hunk -> toast appears WITH Undo; clicking Undo restores
        //    both disk and the open editor buffer, and marks backup restored.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.discard-hunk", window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Discard");
        eventually(cx, "discarded with Undo toast", |cx| {
            std::fs::read_to_string(&file_path).unwrap() == "one\ntwo\nthree\nfour\n"
                && git_view.read_with(cx, |gv, _| gv.toast_has_undo_for_test())
        });
        cx.run_until_parked();
        click(cx, "git-toast-undo", Modifiers::default());
        eventually(cx, "Undo restored working tree and reloaded open editor", |cx| {
            std::fs::read_to_string(&file_path).unwrap() == "one\nTWO_EDIT\nthree\nfour\n"
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).editors.values().any(|ed| {
                        let e = ed.read(cx);
                        e.path() == file_path && e.text(cx) == "one\nTWO_EDIT\nthree\nfour\n"
                    })
                })
        });

        // 2. Discard again, leave Git view, then open Restore Discarded Changes
        //    from the command palette (`vcs.restore-discarded`) and restore via modal.
        eventually(cx, "notes.txt re-listed after Undo", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("notes.txt", false) && gv.hunk_count_for_test() == 1
            })
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.discard-hunk", window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Discard");
        eventually(cx, "second discard completed", |_cx| {
            std::fs::read_to_string(&file_path).unwrap() == "one\ntwo\nthree\nfour\n"
        });

        view.update_in(cx, |app, window, cx| app.run_command("terminal-view", window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            app.run_command("vcs.restore-discarded", window, cx);
        });
        eventually(cx, "restore modal loaded newest-first backups", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.restore_modal_open_for_test() && gv.restore_modal_backups_for_test().len() == 2
            })
        });
        let backups = git_view.read_with(cx, |gv, _| gv.restore_modal_backups_for_test());
        assert!(backups[0].restored_at_ms.is_none(), "newest backup should not be restored yet");
        assert!(
            backups[1].restored_at_ms.is_some(),
            "earlier undone backup must remain listed and marked restored"
        );

        cx.run_until_parked();
        click(cx, "restore-apply-btn", Modifiers::default());
        eventually(cx, "modal restore put changes back on disk", |cx| {
            std::fs::read_to_string(&file_path).unwrap() == "one\nTWO_EDIT\nthree\nfour\n"
                && !git_view.read_with(cx, |gv, _| gv.restore_modal_open_for_test())
        });

        // 3. Stale-backup refusal in modal: overwrite file with conflicting newer
        //    edits, try to restore an old backup -> refused with clear message,
        //    newer edits untouched, and Open Patch File opens the patch in editor.
        std::fs::write(&file_path, "one\nCONFLICTING_NEWER_WORK\nthree\nfour\n").unwrap();
        view.update_in(cx, |app, window, cx| {
            app.run_command("vcs.restore-discarded", window, cx);
        });
        eventually(cx, "restore modal reopened", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.restore_modal_open_for_test() && gv.restore_modal_backups_for_test().len() == 2
            })
        });
        // While the Restore modal is open, Git shortcuts (`cmd-alt-s` = Stage Hunk)
        // must be consumed by the modal and NOT mutate the underlying diff!
        cx.simulate_keystrokes("cmd-alt-s");
        cx.run_until_parked();
        assert!(
            git_view.read_with(cx, |gv, _| gv.restore_modal_open_for_test()),
            "modal must stay open on non-Escape keystrokes"
        );
        assert!(
            !git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", true)),
            "cmd-alt-s while Restore modal is open must NOT stage the underlying hunk"
        );
        cx.run_until_parked();
        click(cx, "restore-apply-btn", Modifiers::default());
        eventually(cx, "stale restore refused with inline error", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.restore_modal_error_for_test()
                    .is_some_and(|e| e.contains("no longer applies cleanly"))
            })
        });
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "one\nCONFLICTING_NEWER_WORK\nthree\nfour\n",
            "refused restore must not modify newer edits on disk"
        );
        cx.run_until_parked();
        click(cx, "restore-open-patch-error", Modifiers::default());
        eventually(cx, "Open Patch File opened backup in built-in editor", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).editors.values().any(|ed| {
                    ed.read(cx).path().extension().and_then(|e| e.to_str()) == Some("patch")
                })
            })
        });
    }
}
