//! Chat History tabs, tabs of which one is enough, and the Session panel.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::hosts;
use tempest_core::pane::{EditorType, PaneTab, default_omlx_tab, default_worktree_tab};
use tempest_core::types::PaneTabKind;
use tempest_history::ProviderId;

use super::AppView;
use super::core::AppCore;
use crate::editor_view::SessionBaselineContext;
use crate::history_view::{HistoryView, HistoryViewEvent};
use crate::host_fs::{HostFs, RemoteGit};
use crate::session_panel::{SessionPanel, SessionPanelEvent, Target};
use tempest_history::insights::remote::{HostSession, HostWork};
use tempest_history::insights::service::{AgentKind, Request};

/// A path in a session's transcript as this app names it: one of a session
/// on a host is on that host, whatever it says.
fn session_path(worktree: &str, path: &str) -> Option<String> {
    match hosts::parse_host_path(worktree) {
        Some((machine, _)) => hosts::host_path(machine, path),
        None => Some(path.to_owned()),
    }
}

impl AppCore {
    /// Reads the sessions of the host a worktree is on.
    pub(super) fn host_session(&self, worktree: &str) -> Option<HostSession> {
        let (machine, folder) = hosts::parse_host_path(worktree)?;
        let client = self.host.as_ref()?.client().clone();
        let files = HostFs::new(client.clone(), machine);
        let git = RemoteGit::new(client, machine, folder);
        Some(HostSession {
            machine: machine.to_owned(),
            service: self.remote_insights.clone(),
            run: Arc::new(move |script, args| files.run_script(script, args)),
            work: Arc::new(move || {
                let (branch, diff) = git.branch_and_changes()?;
                Ok(HostWork { branch, diff })
            }),
        })
    }

    /// What an editor needs to mark a session's changes.
    pub(super) fn session_baseline(&self, request: Request) -> SessionBaselineContext {
        SessionBaselineContext {
            host: self.host_session(&request.workspace_path),
            history: self.history.clone(),
            service: self.insights_service.clone(),
            request,
        }
    }
}

impl AppView {
    /// The button that shows and hides the Session panel.
    pub(super) fn session_panel_button(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let (icon, tooltip) = if self.session_panel_visible {
            (IconName::PanelRightClose, "Hide Session Panel")
        } else {
            (IconName::PanelRightOpen, "Show Session Panel")
        };
        let toggle =
            cx.listener(|this, _, window, cx| this.run_command("session-panel.toggle", window, cx));
        gpui_kit::div()
            .debug_selector(move || id.to_owned())
            .child(Button::new(id).ghost().xsmall().icon(icon).tooltip(tooltip).on_click(toggle))
    }

