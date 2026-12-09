//! Claude Cloud & Managed Agents overlay and Settings → Claude Cloud page.
//!
//! Opens over the window right of the activity bar (like Scheduled Work,
//! Session Manager, and Worktree Manager), lists and follows sessions from
//! both Claude Code Cloud (`claude.ai/code`) and Anthropic Managed Agents,
//! and bridges cloud sessions to Tempest's browser tabs and local terminals
//! (`claude --teleport <id>` and `ant beta:sessions connect <id>`).

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, WeakEntity, Window, div, px};
use tempest_claude_cloud::CloudAuthStatus;
use tempest_core::pane::default_worktree_tab;
use tempest_core::types::PaneTabKind;
use tempest_panels::claude_cloud_view::{ClaudeCloudEvent, ClaudeCloudView, WorktreeDefaults};

use super::AppView;
use super::core::AppCore;
use super::fan_out::AgentLaunchOverride;
use crate::theme;

/// Commands that leave Claude Cloud Sessions open.
pub(super) fn keeps_claude_cloud(command_id: &str) -> bool {
    matches!(
        command_id,
        "claude-cloud"
            | "palette.toggle"
            | "palette.files"
            | "palette.recent-files"
            | "find-in-files"
            | "replace-in-files"
            | "open-settings"
            | "console-log"
            | "notifications.toggle-silence"
            | "add-repo"
            | "clone-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

/// State shown on Settings → Claude Cloud.
#[derive(Default)]
pub(super) struct ClaudeCloudSettings {
    pub status: Option<CloudAuthStatus>,
    pub status_gen: u64,
    pub busy: bool,
    pub message: Option<String>,
    pub error: Option<String>,
}

pub(super) fn api_key_input(window: &mut Window, cx: &mut Context<AppView>) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder("sk-ant-api03-…").masked(true))
}

