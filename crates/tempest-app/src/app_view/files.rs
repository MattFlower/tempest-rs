//! The file tree in the sidebar: the current workspace's files, kept up
//! to date as they change on disk. Listing and watching happen off the
//! main thread; this holds what was last listed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Pixels, Point, SharedString, Window, anchored, deferred, div, px,
};
use tempest_core::file_tree::{self, DirEntry, TreeWatcher};

use super::AppView;
use crate::theme;

/// One workspace's tree, as far as it has been opened.
pub(super) struct FileTree {
    /// Directories whose children are shown.
    expanded: HashSet<String>,
    /// The children of each directory listed so far, or why it could not be.
    children: HashMap<String, Result<Vec<DirEntry>, String>>,
    /// Kept so the workspace goes on being watched; dropping it stops that.
    _watcher: Option<TreeWatcher>,
}

/// The menu shown by right-clicking a file or folder.
pub(super) struct FileMenu {
    pub position: Point<Pixels>,
    pub entry: DirEntry,
}

impl AppView {
    /// Show the files of the current workspace in the sidebar, starting to
    /// watch it if this is the first time.
    pub(super) fn show_files(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        if !self.file_trees.contains_key(&root) {
            let (changed, mut heard) = futures::channel::mpsc::unbounded::<PathBuf>();
            let watcher = TreeWatcher::new(Path::new(&root), move |dir| {
                let _ = changed.unbounded_send(dir);
            })
            .ok();
            self.file_trees.insert(
                root.clone(),
                FileTree { expanded: HashSet::new(), children: HashMap::new(), _watcher: watcher },
            );
            let workspace = root.clone();
            cx.spawn(async move |this, cx| {
                use futures::StreamExt;
                while let Some(dir) = heard.next().await {
                    let dir = dir.to_string_lossy().into_owned();
                    let alive = this.update(cx, |this, cx| {
                        // Only what is on show needs listing again.
                        let listed = this
                            .file_trees
                            .get(&workspace)
                            .is_some_and(|tree| tree.children.contains_key(&dir));
                        if listed {
                            this.list_directory(&workspace, &dir, cx);
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
            .detach();
            self.list_directory(&root, &root, cx);
        }
        cx.notify();
    }

    /// Read a directory's children in the background and show them.
    fn list_directory(&mut self, workspace: &str, dir: &str, cx: &mut Context<Self>) {
        let (workspace, dir) = (workspace.to_owned(), dir.to_owned());
        cx.spawn(async move |this, cx| {
            let (root, target) = (workspace.clone(), dir.clone());
            let listed = cx
                .background_executor()
                .spawn(async move {
                    file_tree::list_dir(Path::new(&target), Some(Path::new(&root)))
                        .map_err(|error| error.to_string())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tree) = this.file_trees.get_mut(&workspace) {
                    // A directory that has gone is no longer expanded.
                    if listed.is_err() && dir != workspace {
                        tree.expanded.remove(&dir);
                        tree.children.remove(&dir);
                    } else {
                        tree.children.insert(dir, listed);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_directory(&mut self, workspace: &str, dir: &str, cx: &mut Context<Self>) {
        let Some(tree) = self.file_trees.get_mut(workspace) else {
            return;
        };
        if !tree.expanded.remove(dir) {
            tree.expanded.insert(dir.to_owned());
            if !tree.children.contains_key(dir) {
                self.list_directory(workspace, dir, cx);
            }
        }
        cx.notify();
    }

    /// Move a file or folder to the Trash, once the user has agreed.
    /// Ask for the name of a new file or folder: inside the directory
    /// that was clicked, or beside the file that was.
    fn open_new_entry(
        &mut self,
        entry: &DirEntry,
        folder: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_menu = None;
        let dir = if entry.is_directory {
            entry.full_path.clone()
        } else {
            entry
                .full_path
                .rsplit_once('/')
                .map_or_else(|| "/".to_owned(), |(dir, _)| dir.to_owned())
        };
        let placeholder = if folder { "folder-name" } else { "file-name.txt" };
        let name = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).placeholder(placeholder)
        });
        self.open_dialog(super::dialogs::Dialog::NewEntry { dir, folder, name }, window, cx);
    }

    fn delete_entry(&mut self, entry: DirEntry, window: &mut Window, cx: &mut Context<Self>) {
        let what = if entry.is_directory { "folder and everything in it" } else { "file" };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Move “{}” to the Trash?", entry.name),
            Some(&format!("The {what} can be put back from the Trash.")),
            &["Move to Trash", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let path = PathBuf::from(&entry.full_path);
            let outcome = cx
                .background_executor()
                .spawn(async move { file_tree::move_to_trash(&path) })
                .await;
            if let Err(error) = outcome {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(format!("Could not delete {}: {error}", entry.name));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_entries(
        &self,
        workspace: &str,
        dir: &str,
        depth: usize,
        rows: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) {
        let Some(tree) = self.file_trees.get(workspace) else {
            return;
        };
        let indent = px(8. + depth as f32 * 14.);
        let entries = match tree.children.get(dir) {
            Some(Ok(entries)) => entries,
            Some(Err(error)) => {
                rows.push(
                    div()
                        .pl(indent)
                        .py_1()
                        .text_color(theme::red())
                        .child(error.clone())
                        .into_any_element(),
                );
                return;
            }
            None => {
                rows.push(
                    div()
                        .pl(indent)
                        .py_1()
                        .text_color(theme::overlay())
                        .child("…")
                        .into_any_element(),
                );
                return;
            }
        };
        for entry in entries {
            let expanded = entry.is_directory && tree.expanded.contains(&entry.full_path);
            let marker = match (entry.is_directory, expanded) {
                (true, true) => "▾",
                (true, false) => "▸",
                (false, _) => "",
            };
            let (click_workspace, clicked) = (workspace.to_owned(), entry.clone());
            let menu_entry = entry.clone();
            rows.push(
                div()
                    .id(SharedString::from(format!("file-{}", entry.full_path)))
                    .pl(indent)
                    .pr_2()
                    .py_0p5()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(if entry.is_ignored { theme::overlay() } else { theme::text() })
                    .hover(|style| style.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if clicked.is_directory {
                            this.toggle_directory(&click_workspace, &clicked.full_path, cx);
                        } else {
                            this.open_file(&clicked.full_path, None, None, window, cx);
                        }
                    }))
                    .on_mouse_down(
                        gpui_kit::MouseButton::Right,
                        cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            this.file_menu = Some(FileMenu {
                                position: event.position,
                                entry: menu_entry.clone(),
                            });
                            cx.notify();
                        }),
                    )
                    .child(div().w(px(10.)).flex_none().text_color(theme::overlay()).child(marker))
                    .child(div().truncate().child(entry.name.clone()))
                    .into_any_element(),
            );
            if expanded {
                self.render_entries(workspace, &entry.full_path, depth + 1, rows, cx);
            }
        }
    }

    /// The sidebar's file tree for the current workspace.
    pub(super) fn render_file_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = Vec::new();
        let title = match &self.selected {
            Some(root) => {
                self.render_entries(root, root, 0, &mut rows, cx);
                root.rsplit('/').find(|part| !part.is_empty()).unwrap_or("FILES").to_uppercase()
            }
            None => {
                rows.push(
                    div()
                        .p_2()
                        .text_color(theme::overlay())
                        .child("No workspace selected.")
                        .into_any_element(),
                );
                "FILES".to_owned()
            }
        };
        div()
            .w(px(260.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::crust())
            .border_r_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .px_4()
                    .pt_8()
                    .pb_2()
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .child(div().flex_1().truncate().text_color(theme::overlay()).child(title))
                    .child(
                        div()
                            .id("files-back")
                            .cursor_pointer()
                            .text_color(theme::subtext())
                            .hover(|style| style.text_color(theme::text()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_mode = super::SidebarMode::Workspaces;
                                cx.notify();
                            }))
                            .child("Workspaces"),
                    ),
            )
            .child(
                div()
                    .id("file-tree")
                    .flex_1()
                    .overflow_y_scroll()
                    .px_1()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .into_any_element()
    }

    /// The menu for a file or folder: where it is, and getting rid of it.
    pub(super) fn render_file_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.file_menu.as_ref()?;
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
        let (reveal, copy, delete) = (menu.entry.clone(), menu.entry.clone(), menu.entry.clone());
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
                this.file_menu = None;
                cx.notify();
            }))
            .child(item("file-new-file", "New File…", false).on_click(cx.listener({
                let entry = menu.entry.clone();
                move |this, _, window, cx| this.open_new_entry(&entry, false, window, cx)
            })))
            .child(item("file-new-folder", "New Folder…", false).on_click(cx.listener({
                let entry = menu.entry.clone();
                move |this, _, window, cx| this.open_new_entry(&entry, true, window, cx)
            })))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("file-reveal", "Reveal in Finder", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.file_menu = None;
                    let path = reveal.full_path.clone();
                    std::thread::spawn(move || {
                        let _ = std::process::Command::new("/usr/bin/open")
                            .args(["-R", &path])
                            .status();
                    });
                    cx.notify();
                },
            )))
            .child(item("file-copy-path", "Copy Path", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.file_menu = None;
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                        copy.full_path.clone(),
                    ));
                    cx.notify();
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("file-delete", "Move to Trash…", true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.file_menu = None;
                    this.delete_entry(delete.clone(), window, cx);
                },
            )));
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }
}
