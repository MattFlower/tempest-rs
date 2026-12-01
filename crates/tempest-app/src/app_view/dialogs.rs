//! Workspace dialogs (new, rename, archive) and the sidebar's context menu.

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::{
    AnyElement, Context, Entity, IntoElement, MouseButton, Pixels, Point, SharedString, Window,
    anchored, deferred, div, prelude::*, px,
};
use tempest_core::config::{
    AppConfig, CustomScript, McpToolConfig, NotificationsConfig, RepoSettings, SessionsOnQuit,
};
use tempest_core::types::{PaneTabKind, VcsType};
use tempest_core::vcs::VcsError;
use tempest_core::workspace::{SourceRepo, Workspace};

use super::AppView;
use crate::theme;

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
    },
    /// The address of an existing pull request, to make it the workspace's.
    LinkPr {
        workspace: String,
        url: Entity<InputState>,
    },
    /// The first run: where workspaces go, and which tools were found.
    Onboarding {
        root: Entity<InputState>,
        /// Each program, whether it was found, and whether it can be done without.
        programs: Vec<(&'static str, bool, bool)>,
    },
    /// The app's settings, edited in a copy until saved.
    Settings {
        draft: Box<tempest_core::config::AppConfig>,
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
    pub dialog: Dialog,
    pub error: Option<String>,
    pub busy: bool,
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
            Dialog::RepoSettings { script_name, script_command, .. } => {
                self.submit_on_enter(script_name, window, cx);
                self.submit_on_enter(script_command, window, cx);
                None
            }
            Dialog::ScriptParameters { values, .. } => {
                for value in values.iter().skip(1) {
                    self.submit_on_enter(value, window, cx);
                }
                values.first().cloned()
            }
            Dialog::Archive { .. } | Dialog::Settings { .. } => None,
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
        self.dialog = Some(DialogState { dialog, error: None, busy: false });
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
        self.open_dialog(Dialog::Archive { workspace }, window, cx);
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
            Dialog::RepoSettings { repo, draft, prepare, archive, script_name, script_command } => {
                let mut settings = (**draft).clone();
                settings.prepare_script = prepare.read(cx).value().to_string();
                settings.archive_script = archive.read(cx).value().to_string();
                let name = script_name.read(cx).value().trim().to_owned();
                let command = script_command.read(cx).value().trim().to_owned();
                match (name.is_empty(), command.is_empty()) {
                    (true, true) => {}
                    (false, false) => {
                        settings.custom_scripts.get_or_insert_with(Vec::new).push(CustomScript {
                            id: format!("script-{}", tempest_core::time::now_ms()),
                            name,
                            script: command,
                            script_path: None,
                            parameters: None,
                            show_output: None,
                            run_mode: None,
                        })
                    }
                    _ => return self.fail_dialog("A script needs both a name and a command", cx),
                }
                let repo_path = repo.path.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let saved = cx
                        .background_executor()
                        .spawn(
                            async move { manager.lock().save_repo_settings(&repo_path, &settings) },
                        )
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match saved {
                        Ok(()) => this.close_dialog(window, cx),
                        Err(error) => this.fail_dialog(error.to_string(), cx),
                    });
                })
                .detach();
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
            Dialog::Settings { draft } => {
                let draft = (**draft).clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let saving = draft.clone();
                    let saved = cx
                        .background_executor()
                        .spawn(async move { manager.lock().save_config(saving) })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match saved {
                        Ok(()) => {
                            this.sessions_on_quit = draft
                                .sessions_on_quit
                                .unwrap_or(tempest_core::config::SessionsOnQuit::Keep);
                            this.config = draft;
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
            Dialog::Archive { workspace } => {
                let workspace = workspace.clone();
                state.busy = true;
                state.error = None;
                // Its terminals go first, so nothing is running inside the
                // directory while it is removed.
                self.forget_workspace(&workspace.path);
                cx.spawn_in(window, async move |this, cx| {
                    let archived = {
                        let workspace = workspace.clone();
                        cx.background_executor()
                            .spawn(async move {
                                let mut manager = manager.lock();
                                manager.archive_workspace(&workspace.id)?;
                                let repo_id =
                                    tempest_core::workspace::stable_id(&workspace.repo_path);
                                let workspaces = manager.workspaces(&repo_id);
                                Ok::<_, VcsError>((repo_id, workspaces))
                            })
                            .await
                    };
                    let _ = this.update_in(cx, |this, window, cx| match archived {
                        Ok((repo_id, workspaces)) => {
                            this.workspaces.insert(repo_id, workspaces);
                            this.dialog = None;
                            if this.selected.as_deref() == Some(workspace.path.as_str()) {
                                this.selected = None;
                                let next = this
                                    .workspaces
                                    .values()
                                    .flatten()
                                    .next()
                                    .map(|ws| ws.path.clone());
                                if let Some(next) = next {
                                    this.select_workspace(&next, window, cx);
                                }
                            }
                            this.focus_current_tab(window, cx);
                            cx.notify();
                        }
                        Err(error) => this.fail_dialog(error.0, cx),
                    });
                })
                .detach();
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
    fn forget_workspace(&mut self, path: &str) {
        self.trees.remove(path);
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
            Dialog::Archive { workspace } => {
                let body = div()
                    .text_size(px(13.))
                    .text_color(theme::subtext())
                    .child(format!(
                        "This removes the workspace and its directory, including uncommitted changes:\n{}",
                        workspace.path
                    ))
                    .into_any_element();
                (format!("Archive {}?", workspace.name).into(), body, "Archive")
            }
            Dialog::RepoSettings { repo, draft, prepare, archive, script_name, script_command } => {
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
                    .child(label("Scripts offered by Run Script"))
                    .child(toggle(
                        "repo-package-scripts",
                        "package.json scripts",
                        shown(draft.disable_package_scripts),
                        cx,
                        |settings, on| settings.disable_package_scripts = Some(!on),
                    ))
                    .child(toggle(
                        "repo-maven-scripts",
                        "Maven goals",
                        shown(draft.disable_maven_scripts),
                        cx,
                        |settings, on| settings.disable_maven_scripts = Some(!on),
                    ))
                    .child(toggle(
                        "repo-gradle-scripts",
                        "Gradle tasks",
                        shown(draft.disable_gradle_scripts),
                        cx,
                        |settings, on| settings.disable_gradle_scripts = Some(!on),
                    ));
                for (index, script) in draft.custom_scripts.iter().flatten().enumerate() {
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(div().flex_none().child(script.name.clone()))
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
                let body = body
                    .child(label("Add a script"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().w(px(120.)).flex_none().child(field(script_name)))
                            .child(div().flex_1().child(field(script_command))),
                    )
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
                    .child(field(root))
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
            Dialog::Settings { draft } => ("Settings".into(), settings_form(draft, cx), "Save"),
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
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(self.button("dialog-cancel", "Cancel", false, cx, |this, window, cx| {
                        this.close_dialog(window, cx)
                    }))
                    .child(self.button(
                        "dialog-confirm",
                        if state.busy { "Working…" } else { confirm },
                        true,
                        cx,
                        |this, window, cx| this.submit_dialog(window, cx),
                    )),
            );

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
        let Some(manager) = &self.manager else {
            return;
        };
        let draft = Box::new(manager.lock().repo_settings(&repo.path));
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
        self.open_dialog(
            Dialog::RepoSettings { repo, draft, prepare, archive, script_name, script_command },
            window,
            cx,
        );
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

/// Change the settings being edited, if the Settings dialog is open.
fn edit_settings(
    this: &mut AppView,
    cx: &mut Context<AppView>,
    change: impl FnOnce(&mut AppConfig),
) {
    if let Some(DialogState { dialog: Dialog::Settings { draft }, .. }) = &mut this.dialog {
        change(draft);
        cx.notify();
    }
}

/// The Settings dialog's rows: what tempest2 has on its General, MCP Tools
/// and LSP tabs.
fn settings_form(draft: &AppConfig, cx: &mut Context<AppView>) -> AnyElement {
    let heading = |text: &'static str| {
        div().pt_1().text_size(px(11.)).text_color(theme::overlay()).child(text.to_uppercase())
    };
    // One of several values, as a row of buttons.
    fn choice(
        id: String,
        label: &'static str,
        chosen: bool,
        cx: &mut Context<AppView>,
        change: impl Fn(&mut AppConfig) + 'static,
    ) -> AnyElement {
        div()
            .id(SharedString::from(id))
            .px_2()
            .py_0p5()
            .rounded_sm()
            .cursor_pointer()
            .text_size(px(12.))
            .when(chosen, |button| button.bg(theme::blue()).text_color(theme::crust()))
            .when(!chosen, |button| button.bg(theme::surface1()))
            .on_click(cx.listener(move |this, _, _, cx| edit_settings(this, cx, &change)))
            .child(label)
            .into_any_element()
    }
    // Something that is on or off.
    fn toggle(
        id: &'static str,
        label: &'static str,
        on: bool,
        cx: &mut Context<AppView>,
        change: impl Fn(&mut AppConfig) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .text_size(px(12.))
            .on_click(cx.listener(move |this, _, _, cx| edit_settings(this, cx, &change)))
            .child(crate::vcs_view::check_box(on))
            .child(label)
            .into_any_element()
    }
    let row = |label: &'static str| {
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_1()
            .child(div().w(px(120.)).flex_none().text_size(px(12.)).child(label))
    };

    let builtin = draft.editor.as_deref() == Some("monaco");
    let vim = draft.monaco_vim_mode == Some(true);
    let keep = draft.sessions_on_quit != Some(SessionsOnQuit::Stop);
    let opens_with = draft.default_pane_kind.unwrap_or(PaneTabKind::Claude);
    let tools = draft.mcp_tools.clone().unwrap_or_default();
    let lsp = draft.lsp_disabled != Some(true);

    let mut kinds = row("New workspaces");
    for kind in PaneTabKind::DEFAULT_WORKSPACE_KINDS {
        let label = match kind {
            PaneTabKind::Claude => "Claude",
            PaneTabKind::Pi => "Pi",
            PaneTabKind::Codex => "Codex",
            PaneTabKind::Antigravity => "Antigravity",
            PaneTabKind::Shell => "Shell",
            PaneTabKind::Browser => "Browser",
            PaneTabKind::HistoryViewer => "History",
            PaneTabKind::PrDashboard => "Code Review",
            _ => "Shortcuts",
        };
        kinds = kinds.child(choice(
            format!("settings-kind-{label}"),
            label,
            kind == opens_with,
            cx,
            move |config| config.default_pane_kind = Some(kind),
        ));
    }
    let tool = |id,
                label,
                on: Option<bool>,
                cx: &mut Context<AppView>,
                set: fn(&mut McpToolConfig, bool)| {
        let on = on != Some(false);
        toggle(id, label, on, cx, move |config| {
            set(config.mcp_tools.get_or_insert_with(Default::default), !on)
        })
    };

    let notifications = NotificationsConfig::resolve(draft.notifications.as_ref());
    let notify = |id,
                  label,
                  on: bool,
                  cx: &mut Context<AppView>,
                  set: fn(&mut NotificationsConfig, bool)| {
        toggle(id, label, on, cx, move |config| {
            set(config.notifications.get_or_insert_with(Default::default), !on)
        })
    };

    div()
        .id("settings-form")
        .max_h(px(520.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2()
        .child(heading("General"))
        .child(
            row("Editor")
                .child(choice("settings-editor-nvim".into(), "Neovim", !builtin, cx, |config| {
                    config.editor = Some("nvim".to_owned())
                }))
                .child(choice(
                    "settings-editor-builtin".into(),
                    "Built-in",
                    builtin,
                    cx,
                    |config| config.editor = Some("monaco".to_owned()),
                )),
        )
        .child(toggle("settings-vim", "Vim keys in the built-in editor", vim, cx, move |config| {
            config.monaco_vim_mode = Some(!vim)
        }))
        .child(kinds)
        .child(toggle(
            "settings-keep",
            "Keep terminals running when Tempest quits",
            keep,
            cx,
            move |config| {
                config.sessions_on_quit =
                    Some(if keep { SessionsOnQuit::Stop } else { SessionsOnQuit::Keep })
            },
        ))
        .child(heading("Notifications"))
        .child(notify(
            "settings-notify-input",
            "When an agent needs input",
            notifications.notify_on_needs_input,
            cx,
            |n, on| n.notify_on_needs_input = Some(on),
        ))
        .child(notify(
            "settings-notify-turn",
            "When an agent finishes a turn",
            notifications.notify_on_turn_finished,
            cx,
            |n, on| n.notify_on_turn_finished = Some(on),
        ))
        .child(notify(
            "settings-notify-sound",
            "Play a sound",
            notifications.play_sound,
            cx,
            |n, on| n.play_sound = Some(on),
        ))
        .child(notify(
            "settings-notify-badge",
            "Count waiting agents on the Dock icon",
            notifications.show_dock_badge,
            cx,
            |n, on| n.show_dock_badge = Some(on),
        ))
        .child(notify(
            "settings-notify-silence",
            "Silence all notifications",
            notifications.silenced,
            cx,
            |n, on| n.silenced = Some(on),
        ))
        .child(heading("Tools offered to agents"))
        .child(tool("settings-tool-web", "Show a web page", tools.show_webpage, cx, |tools, on| {
            tools.show_webpage = Some(on)
        }))
        .child(tool(
            "settings-tool-mermaid",
            "Show a Mermaid diagram",
            tools.show_mermaid_diagram,
            cx,
            |tools, on| tools.show_mermaid_diagram = Some(on),
        ))
        .child(tool(
            "settings-tool-markdown",
            "Show markdown",
            tools.show_markdown,
            cx,
            |tools, on| tools.show_markdown = Some(on),
        ))
        .child(tool(
            "settings-tool-agents",
            "Control other agents",
            tools.agent_control,
            cx,
            |tools, on| tools.agent_control = Some(on),
        ))
        .child(heading("Language servers"))
        .child(toggle(
            "settings-lsp",
            "Start language servers for open files",
            lsp,
            cx,
            move |config| config.lsp_disabled = Some(lsp),
        ))
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child("Changes apply to tabs opened from now on."),
        )
        .into_any_element()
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
    fn settings_are_saved_and_a_repository_is_refreshed_and_removed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);

        // Settings: edited in a copy, written on Save.
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        view.update_in(cx, |app, _, cx| {
            edit_settings(app, cx, |config| {
                config.editor = Some("nvim".to_owned());
                config.lsp_disabled = Some(true);
            });
            assert_eq!(app.config.editor.as_deref(), Some("monaco"));
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the settings are saved", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none() && app.config.lsp_disabled == Some(true)
            })
        });
        let saved = std::fs::read_to_string(scratch.config.join("config.json")).unwrap();
        assert!(
            saved.contains(r#""editor": "nvim""#) && saved.contains(r#""lspDisabled": true"#),
            "{saved}"
        );
        // What the dialog does not show is kept.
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
}