impl AppCore {
    /// Inspect Claude Code OAuth & Managed Agents API key status off the main thread.
    pub(super) fn load_claude_cloud_status(&mut self, cx: &mut Context<Self>) {
        // Non-live test harnesses that have not injected a fake CloudClient
        // must never touch the developer's credentials or the network when
        // opening Settings.
        if !self.live && self.cloud_client.is_system_default() {
            self.claude_cloud_settings.status = Some(CloudAuthStatus::default());
            cx.notify();
            return;
        }
        self.claude_cloud_settings.status_gen =
            self.claude_cloud_settings.status_gen.wrapping_add(1);
        let generation = self.claude_cloud_settings.status_gen;
        let client = self.cloud_client.clone();
        let allow_keychain = self.live;
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_executor()
                .spawn(async move { client.auth_status(allow_keychain) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.claude_cloud_settings.status_gen == generation
                    && !this.claude_cloud_settings.busy
                {
                    this.claude_cloud_settings.status = Some(status);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Verify and save a Managed Agents API key in Tempest's Keychain store.
    pub(super) fn save_claude_cloud_api_key(&mut self, key: String, cx: &mut Context<Self>) {
        if self.claude_cloud_settings.busy {
            return;
        }
        let trimmed = key.trim().to_owned();
        if trimmed.is_empty() {
            self.claude_cloud_settings.error = Some("Enter an Anthropic API key first.".into());
            cx.notify();
            return;
        }
        self.claude_cloud_settings.status_gen =
            self.claude_cloud_settings.status_gen.wrapping_add(1);
        self.claude_cloud_settings.busy = true;
        self.claude_cloud_settings.error = None;
        self.claude_cloud_settings.message = None;
        let client = self.cloud_client.clone();
        let allow_keychain = self.live;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let agent_count = client.verify_managed_api_key(&trimmed)?;
                    client.save_managed_api_key(&trimmed)?;
                    let status = client.auth_status(allow_keychain);
                    Ok::<_, tempest_claude_cloud::Error>((agent_count, status))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.claude_cloud_settings.busy = false;
                match outcome {
                    Ok((count, status)) => {
                        this.claude_cloud_settings.status = Some(status);
                        this.claude_cloud_settings.message = Some(format!(
                            "Saved API key ({count} Managed {} available).",
                            if count == 1 { "Agent" } else { "Agents" }
                        ));
                        this.refresh_open_claude_cloud_views(cx);
                    }
                    Err(err) => {
                        this.claude_cloud_settings.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Remove the saved Managed Agents API key from Tempest's Keychain store.
    pub(super) fn clear_claude_cloud_api_key(&mut self, cx: &mut Context<Self>) {
        if self.claude_cloud_settings.busy {
            return;
        }
        self.claude_cloud_settings.status_gen =
            self.claude_cloud_settings.status_gen.wrapping_add(1);
        self.claude_cloud_settings.busy = true;
        self.claude_cloud_settings.error = None;
        self.claude_cloud_settings.message = None;
        let client = self.cloud_client.clone();
        let allow_keychain = self.live;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    client.clear_managed_api_key()?;
                    Ok::<_, tempest_claude_cloud::Error>(client.auth_status(allow_keychain))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.claude_cloud_settings.busy = false;
                match outcome {
                    Ok(status) => {
                        this.claude_cloud_settings.status = Some(status);
                        this.claude_cloud_settings.message = Some("Removed saved API key.".into());
                        this.refresh_open_claude_cloud_views(cx);
                    }
                    Err(err) => {
                        this.claude_cloud_settings.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Refresh any already-open Claude Cloud Sessions overlay after credentials change.
    fn refresh_open_claude_cloud_views(&self, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let panel = view.upgrade().and_then(|v| v.read(cx).claude_cloud.clone());
                if let Some(panel) = panel {
                    panel.update(cx, |view, cx| view.refresh(cx));
                }
            }
        });
    }
}

impl AppView {
    pub(super) fn toggle_claude_cloud(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.claude_cloud.is_some() {
            self.close_claude_cloud(window, cx);
        } else {
            self.open_claude_cloud(window, cx);
        }
    }

    pub(super) fn open_claude_cloud(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.claude_cloud.is_some() {
            return;
        }
        self.set_pr_review_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.change_reviews = None;

        let (client, allow_keychain) = {
            let core = self.core.read(cx);
            (core.cloud_client.clone(), core.live)
        };
        let defaults = self.cloud_worktree_defaults(cx);
        let view = cx.new(|cx| ClaudeCloudView::new(client, allow_keychain, defaults.clone(), cx));
        // Resolve the active repository's GitHub remote URL off the main thread so
        // "+ New Session" prefills it without any I/O on the UI thread.
        if let Some((repo_path, branch)) = self.active_repo_path_and_branch(cx) {
            let weak_view = view.downgrade();
            cx.spawn(async move |_, cx| {
                let url = cx
                    .background_executor()
                    .spawn(async move { git_origin_github_url(&repo_path) })
                    .await;
                if let Some(repo_url) = url {
                    let _ = weak_view.update(cx, |v, _| {
                        v.set_defaults(WorktreeDefaults { repo_url: Some(repo_url), branch });
                    });
                }
            })
            .detach();
        }
        cx.subscribe_in(
            &view,
            window,
            |this, _, event: &ClaudeCloudEvent, window, cx| match event {
                ClaudeCloudEvent::OpenInBrowser(url) => {
                    if let Some(wt) = this.selected.clone() {
                        this.vcs_mode.remove(&wt);
                    }
                    this.close_claude_cloud(window, cx);
                    this.open_in_browser_tab(url, window, cx);
                }
                ClaudeCloudEvent::OpenExternally(url) => {
                    if let Some(safe) = tempest_core::pr::checks::safe_http_url(url) {
                        cx.open_url(safe);
                    }
                }
                ClaudeCloudEvent::OpenFile { file, repo_url, branch, mount_path, builtin_only } => {
                    this.open_cloud_session_file(
                        file.clone(),
                        repo_url.clone(),
                        branch.clone(),
                        mount_path.clone(),
                        *builtin_only,
                        window,
                        cx,
                    );
                }
                ClaudeCloudEvent::Teleport { session_id, title, repo_url, branch } => {
                    this.teleport_cloud_session(
                        session_id.clone(),
                        title.clone(),
                        repo_url.clone(),
                        branch.clone(),
                        window,
                        cx,
                    );
                }
                ClaudeCloudEvent::ConnectTerminal { session_id, title } => {
                    this.connect_managed_terminal(session_id.clone(), title.clone(), window, cx);
                }
                ClaudeCloudEvent::OpenSettings => {
                    this.open_settings_on_page("claude-cloud", window, cx);
                }
                ClaudeCloudEvent::Close => this.close_claude_cloud(window, cx),
            },
        )
        .detach();
        self.claude_cloud = Some(view);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn open_settings_on_page(&mut self, page: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            self.run_command("open-settings", window, cx);
        }
        if let Some(page_ix) = super::settings::page_index_for(page)
            && let Some(state) = self.settings_state.clone()
        {
            state.update(cx, |state, cx| {
                state.set_selected_index(
                    gpui_kit::component::setting::SelectIndex { page_ix, group_ix: None },
                    cx,
                );
            });
        }
    }

    pub(super) fn close_claude_cloud(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.claude_cloud.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    fn cloud_worktree_defaults(&self, cx: &App) -> WorktreeDefaults {
        let Some(path) = self.selected.as_deref() else {
            return WorktreeDefaults::default();
        };
        let core = self.core.read(cx);
        let branch = core.sidebar_info.get(path).and_then(|info| info.bookmark_name.clone());
        WorktreeDefaults { repo_url: None, branch }
    }

    fn active_repo_path_and_branch(&self, cx: &App) -> Option<(String, Option<String>)> {
        let path = self.selected.as_deref()?;
        if tempest_core::hosts::is_host_path(path) {
            return None;
        }
        let core = self.core.read(cx);
        let repo_path = core
            .worktrees
            .values()
            .flatten()
            .find(|w| w.path == path)
            .map(|w| w.repo_path.clone())?;
        let branch = core.sidebar_info.get(path).and_then(|info| info.bookmark_name.clone());
        Some((repo_path, branch))
    }

    /// Resolve a file clicked in a Claude Cloud or Managed Agents transcript
    /// against the matching local repository worktree (or active local worktree),
    /// strictly confining resolution to regular files inside that worktree.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_cloud_session_file(
        &mut self,
        file: tempest_core::file_links::FileRef,
        repo_url: Option<String>,
        branch: Option<String>,
        mount_path: Option<String>,
        builtin_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use std::path::Path;
        use tempest_core::file_links::{ResolvedFile, resolve_local_file_with_mounts};
        use tempest_core::pane::EditorType;

        let wanted_repo = repo_url.as_deref().and_then(normalize_github_https_url);
        let wanted_branch =
            branch.as_deref().map(str::trim).filter(|b| !b.is_empty()).map(str::to_owned);
        let extra_mounts: Vec<String> =
            mount_path.into_iter().map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect();
        let selected_local =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p));
        let worktree_candidates: Vec<(String, String, Option<String>)> = {
            let core = self.core.read(cx);
            let mut candidates = Vec::new();
            for repo in &core.repos {
                if tempest_core::hosts::is_host_path(&repo.path) {
                    continue;
                }
                if let Some(wts) = core.worktrees.get(&repo.id) {
                    for w in wts.iter().filter(|w| !tempest_core::hosts::is_host_path(&w.path)) {
                        let br = core
                            .sidebar_info
                            .get(&w.path)
                            .and_then(|info| info.bookmark_name.clone());
                        candidates.push((repo.path.clone(), w.path.clone(), br));
                    }
                }
            }
            candidates
        };

        let line = file.line;
        cx.spawn_in(window, async move |this, cx| {
            let resolved: Result<(String, ResolvedFile), String> = cx
                .background_executor()
                .spawn(async move {
                    let matching_wts: Vec<(String, Option<String>)> =
                        if let Some(wanted) = wanted_repo.as_deref() {
                            worktree_candidates
                                .into_iter()
                                .filter(|(repo_path, _, _)| {
                                    git_origin_github_url(repo_path)
                                        .is_some_and(|u| u.eq_ignore_ascii_case(wanted))
                                })
                                .map(|(_, wt, br)| (wt, br))
                                .collect()
                        } else {
                            worktree_candidates
                                .into_iter()
                                .map(|(_, wt, br)| (wt, br))
                                .collect()
                        };

                    let branch_matches = |wt: &str, cached: Option<&str>, target_br: &str| {
                        if let Some(c) = cached {
                            return c == target_br;
                        }
                        git_worktree_branch(wt).as_deref() == Some(target_br)
                    };

                    let target_wt = if !matching_wts.is_empty() {
                        let by_branch = wanted_branch.as_deref().and_then(|target_br| {
                            // If `selected_local` is in this repo AND already on `target_br`, keep it;
                            // otherwise prefer any worktree of this repo checked out on `target_br`.
                            if let Some(sel) = selected_local.as_deref()
                                && let Some((_, br)) =
                                    matching_wts.iter().find(|(wt, _)| wt == sel)
                                && branch_matches(sel, br.as_deref(), target_br)
                            {
                                return Some(sel.to_owned());
                            }
                            matching_wts
                                .iter()
                                .find(|(wt, br)| branch_matches(wt, br.as_deref(), target_br))
                                .map(|(wt, _)| wt.clone())
                        });
                        by_branch
                            .or_else(|| {
                                selected_local.as_deref().and_then(|sel| {
                                    matching_wts
                                        .iter()
                                        .any(|(wt, _)| wt == sel)
                                        .then(|| sel.to_owned())
                                })
                            })
                            .or_else(|| matching_wts.into_iter().next().map(|(wt, _)| wt))
                    } else {
                        selected_local
                    };
                    let Some(wt) = target_wt else {
                        return Err(
                            "Open or add a local repository first to open files from a cloud session."
                                .to_owned(),
                        );
                    };
                    let outcome = resolve_local_file_with_mounts(
                        &file,
                        std::slice::from_ref(&wt),
                        true,
                        &extra_mounts,
                    );
                    if let ResolvedFile::Found(ref found) = outcome {
                        let contained = tempest_core::change_review::scope::relative_path(
                            Path::new(&wt),
                            found,
                        )
                        .is_some()
                            && std::fs::canonicalize(&wt)
                                .ok()
                                .zip(std::fs::canonicalize(found).ok())
                                .is_some_and(|(canon_wt, canon_file)| {
                                    canon_file.starts_with(&canon_wt)
                                });
                        if !contained {
                            return Err(
                                "Refused to open a file outside the local repository worktree."
                                    .to_owned(),
                            );
                        }
                    }
                    Ok((wt, outcome))
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| match resolved {
                Err(msg) => {
                    this.notice = Some(msg);
                    cx.notify();
                }
                Ok((wt, ResolvedFile::Found(found))) => {
                    this.close_claude_cloud(window, cx);
                    let editor = builtin_only.then_some(EditorType::BuiltIn);
                    let other_owner = this
                        .core
                        .read(cx)
                        .primary_window_for(&wt)
                        .filter(|w| w.id != this.window_id)
                        .map(|w| (w.handle, w.view.clone()));
                    if let Some((handle, view)) = other_owner {
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, other_win, cx| {
                                other_win.activate_window();
                                let _ = view.update(cx, |app, cx| {
                                    app.vcs_mode.remove(&wt);
                                    app.open_file(&found, line, editor, other_win, cx);
                                });
                            });
                        });
                    } else {
                        if this.selected.as_deref() != Some(wt.as_str()) {
                            this.select_worktree(&wt, window, cx);
                        }
                        this.vcs_mode.remove(&wt);
                        this.open_file(&found, line, editor, window, cx);
                    }
                }
                Ok((_, ResolvedFile::Directory(dir))) => {
                    this.notice = Some(format!("“{dir}” is a folder, not a file."));
                    cx.notify();
                }
                Ok((_, ResolvedFile::Ambiguous { name, count })) => {
                    this.notice = Some(format!(
                        "“{name}” matches {count} files in this worktree; use Go to File (⌘P) to choose one."
                    ));
                    cx.notify();
                }
                Ok((_, ResolvedFile::NotFound(raw))) => {
                    this.notice = Some(format!("File not found: {raw}"));
                    cx.notify();
                }
                Ok((_, ResolvedFile::Error(msg))) => {
                    this.notice = Some(msg);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Launch a local Claude terminal tab running `claude --teleport <session_id>`.
    fn teleport_cloud_session(
        &mut self,
        session_id: String,
        title: String,
        repo_url: Option<String>,
        _branch: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_claude_cloud(window, cx);
        let wanted_repo = repo_url.as_deref().and_then(normalize_github_https_url);
        let selected = self.selected.clone();

        let Some(wanted_repo) = wanted_repo else {
            self.route_teleport_to_worktree(selected, session_id, title, window, cx);
            return;
        };

        // Snapshot local candidate repos so we can resolve their exact `origin`
        // URL (`owner/repo`) off the main thread. Checking the currently selected
        // worktree's repo first keeps the user on their active feature worktree
        // whenever it already belongs to the session's repository.
        let (selected_local, selected_repo_path, repo_candidates) = {
            let core = self.core.read(cx);
            let selected_local = selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p));
            let selected_repo_path = selected_local.as_deref().and_then(|path| {
                core.worktrees
                    .values()
                    .flatten()
                    .find(|w| w.path == path)
                    .map(|w| w.repo_path.clone())
            });
            let mut candidates: Vec<(String, String)> = Vec::new();
            for repo in &core.repos {
                if tempest_core::hosts::is_host_path(&repo.path) {
                    continue;
                }
                if let Some(wt_path) = core.worktrees.get(&repo.id).and_then(|wts| {
                    wts.iter()
                        .find(|w| !tempest_core::hosts::is_host_path(&w.path))
                        .map(|w| w.path.clone())
                }) {
                    candidates.push((repo.path.clone(), wt_path));
                }
            }
            (selected_local, selected_repo_path, candidates)
        };

        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let target = cx
                .background_executor()
                .spawn(async move {
                    if let (Some(sel_wt), Some(sel_repo)) =
                        (selected_local.as_ref(), selected_repo_path.as_deref())
                        && git_origin_github_url(sel_repo)
                            .is_some_and(|u| u.eq_ignore_ascii_case(&wanted_repo))
                    {
                        return Some(sel_wt.clone());
                    }
                    for (repo_path, wt_path) in repo_candidates {
                        if git_origin_github_url(&repo_path)
                            .is_some_and(|u| u.eq_ignore_ascii_case(&wanted_repo))
                        {
                            return Some(wt_path);
                        }
                    }
                    selected
                })
                .await;
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.route_teleport_to_worktree(target, session_id, title, window, cx);
                });
            });
        })
        .detach();
    }

    fn route_teleport_to_worktree(
        &mut self,
        target_worktree: Option<String>,
        session_id: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = target_worktree else {
            self.core.update(cx, |core, cx| {
                core.notice = Some(
                    "Open or add a local repository first before teleporting a cloud session."
                        .into(),
                );
                cx.notify();
            });
            return;
        };
        if tempest_core::hosts::is_host_path(&worktree) {
            self.core.update(cx, |core, cx| {
                core.notice = Some(
                    "Teleport runs `claude --teleport` locally. Select a local repository first."
                        .into(),
                );
                cx.notify();
            });
            return;
        }
        // One-owner rule: if another primary window already owns `worktree`,
        // activate that window and open the teleport tab inside it rather than
        // adding a tab to this window's unrelated active worktree.
        let other_owner = self
            .core
            .read(cx)
            .primary_window_for(&worktree)
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = other_owner {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_window, cx| {
                    other_window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.open_teleport_tab_here(worktree, session_id, title, other_window, cx);
                    });
                });
            });
            return;
        }
        self.open_teleport_tab_here(worktree, session_id, title, window, cx);
    }

    fn open_teleport_tab_here(
        &mut self,
        worktree: String,
        session_id: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_deref() != Some(worktree.as_str()) {
            self.select_worktree(&worktree, window, cx);
        }
        if self.selected.as_deref() != Some(worktree.as_str()) {
            return;
        }
        // Clear any covering overlay or VCS view on the destination window so
        // the newly created teleport tab is always visible (even when another
        // primary window already had this worktree selected behind an overlay).
        self.set_pr_review_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.vcs_mode.remove(&worktree);
        let Some(pane_id) = self.current_pane(cx).map(|p| p.id.clone()) else {
            return;
        };
        let mut tab = default_worktree_tab(Some(PaneTabKind::Claude));
        let short_title: String = title.chars().take(28).collect();
        if !short_title.is_empty() {
            tab.label = format!("Claude · {short_title}");
        }
        if let Some(tid) = tab.terminal_id.clone() {
            self.core.update(cx, |core, _| {
                core.launch_overrides.insert(
                    (worktree.clone(), tid),
                    AgentLaunchOverride {
                        teleport_session_id: Some(session_id),
                        ..Default::default()
                    },
                );
            });
        }
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Launch a local terminal tab running `ant beta:sessions connect <session_id>`.
    fn connect_managed_terminal(
        &mut self,
        session_id: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_claude_cloud(window, cx);
        let Some(worktree) = self.selected.clone() else {
            self.core.update(cx, |core, cx| {
                core.notice =
                    Some("Open a worktree first to connect a terminal to a Managed Agent.".into());
                cx.notify();
            });
            return;
        };
        if tempest_core::hosts::is_host_path(&worktree) {
            self.core.update(cx, |core, cx| {
                core.notice = Some(
                    "Connect Terminal runs `ant` locally. Select a local worktree first.".into(),
                );
                cx.notify();
            });
            return;
        }
        self.vcs_mode.remove(&worktree);
        let Some(pane_id) = self.current_pane(cx).map(|p| p.id.clone()) else {
            return;
        };
        let mut tab = default_worktree_tab(Some(PaneTabKind::Shell));
        let short_title: String = title.chars().take(28).collect();
        tab.label = if short_title.is_empty() {
            format!("ant · {session_id}")
        } else {
            format!("ant · {short_title}")
        };
        if let Some(tid) = tab.terminal_id.clone() {
            self.core.update(cx, |core, _| {
                core.launch_overrides.insert(
                    (worktree.clone(), tid),
                    AgentLaunchOverride {
                        ant_connect_session_id: Some(session_id),
                        ..Default::default()
                    },
                );
            });
        }
        self.add_tab(&pane_id, tab, window, cx);
    }

    fn save_claude_cloud_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.claude_cloud_key_input.clone() else {
            return;
        };
        let key = input.read(cx).value().to_string();
        input.update(cx, |input, cx| input.set_value("", window, cx));
        self.core.update(cx, |core, cx| core.save_claude_cloud_api_key(key, cx));
    }
}