    /// Show the worktree's tab of this kind, opening one if there is none.
    pub(super) fn show_single_tab(
        &mut self,
        kind: PaneTabKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.current_tree(cx).and_then(|(_, tree)| {
            tree.all_panes().into_iter().find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| tab.kind == kind)?;
                Some((pane.id.clone(), tab.id.clone()))
            })
        });
        match existing {
            Some((pane_id, tab_id)) => self.select_tab(&pane_id, &tab_id, window, cx),
            None => {
                if let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) {
                    self.add_tab(&pane_id, default_worktree_tab(Some(kind)), window, cx);
                }
            }
        }
    }

    /// Make a history view for each open history tab, drop closed ones, and
    /// keep every open view on the selected worktree.
    pub(super) fn sync_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.core.update(cx, |core, _| {
            let open_ids: Vec<String> = core
                .all_trees()
                .into_iter()
                .flat_map(|(_, tree)| tree.all_panes())
                .flat_map(|pane| pane.tabs.iter())
                .filter(|tab| tab.kind == PaneTabKind::HistoryViewer)
                .map(|tab| tab.id.clone())
                .collect();
            core.history_views.retain(|id, _| open_ids.iter().any(|open| open == id));
        });
        let visible_ids: Vec<String> = self
            .current_tree(cx)
            .into_iter()
            .flat_map(|(_, tree)| tree.all_panes())
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| tab.kind == PaneTabKind::HistoryViewer)
            .map(|tab| tab.id.clone())
            .collect();
        let worktree = self.selected.clone();
        for tab_id in visible_ids {
            let existing = self.core.read(cx).history_views.get(&tab_id).cloned();
            if let Some(view) = existing {
                view.update(cx, |view, cx| view.set_worktree(worktree.clone(), cx));
            } else {
                let history = self.core.read(cx).history.clone();
                let view = cx.new(|cx| HistoryView::new(history, worktree.clone(), window, cx));
                let tab_for_resume = tab_id.clone();
                self.core.update(cx, |core, core_cx| {
                    core_cx
                        .subscribe(&view, move |core, _, event: &HistoryViewEvent, cx| {
                            let target = core
                                .window_for_tab(&tab_for_resume)
                                .or_else(|| core.active_or_first_window())
                                .map(|w| (w.handle, w.view.clone()));
                            match event {
                                HistoryViewEvent::Resume(provider, id) => {
                                    let (provider, id) = (*provider, id.clone());
                                    if let Some((handle, view)) = target {
                                        cx.defer(move |cx| {
                                            let _ = handle.update(cx, |_, window, cx| {
                                                let _ = view.update(cx, |app, cx| {
                                                    app.resume_session(provider, id, window, cx)
                                                });
                                            });
                                        });
                                    }
                                }
                                HistoryViewEvent::OpenLink {
                                    link,
                                    session_cwd,
                                    open_externally,
                                    builtin_only,
                                } => {
                                    let link = link.clone();
                                    let session_cwd = session_cwd.clone();
                                    let open_externally = *open_externally;
                                    let builtin_only = *builtin_only;
                                    let source_tab = tab_for_resume.clone();
                                    match link {
                                        tempest_core::file_links::ChatLink::Web(url) => {
                                            let Some(safe) =
                                                tempest_core::pr::checks::safe_http_url(&url)
                                            else {
                                                return;
                                            };
                                            if open_externally {
                                                cx.open_url(safe);
                                            } else if let Some((handle, view)) = target {
                                                let safe = safe.to_owned();
                                                cx.defer(move |cx| {
                                                    let _ = handle.update(cx, |_, window, cx| {
                                                        let _ = view.update(cx, |app, cx| {
                                                            app.open_in_browser_tab(
                                                                &safe, window, cx,
                                                            );
                                                        });
                                                    });
                                                });
                                            } else {
                                                cx.open_url(safe);
                                            }
                                        }
                                        tempest_core::file_links::ChatLink::File(file) => {
                                            if let Some((handle, view)) = target {
                                                let roots: Vec<String> = session_cwd
                                                    .into_iter()
                                                    .filter(|c| !c.is_empty())
                                                    .collect();
                                                cx.defer(move |cx| {
                                                    let _ = handle.update(cx, |_, window, cx| {
                                                        let _ = view.update(cx, |app, cx| {
                                                            app.open_clicked_file(
                                                                file,
                                                                roots,
                                                                None,
                                                                Some(source_tab),
                                                                false,
                                                                false,
                                                                builtin_only,
                                                                false,
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    });
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        })
                        .detach();
                    core.history_views.insert(tab_id, view);
                });
            }
        }
    }

    /// Continue a past session in a new tab of the pane in front.
    pub(super) fn resume_session(
        &mut self,
        provider: ProviderId,
        session: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_cloud().is_some() {
            // A tab here only ever shows the cloud session.
            self.notice.set("Select a worktree on this Mac to resume this session in.".to_owned());
            return cx.notify();
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            return;
        };
        let (kind, label) = match provider {
            ProviderId::Claude => (PaneTabKind::Claude, "Claude"),
            ProviderId::Codex => (PaneTabKind::Codex, "Codex"),
            ProviderId::Pi => (PaneTabKind::Pi, "Pi"),
            ProviderId::Antigravity => (PaneTabKind::Antigravity, "Antigravity"),
            ProviderId::Vibe => (PaneTabKind::Vibe, "Mistral Vibe"),
        };
        let use_omlx = kind.supports_omlx() && self.core.read(cx).is_omlx_session(kind, &session);
        let mut tab = if use_omlx {
            default_omlx_tab(kind)
        } else {
            let mut tab = PaneTab::new(kind, label);
            tab.terminal_id = default_worktree_tab(Some(kind)).terminal_id;
            tab
        };
        tab.session_id = Some(session);
        tab.resume = true;
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// The agent tab the Session panel is about: the one in front if it
    /// is an agent's, else the one it was last about, else the first.
    fn session_panel_target(&mut self, cx: &gpui_kit::App) -> Option<Target> {
        let agent_kind = |kind: PaneTabKind| match kind {
            PaneTabKind::Claude => Some(AgentKind::Claude),
            PaneTabKind::Codex => Some(AgentKind::Codex),
            PaneTabKind::Pi => Some(AgentKind::Pi),
            PaneTabKind::Antigravity => Some(AgentKind::Antigravity),
            PaneTabKind::Vibe => Some(AgentKind::Vibe),
            _ => None,
        };
        let (path, browser_urls, chosen_tab) = {
            let (path, tree) = self.current_tree(cx)?;
            let path = path.to_owned();
            let browser_urls = tree.browser_urls();
            let agents: Vec<&PaneTab> = tree
                .all_panes()
                .into_iter()
                .flat_map(|pane| &pane.tabs)
                .filter(|tab| agent_kind(tab.kind).is_some())
                .collect();
            let in_front = self
                .current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .map(|tab| tab.id.as_str());
            let last = self.session_panel_tabs.get(&path).map(String::as_str);
            let tab = agents
                .iter()
                .find(|tab| Some(tab.id.as_str()) == in_front)
                .or_else(|| agents.iter().find(|tab| Some(tab.id.as_str()) == last))
                .or(agents.first())
                .copied()
                .cloned();
            (path, browser_urls, tab)
        };
        let core = self.core.read(cx);
        let tab = chosen_tab.as_ref();
        // Without an agent the panel is about the worktree alone.
        let target = Target {
            request: Request {
                workspace_path: path.clone(),
                agent_kind: tab.and_then(|tab| agent_kind(tab.kind)),
                session_id: tab.and_then(|tab| tab.session_id.clone()),
            },
            label: match tab {
                Some(tab) => tab.label.clone(),
                None => path.rsplit('/').next().unwrap_or(&path).to_owned(),
            },
            pr_url: core.worktree_pr_state(&path).map(|pr| super::pr_watch::pr_key(&pr.pr_url)),
            issue: core.issue_links.get(&path).cloned(),
            branch: core.sidebar_info.get(&path).and_then(|info| info.bookmark_name.clone()),
            diff: core.sidebar_info.get(&path).and_then(|info| info.diff_stats),
            statuses: core
                .pr_statuses
                .iter()
                .filter_map(|(url, (_, detail))| Some((url.clone(), detail.clone()?)))
                .collect(),
            watches: core.pr_watch.prs.clone(),
            browser_urls,
        };
        if let Some(tab_id) = tab.map(|tab| tab.id.clone()) {
            self.session_panel_tabs.insert(path, tab_id);
        }
        Some(target)
    }

    /// The terminal of the agent tab the Session panel is about, if any.
    pub(super) fn session_panel_agent_terminal(&self, cx: &gpui_kit::App) -> Option<String> {
        let (path, tree) = self.current_tree(cx)?;
        let tab_id = self.session_panel_tabs.get(path)?;
        tree.all_panes()
            .into_iter()
            .flat_map(|pane| &pane.tabs)
            .find(|tab| &tab.id == tab_id)
            .and_then(|tab| tab.terminal_id.clone())
    }

    /// Make the Session panel when it is first shown, and keep it on the
    /// agent in front.
    pub(super) fn sync_session_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Not for a cloud session, which has no folder to read it in, nor while PR Review
        // or the Worktree Manager covers it.
        if !self.session_panel_visible
            || self.is_window_covered()
            || self.selected_cloud().is_some()
        {
            if let Some(panel) = &self.session_panel {
                panel.update(cx, |panel, _| panel.hide());
            }
            return;
        }
        self.refresh_pr_detail(cx);
        let target = self.session_panel_target(cx);
        let panel = match &self.session_panel {
            Some(panel) => panel.clone(),
            None => {
                let (history, service, paths) = {
                    let core = self.core.read(cx);
                    (core.history.clone(), core.insights_service.clone(), core.paths.clone())
                };
                let panel = cx.new(|cx| SessionPanel::new(history, service, paths, cx));
                cx.subscribe_in(
                    &panel,
                    window,
                    |this, _, event: &SessionPanelEvent, window, cx| match event {
                        SessionPanelEvent::OpenChangedFile { path, request } => {
                            if let Some(path) = session_path(&request.workspace_path, path) {
                                this.open_changed_file(&path, request.clone(), window, cx)
                            }
                        }
                        SessionPanelEvent::OpenPlanFile(path) => {
                            this.open_plan_of_session(path, None, window, cx)
                        }
                        SessionPanelEvent::OpenPlanInEditor(path) => {
                            this.open_plan_of_session(path, Some(EditorType::BuiltIn), window, cx)
                        }
                        SessionPanelEvent::OpenUrl(url) => {
                            this.open_in_browser_tab(&url.clone(), window, cx)
                        }
                        SessionPanelEvent::OpenExternally(url) => cx.open_url(url),
                        SessionPanelEvent::CreatePr { draft } => {
                            this.open_pr_dialog(*draft, window, cx)
                        }
                        SessionPanelEvent::PushPr => this.open_or_update_pr(false, window, cx),
                        SessionPanelEvent::LinkPr => this.open_link_pr(window, cx),
                        SessionPanelEvent::ViewChanges(url) => {
                            this.view_pr_changes(&url.clone(), window, cx)
                        }
                        SessionPanelEvent::SetWatch { url, option, on } => {
                            this.set_pr_watch_option(&url.clone(), *option, *on, window, cx)
                        }
                        SessionPanelEvent::SetDraft { url, draft } => {
                            this.set_pr_draft(&url.clone(), *draft, window, cx)
                        }
                        SessionPanelEvent::Dismiss(url) => this.dismiss_pr(&url.clone(), cx),
                        SessionPanelEvent::Listed { worktree_path, urls } => {
                            let origin_agent = (this.selected.as_deref()
                                == Some(worktree_path.as_str()))
                            .then(|| this.session_panel_agent_terminal(cx))
                            .flatten();
                            this.core.update(cx, |core, cx| {
                                if core.record_panel_prs(
                                    worktree_path,
                                    urls,
                                    origin_agent.as_deref(),
                                    cx,
                                ) {
                                    cx.notify();
                                }
                            });
                        }
                        SessionPanelEvent::OpenChangeReviews { worktree_path, review_id } => {
                            this.open_change_reviews(
                                Some(worktree_path.clone()),
                                review_id.clone(),
                                window,
                                cx,
                            );
                        }
                    },
                )
                .detach();
                self.session_panel = Some(panel.clone());
                panel
            }
        };
        let host = target
            .as_ref()
            .and_then(|target| self.core.read(cx).host_session(&target.request.workspace_path));
        panel.update(cx, |panel, cx| {
            panel.set_host(host);
            panel.set_target(target, cx)
        });
    }

    fn open_plan_of_session(
        &mut self,
        path: &str,
        editor: Option<EditorType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worktree = self.selected.clone().unwrap_or_default();
        if let Some(path) = session_path(&worktree, path) {
            self.open_file(&path, None, editor, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use gpui_kit::TestAppContext;
    use serde_json::json;
    use tempest_core::agents::claude_project_dir_name;
    use tempest_core::line_changes::BaselineSource;
    use tempest_history::insights::service::Service;

    #[gpui_kit::test]
    fn opening_a_changed_file_uses_builtin_editor_marks_session_changes_and_reuses_tab(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let session_id = "aaaaaaaa-1111-2222-3333-bbbbbbbbbbbb";
        // Use a .md file AND set default editor to neovim to verify session-changed
        // files always open in the built-in editor (never viewer or terminal editor).
        let md_path = scratch.repo.join("README.md");
        std::fs::write(&md_path, "# Title\nupdated line\n").unwrap();

        let claude = scratch._dir.path().join("claude");
        let backup_dir = claude.join("file-history").join(session_id);
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("readme@v1"), "# Title\noriginal line\n").unwrap();
        let project_dir = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project_dir).unwrap();
        let snapshot = json!({
            "type": "file-history-snapshot",
            "snapshot": {
                "trackedFileBackups": {
                    "README.md": {
                        "version": 1,
                        "backupFileName": "readme@v1",
                        "realParentDir": scratch.worktree,
                    }
                }
            }
        });
        std::fs::write(project_dir.join(format!("{session_id}.jsonl")), format!("{snapshot}\n"))
            .unwrap();

        let scratch_service = Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("brain"),
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.editor = Some("nvim".to_owned());
                core.insights_service =
                    std::sync::Arc::new(parking_lot::Mutex::new(scratch_service));
            });
        });

        let request = Request {
            workspace_path: scratch.worktree.clone(),
            agent_kind: Some(AgentKind::Claude),
            session_id: Some(session_id.to_owned()),
        };
        let path_str = md_path.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.open_changed_file(&path_str, request.clone(), window, cx);
        });
        cx.run_until_parked();

        // Tab was opened as a built-in editor with session_changes attached.
        let tab_id = view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            let tabs: Vec<_> = tree
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .filter(|t| t.editor_file_path.as_deref() == Some(path_str.as_str()))
                .collect();
            assert_eq!(tabs.len(), 1);
            assert_eq!(tabs[0].editor_type, Some(EditorType::BuiltIn));
            assert!(tabs[0].session_changes.is_some());
            tabs[0].id.clone()
        });

        eventually(cx, "editor computes session-start baseline", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).editors.get(&tab_id).is_some_and(|ed| {
                    let ed = ed.read(cx);
                    ed.baseline_source() == Some(BaselineSource::SessionStart)
                        && ed.change_summary() == (1, 1)
                })
            })
        });

        // Opening the same changed file again reuses the existing session-changes tab.
        view.update_in(cx, |app, window, cx| {
            app.open_changed_file(&path_str, request, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            let count = tree
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .filter(|t| t.editor_file_path.as_deref() == Some(path_str.as_str()))
                .count();
            assert_eq!(count, 1, "existing session-changes tab is reused");
        });
    }

    #[gpui_kit::test]
    fn opening_a_session_file_reuses_an_already_open_ordinary_builtin_editor(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let session_id = "bbbbbbbb-1111-2222-3333-cccccccccccc";
        let notes = scratch.repo.join("notes.txt");
        let path_str = notes.to_string_lossy().into_owned();

        let claude = scratch._dir.path().join("claude");
        let backup_dir = claude.join("file-history").join(session_id);
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("notes@v1"), "one\ntwo\n").unwrap();
        let project_dir = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project_dir).unwrap();
        let snapshot = json!({
            "type": "file-history-snapshot",
            "snapshot": {
                "trackedFileBackups": {
                    "notes.txt": {
                        "version": 1,
                        "backupFileName": "notes@v1",
                        "realParentDir": scratch.worktree,
                    }
                }
            }
        });
        std::fs::write(project_dir.join(format!("{session_id}.jsonl")), format!("{snapshot}\n"))
            .unwrap();

        let scratch_service = Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("brain"),
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.insights_service =
                    std::sync::Arc::new(parking_lot::Mutex::new(scratch_service));
            });
        });

        // First open the file as an ordinary built-in editor tab and wait for it to load.
        view.update_in(cx, |app, window, cx| {
            app.open_file(&path_str, None, Some(EditorType::BuiltIn), window, cx);
        });
        let tab_id = view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            tree.all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.editor_file_path.as_deref() == Some(path_str.as_str()))
                .unwrap()
                .id
                .clone()
        });
        eventually(cx, "ordinary editor loaded", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });

        // Make an unsaved edit in that ordinary buffer.
        let editor =
            view.read_with(cx, |app, cx| app.core.read(cx).editors.get(&tab_id).unwrap().clone());
        editor.update_in(cx, |ed, window, cx| ed.focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("unsaved ");
        cx.run_until_parked();
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));
        let edited_text = editor.read_with(cx, |ed, cx| ed.text(cx));

        // Now open the same file from the Session panel: must reuse the same tab and buffer!
        let request = Request {
            workspace_path: scratch.worktree.clone(),
            agent_kind: Some(AgentKind::Claude),
            session_id: Some(session_id.to_owned()),
        };
        view.update_in(cx, |app, window, cx| {
            app.open_changed_file(&path_str, request, window, cx);
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            let tabs: Vec<_> = tree
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .filter(|t| t.editor_file_path.as_deref() == Some(path_str.as_str()))
                .collect();
            assert_eq!(tabs.len(), 1, "must not open a second editor for the same file");
            assert_eq!(tabs[0].id, tab_id);
            assert!(tabs[0].session_changes.is_some());
        });

        eventually(cx, "reused editor switched to session-start baseline", |cx| {
            editor.read_with(cx, |ed, cx| {
                ed.baseline_source() == Some(BaselineSource::SessionStart)
                    && ed.text(cx) == edited_text
                    && ed.is_dirty()
                    && ed.change_summary() == (1, 1)
            })
        });
    }

    #[gpui_kit::test]
    fn session_panel_instructions_shows_linear_issue_and_opens_plan_file_in_viewer(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        let (scratch, view, cx) = app_on_repo(cx);
        let session_id = "bbbbbbbb-1111-2222-3333-cccccccccccc";
        let claude = scratch._dir.path().join("claude");
        let plans_dir = claude.join("plans");
        std::fs::create_dir_all(&plans_dir).unwrap();
        let plan_path = plans_dir.join("quiet-river.md");
        std::fs::write(&plan_path, "# TEM-17 Plan\n\nMove issue into Instructions.\n").unwrap();
        let project_dir = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join(format!("{session_id}.jsonl")),
            format!(
                "{}\n",
                json!({
                    "type": "user",
                    "slug": "quiet-river",
                    "cwd": scratch.worktree,
                    "message": {"content": "Write a plan"}
                })
            ),
        )
        .unwrap();

        let scratch_service = Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("brain"),
        );
        let linear_issue = tempest_core::issue::LinkedIssue {
            source: tempest_core::issue::IssueSource::Linear,
            number: 17,
            title: "Linear issue in \"Changes\" section".into(),
            url: "https://linear.app/tempest-rs/issue/TEM-17".into(),
            repo_slug: None,
            identifier: Some("TEM-17".into()),
        };
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.insights_service =
                    std::sync::Arc::new(parking_lot::Mutex::new(scratch_service));
                core.issue_links.insert(scratch.worktree.clone(), linear_issue);
            });
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.session_id = Some(session_id.to_owned());
            app.add_tab(&pane_id, tab, window, cx);
            app.session_panel_visible = true;
            app.sync_session_panel(window, cx);
            cx.notify();
        });

        eventually(
            cx,
            "Session panel renders Instructions above Changes with issue and plan",
            |cx| {
                cx.debug_bounds("panel-instructions-section").is_some()
                    && cx.debug_bounds("panel-linked-issue").is_some()
                    && cx.debug_bounds("panel-plan-0").is_some()
                    && cx.debug_bounds("panel-changes-section").is_some()
            },
        );

        let instructions = cx.debug_bounds("panel-instructions-section").unwrap();
        let changes = cx.debug_bounds("panel-changes-section").unwrap();
        let issue = cx.debug_bounds("panel-linked-issue").unwrap();
        let plan = cx.debug_bounds("panel-plan-0").unwrap();
        let changes_summary = cx.debug_bounds("panel-changes-summary").unwrap();
        assert!(instructions.bottom() <= changes.origin.y);
        assert!(issue.origin.y < changes_summary.origin.y);
        assert!(plan.origin.y < changes_summary.origin.y);

        // Clicking the plan link opens it in the Markdown viewer.
        cx.simulate_click(plan.center(), Modifiers::default());
        cx.run_until_parked();

        let expected_path = plan_path.to_string_lossy().into_owned();
        view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            let found = tree.all_panes().into_iter().flat_map(|pane| pane.tabs.iter()).any(|tab| {
                tab.kind == PaneTabKind::MarkdownViewer
                    && tab.markdown_file_path.as_deref() == Some(expected_path.as_str())
            });
            assert!(found, "expected a MarkdownViewer tab for {expected_path}");
        });
    }

    #[gpui_kit::test]
    fn clickable_files_open_from_terminal_history_vcs_and_cloud_chats(cx: &mut TestAppContext) {
        use crate::terminal_view::TerminalViewEvent;
        use tempest_core::file_links::{ChatLink, FileRef};

        let (scratch, view, cx) = app_on_repo(cx);
        let nested_dir = scratch.repo.join("src/nested");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let widget_path = nested_dir.join("widget.rs");
        std::fs::write(&widget_path, "line 1\nline 2\nline 3\nline 4\nline 5\n").unwrap();
        let readme_path = scratch.repo.join("README.md");
        std::fs::write(&readme_path, "# Project\nDetails here.\n").unwrap();
        let outside_secret = scratch._dir.path().join("outside-secret.txt");
        std::fs::write(&outside_secret, "top secret\n").unwrap();

        let widget_str = widget_path.to_string_lossy().into_owned();
        let readme_str = readme_path.to_string_lossy().into_owned();

        // Configure built-in editor and split the pane so we have left (terminal) + right pane.
        let (left_pane_id, right_pane_id, term_id) = view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.editor = Some("monaco".to_owned());
            });
            app.run_command("split-pane", window, cx);
            let (_, tree) = app.current_tree(cx).unwrap();
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 2);
            let left_id = panes[0].id.clone();
            let right_id = panes[1].id.clone();
            let tid = panes[0].tabs[0].terminal_id.clone().expect("shell terminal id");
            // Focus back on the left terminal pane.
            let left_tab_id = panes[0].tabs[0].id.clone();
            app.select_tab(&left_id, &left_tab_id, window, cx);
            (left_id, right_id, tid)
        });
        cx.run_until_parked();

        // 1. Terminal file click on bare filename `widget.rs:3` resolves unique basename
        //    off-thread, opens in the sibling right pane (leaving terminal visible on left),
        //    and jumps the editor cursor to line 3 (0-based row 2).
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.on_terminal_event(
                    &scratch.worktree,
                    &term_id,
                    &TerminalViewEvent::OpenFile {
                        file: FileRef::new("widget.rs", Some(3)),
                        builtin_only: false,
                    },
                    cx,
                );
            });
        });

        eventually(cx, "widget.rs opens in sibling pane at line 3", |cx| {
            view.read_with(cx, |app, cx| {
                let Some((_, tree)) = app.current_tree(cx) else {
                    return false;
                };
                let right = tree.find_pane(&right_pane_id).unwrap();
                let Some(ed_tab) = right
                    .tabs
                    .iter()
                    .find(|t| t.editor_file_path.as_deref() == Some(widget_str.as_str()))
                else {
                    return false;
                };
                // Left pane still shows the terminal tab.
                let left = tree.find_pane(&left_pane_id).unwrap();
                assert!(
                    left.tabs
                        .iter()
                        .all(|t| t.editor_file_path.as_deref() != Some(widget_str.as_str()))
                );
                app.core
                    .read(cx)
                    .editors
                    .get(&ed_tab.id)
                    .and_then(|ed| ed.read(cx).state_entity())
                    .is_some_and(|st| st.read(cx).cursor_position().line == 2)
            })
        });

        // 2. Clicking a missing file reports a clear notice without opening a broken tab.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.on_terminal_event(
                    &scratch.worktree,
                    &term_id,
                    &TerminalViewEvent::OpenFile {
                        file: FileRef::new("does_not_exist.rs", Some(1)),
                        builtin_only: false,
                    },
                    cx,
                );
            });
        });
        eventually(cx, "missing file sets notice", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref() == Some("File not found: does_not_exist.rs")
            })
        });

        // 3. Option-click (`builtin_only: true`) on `README.md` opens it in the
        //    Built-in Editor even when `config.editor` is `"nvim"` and no line is given.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.editor = Some("nvim".to_owned());
                core.on_terminal_event(
                    &scratch.worktree,
                    &term_id,
                    &TerminalViewEvent::OpenFile {
                        file: FileRef::new("README.md", None),
                        builtin_only: true,
                    },
                    cx,
                );
            });
        });
        eventually(cx, "README.md opens in Built-in Editor on Option-click", |cx| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()).any(|t| {
                    t.kind == PaneTabKind::Editor
                        && t.editor_type == Some(EditorType::BuiltIn)
                        && t.editor_file_path.as_deref() == Some(readme_str.as_str())
                })
            })
        });

        // 4. AI Context link click inside VCS view leaves VCS mode and jumps to line 5.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.editor = Some("monaco".to_owned());
            });
            app.vcs_mode.insert(scratch.worktree.clone());
            app.open_chat_link_from_vcs(
                &scratch.worktree.clone(),
                ChatLink::File(FileRef::new("src/nested/widget.rs", Some(5))),
                false,
                false,
                window,
                cx,
            );
        });
        eventually(cx, "VCS AI Context click leaves vcs_mode and jumps to line 5", |cx| {
            view.read_with(cx, |app, cx| {
                if app.vcs_mode.contains(&scratch.worktree) {
                    return false;
                }
                let (_, tree) = app.current_tree(cx).unwrap();
                let Some(tab_id) = tree
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.editor_file_path.as_deref() == Some(widget_str.as_str()))
                    .map(|t| t.id.clone())
                else {
                    return false;
                };
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .and_then(|ed| ed.read(cx).state_entity())
                    .is_some_and(|st| st.read(cx).cursor_position().line == 4)
            })
        });

        // 5. Claude Cloud session file click strips `/workspace/` sandbox mount prefix
        //    to open `<worktree>/src/nested/widget.rs` at line 2, while refusing any
        //    file outside the local repository worktree.
        view.update_in(cx, |app, window, cx| {
            app.open_cloud_session_file(
                FileRef::new("/workspace/repo/src/nested/widget.rs", Some(2)),
                None,
                None,
                None,
                true,
                window,
                cx,
            );
        });
        eventually(cx, "Cloud /workspace/ path opens local worktree file at line 2", |cx| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                let Some(tab_id) = tree
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.editor_file_path.as_deref() == Some(widget_str.as_str()))
                    .map(|t| t.id.clone())
                else {
                    return false;
                };
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .and_then(|ed| ed.read(cx).state_entity())
                    .is_some_and(|st| st.read(cx).cursor_position().line == 1)
            })
        });

        let outside_str = outside_secret.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.open_cloud_session_file(
                FileRef::new(&outside_str, None),
                None,
                None,
                None,
                true,
                window,
                cx,
            );
        });
        eventually(cx, "Cloud session refuses file outside worktree", |cx| {
            view.read_with(cx, |app, cx| {
                let not_opened = app.current_tree(cx).is_some_and(|(_, tree)| {
                    tree.all_panes()
                        .into_iter()
                        .flat_map(|p| p.tabs.iter())
                        .all(|t| t.editor_file_path.as_deref() != Some(outside_str.as_str()))
                });
                not_opened
                    && app.notice.as_deref()
                        == Some("Refused to open a file outside the local repository worktree.")
            })
        });
        // 6. Chat History tab emits `HistoryViewEvent::OpenLink` and opens a file at its line.
        let history_entity = view.update_in(cx, |app, window, cx| {
            app.run_command("history", window, cx);
            app.sync_history(window, cx);
            app.core.read(cx).history_views.values().next().cloned().expect("history view created")
        });
        history_entity.update(cx, |_, cx| {
            cx.emit(HistoryViewEvent::OpenLink {
                link: ChatLink::File(FileRef::new("src/nested/widget.rs", Some(4))),
                session_cwd: Some(scratch.worktree.clone()),
                open_externally: false,
                builtin_only: true,
            });
        });
        eventually(cx, "HistoryView link click jumps widget.rs to line 4", |cx| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                let Some(tab_id) = tree
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.editor_file_path.as_deref() == Some(widget_str.as_str()))
                    .map(|t| t.id.clone())
                else {
                    return false;
                };
                app.core
                    .read(cx)
                    .editors
                    .get(&tab_id)
                    .and_then(|ed| ed.read(cx).state_entity())
                    .is_some_and(|st| st.read(cx).cursor_position().line == 3)
            })
        });

        // 7. History session from a DIFFERENT directory (`other_proj`) does NOT
        //    silently substitute `scratch.worktree`'s file when missing in `other_proj` (F4).
        let other_proj = scratch._dir.path().join("other-project");
        std::fs::create_dir_all(&other_proj).unwrap();
        history_entity.update(cx, |_, cx| {
            cx.emit(HistoryViewEvent::OpenLink {
                link: ChatLink::File(FileRef::new("src/nested/widget.rs", Some(1))),
                session_cwd: Some(other_proj.to_string_lossy().into_owned()),
                open_externally: false,
                builtin_only: true,
            });
        });
        eventually(
            cx,
            "HistoryView missing file in other project does not open selected project's copy",
            |cx| {
                view.read_with(cx, |app, _| {
                    app.notice.as_deref() == Some("File not found: src/nested/widget.rs")
                })
            },
        );

        // 8. Non-local `file://host/...` authority refuses unconnected host instead of
        //    opening a same-named local file (F8).
        view.update_in(cx, |app, window, cx| {
            app.open_clicked_file(
                FileRef::with_host("unconnected-box.corp", &widget_str, Some(1)),
                vec![scratch.worktree.clone()],
                None,
                None,
                false,
                false,
                true,
                false,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            let notice = app.notice.as_deref().unwrap_or("");
            assert!(
                notice.contains("unconnected-box.corp") && notice.contains("not connected"),
                "unexpected notice: {notice}"
            );
        });
    }

    /// The panel for a folder on an SSH host: what the session there did, the
    /// folder's branch and changes, and files that open there and not here.
    #[gpui_kit::test]
    fn session_panel_reads_a_session_on_a_host_and_opens_its_files_there(cx: &mut TestAppContext) {
        use crate::app_view::test_support::git;
        use crate::host_fs::test_support::ScratchHost;
        use gpui_kit::Modifiers;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("session-panel") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let project = home.join("app");
        std::fs::create_dir_all(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        std::fs::write(project.join("a.txt"), "one\n").unwrap();
        git(&project, &["add", "."]);
        git(&project, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "first"]);
        git(&project, &["checkout", "-qb", "feature"]);
        std::fs::write(project.join("a.txt"), "two\nthree\n").unwrap();
        let project = project.to_string_lossy().into_owned();

        let session_id = "cccccccc-1111-2222-3333-dddddddddddd";
        let transcripts = home.join(".claude/projects").join(claude_project_dir_name(&project));
        std::fs::create_dir_all(&transcripts).unwrap();
        let transcript = transcripts.join(format!("{session_id}.jsonl"));
        let edit = json!({"type": "assistant", "timestamp": "2026-12-01T10:00:00Z", "cwd": project,
            "message": {"content": [{"type": "tool_use", "id": "e1", "name": "Edit", "input": {
                "file_path": format!("{project}/a.txt"),
                "old_string": "one", "new_string": "two\nthree"}}]}});
        let started = json!({"type": "user", "cwd": project, "message": {"content": "go"}});
        std::fs::write(&transcript, format!("{started}\n{edit}\n")).unwrap();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.host_folders.add(&host.machine, &project).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            // Behind the shell tab, so that no real `claude` is started.
            app.core.update(cx, |core, _| {
                let tree = core.trees.get(&worktree).unwrap().clone();
                let pane_id = tree.all_panes()[0].id.clone();
                let tree = tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                    tab.session_id = Some(session_id.to_owned());
                    pane.tabs.push(tab);
                    pane
                });
                core.trees.insert(worktree.clone(), tree);
            });
            app.session_panel_visible = false;
            cx.notify();
            worktree
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("host-toolbar-session-panel").expect("button").center();
        cx.simulate_click(button, Modifiers::default());

        eventually(cx, "the panel lists the file the session changed", |cx| {
            cx.debug_bounds("panel-section-Files-summary").is_some()
        });
        assert!(cx.debug_bounds("session-panel").is_some());
        assert!(cx.debug_bounds("panel-host-error").is_none());
        let panel = view.read_with(cx, |app, _| app.session_panel.clone().unwrap());
        let (branch, diff) = panel.read_with(cx, |panel, _| {
            let work = panel.host_work().expect("the folder's branch was read");
            (work.branch.clone(), work.diff.unwrap())
        });
        assert_eq!(branch.as_deref(), Some("feature"));
        assert_eq!((diff.additions, diff.deletions, diff.files_changed), (2, 1, 1));

        let heading = cx.debug_bounds("panel-section-Files").unwrap().center();
        cx.simulate_click(heading, Modifiers::default());
        cx.run_until_parked();
        let row: &'static str = Box::leak(
            format!("session-file:Some(Claude):{session_id}:{project}/a.txt").into_boxed_str(),
        );
        let row = cx.debug_bounds(row).expect("the changed file is listed").center();
        cx.simulate_click(row, Modifiers::default());
        let opened = format!("{worktree}/a.txt");
        eventually(cx, "the file opens there, against how the session found it", |cx| {
            view.read_with(cx, |app, cx| {
                let tab = app.current_tree(cx).and_then(|(_, tree)| {
                    tree.all_panes()
                        .into_iter()
                        .flat_map(|pane| &pane.tabs)
                        .find(|tab| tab.editor_file_path.as_deref() == Some(opened.as_str()))
                        .map(|tab| tab.id.clone())
                });
                tab.and_then(|id| app.core.read(cx).editors.get(&id)).is_some_and(|editor| {
                    let editor = editor.read(cx);
                    editor.baseline_source() == Some(BaselineSource::SessionStart)
                        && editor.change_summary() == (2, 1)
                })
            })
        });
    }

    #[test]
    fn a_path_a_host_names_is_on_that_host() {
        let of = |worktree: &str, path: &str| super::session_path(worktree, path);
        assert_eq!(of("ssh://box/srv/app", "/etc/hosts").as_deref(), Some("ssh://box/etc/hosts"));
        assert_eq!(of("ssh://box/srv/app", "ssh://other/etc/hosts"), None);
        assert_eq!(of("/repo", "/repo/a").as_deref(), Some("/repo/a"));
    }
}
