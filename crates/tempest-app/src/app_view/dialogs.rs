//! Workspace dialogs (new, rename, archive) and the sidebar's context menu.

use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::{
    AnyElement, Context, Entity, IntoElement, MouseButton, Pixels, Point, SharedString, Window,
    anchored, deferred, div, prelude::*, px,
};
use tempest_core::config::{CustomScript, RepoSettings};
use tempest_core::types::VcsType;
use tempest_core::vcs::VcsError;
use tempest_core::workspace::{SourceRepo, Workspace};

use super::AppView;
use crate::theme;

static NEXT_DIALOG_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ArchiveBranchState {
    /// Waiting for the VCS to report whether this workspace has a deletable
    /// branch or bookmark.
    Pending,
    /// VCS answered: `Some(name)` if deletable, `None` if there is none or it
    /// is protected.
    Ready(Option<String>),
}

pub(super) enum Dialog {
    New {
        repo: SourceRepo,
        name: Entity<InputState>,
        branch: Entity<InputState>,
        /// Branches that already exist, to tell "existing" from "new".
        branches: Vec<String>,
    },
    Rename {
        workspace: Workspace,
        name: Entity<InputState>,
    },
    Archive {
        workspace: Workspace,
        vcs: VcsType,
        /// The branch (Git) or local bookmark (Jujutsu) that may be deleted
        /// with the workspace, once the VCS answers.
        branch: ArchiveBranchState,
        /// Checked by default; only takes effect when `branch` is `Ready(Some(_))`.
        delete_branch: bool,
    },
    /// A repository's settings, edited in a copy until saved.
    RepoSettings {
        repo: SourceRepo,
        draft: Box<RepoSettings>,
        prepare: Entity<TextareaState>,
        archive: Entity<TextareaState>,
        /// A custom script to add: its name and what it runs.
        script_name: Entity<InputState>,
        script_command: Entity<InputState>,
        /// Or the file it is kept in, when `script_from_file`.
        script_file: Entity<InputState>,
        script_from_file: bool,
        /// What the script asks for when it is run: `NAME` or
        /// `NAME=What to call it`, with commas between.
        script_parameters: Entity<InputState>,
        /// The scripts the repository's build files declare, by where
        /// they are from: found once the dialog is open.
        declared: Vec<(&'static str, String)>,
    },
    /// A repository to clone: where from, where to, and with which tool.
    Clone {
        url: Entity<InputState>,
        /// Empty means `~/tempest/repos/<its name>`.
        path: Entity<InputState>,
        with_jj: bool,
        /// With jj: keep a `.git` beside `.jj`, for tools that want one.
        colocate: bool,
    },
    /// Another machine to add: how ssh reaches it.
    AddHost {
        target: Entity<InputState>,
        /// The host aliases of `~/.ssh/config`, to pick from.
        aliases: Vec<String>,
        /// The machine has no herdr-core, or one too old: confirming
        /// copies it there.
        install: bool,
    },
    /// A folder on a host to work in.
    AddHostFolder {
        machine: String,
        path: Entity<InputState>,
    },
    /// The address of an existing pull request, to make it the workspace's.
    LinkPr {
        workspace: String,
        url: Entity<InputState>,
    },
    /// The number of a pull request of this repository (or one named in
    /// full), to check out into a workspace for review.
    ReviewPr {
        repo_id: String,
        number: Entity<InputState>,
    },
    /// The first run: where workspaces go, and which tools were found.
    Onboarding {
        root: Entity<InputState>,
        /// Each program, whether it was found, and whether it can be done without.
        programs: Vec<(&'static str, bool, bool)>,
    },
    /// The values of a script's parameters, before it runs.
    ScriptParameters {
        workspace: String,
        choice: crate::palette::ScriptChoice,
        values: Vec<Entity<InputState>>,
    },
    /// A new file or folder in a directory of the file tree.
    NewEntry {
        dir: String,
        folder: bool,
        name: Entity<InputState>,
    },
    OpenPr {
        workspace: Workspace,
        vcs: VcsType,
        /// jj: the bookmark the pull request is opened from.
        bookmark: Entity<InputState>,
        title: Entity<InputState>,
        body: Entity<TextareaState>,
        draft: bool,
        /// Changes that are not committed, and so will not be in it.
        uncommitted: usize,
    },
}

pub(super) struct DialogState {
    pub id: u64,
    pub dialog: Dialog,
    pub error: Option<String>,
    pub busy: bool,
    /// A script's file to open in the editor once the repository's
    /// settings are saved.
    pub then_edit: Option<String>,
}

/// The menu shown by right-clicking a workspace.
pub(super) struct ContextMenu {
    pub position: Point<Pixels>,
    pub workspace: Workspace,
}

/// The characters a workspace name may not contain, as in tempest2.
fn invalid_name(name: &str) -> bool {
    name.is_empty() || name.chars().any(|c| "/\\:*?\"<>|. ".contains(c))
}

impl AppView {
    pub(super) fn open_dialog(
        &mut self,
        dialog: Dialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match &dialog {
            Dialog::New { name, branch, .. } => {
                self.submit_on_enter(branch, window, cx);
                Some(name.clone())
            }
            Dialog::Rename { name, .. } => Some(name.clone()),
            Dialog::NewEntry { name, .. } => Some(name.clone()),
            Dialog::Onboarding { root, .. } => Some(root.clone()),
            Dialog::LinkPr { url, .. } => Some(url.clone()),
            Dialog::AddHost { target, .. } => Some(target.clone()),
            Dialog::AddHostFolder { path, .. } => Some(path.clone()),
            Dialog::ReviewPr { number, .. } => Some(number.clone()),
            Dialog::Clone { url, path, .. } => {
                self.submit_on_enter(path, window, cx);
                Some(url.clone())
            }
            Dialog::RepoSettings {
                script_name,
                script_command,
                script_file,
                script_parameters,
                ..
            } => {
                self.submit_on_enter(script_name, window, cx);
                self.submit_on_enter(script_command, window, cx);
                self.submit_on_enter(script_file, window, cx);
                self.submit_on_enter(script_parameters, window, cx);
                None
            }
            Dialog::ScriptParameters { values, .. } => {
                for value in values.iter().skip(1) {
                    self.submit_on_enter(value, window, cx);
                }
                values.first().cloned()
            }
            Dialog::Archive { .. } => None,
            Dialog::OpenPr { bookmark, title, .. } => {
                self.submit_on_enter(bookmark, window, cx);
                Some(title.clone())
            }
        };
        match input {
            Some(input) => {
                self.submit_on_enter(&input, window, cx);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            None => self.focus.focus(window, cx),
        }
        self.context_menu = None;
        self.dialog = Some(DialogState {
            id: NEXT_DIALOG_ID.fetch_add(1, Ordering::Relaxed),
            dialog,
            error: None,
            busy: false,
            then_edit: None,
        });
        cx.notify();
    }

    fn submit_on_enter(
        &mut self,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.submit_dialog(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();
    }

    pub(super) fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    pub(super) fn open_new_workspace(
        &mut self,
        repo_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repos.iter().find(|repo| repo.id == repo_id).cloned() else {
            return;
        };
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("my-feature"));
        let branch = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Existing branch, or blank for a new one")
        });
        let dialog = Dialog::New { repo, name, branch, branches: Vec::new() };
        self.open_dialog(dialog, window, cx);

        // Fill in the branch list when the VCS answers.
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let repo_id = repo_id.to_owned();
        cx.spawn(async move |this, cx| {
            let listed = {
                let repo_id = repo_id.clone();
                cx.background_executor()
                    .spawn(async move { manager.lock().branches(&repo_id) })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { dialog: Dialog::New { repo, branches, .. }, .. }) =
                    &mut this.dialog
                    && repo.id == repo_id
                {
                    *branches = listed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn open_rename_workspace(
        &mut self,
        workspace: Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = workspace.name.clone();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(current));
        self.open_dialog(Dialog::Rename { workspace, name }, window, cx);
    }

    pub(super) fn open_archive_workspace(
        &mut self,
        workspace: Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let vcs = self
            .repos
            .iter()
            .find(|repo| repo.path == workspace.repo_path)
            .map(|repo| repo.vcs_type)
            .unwrap_or(VcsType::Git);
        let workspace_path = workspace.path.clone();
        let Some(manager) = self.manager.clone() else {
            self.open_dialog(
                Dialog::Archive {
                    workspace,
                    vcs,
                    branch: ArchiveBranchState::Ready(None),
                    delete_branch: true,
                },
                window,
                cx,
            );
            return;
        };
        self.open_dialog(
            Dialog::Archive {
                workspace,
                vcs,
                branch: ArchiveBranchState::Pending,
                delete_branch: true,
            },
            window,
            cx,
        );
        let dialog_id = self.dialog.as_ref().expect("archive dialog was just opened").id;

        cx.spawn(async move |this, cx| {
            let deletable = cx
                .background_executor()
                .spawn(async move { manager.lock().deletable_branch(&workspace_path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { id, dialog: Dialog::Archive { branch, .. }, .. }) =
                    &mut this.dialog
                    && *id == dialog_id
                {
                    *branch = ArchiveBranchState::Ready(deletable);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn fail_dialog(&mut self, error: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.dialog {
            state.error = Some(error.into());
            state.busy = false;
        }
        cx.notify();
    }

    pub(super) fn submit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(state), Some(manager)) = (&mut self.dialog, self.manager.clone()) else {
            return;
        };
        if state.busy {
            return;
        }
        match &state.dialog {
            Dialog::New { repo, name, branch, branches } => {
                let name = name.read(cx).value().trim().to_owned();
                let branch = branch.read(cx).value().trim().to_owned();
                if invalid_name(&name) {
                    return self.fail_dialog("Name contains invalid characters", cx);
                }
                let use_existing = branches.contains(&branch);
                let repo_id = repo.id.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let created = {
                        let repo_id = repo_id.clone();
                        cx.background_executor()
                            .spawn(async move {
                                let mut manager = manager.lock();
                                let branch = (!branch.is_empty()).then_some(branch.as_str());
                                let created = manager.create_workspace(
                                    &repo_id,
                                    &name,
                                    branch,
                                    use_existing,
                                )?;
                                Ok::<_, VcsError>((created, manager.workspaces(&repo_id)))
                            })
                            .await
                    };
                    let _ = this.update_in(cx, |this, window, cx| match created {
                        Ok((created, workspaces)) => {
                            this.workspaces.insert(repo_id, workspaces);
                            this.dialog = None;
                            this.select_workspace(&created.workspace.path, window, cx);
                            // The workspace exists even if its prepare script failed.
                            this.notice = created.prepare_error;
                        }
                        Err(error) => this.fail_dialog(error.0, cx),
                    });
                })
                .detach();
            }
            Dialog::Rename { workspace, name } => {
                let new_name = name.read(cx).value().trim().to_owned();
                let workspace_id = workspace.id.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let renamed = cx
                        .background_executor()
                        .spawn(async move {
                            let mut manager = manager.lock();
                            let renamed = manager.rename_workspace(&workspace_id, &new_name)?;
                            let workspaces = manager.workspaces(&renamed.repo_id);
                            Ok::<_, VcsError>((renamed, workspaces))
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match renamed {
                        Ok((renamed, workspaces)) => {
                            this.workspaces.insert(renamed.repo_id.clone(), workspaces);
                            this.workspace_moved(&renamed.old_path, &renamed.new_path, cx);
                            this.close_dialog(window, cx);
                        }
                        Err(error) => this.fail_dialog(error.0, cx),
                    });
                })
                .detach();
            }
            Dialog::RepoSettings {
                repo,
                draft,
                prepare,
                archive,
                script_name,
                script_command,
                script_file,
                script_from_file,
                script_parameters,
                ..
            } => {
                // Asked for by a script's Edit; not kept if this fails.
                let then_edit = state.then_edit.take();
                let mut settings = (**draft).clone();
                settings.prepare_script = prepare.read(cx).value().to_string();
                settings.archive_script = archive.read(cx).value().to_string();
                let name = script_name.read(cx).value().trim().to_owned();
                // What the script runs: a command, or the file it is kept
                // in, written down as tempest2 does (`scriptPath`, and an
                // empty `script`).
                let from_file = *script_from_file;
                let runs = if from_file {
                    tempest_core::scripts::kept_script_path(
                        &script_file.read(cx).value(),
                        &tempest_core::config::home_dir(),
                    )
                } else {
                    script_command.read(cx).value().trim().to_owned()
                };
                let parameters = match parse_parameters(&script_parameters.read(cx).value()) {
                    Ok(parameters) => parameters,
                    Err(error) => return self.fail_dialog(&error, cx),
                };
                match (name.is_empty(), runs.is_empty()) {
                    (true, true) => {}
                    (false, false) => {
                        settings.custom_scripts.get_or_insert_with(Vec::new).push(CustomScript {
                            id: format!("script-{}", tempest_core::time::now_ms()),
                            name,
                            script: if from_file { String::new() } else { runs.clone() },
                            script_path: from_file.then_some(runs),
                            parameters: (!parameters.is_empty()).then_some(parameters),
                            show_output: None,
                            run_mode: None,
                        })
                    }
                    _ if from_file => {
                        return self.fail_dialog("A script needs both a name and a file", cx);
                    }
                    _ => return self.fail_dialog("A script needs both a name and a command", cx),
                }
                let repo_path = repo.path.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let (path, kept) = (repo_path.clone(), settings.clone());
                    let saved = cx
                        .background_executor()
                        .spawn(
                            async move { manager.lock().save_repo_settings(&repo_path, &settings) },
                        )
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match saved {
                        Ok(()) => {
                            this.repo_settings.insert(path.clone(), kept);
                            // The toolbar's menu of scripts follows.
                            this.refresh_scripts(cx);
                            this.close_dialog(window, cx);
                            if let Some(script_path) = then_edit {
                                this.edit_script_file(&path, script_path, window, cx);
                            }
                        }
                        Err(error) => this.fail_dialog(error.to_string(), cx),
                    });
                })
                .detach();
            }
            Dialog::Clone { url, path, with_jj, colocate } => {
                let url = url.read(cx).value().trim().to_owned();
                if url.is_empty() {
                    return self.fail_dialog("Give the repository's address", cx);
                }
                let typed = path.read(cx).value().trim().to_owned();
                let local = if typed.is_empty() {
                    format!("~/tempest/repos/{}", tempest_core::url_utils::repo_name_from_url(&url))
                } else {
                    typed
                };
                let vcs = if *with_jj { VcsType::Jj } else { VcsType::Git };
                let colocate = *colocate;
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let cloned = cx
                        .background_executor()
                        .spawn(async move {
                            // A folder that is already there (one chosen with
                            // Browse, say) is where the clone goes into,
                            // under the repository's own name.
                            let name = tempest_core::url_utils::repo_name_from_url(&url);
                            let expanded = match local.strip_prefix("~/") {
                                Some(rest) => tempest_core::config::home_dir().join(rest),
                                None => std::path::PathBuf::from(&local),
                            };
                            let local = if expanded.is_dir() {
                                format!("{}/{name}", local.trim_end_matches('/'))
                            } else {
                                local
                            };
                            let mut manager = manager.lock();
                            let repo = manager.clone_repo(vcs, &url, &local, colocate)?;
                            let workspaces = manager.workspaces(&repo.id);
                            Ok::<_, tempest_core::vcs::VcsError>((repo, workspaces))
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match cloned {
                        Ok((repo, workspaces)) => {
                            if !this.repos.iter().any(|existing| existing.id == repo.id) {
                                this.repos.push(repo.clone());
                            }
                            let first = workspaces.first().map(|workspace| workspace.path.clone());
                            this.workspaces.insert(repo.id, workspaces);
                            this.close_dialog(window, cx);
                            if let Some(path) = first {
                                this.select_workspace(&path, window, cx);
                            }
                            cx.notify();
                        }
                        Err(error) => this.fail_dialog(error.0, cx),
                    });
                })
                .detach();
            }
            Dialog::AddHost { target, install, .. } => {
                let (target, install) = (target.read(cx).value().trim().to_owned(), *install);
                self.submit_add_host(target, install, window, cx);
            }
            Dialog::AddHostFolder { machine, path } => {
                let (machine, path) = (machine.clone(), path.read(cx).value().trim().to_owned());
                self.submit_add_host_folder(machine, path, window, cx);
            }
            Dialog::LinkPr { workspace, url } => {
                let url = url.read(cx).value().trim().to_owned();
                // An address, or `owner/repo#12`; kept as the address.
                let Some((owner, repo, number)) =
                    tempest_core::pr::review::parse_pr_reference(&url)
                else {
                    return self.fail_dialog("That is not a pull request's address", cx);
                };
                let url = format!("https://github.com/{owner}/{repo}/pull/{number}");
                let workspace = workspace.clone();
                self.close_dialog(window, cx);
                self.link_pr(&workspace, url, window, cx);
            }
            Dialog::ReviewPr { repo_id, number } => {
                let text = number.read(cx).value().to_string();
                let Some((slug, number)) = tempest_core::pr::review::parse_review_target(&text)
                else {
                    return self.fail_dialog("Give a pull request's number, or its address", cx);
                };
                let repo_id = repo_id.clone();
                self.close_dialog(window, cx);
                self.check_out_pr(repo_id, slug, number, window, cx);
            }
            Dialog::Onboarding { root, programs } => {
                let root = root.read(cx).value().trim().to_owned();
                if programs.iter().any(|(_, found, optional)| !found && !optional) {
                    return self
                        .fail_dialog("Install the missing tools, then start Tempest again", cx);
                }
                if root.is_empty() {
                    return self.fail_dialog("Choose where workspaces are kept", cx);
                }
                let mut config = self.config.clone();
                config.workspace_root = root;
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let saving = config.clone();
                    let saved = cx
                        .background_executor()
                        .spawn(async move { manager.lock().save_config(saving) })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match saved {
                        Ok(()) => {
                            this.config = config;
                            this.close_dialog(window, cx);
                        }
                        Err(error) => this.fail_dialog(error.to_string(), cx),
                    });
                })
                .detach();
            }
            Dialog::ScriptParameters { workspace, choice, values } => {
                let parameters = choice
                    .parameters
                    .iter()
                    .zip(values)
                    .map(|(parameter, value)| {
                        (parameter.name.clone(), value.read(cx).value().to_string())
                    })
                    .collect();
                let (workspace, choice) = (workspace.clone(), choice.clone());
                self.close_dialog(window, cx);
                self.start_script(workspace, choice, parameters, cx);
            }
            Dialog::NewEntry { dir, folder, name } => {
                let (dir, folder) = (std::path::PathBuf::from(dir), *folder);
                let name = name.read(cx).value().trim().to_owned();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let made = cx
                        .background_executor()
                        .spawn(async move {
                            if folder {
                                tempest_core::file_tree::create_directory(&dir, &name)
                            } else {
                                tempest_core::file_tree::create_file(&dir, &name)
                            }
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match made {
                        Ok(path) => {
                            this.close_dialog(window, cx);
                            // A new file is opened, to be written in.
                            if !folder {
                                this.open_file(&path.to_string_lossy(), None, None, window, cx);
                            }
                        }
                        Err(error) => this.fail_dialog(error.to_string(), cx),
                    });
                })
                .detach();
            }
            Dialog::OpenPr { workspace, vcs, bookmark, title, body, draft, .. } => {
                let new = tempest_core::pr::NewPr {
                    title: title.read(cx).value().trim().to_owned(),
                    body: body.read(cx).value().to_string(),
                    draft: *draft,
                    bookmark_name: Some(bookmark.read(cx).value().trim().to_owned())
                        .filter(|name| *vcs == VcsType::Jj && !name.is_empty()),
                };
                if new.title.is_empty() {
                    return self.fail_dialog("A pull request needs a title", cx);
                }
                if *vcs == VcsType::Jj && new.bookmark_name.is_none() {
                    return self.fail_dialog("Name the bookmark to open it from", cx);
                }
                let (workspace, vcs) = (workspace.clone(), *vcs);
                state.busy = true;
                state.error = None;
                self.create_pr(workspace, vcs, new, window, cx);
            }
            Dialog::Archive { workspace, branch, delete_branch, .. } => {
                let ArchiveBranchState::Ready(branch) = branch else {
                    // Do not archive before the branch lookup completes, or
                    // branch deletion would be silently skipped.
                    return;
                };
                let workspace = workspace.clone();
                let expected_branch = (*delete_branch).then(|| branch.clone()).flatten();
                let dialog_id = state.id;
                state.busy = true;
                state.error = None;
                self.archive_workspace_now(workspace, expected_branch, Some(dialog_id), window, cx);
            }
        }
        cx.notify();
    }

    /// Carry a renamed workspace's layout, selection and saved state to its new path.
    fn workspace_moved(&mut self, old_path: &str, new_path: &str, cx: &mut Context<Self>) {
        if let Some(tree) = self.trees.remove(old_path) {
            self.trees.insert(new_path.to_owned(), tree);
        }
        for map in [&mut self.focused_panes, &mut self.maximized_panes] {
            if let Some(value) = map.remove(old_path) {
                map.insert(new_path.to_owned(), value);
            }
        }
        if let Some(info) = self.sidebar_info.remove(old_path) {
            self.sidebar_info.insert(new_path.to_owned(), info);
        }
        if self.selected.as_deref() == Some(old_path) {
            self.selected = Some(new_path.to_owned());
        }
        if let Some(session) = &mut self.session {
            session.migrate_workspace_path(old_path, new_path);
        }
        self.schedule_save(cx);
    }

    /// Drop everything held for a workspace, ending its terminals.
    /// Archive a workspace: stop its terminals, remove it, and delete
    /// `expected_branch` if given. A dialog that asked for it (by id) is
    /// closed, or shows what went wrong.
    pub(super) fn archive_workspace_now(
        &mut self,
        workspace: Workspace,
        expected_branch: Option<String>,
        dialog_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        // Its terminals go first, so nothing is running inside the
        // directory while it is removed.
        self.forget_workspace(&workspace.path);
        cx.spawn_in(window, async move |this, cx| {
            let archived = {
                let workspace = workspace.clone();
                cx.background_executor()
                    .spawn(async move {
                        let mut manager = manager.lock();
                        let archived = manager.archive_workspace_deleting_branch(
                            &workspace.id,
                            expected_branch.as_deref(),
                        )?;
                        let repo_id = tempest_core::workspace::stable_id(&workspace.repo_path);
                        let workspaces = manager.workspaces(&repo_id);
                        Ok::<_, VcsError>((repo_id, workspaces, archived))
                    })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| match archived {
                Ok((repo_id, workspaces, archived)) => {
                    this.workspaces.insert(repo_id, workspaces);
                    let same_dialog =
                        this.dialog.as_ref().is_some_and(|state| Some(state.id) == dialog_id);
                    if same_dialog {
                        this.dialog = None;
                    }
                    if this.selected.as_deref() == Some(workspace.path.as_str()) {
                        this.selected = None;
                        let next =
                            this.workspaces.values().flatten().next().map(|ws| ws.path.clone());
                        if let Some(next) = next {
                            this.select_workspace(&next, window, cx);
                        }
                    }
                    if let Some(error) = archived.branch_delete_error {
                        this.notice = Some(error);
                    }
                    if same_dialog {
                        this.focus_current_tab(window, cx);
                    }
                    cx.notify();
                }
                Err(error) => {
                    if this.dialog.as_ref().is_some_and(|state| Some(state.id) == dialog_id) {
                        this.fail_dialog(error.0, cx);
                    } else {
                        this.notice = Some(error.0);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn forget_workspace(&mut self, path: &str) {
        self.trees.remove(path);
        self.forget_run_pane(path);
        self.focused_panes.remove(path);
        self.maximized_panes.remove(path);
        self.sidebar_info.remove(path);
        self.drop_closed_terminals();
    }

    // --- Rendering ---

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        primary: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .px_3()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .text_size(px(12.))
            .when(primary, |button| button.bg(theme::blue()).text_color(theme::crust()))
            .when(!primary, |button| button.bg(theme::surface1()))
            .hover(|style| style.opacity(0.85))
            .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            .child(label)
            .into_any_element()
    }

    pub(super) fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.dialog.as_ref()?;
        let label =
            |text: &'static str| div().text_size(px(11.)).text_color(theme::subtext()).child(text);
        let field = |input: &Entity<InputState>| {
            div()
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .child(Input::new(input).appearance(false))
        };

        let (title, body, confirm): (SharedString, AnyElement, &'static str) = match &state.dialog {
            Dialog::New { repo, name, branch, branches } => {
                let typed = branch.read(cx).value();
                let typed = typed.trim();
                let badge = if typed.is_empty() {
                    None
                } else if branches.iter().any(|existing| existing == typed) {
                    Some(("existing", theme::green()))
                } else {
                    Some(("new", theme::blue()))
                };
                let branch_label = match repo.vcs_type {
                    VcsType::Git => "Branch",
                    VcsType::Jj => "Start from bookmark",
                };
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Name"))
                    .child(field(name))
                    .child(div().flex().items_center().gap_2().child(label(branch_label)).children(
                        badge.map(|(text, color)| {
                            div().text_size(px(10.)).text_color(color).child(text)
                        }),
                    ))
                    .child(field(branch))
                    .children(branch_suggestions(branches, typed, branch, cx))
                    .into_any_element();
                (format!("New Workspace in {}", repo.name).into(), body, "Create")
            }
            Dialog::Rename { workspace, name } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("New name"))
                    .child(field(name))
                    .into_any_element();
                (format!("Rename {}", workspace.name).into(), body, "Rename")
            }
            Dialog::Archive { workspace, vcs, branch, delete_branch } => {
                let branch_row = match branch {
                    ArchiveBranchState::Pending => Some(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Checking branch…")
                            .into_any_element(),
                    ),
                    ArchiveBranchState::Ready(Some(branch)) => {
                        let text = match vcs {
                            VcsType::Git => format!("Also delete the branch {branch}"),
                            VcsType::Jj => format!("Also forget the bookmark {branch}"),
                        };
                        Some(
                            Checkbox::new("archive-delete-branch")
                                .debug_selector(|| "archive-delete-branch".to_owned())
                                .small()
                                .checked(*delete_branch)
                                .disabled(state.busy)
                                .label(text)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        dialog: Dialog::Archive { delete_branch, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        *delete_branch = *checked;
                                        cx.notify();
                                    }
                                }))
                                .into_any_element(),
                        )
                    }
                    ArchiveBranchState::Ready(None) => None,
                };
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_size(px(13.)).text_color(theme::subtext()).child(format!(
                        "This removes the workspace and its directory, including uncommitted changes:\n{}",
                        workspace.path
                    )))
                    .children(branch_row)
                    .into_any_element();
                (format!("Archive {}?", workspace.name).into(), body, "Archive")
            }
            Dialog::RepoSettings {
                repo,
                draft,
                prepare,
                archive,
                script_name,
                script_command,
                script_file,
                script_from_file,
                script_parameters,
                declared,
            } => {
                let area = |input: &Entity<TextareaState>| {
                    div()
                        .h(px(64.))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .overflow_hidden()
                        .child(Textarea::new(input).appearance(false).h(px(64.)))
                };
                let toggle = |id: &'static str,
                              text: &'static str,
                              on: bool,
                              cx: &mut Context<Self>,
                              change: fn(&mut RepoSettings, bool)| {
                    div()
                        .id(id)
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_size(px(12.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(DialogState {
                                dialog: Dialog::RepoSettings { draft, .. },
                                ..
                            }) = &mut this.dialog
                            {
                                change(draft, !on);
                                cx.notify();
                            }
                        }))
                        .child(crate::vcs_view::check_box(on))
                        .child(text)
                };
                let shown = |hidden: Option<bool>| hidden != Some(true);
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Prepare workspace script"))
                    .child(area(prepare))
                    .child(label("Archive workspace script"))
                    .child(area(archive))
                    .child(label("Scripts offered by Run Script (click one to hide it)"))
                    .child(toggle(
                        "repo-package-scripts",
                        "package.json scripts",
                        shown(draft.disable_package_scripts),
                        cx,
                        |settings, on| settings.disable_package_scripts = Some(!on),
                    ))
                    .children(declared_scripts("package.json", declared, draft, cx))
                    .child(toggle(
                        "repo-maven-scripts",
                        "Maven goals",
                        shown(draft.disable_maven_scripts),
                        cx,
                        |settings, on| settings.disable_maven_scripts = Some(!on),
                    ))
                    .children(declared_scripts("Maven", declared, draft, cx))
                    .child(toggle(
                        "repo-gradle-scripts",
                        "Gradle tasks",
                        shown(draft.disable_gradle_scripts),
                        cx,
                        |settings, on| settings.disable_gradle_scripts = Some(!on),
                    ))
                    .children(declared_scripts("Gradle", declared, draft, cx));
                for (index, script) in draft.custom_scripts.iter().flatten().enumerate() {
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(div().flex_none().child(script.name.clone()))
                            .children(script.parameters.as_ref().filter(|p| !p.is_empty()).map(
                                |parameters| {
                                    let names: Vec<&str> =
                                        parameters.iter().map(|p| p.name.as_str()).collect();
                                    div()
                                        .flex_none()
                                        .text_size(px(10.))
                                        .text_color(theme::blue())
                                        .child(format!("asks for {}", names.join(", ")))
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .font_family("Menlo")
                                    .text_color(theme::overlay())
                                    .child(
                                        script.script_path.clone().unwrap_or(script.script.clone()),
                                    ),
                            )
                            // A script kept in a file is edited there, in a tab.
                            .children(script.script_path.clone().map(|script_path| {
                                div()
                                    .id(SharedString::from(format!("repo-script-edit-{index}")))
                                    .debug_selector(move || format!("repo-script-edit-{index}"))
                                    .flex_none()
                                    .cursor_pointer()
                                    .text_color(theme::blue())
                                    .tooltip(|window, cx| {
                                        gpui_kit::component::tooltip::Tooltip::new(
                                            "Save, and open the file in the editor",
                                        )
                                        .build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(state) =
                                            this.dialog.as_mut().filter(|state| !state.busy)
                                        {
                                            state.then_edit = Some(script_path.clone());
                                        }
                                        this.submit_dialog(window, cx);
                                    }))
                                    .child("Edit")
                            }))
                            .child(
                                div()
                                    .id(SharedString::from(format!("repo-script-remove-{index}")))
                                    .cursor_pointer()
                                    .text_color(theme::overlay())
                                    .hover(|style| style.text_color(theme::red()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(DialogState {
                                            dialog: Dialog::RepoSettings { draft, .. },
                                            ..
                                        }) = &mut this.dialog
                                            && let Some(scripts) = &mut draft.custom_scripts
                                            && index < scripts.len()
                                        {
                                            scripts.remove(index);
                                            cx.notify();
                                        }
                                    }))
                                    .child("×"),
                            ),
                    );
                }
                // A new script runs a command, or a file.
                let from_file = *script_from_file;
                let kind =
                    |id: &'static str, text: &'static str, file: bool, cx: &mut Context<Self>| {
                        crate::vcs_view::button(id, text)
                            .debug_selector(move || id.to_owned())
                            .when(file == from_file, |button| {
                                button.bg(theme::surface1()).text_color(theme::text())
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(DialogState {
                                    dialog: Dialog::RepoSettings { script_from_file, .. },
                                    ..
                                }) = &mut this.dialog
                                {
                                    *script_from_file = file;
                                    cx.notify();
                                }
                            }))
                    };
                let runs = if from_file {
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().child(field(script_file)))
                        .child(crate::vcs_view::button("repo-script-browse", "Browse…").on_click(
                            cx.listener({
                                let script_file = script_file.clone();
                                move |this, _, window, cx| {
                                    this.browse_for_file(script_file.clone(), window, cx)
                                }
                            }),
                        ))
                } else {
                    div().flex_1().child(field(script_command))
                };
                let body = body
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().flex_1().child(label("Add a script")))
                            .child(kind("repo-script-command", "Command", false, cx))
                            .child(kind("repo-script-file", "File", true, cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().w(px(120.)).flex_none().child(field(script_name)))
                            .child(runs),
                    )
                    .child(field(script_parameters))
                    .child(label("Language servers"))
                    .child(toggle(
                        "repo-lsp",
                        "Start language servers in this repository",
                        draft.disable_lsp != Some(true),
                        cx,
                        |settings, on| settings.disable_lsp = Some(!on),
                    ))
                    .into_any_element();
                (format!("Settings for {}", repo.name).into(), body, "Save")
            }
            Dialog::Clone { url, path, with_jj, colocate } => {
                let toggle = |id: &'static str,
                              text: &'static str,
                              on: bool,
                              cx: &mut Context<Self>,
                              flip: fn(&mut Dialog)| {
                    div()
                        .id(id)
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_size(px(12.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(state) = &mut this.dialog {
                                flip(&mut state.dialog);
                                cx.notify();
                            }
                        }))
                        .child(crate::vcs_view::check_box(on))
                        .child(text)
                };
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Address"))
                    .child(field(url))
                    .child(label("Where to put it (empty: ~/tempest/repos/<its name>)"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().child(field(path)))
                            .child(crate::vcs_view::button("clone-browse", "Browse…").on_click(
                                cx.listener({
                                    let path = path.clone();
                                    move |this, _, window, cx| {
                                        this.browse_for_folder(path.clone(), window, cx)
                                    }
                                }),
                            )),
                    )
                    .child(toggle("clone-with-jj", "Clone with Jujutsu", *with_jj, cx, |dialog| {
                        if let Dialog::Clone { with_jj, .. } = dialog {
                            *with_jj = !*with_jj;
                        }
                    }))
                    .when(*with_jj, |body| {
                        body.child(toggle(
                            "clone-colocate",
                            "Keep a .git beside it (colocate)",
                            *colocate,
                            cx,
                            |dialog| {
                                if let Dialog::Clone { colocate, .. } = dialog {
                                    *colocate = !*colocate;
                                }
                            },
                        ))
                    })
                    .into_any_element();
                ("Add Remote Repository".into(), body, "Clone")
            }
            Dialog::AddHost { target, aliases, install } => {
                let mut chips = div().flex().flex_wrap().gap_1();
                for alias in aliases {
                    let (target, name) = (target.clone(), alias.clone());
                    chips = chips.child(
                        crate::vcs_view::button(
                            SharedString::from(format!("host-alias-{alias}")),
                            alias.clone(),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                target.update(cx, |input, cx| {
                                    input.set_value(name.clone(), window, cx)
                                });
                                // Another host: whether it needs herdr-core is not known yet.
                                if let Some(state) = &mut this.dialog {
                                    state.error = None;
                                    if let Dialog::AddHost { install, .. } = &mut state.dialog {
                                        *install = false;
                                    }
                                }
                                cx.notify();
                            },
                        )),
                    );
                }
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_size(px(12.)).text_color(theme::overlay()).child(
                        "Terminals and agents can run on another machine you reach with ssh. \
                             Its keys, jump hosts and options stay in your ssh configuration.",
                    ))
                    .child(label("Host"))
                    .child(field(target))
                    .when(!aliases.is_empty(), |body| {
                        body.child(label("From ~/.ssh/config")).child(chips)
                    })
                    .into_any_element();
                ("Add SSH Host".into(), body, if *install { "Install and Add" } else { "Add" })
            }
            Dialog::AddHostFolder { machine, path } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Folder on that machine"))
                    .child(field(path))
                    .into_any_element();
                (format!("Add a Folder on {machine}").into(), body, "Add")
            }
            Dialog::LinkPr { url, .. } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Pull request address"))
                    .child(field(url))
                    .into_any_element();
                ("Link a Pull Request".into(), body, "Link")
            }
            Dialog::ReviewPr { number, .. } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Pull request number"))
                    .child(field(number))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("It is fetched and checked out into a workspace of its own."),
                    )
                    .into_any_element();
                ("Review a Pull Request".into(), body, "Check Out")
            }
            Dialog::Onboarding { root, programs } => {
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Parallel coding agents, each in their own workspace."),
                    )
                    .child(label("Workspace Root"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().child(field(root)))
                            .child(
                                crate::vcs_view::button("onboarding-browse", "Browse…").on_click(
                                    cx.listener({
                                        let root = root.clone();
                                        move |this, _, window, cx| {
                                            this.browse_for_folder(root.clone(), window, cx)
                                        }
                                    }),
                                ),
                            ),
                    )
                    .child(label("Tools"));
                for (name, found, optional) in programs {
                    let (mark, colour, note) = match (found, optional) {
                        (true, _) => ("✓", theme::green(), ""),
                        (false, true) => ("–", theme::overlay(), "Not installed"),
                        (false, false) => ("✕", theme::red(), "Not found"),
                    };
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(div().w(px(12.)).text_color(colour).child(mark))
                            .child(div().font_family("Menlo").child(*name))
                            .child(div().flex_1())
                            .child(div().text_color(colour).child(note)),
                    );
                }
                ("Welcome to Tempest".into(), body.into_any_element(), "Get Started")
            }
            Dialog::ScriptParameters { choice, values, .. } => {
                let mut body = div().flex().flex_col().gap_2();
                for (parameter, value) in choice.parameters.iter().zip(values) {
                    let shown = if parameter.display_name.is_empty() {
                        parameter.name.clone()
                    } else {
                        parameter.display_name.clone()
                    };
                    body = body
                        .child(div().text_size(px(11.)).text_color(theme::subtext()).child(shown))
                        .child(field(value));
                }
                (format!("Run {}", choice.name).into(), body.into_any_element(), "Run")
            }
            Dialog::NewEntry { dir, folder, name } => {
                let shown = dir.rsplit('/').next().unwrap_or(dir).to_owned();
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Name"))
                    .child(field(name))
                    .into_any_element();
                let what = if *folder { "Folder" } else { "File" };
                (format!("New {what} in {shown}").into(), body, "Create")
            }
            Dialog::OpenPr { workspace, vcs, bookmark, title, body, draft, uncommitted } => {
                let is_jj = *vcs == VcsType::Jj;
                let draft = *draft;
                let mut form = div().flex().flex_col().gap_2().child(
                    div().text_size(px(12.)).text_color(theme::overlay()).child(if is_jj {
                        "Set a bookmark and push to create a PR"
                    } else {
                        "Push current branch and create a PR"
                    }),
                );
                if *uncommitted > 0 {
                    form =
                        form
                            .child(div().text_size(px(12.)).text_color(theme::red()).child(format!(
                            "{uncommitted} uncommitted change{} will not be in the pull request.",
                            if *uncommitted == 1 { "" } else { "s" }
                        )));
                }
                if is_jj {
                    form = form.child(label("Bookmark")).child(field(bookmark));
                }
                let body = form
                    .child(label("Title"))
                    .child(field(title))
                    .child(label("Description"))
                    .child(
                        div()
                            .h(px(110.))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .overflow_hidden()
                            .child(Textarea::new(body).appearance(false).h(px(110.))),
                    )
                    .child(
                        div()
                            .id("pr-draft")
                            .flex()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(DialogState {
                                    dialog: Dialog::OpenPr { draft, .. },
                                    ..
                                }) = &mut this.dialog
                                {
                                    *draft = !*draft;
                                    cx.notify();
                                }
                            }))
                            .child(crate::vcs_view::check_box(draft))
                            .child("Open as a draft"),
                    )
                    .into_any_element();
                (format!("Open PR for {}", workspace.name).into(), body, "Open PR")
            }
        };

        let card = div()
            .w(px(440.))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div().text_size(px(14.)).font_weight(gpui_kit::FontWeight::SEMIBOLD).child(title),
            )
            .child(body)
            .children(
                state
                    .error
                    .clone()
                    .map(|error| div().text_size(px(12.)).text_color(theme::red()).child(error)),
            )
            .child({
                let pending = matches!(
                    state.dialog,
                    Dialog::Archive { branch: ArchiveBranchState::Pending, .. }
                );
                let confirm_label = if state.busy {
                    "Working…"
                } else if pending {
                    "Checking…"
                } else {
                    confirm
                };
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(self.button("dialog-cancel", "Cancel", false, cx, |this, window, cx| {
                        this.close_dialog(window, cx)
                    }))
                    .child(div().when(state.busy || pending, |el| el.opacity(0.5)).child(
                        self.button(
                            "dialog-confirm",
                            confirm_label,
                            true,
                            cx,
                            |this, window, cx| this.submit_dialog(window, cx),
                        ),
                    ))
            });

        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_start()
                .justify_center()
                .pt(px(120.))
                .bg(gpui_kit::black().opacity(0.4))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                )
                .child(card)
                .into_any_element(),
        )
    }

    /// The menu shown by right-clicking a repository.
    pub(super) fn render_repo_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (position, repo) = self.repo_menu.as_ref()?;
        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let (new_in, refresh, remove) = (repo.id.clone(), repo.id.clone(), repo.clone());
        let list = div()
            .min_w(px(180.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.repo_menu = None;
                cx.notify();
            }))
            .child(item("repo-new-workspace", "New Workspace…", false).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.open_new_workspace(&new_in, window, cx);
                },
            )))
            .child(item("repo-settings", "Repository Settings…", false).on_click(cx.listener({
                let repo = repo.clone();
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.open_repo_settings(repo.clone(), window, cx);
                }
            })))
            .child(item("repo-refresh", "Refresh Workspaces", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.repo_menu = None;
                    this.refresh_repo_workspaces(refresh.clone(), cx);
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("repo-remove", "Remove Repository", true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.remove_repository(remove.clone(), window, cx);
                },
            )));
        Some(
            deferred(anchored().position(*position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    /// Edit a repository's settings.
    pub(super) fn open_repo_settings(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = Box::new(self.repo_settings.get(&repo.path).cloned().unwrap_or_default());
        let repo_path = repo.path.clone();
        let area = |text: &str, hint: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            let text = text.to_owned();
            cx.new(|cx| {
                let mut state = TextareaState::new(window, cx).placeholder(hint);
                state.set_value(text, window, cx);
                state
            })
        };
        let prepare = area(&draft.prepare_script, "e.g. npm install", window, cx);
        let archive = area(&draft.archive_script, "e.g. docker compose down", window, cx);
        let script_name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let script_command = cx.new(|cx| InputState::new(window, cx).placeholder("Command"));
        let script_file = cx.new(|cx| {
            InputState::new(window, cx).placeholder("/path/to/script.sh, or one in the workspace")
        });
        let script_parameters = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Asks for (optional): TICKET, BRANCH_NAME=Branch name")
        });
        self.open_dialog(
            Dialog::RepoSettings {
                repo,
                draft,
                prepare,
                archive,
                script_name,
                script_command,
                script_file,
                script_from_file: false,
                script_parameters,
                declared: Vec::new(),
            },
            window,
            cx,
        );
        // What the build files declare, so that single scripts can be
        // hidden. Reading them is not for the main thread.
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    use tempest_core::scripts;
                    let dir = std::path::Path::new(&repo_path);
                    let named = |source: &'static str, found: Vec<scripts::Script>| {
                        found.into_iter().map(move |script| (source, script.name))
                    };
                    let all: Vec<(&'static str, String)> =
                        named("package.json", scripts::package_scripts(dir))
                            .chain(named("Maven", scripts::maven_scripts(dir)))
                            .chain(named("Gradle", scripts::gradle_scripts(dir)))
                            .collect();
                    (repo_path, all)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { repo, declared, .. }, ..
                }) = &mut this.dialog
                    && repo.path == found.0
                {
                    *declared = found.1;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Let the user pick a folder in the system's own panel, and put its
    /// path in an input.
    fn browse_for_folder(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = input.update_in(cx, |input, window, cx| {
                input.set_value(path.to_string_lossy().into_owned(), window, cx);
            });
        })
        .detach();
    }

    /// Let the user pick a file in the system's own panel, and put its
    /// path in an input.
    fn browse_for_file(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = input.update_in(cx, |input, window, cx| {
                input.set_value(path.to_string_lossy().into_owned(), window, cx);
            });
        })
        .detach();
    }

    /// Open a custom script's file in an editor tab, making it first if
    /// it is not there yet. A path that is not absolute is in the
    /// workspace, where the script is run from; one kept with a `~` is
    /// in the home directory.
    pub(super) fn edit_script_file(
        &mut self,
        repo_path: &str,
        script_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The workspace in front, if it is one of this repository's.
        let workspace = self
            .selected
            .as_ref()
            .filter(|selected| {
                self.workspaces.values().flatten().any(|workspace| {
                    &workspace.path == *selected && workspace.repo_path == repo_path
                })
            })
            .cloned()
            .unwrap_or_else(|| repo_path.to_owned());
        // The file Run runs: both ask `script_file` where it is.
        let file = tempest_core::scripts::script_file(
            &script_path,
            &workspace,
            &tempest_core::config::home_dir(),
        );
        cx.spawn_in(window, async move |this, cx| {
            let made = {
                let file = file.clone();
                cx.background_executor()
                    .spawn(async move { tempest_core::scripts::ensure_script_file(&file) })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| match made {
                Ok(()) => this.open_file(&file.to_string_lossy(), None, None, window, cx),
                Err(error) => {
                    this.notice = Some(format!("Could not make {}: {error}", file.display()));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask for a repository to clone.
    pub(super) fn open_clone_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://github.com/owner/repository.git")
        });
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("~/tempest/repos/…"));
        self.open_dialog(Dialog::Clone { url, path, with_jj: false, colocate: false }, window, cx);
    }

    /// Ask version control again which workspaces a repository has.
    fn refresh_repo_workspaces(&mut self, repo_id: String, cx: &mut Context<Self>) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let id = repo_id.clone();
            let workspaces = cx
                .background_executor()
                .spawn(async move { manager.lock().refresh_workspaces(&id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.workspaces.insert(repo_id, workspaces);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Take a repository out of Tempest, once the user has agreed. Its
    /// files, and its workspaces on disk, are left as they are.
    fn remove_repository(&mut self, repo: SourceRepo, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Remove “{}” from Tempest?", repo.name),
            Some("The repository and its workspaces stay on disk."),
            &["Remove", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let id = repo.id.clone();
            let removed = cx
                .background_executor()
                .spawn(async move {
                    let mut manager = manager.lock();
                    manager.remove_repo(&id).map(|()| manager.repos())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match removed {
                    Ok(repos) => {
                        // Its workspace is no longer the one in front.
                        let gone = this.workspaces.remove(&repo.id).unwrap_or_default();
                        for workspace in &gone {
                            this.forget_run_pane(&workspace.path);
                        }
                        if gone
                            .iter()
                            .any(|workspace| Some(&workspace.path) == this.selected.as_ref())
                        {
                            this.selected = None;
                        }
                        this.repos = repos;
                    }
                    Err(error) => {
                        this.notice = Some(format!("Could not remove {}: {}", repo.name, error.0))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.context_menu.as_ref()?;
        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let is_default = menu.workspace.name == "default";
        let (rename_target, archive_target) = (menu.workspace.clone(), menu.workspace.clone());
        let mut list = div()
            .min_w(px(180.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }));
        // Open the workspace's directory in whatever is installed.
        for app in &self.installed_apps {
            let (id, target) = (app.id, menu.workspace.path.clone());
            list = list.child(
                div()
                    .id(SharedString::from(format!("menu-open-{id}")))
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.context_menu = None;
                        this.open_workspace_in(id, &target, window, cx);
                    }))
                    .child(format!("Open in {}", app.name)),
            );
        }
        if !self.installed_apps.is_empty() {
            list = list.child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()));
        }
        // The branch the sidebar shows, already read in the background; a
        // detached HEAD or a change with no bookmark has none to copy.
        let branch =
            self.sidebar_info.get(&menu.workspace.path).and_then(|info| info.bookmark_name.clone());
        if let Some(branch) = branch {
            list = list.child(item("menu-copy-branch", "Copy Branch Name", false).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.context_menu = None;
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(branch.clone()));
                    cx.notify();
                }),
            ));
        }
        let hide_target = menu.workspace.path.clone();
        let is_hidden = self.is_workspace_hidden(&hide_target);
        list = list.child(
            item("menu-hide", if is_hidden { "Show in Sidebar" } else { "Hide in Sidebar" }, false)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.context_menu = None;
                    this.set_workspace_hidden(&hide_target, !is_hidden, cx);
                })),
        );
        let mute_target = menu.workspace.path.clone();
        let mute_label = if self.is_workspace_muted(&mute_target) {
            "Unmute Notifications"
        } else {
            "Mute Notifications"
        };
        list = list
            .child(item("menu-mute", mute_label, false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.context_menu = None;
                    this.toggle_workspace_muted(&mute_target, cx);
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()));
        if is_default {
            // The repository's own directory can be neither renamed nor archived.
            list = list.child(
                div()
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Default workspace"),
            );
        } else {
            list = list
                .child(item("menu-rename", "Rename…", false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.open_rename_workspace(rename_target.clone(), window, cx)
                    },
                )))
                .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
                .child(item("menu-archive", "Archive…", true).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.open_archive_workspace(archive_target.clone(), window, cx)
                    },
                )));
        }
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }
}