fn git_origin_github_url(repo_path: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", repo_path, "remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    normalize_github_https_url(&raw)
}

fn git_worktree_branch(wt_path: &str) -> Option<String> {
    let dot_git = std::path::Path::new(wt_path).join(".git");
    let head_path = if dot_git.is_dir() {
        Some(dot_git.join("HEAD"))
    } else if dot_git.is_file() {
        std::fs::read_to_string(&dot_git).ok().and_then(|s| {
            let gd = s.lines().next()?.strip_prefix("gitdir:")?.trim();
            let p = std::path::Path::new(gd);
            Some(if p.is_absolute() {
                p.join("HEAD")
            } else {
                std::path::Path::new(wt_path).join(p).join("HEAD")
            })
        })
    } else {
        None
    };
    if let Some(hp) = head_path
        && let Ok(head) = std::fs::read_to_string(hp)
        && let Some(branch) = head.trim().strip_prefix("ref: refs/heads/")
        && !branch.is_empty()
    {
        return Some(branch.to_owned());
    }
    let out = std::process::Command::new("git")
        .args(["-C", wt_path, "symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|b| !b.is_empty())
}

/// Convert `git@github.com:owner/repo.git` or `https://github.com/owner/repo.git`
/// into `https://github.com/owner/repo`.
fn normalize_github_https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/').trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        return Some(format!("https://github.com/{rest}"));
    }
    if let Some(rest) = trimmed.strip_prefix("ssh://git@github.com/") {
        return Some(format!("https://github.com/{rest}"));
    }
    if trimmed.starts_with("https://github.com/") || trimmed.starts_with("http://github.com/") {
        return Some(trimmed.replacen("http://", "https://", 1));
    }
    None
}

