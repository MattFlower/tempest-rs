//! Workspace dialogs (new, rename, archive) and the sidebar's context menu.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AnyElement, Context, Entity, IntoElement, MouseButton, Pixels, Point, SharedString, Window,
    anchored, deferred, div, prelude::*, px,
};
use tempest_core::types::VcsType;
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
    fn open_dialog(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) {
        let input = match &dialog {
            Dialog::New { name, branch, .. } => {
                self.submit_on_enter(branch, window, cx);
                Some(name.clone())
            }
            Dialog::Rename { name, .. } => Some(name.clone()),
            Dialog::Archive { .. } => None,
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

    fn fail_dialog(&mut self, error: impl Into<String>, cx: &mut Context<Self>) {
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