/// Where a repository's settings keep the names of scripts not to offer.
fn hidden_scripts<'a>(settings: &'a mut RepoSettings, source: &str) -> &'a mut Option<Vec<String>> {
    match source {
        "Maven" => &mut settings.hidden_maven_scripts,
        "Gradle" => &mut settings.hidden_gradle_scripts,
        _ => &mut settings.hidden_package_scripts,
    }
}

/// The scripts of one kind that the build files declare, each to click:
/// a hidden one is struck through and is not offered by Run.
fn declared_scripts(
    source: &'static str,
    declared: &[(&'static str, String)],
    draft: &RepoSettings,
    cx: &mut Context<AppView>,
) -> Option<AnyElement> {
    let names: Vec<&String> =
        declared.iter().filter(|(from, _)| *from == source).map(|(_, name)| name).collect();
    if names.is_empty() {
        return None;
    }
    let mut draft_copy = draft.clone();
    let hidden = hidden_scripts(&mut draft_copy, source).clone().unwrap_or_default();
    let mut row = div().pl_6().flex().flex_wrap().gap_1();
    for name in names {
        let is_hidden = hidden.contains(name);
        let clicked = name.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("repo-script-{source}-{name}")))
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .cursor_pointer()
                .text_size(px(11.))
                .border_1()
                .border_color(theme::surface1())
                .when(is_hidden, |chip| chip.line_through().text_color(theme::overlay()))
                .hover(|style| style.bg(theme::surface1()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(DialogState {
                        dialog: Dialog::RepoSettings { draft, .. }, ..
                    }) = &mut this.dialog
                    {
                        let list = hidden_scripts(draft, source);
                        let names = list.get_or_insert_with(Vec::new);
                        match names.iter().position(|hidden| *hidden == clicked) {
                            Some(index) => {
                                names.remove(index);
                            }
                            None => names.push(clicked.clone()),
                        }
                        if names.is_empty() {
                            *list = None;
                        }
                        cx.notify();
                    }
                }))
                .child(name.clone()),
        );
    }
    Some(row.into_any_element())
}