/// Settings → Claude Cloud page.
pub(super) fn claude_cloud_page(view: &WeakEntity<AppView>) -> SettingPage {
    let status_view = view.clone();
    let key_view = view.clone();
    SettingPage::new("Claude Cloud")
        .icon(Icon::new(IconName::Cloud))
        .description(
            "Show, create, follow, and steer Claude Code Cloud (claude.ai/code) and Anthropic Managed Agents sessions.",
        )
        .group(
            SettingGroup::new()
                .title("Claude Code Cloud (OAuth)")
                .description(
                    "Uses your existing Claude Code CLI sign-in (CLAUDE_CODE_OAUTH_TOKEN, ~/.claude/.credentials.json, or Keychain).",
                )
                .item(SettingItem::render(move |_, _, cx| {
                    render_oauth_status(&status_view, cx)
                })),
        )
        .group(
            SettingGroup::new()
                .title("Anthropic Managed Agents (API Key)")
                .description(
                    "Stored in Tempest's own Keychain item (separate from agents' environment variables), or falls back to ANTHROPIC_API_KEY.",
                )
                .item(SettingItem::render(move |_, _, cx| {
                    render_managed_section(&key_view, cx)
                })),
        )
}

fn render_oauth_status(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let settings = &app.read(cx).core.read(cx).claude_cloud_settings;
    let status = settings.status.as_ref();
    let refresh_view = view.clone();
    let (dot, summary) = match status {
        None => (theme::overlay(), "Checking Claude Code sign-in…".to_owned()),
        Some(st) if st.claude_code_connected => {
            let src = st.claude_code_source.map(|s| s.label()).unwrap_or("OAuth");
            let plan =
                st.claude_code_plan.as_deref().map(|p| format!(" ({p})")).unwrap_or_default();
            (theme::green(), format!("Connected via {src}{plan}."))
        }
        Some(st) if st.claude_code_note.is_some() => {
            (theme::yellow(), st.claude_code_note.clone().unwrap_or_default())
        }
        Some(_) => (
            theme::overlay(),
            "Not signed in. Run `claude` in a terminal to sign in, or set CLAUDE_CODE_OAUTH_TOKEN."
                .to_owned(),
        ),
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().size(px(8.)).rounded_full().bg(dot))
                .child(div().text_size(px(12.)).text_color(theme::text()).child(summary)),
        )
        .child(
            Button::new("claude-cloud-refresh-status")
                .outline()
                .xsmall()
                .label("Refresh")
                .on_click(move |_, _, cx| {
                    let _ = refresh_view.update(cx, |this, cx| {
                        this.core.update(cx, |core, cx| core.load_claude_cloud_status(cx));
                    });
                }),
        )
        .into_any_element()
}