/// What a script asks for, as typed: `NAME` or `NAME=What to call it`,
/// with commas between. A name is an environment variable's.
fn parse_parameters(typed: &str) -> Result<Vec<tempest_core::config::ScriptParameter>, String> {
    let mut parameters = Vec::new();
    for part in typed.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        let (name, shown) = match part.split_once('=') {
            Some((name, shown)) => (name.trim(), shown.trim()),
            None => (part, part),
        };
        if !tempest_core::secrets::is_valid_env_var_name(name) {
            return Err(format!("“{name}” cannot be the name of a parameter"));
        }
        if parameters.iter().any(|known: &tempest_core::config::ScriptParameter| known.name == name)
        {
            return Err(format!("{name} is asked for twice"));
        }
        let display_name = if shown.is_empty() { name } else { shown }.to_owned();
        parameters
            .push(tempest_core::config::ScriptParameter { name: name.to_owned(), display_name });
    }
    Ok(parameters)
}

/// The existing branches that match what has been typed, to pick from.
/// Nothing is listed once the text is a branch's whole name.
fn branch_suggestions(
    branches: &[String],
    typed: &str,
    input: &Entity<InputState>,
    cx: &mut Context<AppView>,
) -> Option<AnyElement> {
    const SHOWN: usize = 6;
    let matching = matching_branches(branches, typed);
    if matching.is_empty() || matching == [typed] {
        return None;
    }
    let mut list = div()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .overflow_hidden();
    for (index, name) in matching.iter().take(SHOWN).enumerate() {
        let (input, chosen) = (input.clone(), (*name).to_owned());
        list = list.child(
            div()
                .id(SharedString::from(format!("branch-suggestion-{index}")))
                .px_2()
                .py_1()
                .text_size(px(12.))
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface1()))
                .on_click(cx.listener(move |_, _, window, cx| {
                    input.update(cx, |input, cx| {
                        input.set_value(chosen.clone(), window, cx);
                        input.focus(window, cx);
                    });
                    cx.notify();
                }))
                .child((*name).to_owned()),
        );
    }
    if matching.len() > SHOWN {
        list = list.child(
            div()
                .px_2()
                .py_1()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(format!("{} more: keep typing", matching.len() - SHOWN)),
        );
    }
    Some(list.into_any_element())
}

/// Branches whose names contain what was typed, whatever the case: those
/// that start with it first, then the rest, each in the order given.
fn matching_branches<'a>(branches: &'a [String], typed: &str) -> Vec<&'a str> {
    let wanted = typed.trim().to_lowercase();
    let (mut starting, mut containing) = (Vec::new(), Vec::new());
    for name in branches {
        let lower = name.to_lowercase();
        if lower.starts_with(&wanted) {
            starting.push(name.as_str());
        } else if lower.contains(&wanted) {
            containing.push(name.as_str());
        }
    }
    starting.extend(containing);
    starting
}

impl AppView {
    /// On the first run (no config file yet), ask where workspaces go and
    /// say which tools were found.
    pub(super) fn offer_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.config.clone();
        let config_file = self.paths.config_file();
        cx.spawn_in(window, async move |this, cx| {
            let programs = cx
                .background_executor()
                .spawn(async move {
                    if config_file.exists() {
                        return None;
                    }
                    let resolver = tempest_core::config::PathResolver::default();
                    let found = |name: &str, configured: &Option<String>| {
                        resolver.resolve(name, configured.as_deref()).is_ok()
                    };
                    Some(vec![
                        ("git", found("git", &config.git_path), false),
                        ("jj", found("jj", &config.jj_path), true),
                        ("claude", found("claude", &config.claude_path), false),
                        ("codex", found("codex", &config.codex_path), true),
                        ("agy", found("agy", &config.antigravity_path), true),
                        ("gh", found("gh", &config.gh_path), true),
                    ])
                })
                .await;
            let Some(programs) = programs else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let default = this.config.workspace_root.clone();
                let root = cx.new(|cx| InputState::new(window, cx).default_value(default));
                this.open_dialog(Dialog::Onboarding { root, programs }, window, cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{app_on_repo, eventually, git};
    use super::*;
    use gpui_kit::TestAppContext;
    use tempest_core::types::PaneTabKind;

    #[test]
    fn a_scripts_parameters_are_read_as_typed() {
        let read = |typed: &str| {
            parse_parameters(typed)
                .map(|all| all.into_iter().map(|p| (p.name, p.display_name)).collect::<Vec<_>>())
        };
        let pair = |name: &str, shown: &str| (name.to_owned(), shown.to_owned());
        assert_eq!(read(""), Ok(vec![]));
        assert_eq!(
            read(" TICKET, BRANCH_NAME = Branch name ,"),
            Ok(vec![pair("TICKET", "TICKET"), pair("BRANCH_NAME", "Branch name")])
        );
        assert!(read("two words").is_err());
        assert!(read("A, A=again").is_err());
    }

    #[test]
    fn branches_are_suggested_by_what_was_typed() {
        let branches: Vec<String> =
            ["main", "feature/login", "Fix/main-menu", "release"].map(str::to_owned).into();
        assert_eq!(matching_branches(&branches, "MAIN"), ["main", "Fix/main-menu"]);
        assert_eq!(matching_branches(&branches, " f"), ["feature/login", "Fix/main-menu"]);
        assert_eq!(matching_branches(&branches, "").len(), 4);
        assert!(matching_branches(&branches, "nothing").is_empty());
    }

    #[gpui_kit::test]
    fn files_opened_lately_are_offered_once_closed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let notes = format!("{}/notes.txt", scratch.workspace);
        std::fs::write(scratch.repo.join("other.txt"), "other\n").unwrap();
        let other = format!("{}/other.txt", scratch.workspace);
        for file in [&notes, &other] {
            view.update_in(cx, |app, window, cx| app.open_file(file, None, None, window, cx));
            cx.run_until_parked();
        }
        let offered = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                app.run_command("palette.recent-files", window, cx)
            });
            let listed = view.read_with(cx, |app, _| {
                app.palette.as_ref().unwrap().files.as_ref().unwrap().files.to_vec()
            });
            view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
            listed
        };
        // Both are open, so neither is offered.
        assert!(offered(cx).is_empty());