fn render_managed_section(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app_ref = app.read(cx);
    let input = app_ref.claude_cloud_key_input.clone();
    let settings = &app_ref.core.read(cx).claude_cloud_settings;
    let busy = settings.busy;
    let message = settings.message.clone();
    let error = settings.error.clone();
    let status = settings.status.clone();

    let (dot, summary, has_saved_key) = match &status {
        None => (theme::overlay(), "Checking Managed Agents API key…".to_owned(), false),
        Some(st) if st.managed_agents_connected => {
            let src = st.managed_agents_source.map(|s| s.label()).unwrap_or("API key");
            let hint = st
                .managed_agents_key_hint
                .as_deref()
                .map(|h| format!(" ({h})"))
                .unwrap_or_default();
            let is_saved = st.managed_agents_source
                == Some(tempest_claude_cloud::ManagedApiKeySource::Keychain);
            (theme::green(), format!("Connected via {src}{hint}."), is_saved)
        }
        Some(st) if st.managed_agents_note.is_some() => {
            let is_saved = st.managed_agents_source
                == Some(tempest_claude_cloud::ManagedApiKeySource::Keychain);
            (theme::yellow(), st.managed_agents_note.clone().unwrap_or_default(), is_saved)
        }
        Some(_) => (
            theme::overlay(),
            "Not configured. Paste an Anthropic API key below or set ANTHROPIC_API_KEY.".to_owned(),
            false,
        ),
    };

    let save_view = view.clone();
    let clear_view = view.clone();
    let mut col = div().w_full().flex().flex_col().gap_2p5().child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(8.)).rounded_full().bg(dot))
                    .child(div().text_size(px(12.)).text_color(theme::text()).child(summary)),
            )
            .when(has_saved_key, |row| {
                row.child(
                    Button::new("claude-cloud-clear-key")
                        .outline()
                        .xsmall()
                        .disabled(busy)
                        .label("Remove")
                        .on_click(move |_, _, cx| {
                            let _ = clear_view.update(cx, |this, cx| {
                                this.core.update(cx, |core, cx| {
                                    core.clear_claude_cloud_api_key(cx);
                                });
                            });
                        }),
                )
            }),
    );

    if let Some(input) = input {
        col = col.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&input).appearance(false)),
                )
                .child(
                    Button::new("claude-cloud-save-key")
                        .outline()
                        .xsmall()
                        .disabled(busy)
                        .label(if busy { "Verifying…" } else { "Save" })
                        .on_click(move |_, window, cx| {
                            let _ = save_view.update(cx, |this, cx| {
                                this.save_claude_cloud_key(window, cx);
                            });
                        }),
                ),
        );
    }

    col.when_some(message, |col, msg| {
        col.child(div().text_size(px(11.)).text_color(theme::green()).child(msg))
    })
    .when_some(error, |col, err| {
        col.child(div().text_size(px(11.)).text_color(theme::red()).child(err))
    })
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use tempest_claude_cloud::fake::FakeAnthropicServer;
    use tempest_claude_cloud::{
        CreateCloudSessionRequest, SessionSource, SessionStatus, pending_tool_approvals,
    };
    use tempest_core::types::PaneTabKind;
    use tempest_panels::claude_cloud_view::ClaudeCloudEvent;

    use crate::app_view::test_support::{app_on_repo, eventually};

    #[gpui_kit::test]
    fn claude_cloud_view_lists_follows_approves_creates_and_teleports(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let server = FakeAnthropicServer::start();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.cloud_client = server.client();
            });
        });

        // Open overlay via the registered command.
        view.update_in(cx, |app, window, cx| app.run_command("claude-cloud", window, cx));
        eventually(cx, "cloud view opens and loads both sessions", |cx| {
            view.read_with(cx, |app, cx| {
                app.claude_cloud.as_ref().is_some_and(|v| v.read(cx).sessions().len() == 2)
            })
        });

        let cloud_view = view.read_with(cx, |app, _| app.claude_cloud.clone().unwrap());

        // Newest session (`sesn_01managed`) is auto-selected, loads events + SSE stream,
        // and surfaces its pending tool approval.
        eventually(cx, "managed session events and SSE update arrive", |cx| {
            cloud_view.read_with(cx, |v, _| {
                v.selected_session().is_some_and(|s| s.id == "sesn_01managed")
                    && !pending_tool_approvals(v.events()).is_empty()
                    && v.events().iter().any(|e| e.text.contains("Live streamed update from SSE."))
            })
        });

        // Approve the pending tool call.
        cloud_view.update(cx, |v, cx| v.respond_tool_confirmation("sevt_2".into(), true, cx));
        eventually(cx, "tool approval clears pending banner and resumes session", |cx| {
            cloud_view.read_with(cx, |v, _| {
                pending_tool_approvals(v.events()).is_empty()
                    && v.selected_session().is_some_and(|s| s.status == SessionStatus::Running)
            })
        });

        // Interrupt moves it back to Idle.
        cloud_view.update(cx, |v, cx| v.interrupt_selected(cx));
        eventually(cx, "interrupt moves session to idle", |cx| {
            cloud_view.read_with(cx, |v, _| {
                v.selected_session().is_some_and(|s| s.status == SessionStatus::Idle)
            })
        });

        // Create a new Claude Code Cloud session.
        cloud_view.update(cx, |v, cx| {
            v.create_cloud_session(
                CreateCloudSessionRequest {
                    prompt: "Add unit tests".into(),
                    title: Some("Add tests".into()),
                    environment_id: None,
                    repo_url: Some("https://github.com/acme/tempest".into()),
                    branch: Some("main".into()),
                    model: None,
                },
                cx,
            );
        });
        eventually(cx, "new cloud session is created and selected", |cx| {
            cloud_view.read_with(cx, |v, _| {
                v.selected_session().is_some_and(|s| {
                    s.title == "Add tests" && s.source == SessionSource::ClaudeCodeCloud
                })
            })
        });

        // Send a follow-up message to the new cloud session.
        cloud_view.update(cx, |v, cx| v.send_message_text("Keep it concise".into(), cx));
        eventually(cx, "follow-up message appears in transcript", |cx| {
            cloud_view
                .read_with(cx, |v, _| v.events().iter().any(|e| e.text.contains("Keep it concise")))
        });

        // Teleport closes the overlay and opens a Claude tab with a teleport override.
        let created_id = cloud_view.read_with(cx, |v, _| v.selected_session().unwrap().id.clone());
        cloud_view.update(cx, |_, cx| {
            cx.emit(ClaudeCloudEvent::Teleport {
                session_id: created_id.clone(),
                title: "Add tests".into(),
                repo_url: None,
                branch: None,
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.claude_cloud.is_none(), "overlay closes after teleport");
            let pane = app.current_pane(cx).unwrap();
            let active =
                pane.tabs.iter().find(|t| Some(&t.id) == pane.selected_tab_id.as_ref()).unwrap();
            assert_eq!(active.kind, PaneTabKind::Claude);
            assert!(active.label.contains("Add tests"), "{}", active.label);
        });
    }

    #[gpui_kit::test]
    fn settings_claude_cloud_saves_verifies_and_clears_api_key(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let server = FakeAnthropicServer::start();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // Start with no saved Managed Agents key.
                core.cloud_client = server.client_with(false, false);
                core.load_claude_cloud_status(cx);
            });
        });
        eventually(cx, "initial status reports disconnected", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .claude_cloud_settings
                    .status
                    .as_ref()
                    .is_some_and(|s| !s.managed_agents_connected)
            })
        });

        // Invalid key is rejected before saving.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.save_claude_cloud_api_key("sk-ant-wrong".into(), cx);
            });
        });
        eventually(cx, "invalid key surfaces error", |cx| {
            view.read_with(cx, |app, cx| {
                let s = &app.core.read(cx).claude_cloud_settings;
                !s.busy && s.error.is_some()
            })
        });

        // Valid key verifies against /v1/agents and connects.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.save_claude_cloud_api_key("sk-ant-test-key-1234".into(), cx);
            });
        });
        eventually(cx, "valid key saves and connects", |cx| {
            view.read_with(cx, |app, cx| {
                let s = &app.core.read(cx).claude_cloud_settings;
                !s.busy
                    && s.status.as_ref().is_some_and(|st| st.managed_agents_connected)
                    && s.message.as_deref().is_some_and(|m| m.contains("1 Managed Agent"))
            })
        });

        // Clearing disconnects cleanly.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.clear_claude_cloud_api_key(cx));
        });
        eventually(cx, "clearing key disconnects", |cx| {
            view.read_with(cx, |app, cx| {
                let s = &app.core.read(cx).claude_cloud_settings;
                !s.busy && s.status.as_ref().is_some_and(|st| !st.managed_agents_connected)
            })
        });
    }

    #[gpui_kit::test]
    fn saving_api_key_refreshes_already_open_overlay(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let server = FakeAnthropicServer::start();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.cloud_client = server.client_with(false, false);
            });
        });

        view.update_in(cx, |app, window, cx| app.run_command("claude-cloud", window, cx));
        let cloud_view = view.read_with(cx, |app, _| app.claude_cloud.clone().unwrap());
        eventually(cx, "overlay initially shows disconnected", |cx| {
            cloud_view.read_with(cx, |v, _| !v.is_loading() && !v.auth().managed_agents_connected)
        });

        // Saving the key in Settings must refresh the still-open overlay.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.save_claude_cloud_api_key("sk-ant-test-key-1234".into(), cx);
            });
        });
        eventually(cx, "already-open overlay reconnects and loads managed session", |cx| {
            cloud_view.read_with(cx, |v, _| {
                v.auth().managed_agents_connected
                    && v.sessions().iter().any(|s| s.id == "sesn_01managed")
            })
        });
    }

    #[gpui_kit::test]
    fn terminal_bridges_clear_vcs_mode_refuse_ssh_hosts_and_do_not_fall_back_to_shell(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let server = FakeAnthropicServer::start();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.cloud_client = server.client();
            });
        });

        // Turn on VCS view for the active worktree, then open the overlay and
        // trigger Connect Terminal; vcs_mode must be cleared so the new tab is visible.
        view.update_in(cx, |app, window, cx| {
            let wt = app.selected.clone().unwrap();
            app.vcs_mode.insert(wt);
            app.run_command("claude-cloud", window, cx);
        });
        let cloud_view = view.read_with(cx, |app, _| app.claude_cloud.clone().unwrap());
        cloud_view.update(cx, |_, cx| {
            cx.emit(ClaudeCloudEvent::ConnectTerminal {
                session_id: "sesn_01managed".into(),
                title: "Managed test".into(),
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let wt = app.selected.as_deref().unwrap();
            assert!(!app.vcs_mode.contains(wt), "Connect Terminal must clear vcs_mode");
            let pane = app.current_pane(cx).unwrap();
            let active =
                pane.tabs.iter().find(|t| Some(&t.id) == pane.selected_tab_id.as_ref()).unwrap();
            assert_eq!(active.kind, PaneTabKind::Shell);
            assert!(active.label.contains("ant ·"), "{}", active.label);
        });

        // Repeated launch_for_tab while `launching` is in flight must never
        // fall through to an ordinary login shell (F1).
        view.update(cx, |app, cx| {
            let wt = app.selected.clone().unwrap();
            let tab = tempest_core::pane::default_worktree_tab(Some(PaneTabKind::Shell));
            let tid = tab.terminal_id.clone().unwrap();
            app.core.update(cx, |core, cx| {
                core.launch_overrides.insert(
                    (wt.clone(), tid.clone()),
                    super::AgentLaunchOverride {
                        ant_connect_session_id: Some("sesn_01managed".into()),
                        ..Default::default()
                    },
                );
                let first = core.launch_for_tab(&tab, &tid, &wt, cx);
                let second = core.launch_for_tab(&tab, &tid, &wt, cx);
                assert!(first.is_none(), "first call starts background resolution");
                assert!(second.is_none(), "second call must not fall back to a login shell");
            });
        });

        // SSH host paths must be refused cleanly by Connect Terminal and Teleport (F7).
        view.update_in(cx, |app, window, cx| {
            app.selected = tempest_core::hosts::host_path("devbox", "/srv/repo");
            app.connect_managed_terminal("sesn_01managed".into(), "Remote".into(), window, cx);
        });
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.as_deref().unwrap_or("");
            assert!(notice.contains("local worktree"), "unexpected notice: {notice}");
        });
    }
}