        // Close the first; it is offered, and Enter opens it again.
        let (pane, tab) = view.read_with(cx, |app, _| {
            let pane = app.current_pane().unwrap();
            let tab = pane.tabs.iter().find(|tab| tab.editor_file_path.as_deref() == Some(&notes));
            (pane.id.clone(), tab.unwrap().id.clone())
        });
        view.update_in(cx, |app, window, cx| app.close_tab_now(&pane, &tab, window, cx));
        cx.run_until_parked();
        assert_eq!(offered(cx), std::slice::from_ref(&notes));
        view.update_in(cx, |app, window, cx| app.run_command("palette.recent-files", window, cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            let tab = app.current_pane().and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(tab.editor_file_path.as_deref(), Some(notes.as_str()));
        });
    }

    #[gpui_kit::test]
    fn the_toolbar_opens_tabs_and_panes(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let panes = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                let (_, tree) = app.current_tree().unwrap();
                tree.all_panes()
                    .iter()
                    .map(|pane| pane.tabs.iter().map(|tab| tab.kind).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(panes(cx), [[PaneTabKind::Shell]]);
        // New: a tab in the pane in front. Split: a pane beside it.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::HistoryViewer, false, false, window, cx)
        });
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, true, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            panes(cx),
            [vec![PaneTabKind::Shell, PaneTabKind::HistoryViewer], vec![PaneTabKind::KeymapHelp]]
        );
        // The frame draws with every part of it showing.
        view.update_in(cx, |app, window, cx| {
            app.run_command("run-pane.toggle", window, cx);
            app.run_command("session-panel.toggle", window, cx);
            app.run_command("sidebar.files", window, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.run_command("sidebar.attention", window, cx));
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn the_edges_of_the_side_panels_and_the_run_pane_drag(cx: &mut TestAppContext) {
        use gpui_kit::{Modifiers, MouseButton, point};
        let (scratch, view, cx) = app_on_repo(cx);
        let drag = |from: gpui_kit::Point<gpui_kit::Pixels>,
                    to: gpui_kit::Point<gpui_kit::Pixels>,
                    cx: &mut gpui_kit::VisualTestContext| {
            cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
            cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
            cx.run_until_parked();
        };
        // The sidebar's edge is past the activity bar and the sidebar.
        let edge = view.read_with(cx, |app, _| px(44.) + px(app.sidebar_width));
        drag(point(edge, px(300.)), point(edge + px(60.), px(300.)), cx);
        view.read_with(cx, |app, _| {
            assert_eq!(app.sidebar_width, 320.);
            assert!(app.edge_drag.is_none());
        });
        // It stops at its narrowest.
        drag(point(edge + px(60.), px(300.)), point(px(10.), px(300.)), cx);
        view.read_with(cx, |app, _| assert_eq!(app.sidebar_width, 180.));

        // The session panel's edge: dragging left widens it.
        view.update_in(cx, |app, window, cx| app.run_command("session-panel.toggle", window, cx));
        cx.run_until_parked();
        let (width, height) = cx.update(|window, _| {
            let size = window.viewport_size();
            (size.width, size.height)
        });
        let edge = view.read_with(cx, |app, _| width - px(app.session_panel_width));
        drag(point(edge, px(300.)), point(edge - px(40.), px(300.)), cx);
        view.read_with(cx, |app, _| assert_eq!(app.session_panel_width, 340.));

        // The Run pane's top edge: dragging up makes it taller.
        let workspace = scratch.workspace.clone();
        view.update_in(cx, |app, window, cx| app.run_command("run-pane.toggle", window, cx));
        cx.run_until_parked();
        let before = view.read_with(cx, |app, _| app.run_pane_height(&workspace));
        // Above the status bar by the pane's height.
        let top = height - px(34.) - px(before);
        drag(point(px(600.), top + px(1.)), point(px(600.), top - px(49.)), cx);
        view.read_with(cx, |app, _| assert_eq!(app.run_pane_height(&workspace), before + 50.));
    }

    #[gpui_kit::test]
    fn a_row_of_the_palette_can_be_clicked(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
        cx.simulate_input("keyboard shortcuts");
        cx.run_until_parked();
        // The first row, under the palette's input.
        let width = cx.update(|window, _| window.viewport_size().width);
        cx.simulate_click(gpui_kit::point(width / 2., px(160.)), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            let tab = app.current_pane().and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(tab.kind, PaneTabKind::KeymapHelp);
        });
    }

    #[gpui_kit::test]
    fn a_repository_is_cloned_and_gone_to(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let target = scratch.repo.parent().unwrap().join("clones/copy");
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        // Without an address nothing is tried.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| assert!(app.dialog.as_ref().unwrap().error.is_some()));
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::Clone { url, path, .. }, .. }) = &app.dialog
            else {
                panic!("the dialog is not open");
            };
            let (from, to) = (scratch.repo.to_string_lossy(), target.to_string_lossy());
            url.clone().update(cx, |input, cx| input.set_value(from.into_owned(), window, cx));
            path.clone().update(cx, |input, cx| input.set_value(to.into_owned(), window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the clone is among the repositories", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none() && app.repos.len() == 2)
        });
        assert!(target.join(".git").exists());
        // Its own workspace is the one in front.
        let real = target.canonicalize().unwrap();
        view.read_with(cx, |app, _| {
            let selected = std::path::PathBuf::from(app.selected.clone().unwrap());
            assert_eq!(selected.canonicalize().unwrap(), real);
        });
    }

    #[gpui_kit::test]
    fn a_missing_claude_settings_file_is_made_when_agreed_to(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let file = std::path::PathBuf::from(&scratch.workspace).join(".claude/settings.json");
        let ask = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                app.run_command("open-workspace-claude-settings", window, cx)
            });
            eventually(cx, "the question is asked", |cx| cx.has_pending_prompt());
        };
        // Declined, nothing is made.
        ask(cx);
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(!file.exists());
        // Agreed to, it is made and opened.
        ask(cx);
        cx.simulate_prompt_answer("Create");
        let path = file.to_string_lossy().into_owned();
        eventually(cx, "the file is open", |cx| {
            view.read_with(cx, |app, _| {
                app.current_pane()
                    .and_then(|pane| pane.selected_tab())
                    .is_some_and(|tab| tab.editor_file_path.as_deref() == Some(path.as_str()))
            })
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}\n");
    }

    #[gpui_kit::test]
    fn a_command_opens_its_tab_in_a_pane_to_the_side(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
        cx.simulate_input("keyboard shortcuts");
        cx.run_until_parked();
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            let (_, tree) = app.current_tree().unwrap();
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 2);
            // The new pane is on the right, with the shortcuts in it.
            assert_eq!(panes[1].selected_tab().unwrap().kind, PaneTabKind::KeymapHelp);
            assert_eq!(panes[0].tabs.len(), 1);
        });
    }

    #[gpui_kit::test]
    fn a_file_is_opened_in_a_pane_to_the_side(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("beside.txt"), "text\n").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("open-with-monaco", window, cx));
        eventually(cx, "the files are listed", |cx| {
            view.read_with(cx, |app, _| {
                app.palette
                    .as_ref()
                    .and_then(|palette| palette.files.as_ref())
                    .is_some_and(|list| !list.loading)
            })
        });
        cx.simulate_input("beside");
        cx.run_until_parked();
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            let (_, tree) = app.current_tree().unwrap();
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 2);
            // The first pane is as it was; the file is in the new one, in front.
            assert_eq!(panes[0].tabs.len(), 1);
            let tab = panes[1].selected_tab().unwrap();
            assert!(tab.editor_file_path.as_deref().is_some_and(|p| p.ends_with("/beside.txt")));
            assert_eq!(app.current_pane().unwrap().id, panes[1].id);
        });
    }

    #[gpui_kit::test]
    fn a_repositorys_settings_decide_which_scripts_are_offered(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("package.json"), r#"{"scripts":{"dev":"echo dev"}}"#)
            .unwrap();
        let repo = view.read_with(cx, |app, _| app.repos[0].clone());
        let offered = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.run_command("run-script", window, cx));
            eventually(cx, "the scripts are listed", |cx| {
                view.read_with(cx, |app, _| {
                    app.palette
                        .as_ref()
                        .and_then(|palette| palette.files.as_ref())
                        .is_some_and(|list| !list.loading)
                })
            });
            let listed = view.read_with(cx, |app, _| {
                app.palette.as_ref().unwrap().files.as_ref().unwrap().files.to_vec()
            });
            view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
            listed
        };
        assert_eq!(offered(cx), ["package.json/dev"]);

        // Add a script, set the prepare script, and turn package.json's off.
        view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, prepare, script_name, script_command, .. },
                ..
            }) = &mut app.dialog
            else {
                panic!("the dialog is not open");
            };
            draft.disable_package_scripts = Some(true);
            prepare.update(cx, |input, cx| input.set_value("make deps", window, cx));
            script_name.update(cx, |input, cx| input.set_value("greet", window, cx));
            script_command.clone().update(cx, |input, cx| input.set_value("", window, cx));
        });
        // A name without a command is refused.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| assert!(app.dialog.as_ref().unwrap().error.is_some()));
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_command, .. }, ..
            }) = &app.dialog
            {
                script_command
                    .clone()
                    .update(cx, |input, cx| input.set_value("echo hi", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the settings are saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        let saved = std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap();
        assert!(saved.contains("make deps") && saved.contains("echo hi"), "{saved}");
        assert_eq!(offered(cx), ["Custom/greet"]);

        // The script can be taken away again.
        view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, .. }) =
                &mut app.dialog
            {
                assert_eq!(draft.prepare_script, "make deps");
                draft.custom_scripts = Some(Vec::new());
                draft.disable_package_scripts = Some(false);
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the settings are saved again", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert_eq!(offered(cx), ["package.json/dev"]);
    }

    #[gpui_kit::test]
    fn a_script_can_be_kept_in_a_file_and_edited_in_a_tab(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, _| app.repos[0].clone());
        // One as tempest2 writes it: a file in the workspace, by a relative path.
        let from_tempest2: RepoSettings = serde_json::from_value(serde_json::json!({
            "prepareScript": "", "archiveScript": "",
            "customScripts": [{ "id": "a", "name": "deploy", "script": "", "scriptPath": "scripts/deploy.sh" }],
        }))
        .unwrap();
        view.update(cx, |app, _| app.repo_settings.insert(repo.path.clone(), from_tempest2));
        std::fs::create_dir_all(scratch.repo.join("scripts")).unwrap();
        std::fs::write(scratch.repo.join("scripts/deploy.sh"), "echo deploying\n").unwrap();

        // Add another, kept in a file that is not there yet.
        let lint = scratch.config.join("lint.sh");
        view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
        cx.run_until_parked();
        let choose = cx.debug_bounds("repo-script-file").expect("the kinds are drawn").center();
        cx.simulate_click(choose, gpui_kit::Modifiers::default());
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState {
                dialog:
                    Dialog::RepoSettings { draft, script_name, script_file, script_from_file, .. },
                ..
            }) = &mut app.dialog
            else {
                panic!("the dialog is not open");
            };
            assert!(*script_from_file);
            let kept: Vec<_> = draft.custom_scripts.iter().flatten().collect();
            assert_eq!(kept[0].script_path.as_deref(), Some("scripts/deploy.sh"));
            script_name.update(cx, |input, cx| input.set_value("lint", window, cx));
            let script_file = script_file.clone();
            // A name without a file is refused.
            app.submit_dialog(window, cx);
            assert_eq!(
                app.dialog.as_ref().unwrap().error.as_deref(),
                Some("A script needs both a name and a file")
            );
            let path = lint.to_string_lossy().into_owned();
            script_file.update(cx, |input, cx| input.set_value(path, window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the settings are saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        // On disk as tempest2 keeps it: `scriptPath`, and no inline text.
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap(),
        )
        .unwrap();
        let scripts = saved[&repo.path]["customScripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 2);
        assert_eq!(scripts[0]["scriptPath"], "scripts/deploy.sh");
        assert_eq!(scripts[1]["name"], "lint");
        assert_eq!(scripts[1]["script"], "");
        assert_eq!(scripts[1]["scriptPath"], lint.to_string_lossy().as_ref());
        assert!(!lint.exists(), "nothing is made until it is edited");

        // Edit saves, makes the file that is missing, and opens it in a tab.
        let open_files = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                let (_, tree) = app.current_tree().unwrap();
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .filter_map(|tab| tab.editor_file_path.clone())
                    .collect::<Vec<_>>()
            })
        };
        for (index, file) in [(1, lint.clone()), (0, scratch.repo.join("scripts/deploy.sh"))] {
            view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
            cx.run_until_parked();
            let edit = cx
                .debug_bounds(Box::leak(format!("repo-script-edit-{index}").into_boxed_str()))
                .expect("a script in a file can be edited")
                .center();
            cx.simulate_click(edit, gpui_kit::Modifiers::default());
            let wanted = file.to_string_lossy().into_owned();
            eventually(cx, "the script's file is open in a tab", |cx| {
                open_files(cx).contains(&wanted)
            });
            view.read_with(cx, |app, _| assert!(app.dialog.is_none()));
        }
        assert_eq!(std::fs::read_to_string(&lint).unwrap(), tempest_core::scripts::NEW_SCRIPT_FILE);
        // The one that was there is as it was.
        assert_eq!(
            std::fs::read_to_string(scratch.repo.join("scripts/deploy.sh")).unwrap(),
            "echo deploying\n"
        );
    }

    #[gpui_kit::test]
    fn settings_are_saved_and_a_repository_is_refreshed_and_removed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);

        // Settings take effect at once and are written soon after.
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, _, cx| {
            assert!(app.settings_open);
            app.change_config(
                |config| {
                    config.editor = Some("nvim".to_owned());
                    config.lsp_disabled = Some(true);
                },
                cx,
            );
            assert_eq!(app.config.editor.as_deref(), Some("nvim"));
        });
        eventually(cx, "the settings are saved", |_| {
            std::fs::read_to_string(scratch.config.join("config.json"))
                .is_ok_and(|saved| saved.contains(r#""lspDisabled": true"#))
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |app, _| assert!(!app.settings_open));
        let saved = std::fs::read_to_string(scratch.config.join("config.json")).unwrap();
        assert!(saved.contains(r#""editor": "nvim""#), "{saved}");
        // What the settings do not show is kept.
        assert!(saved.contains(r#""defaultPaneKind": "shell""#), "{saved}");

        // A worktree made outside Tempest appears on Refresh Workspaces.
        let repo = view.read_with(cx, |app, _| app.repos[0].clone());
        let other = scratch.repo.parent().unwrap().join("other");
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "other", &other.to_string_lossy()]);
        view.read_with(cx, |app, _| assert_eq!(app.workspaces[&repo.id].len(), 1));
        view.update_in(cx, |app, _, cx| app.refresh_repo_workspaces(repo.id.clone(), cx));
        eventually(cx, "the worktree is listed", |cx| {
            view.read_with(cx, |app, _| app.workspaces[&repo.id].len() == 2)
        });

        // Removing asks first, and leaves the files alone.
        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert_eq!(app.repos.len(), 1));
        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");
        eventually(cx, "the repository is gone", |cx| {
            view.read_with(cx, |app, _| app.repos.is_empty() && app.selected.is_none())
        });
        assert!(scratch.repo.join("notes.txt").exists());
        let listed = std::fs::read_to_string(scratch.config.join("repos.json")).unwrap();
        assert!(!listed.contains("repo"), "{listed}");
    }

    #[gpui_kit::test]
    fn archive_dialog_deletes_or_keeps_branch_and_reports_delete_failure(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, _| app.repos[0].clone());
        let parent = scratch.repo.parent().unwrap();
        let branch_exists = |branch: &str| {
            std::process::Command::new("git")
                .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
                .current_dir(&scratch.repo)
                .status()
                .unwrap()
                .success()
        };

        // Create worktrees in the scratch directory and refresh the app's list.
        let delete_dir = parent.join("delete-me");
        let keep_dir = parent.join("keep-me");
        let detached_dir = parent.join("detached");
        let shared_a_dir = parent.join("shared-a");
        let shared_b_dir = parent.join("shared-b");
        let switched_dir = parent.join("switched");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "delete-me", &delete_dir.to_string_lossy()],
        );
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "keep-me", &keep_dir.to_string_lossy()],
        );
        git(&scratch.repo, &["worktree", "add", "-q", "--detach", &detached_dir.to_string_lossy()]);
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "shared", &shared_a_dir.to_string_lossy()],
        );
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "other", &shared_b_dir.to_string_lossy()],
        );
        git(&shared_b_dir, &["checkout", "-q", "--ignore-other-worktrees", "shared"]);
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "switched-a", &switched_dir.to_string_lossy()],
        );

        view.update_in(cx, |app, _, cx| app.refresh_repo_workspaces(repo.id.clone(), cx));
        eventually(cx, "the worktrees are listed", |cx| {
            view.read_with(cx, |app, _| app.workspaces[&repo.id].len() == 7)
        });
        let workspace_named = |name: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                app.workspaces[&repo.id].iter().find(|ws| ws.name == name).unwrap().clone()
            })
        };

        // 0. Submitting while branch lookup is still Pending is ignored, and
        // reopening the same workspace allocates a distinct dialog instance id.
        let ws_delete = workspace_named("delete-me", cx);
        view.update_in(cx, |app, window, cx| {
            app.open_archive_workspace(ws_delete.clone(), window, cx);
            let first_id = app.dialog.as_ref().unwrap().id;
            assert!(matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::Archive { branch: ArchiveBranchState::Pending, .. },
                    busy: false,
                    ..
                })
            ));
            app.submit_dialog(window, cx);
            // Still pending and not busy: submit was guarded.
            assert!(!app.dialog.as_ref().unwrap().busy);
            app.close_dialog(window, cx);
            app.open_archive_workspace(ws_delete.clone(), window, cx);
            assert_ne!(app.dialog.as_ref().unwrap().id, first_id);
        });

        // 1. Checked by default: archiving deletes the branch.
        eventually(cx, "deletable branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b == "delete-me"
                )
            })
        });
        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("archive-delete-branch").is_some(), "checkbox is shown");
        }
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "delete-me is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!delete_dir.exists());
        assert!(!branch_exists("delete-me"));
        view.read_with(cx, |app, _| assert_eq!(app.notice, None));

        // 2. Unchecking the checkbox via click keeps the branch.
        let ws_keep = workspace_named("keep-me", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_workspace(ws_keep, window, cx));
        eventually(cx, "keep-me branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b == "keep-me"
                )
            })
        });
        if cfg!(debug_assertions) {
            let checkbox =
                cx.debug_bounds("archive-delete-branch").expect("checkbox is drawn").center();
            cx.simulate_click(checkbox, gpui_kit::Modifiers::default());
            cx.run_until_parked();
        } else {
            view.update_in(cx, |app, _, cx| {
                if let Some(DialogState { dialog: Dialog::Archive { delete_branch, .. }, .. }) =
                    &mut app.dialog
                {
                    *delete_branch = false;
                    cx.notify();
                }
            });
        }
        view.read_with(cx, |app, _| {
            assert!(matches!(
                &app.dialog,
                Some(DialogState { dialog: Dialog::Archive { delete_branch: false, .. }, .. })
            ));
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "keep-me is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!keep_dir.exists());
        assert!(branch_exists("keep-me"));
        view.read_with(cx, |app, _| assert_eq!(app.notice, None));

        // 3. Detached HEAD completes lookup with Ready(None) and hides the checkbox.
        let ws_detached = workspace_named("detached", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_workspace(ws_detached, window, cx));
        eventually(cx, "detached branch lookup completes", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive { branch: ArchiveBranchState::Ready(None), .. },
                        ..
                    })
                )
            })
        });
        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("archive-delete-branch").is_none(), "checkbox is hidden");
        }
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        // 4. Switching branches after the dialog opens preserves both branches and shows a notice.
        let ws_switched = workspace_named("switched", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_workspace(ws_switched, window, cx));
        eventually(cx, "switched-a branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b == "switched-a"
                )
            })
        });
        git(&switched_dir, &["checkout", "-q", "-b", "switched-b"]);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "switched is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!switched_dir.exists());
        assert!(branch_exists("switched-a"));
        assert!(branch_exists("switched-b"));
        view.read_with(cx, |app, _| {
            let notice = app.notice.as_deref().expect("stale branch mismatch is shown");
            assert!(notice.contains("switched-a"), "{notice}");
        });
        view.update(cx, |app, _| app.notice = None);

        // 5. If deleting the branch fails, the archive still finishes and shows a notice.
        let ws_shared = workspace_named("shared-a", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_workspace(ws_shared, window, cx));
        eventually(cx, "shared branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b == "shared"
                )
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "shared-a is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!shared_a_dir.exists());
        assert!(branch_exists("shared"));
        view.read_with(cx, |app, _| {
            let notice = app.notice.as_deref().expect("branch delete error is shown");
            assert!(notice.contains("shared"), "{notice}");
            assert!(!app.workspaces[&repo.id].iter().any(|ws| ws.name == "shared-a"));
        });
    }

    /// Right-click the workspace's row in the sidebar.
    fn open_workspace_menu(
        view: &gpui_kit::Entity<AppView>,
        path: &str,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        let id = view.read_with(cx, |app, _| {
            app.workspaces.values().flatten().find(|ws| ws.path == path).unwrap().id.clone()
        });
        let row: &'static str = format!("workspace-{id}").leak();
        let place = cx.debug_bounds(row).expect("the workspace's row is drawn").center();
        cx.simulate_mouse_down(place, gpui_kit::MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(place, gpui_kit::MouseButton::Right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.context_menu.is_some(), "the menu is open"));
    }

    #[gpui_kit::test]
    fn a_workspaces_branch_name_is_copied_from_its_menu(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.workspace.clone();
        eventually(cx, "the sidebar knows the branch", |cx| {
            view.read_with(cx, |app, _| {
                app.sidebar_info.get(&path).and_then(|info| info.bookmark_name.as_deref())
                    == Some("main")
            })
        });
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("before".into()));
        open_workspace_menu(&view, &path, cx);
        let item = cx.debug_bounds("menu-copy-branch").expect("the item is offered").center();
        cx.simulate_click(item, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.context_menu.is_none(), "the menu closed"));
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("main"));
    }

    #[gpui_kit::test]
    fn no_branch_name_is_offered_for_a_detached_head(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.workspace.clone();
        eventually(cx, "the sidebar knows the branch", |cx| {
            view.read_with(cx, |app, _| app.sidebar_info.contains_key(&path))
        });
        git(&scratch.repo, &["checkout", "-q", "--detach"]);
        // Read again as the sidebar's refresh does, without waiting for it.
        let target = view.read_with(cx, |app, _| {
            let manager = app.manager.as_ref().unwrap().lock();
            manager.sidebar_targets().into_iter().find(|t| t.workspace_path == path).unwrap()
        });
        let info = target.info().expect("git answers");
        assert_eq!(info.bookmark_name, None);
        view.update(cx, |app, cx| {
            app.sidebar_info.insert(path.clone(), info);
            cx.notify();
        });
        open_workspace_menu(&view, &path, cx);
        assert!(cx.debug_bounds("menu-copy-branch").is_none(), "nothing to copy");
        assert!(cx.debug_bounds("menu-hide").is_some(), "the rest of the menu is there");
    }
}
