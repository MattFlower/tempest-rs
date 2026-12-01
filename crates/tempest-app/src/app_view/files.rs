//! The file tree in the sidebar: the current workspace's files, kept up
//! to date as they change on disk. Listing and watching happen off the
//! main thread; this holds what was last listed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Pixels, Point, SharedString, Window, anchored, deferred, div, px,
};
use tempest_core::config::PathResolver;
use tempest_core::file_tree::{self, DirEntry, TreeWatcher};
use tempest_core::pr::Tools;
use tempest_core::types::VcsType;
use tempest_core::vcs::git_changes::{ChangeType, GitChanges};
use tempest_core::vcs::jj_changes::JjChanges;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Icon, Sizable as _};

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
    /// What version control says of each changed file, by full path:
    /// M, A, D, R, or U for one it does not know.
    badges: HashMap<String, char>,
    /// The badges are being worked out; and whether to do so again after.
    reading_badges: bool,
    badges_stale: bool,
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
        // A folder on another machine is not a directory here.
        if tempest_core::hosts::is_host_path(&root) {
            return;
        }
        if !self.file_trees.contains_key(&root) {
            let (changed, mut heard) = futures::channel::mpsc::unbounded::<PathBuf>();
            let watcher = TreeWatcher::new(Path::new(&root), move |dir| {
                let _ = changed.unbounded_send(dir);
            })
            .ok();
            let remembered: Vec<String> =
                self.remembered_directories.get(&root).cloned().unwrap_or_default();
            self.file_trees.insert(
                root.clone(),
                FileTree {
                    // As it was left the last time, where that still exists.
                    expanded: remembered.iter().cloned().collect(),
                    children: HashMap::new(),
                    _watcher: watcher,
                    badges: HashMap::new(),
                    reading_badges: false,
                    badges_stale: false,
                },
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
                        // A change on disk is how an edit is noticed.
                        this.read_file_badges(&workspace, cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
            .detach();
            self.list_directory(&root, &root, cx);
            // And what was open in it. One that has gone since is
            // dropped when it cannot be listed.
            for dir in &remembered {
                self.list_directory(&root, dir, cx);
            }
        }
        self.read_file_badges(&root, cx);
        cx.notify();
    }

    /// Ask version control which files have changed, to mark them in the
    /// tree. One question at a time; changes meanwhile ask once more.
    fn read_file_badges(&mut self, workspace: &str, cx: &mut Context<Self>) {
        let vcs = self.workspace_vcs(workspace);
        let Some(tree) = self.file_trees.get_mut(workspace) else {
            return;
        };
        if tree.reading_badges {
            tree.badges_stale = true;
            return;
        }
        tree.reading_badges = true;
        let tools = Tools::new(&self.config, &PathResolver::default());
        let root = workspace.to_owned();
        cx.spawn(async move |this, cx| {
            let dir = PathBuf::from(&root);
            let badges = cx
                .background_executor()
                .spawn(async move {
                    let letter = |change: ChangeType| match change {
                        ChangeType::Modified => 'M',
                        ChangeType::Added => 'A',
                        ChangeType::Deleted => 'D',
                        ChangeType::Renamed | ChangeType::Copied => 'R',
                        ChangeType::Untracked => 'U',
                    };
                    let changed: Vec<(String, ChangeType)> = match vcs {
                        VcsType::Git => GitChanges::new(&tools.git, &dir)
                            .status()
                            .ok()?
                            .files
                            .into_iter()
                            .map(|file| (file.path, file.change_type))
                            .collect(),
                        VcsType::Jj => JjChanges::new(&tools.jj, &dir)
                            .changed_files("@")
                            .ok()?
                            .into_iter()
                            .map(|file| (file.path, file.change_type))
                            .collect(),
                    };
                    let base = dir.to_string_lossy();
                    Some(
                        changed
                            .into_iter()
                            .map(|(path, change)| (format!("{base}/{path}"), letter(change)))
                            .collect::<HashMap<String, char>>(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(tree) = this.file_trees.get_mut(&root) else {
                    return;
                };
                tree.reading_badges = false;
                // Without an answer the tree simply has no badges.
                if let Some(badges) = badges
                    && tree.badges != badges
                {
                    tree.badges = badges;
                    cx.notify();
                }
                if std::mem::take(&mut tree.badges_stale) {
                    this.read_file_badges(&root, cx);
                }
            });
        })
        .detach();
    }

    /// Put a file back as it was last committed, once the user has agreed.
    fn revert_entry(&mut self, entry: DirEntry, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        let Some(relative) = entry.full_path.strip_prefix(&format!("{root}/")).map(str::to_owned)
        else {
            return;
        };
        let vcs = self.workspace_vcs(&root);
        let tools = Tools::new(&self.config, &PathResolver::default());
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Revert “{}”?", entry.name),
            Some("Its changes since the last commit will be lost."),
            &["Revert", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let dir = PathBuf::from(&root);
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    match vcs {
                        VcsType::Git => GitChanges::new(&tools.git, &dir)
                            .revert(&[relative])
                            .map_err(|error| error.to_string()),
                        // The working copy is @; what it was is @-.
                        VcsType::Jj => {
                            JjChanges::new(&tools.jj, &dir).restore("@", "@-", &relative)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match outcome {
                    Ok(()) => format!("Reverted {}", entry.name),
                    Err(error) => format!("Could not revert {}: {error}", entry.name),
                });
                this.read_file_badges(&root, cx);
                cx.notify();
            });
        })
        .detach();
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
        // Remembered for the next run.
        self.save_layout(cx);
        cx.notify();
    }

    /// The directories open in each workspace's tree, to be remembered:
    /// those of the trees shown this run, and for the rest what was
    /// remembered before. A tree's are capped, so that the file stays small.
    pub(super) fn open_directories(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        const MOST: usize = 200;
        let mut all = self.remembered_directories.clone();
        for (workspace, tree) in &self.file_trees {
            let mut open: Vec<String> = tree.expanded.iter().cloned().collect();
            open.sort();
            open.truncate(MOST);
            if open.is_empty() {
                all.remove(workspace);
            } else {
                all.insert(workspace.clone(), open);
            }
        }
        all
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
        // Never the workspace itself, whatever asked.
        if self.selected.as_deref() == Some(entry.full_path.as_str()) {
            return;
        }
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
        let active = self.active_file();
        let under_keys = self.tree_cursor.as_deref();
        for entry in entries {
            let expanded = entry.is_directory && tree.expanded.contains(&entry.full_path);
            let marker = match (entry.is_directory, expanded) {
                (true, true) => Some(IconName::ChevronDown),
                (true, false) => Some(IconName::ChevronRight),
                (false, _) => None,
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
                    .text_color(if entry.is_ignored && !self.show_ignored {
                        theme::overlay()
                    } else {
                        theme::text()
                    })
                    // The file in the tab in front is marked.
                    .when(active == Some(entry.full_path.as_str()), |row| row.bg(theme::surface0()))
                    // Where the keys are, while the tree has them.
                    .when(under_keys == Some(entry.full_path.as_str()), |row| {
                        row.bg(theme::surface1())
                    })
                    .hover(|style| style.bg(theme::surface0()))
                    // Dragged onto a terminal, the path is typed there.
                    .on_drag(
                        crate::terminal_view::DraggedFile(entry.full_path.clone()),
                        |file, _, _, cx| {
                            let name = file.0.rsplit('/').next().unwrap_or(&file.0).to_owned();
                            cx.new(|_| crate::terminal_view::DraggedFileLabel(name))
                        },
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tree_cursor = Some(clicked.full_path.clone());
                        if clicked.is_directory {
                            // A directory keeps the keys in the tree; a file
                            // takes them with it to its tab.
                            this.tree_focus.focus(window, cx);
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
                            // Not also the menu of the tree around it.
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(12.))
                            .flex_none()
                            .text_color(theme::overlay())
                            .children(marker.map(|icon| Icon::new(icon).with_size(px(12.)))),
                    )
                    .child(
                        Icon::new(if entry.is_directory {
                            if expanded { IconName::FolderOpen } else { IconName::Folder }
                        } else {
                            IconName::File
                        })
                        .with_size(px(13.))
                        .text_color(theme::overlay()),
                    )
                    .child(div().flex_1().truncate().child(entry.name.clone()))
                    .children(tree.badges.get(&entry.full_path).map(|badge| {
                        let colour = match badge {
                            'A' | 'U' => theme::green(),
                            'D' => theme::red(),
                            'R' => theme::blue(),
                            _ => theme::blue(),
                        };
                        div()
                            .flex_none()
                            .text_size(px(10.))
                            .text_color(colour)
                            .child(badge.to_string())
                    }))
                    .into_any_element(),
            );
            if expanded {
                self.render_entries(workspace, &entry.full_path, depth + 1, rows, cx);
            }
        }
    }

    /// The file the tab in front shows, if it shows one.
    fn active_file(&self) -> Option<&str> {
        let tab = self.current_pane()?.selected_tab()?;
        tab.editor_file_path
            .as_deref()
            .or(tab.markdown_file_path.as_deref())
            .or(tab.image_file_path.as_deref())
    }

    /// Open the tree down to the file in the tab in front.
    pub(super) fn reveal_active_file(&mut self, cx: &mut Context<Self>) {
        let (Some(root), Some(file)) =
            (self.selected.clone(), self.active_file().map(str::to_owned))
        else {
            return;
        };
        let Some(inside) = file.strip_prefix(&format!("{root}/")) else {
            return;
        };
        // Nothing outside the workspace is opened up.
        if inside.split('/').any(|part| part == "..") {
            return;
        }
        // Every directory between the workspace and the file.
        let mut dir = root.clone();
        let mut ancestors = Vec::new();
        for part in inside
            .split('/')
            .collect::<Vec<_>>()
            .split_last()
            .map(|(_, dirs)| dirs)
            .unwrap_or_default()
        {
            dir = format!("{dir}/{part}");
            ancestors.push(dir.clone());
        }
        let mut unlisted = Vec::new();
        if let Some(tree) = self.file_trees.get_mut(&root) {
            for dir in ancestors {
                tree.expanded.insert(dir.clone());
                if !tree.children.contains_key(&dir) {
                    unlisted.push(dir);
                }
            }
        }
        for dir in unlisted {
            self.list_directory(&root, &dir, cx);
        }
        self.save_layout(cx);
        cx.notify();
    }

    /// The entries the tree shows, top to bottom, each with the directory
    /// it is in.
    fn visible_entries(&self, workspace: &str) -> Vec<(String, DirEntry)> {
        fn walk(tree: &FileTree, dir: &str, into: &mut Vec<(String, DirEntry)>) {
            let Some(Ok(entries)) = tree.children.get(dir) else {
                return;
            };
            for entry in entries {
                into.push((dir.to_owned(), entry.clone()));
                if entry.is_directory && tree.expanded.contains(&entry.full_path) {
                    walk(tree, &entry.full_path, into);
                }
            }
        }
        let mut shown = Vec::new();
        if let Some(tree) = self.file_trees.get(workspace) {
            walk(tree, workspace, &mut shown);
        }
        shown
    }

    /// A key pressed in the tree: the arrows move through it, open and
    /// close directories; Return opens.
    fn tree_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        let Some(workspace) = self.selected.clone() else {
            return;
        };
        let shown = self.visible_entries(&workspace);
        let at = self
            .tree_cursor
            .as_ref()
            .and_then(|cursor| shown.iter().position(|(_, entry)| &entry.full_path == cursor));
        let key = event.keystroke.key.as_str();
        let Some(at) = at else {
            // Nothing chosen yet: any arrow starts at the top.
            if matches!(key, "up" | "down" | "left" | "right") {
                self.tree_cursor = shown.first().map(|(_, entry)| entry.full_path.clone());
                cx.stop_propagation();
                cx.notify();
            }
            return;
        };
        let (parent, entry) = shown[at].clone();
        let expanded = entry.is_directory
            && self
                .file_trees
                .get(&workspace)
                .is_some_and(|t| t.expanded.contains(&entry.full_path));
        let move_to = |this: &mut Self, index: usize| {
            this.tree_cursor = shown.get(index).map(|(_, entry)| entry.full_path.clone());
        };
        match key {
            "down" => move_to(self, (at + 1).min(shown.len() - 1)),
            "up" => move_to(self, at.saturating_sub(1)),
            "right" if entry.is_directory && !expanded => {
                self.toggle_directory(&workspace, &entry.full_path, cx)
            }
            // Into an open directory: to its first entry, if it has one.
            "right" if entry.is_directory => {
                if shown.get(at + 1).is_some_and(|(parent, _)| *parent == entry.full_path) {
                    move_to(self, at + 1);
                }
            }
            "left" if expanded => self.toggle_directory(&workspace, &entry.full_path, cx),
            // Out of a directory, to the directory itself.
            "left" if parent != workspace => self.tree_cursor = Some(parent),
            "enter" | "space" if entry.is_directory => {
                self.toggle_directory(&workspace, &entry.full_path, cx)
            }
            "enter" => self.open_file(&entry.full_path, None, None, window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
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
            .w_full()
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
                    .pt_3()
                    .pb_2()
                    .flex()
                    .items_center()
                    .text_size(px(11.))
                    .child(div().flex_1().truncate().text_color(theme::overlay()).child(title))
                    .child(
                        Button::new("files-reveal")
                            .ghost()
                            .xsmall()
                            .icon(IconName::LocateFixed)
                            .tooltip("Reveal the Open File")
                            .on_click(cx.listener(|this, _, _, cx| this.reveal_active_file(cx))),
                    )
                    .child(
                        Button::new("files-ignored")
                            .ghost()
                            .xsmall()
                            .icon(if self.show_ignored { IconName::Eye } else { IconName::EyeOff })
                            .tooltip(if self.show_ignored {
                                "Dim Ignored Files"
                            } else {
                                "Show Ignored Files at Full Strength"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_ignored = !this.show_ignored;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("file-tree")
                    .track_focus(&self.tree_focus)
                    .on_key_down(cx.listener(Self::tree_key))
                    // On the empty part, the menu is the workspace's own
                    // directory's: a new file or folder at the top.
                    .on_mouse_down(
                        gpui_kit::MouseButton::Right,
                        cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            let Some(root) = this.selected.clone() else {
                                return;
                            };
                            let name = root.rsplit('/').next().unwrap_or_default().to_owned();
                            this.file_menu = Some(FileMenu {
                                position: event.position,
                                entry: DirEntry {
                                    name,
                                    full_path: root,
                                    is_directory: true,
                                    is_symlink: false,
                                    is_ignored: false,
                                },
                            });
                            cx.notify();
                        }),
                    )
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
        let revert = menu.entry.clone();
        let is_workspace = self.selected.as_deref() == Some(menu.entry.full_path.as_str());
        // Only a file version control sees a change in can be reverted.
        let changed =
            self.file_trees.values().any(|tree| tree.badges.contains_key(&menu.entry.full_path));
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
            .when(changed, |list| {
                list.child(item("file-revert", "Revert…", true).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.file_menu = None;
                        this.revert_entry(revert.clone(), window, cx);
                    },
                )))
            })
            // The workspace's own directory is not to be thrown away from here.
            .when(!is_workspace, |list| {
                list.child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1())).child(
                    item("file-delete", "Move to Trash…", true).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.file_menu = None;
                            this.delete_entry(delete.clone(), window, cx);
                        },
                    )),
                )
            });
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{app_on_repo, eventually};
    use gpui_kit::TestAppContext;
    use tempest_core::types::PaneTabKind;

    #[gpui_kit::test]
    fn open_directories_are_remembered(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.workspace.clone();
        std::fs::create_dir_all(scratch.repo.join("src/deep")).unwrap();
        let (src, deep, gone) =
            (format!("{root}/src"), format!("{root}/src/deep"), format!("{root}/gone"));
        // As a layout read from disk would have it.
        view.update_in(cx, |app, window, cx| {
            app.remembered_directories =
                [(root.clone(), vec![src.clone(), deep.clone(), gone.clone()])].into();
            app.run_command("sidebar.files", window, cx);
        });
        eventually(cx, "what was open is listed again", |cx| {
            view.read_with(cx, |app, _| {
                let tree = &app.file_trees[&root];
                [&src, &deep].iter().all(|dir| tree.children.contains_key(*dir))
                    && tree.expanded.contains(&deep)
                    && !tree.expanded.contains(&gone)
            })
        });
        // What is remembered next is what is open, less what was not there.
        view.read_with(cx, |app, _| {
            assert_eq!(app.open_directories()[&root], [src.clone(), deep.clone()]);
        });
        view.update(cx, |app, cx| app.toggle_directory(&root, &deep, cx));
        view.read_with(cx, |app, _| assert_eq!(app.open_directories()[&root], [src]));
    }

    #[gpui_kit::test]
    fn the_arrows_move_through_the_tree(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.workspace.clone();
        std::fs::create_dir_all(scratch.repo.join("src")).unwrap();
        std::fs::write(scratch.repo.join("src/inner.txt"), "text\n").unwrap();
        view.update_in(cx, |app, window, cx| {
            app.run_command("sidebar.files", window, cx);
            app.tree_focus.focus(window, cx);
        });
        let listed = |dir: String, cx: &mut gpui_kit::VisualTestContext| {
            eventually(cx, "the directory is listed", |cx| {
                view.read_with(cx, |app, _| {
                    app.file_trees.get(&root).is_some_and(|tree| tree.children.contains_key(&dir))
                })
            });
        };
        listed(root.clone(), cx);
        let src = format!("{root}/src");
        // Down from nothing starts at the top; on to the directory.
        let names = view.read_with(cx, |app, _| app.visible_entries(&root));
        let steps = names.iter().position(|(_, entry)| entry.full_path == src).unwrap() + 1;
        for _ in 0..steps {
            cx.simulate_keystrokes("down");
        }
        view.read_with(cx, |app, _| assert_eq!(app.tree_cursor.as_deref(), Some(src.as_str())));
        // Right opens it, right again goes in; left comes out and closes.
        cx.simulate_keystrokes("right");
        listed(src.clone(), cx);
        cx.simulate_keystrokes("right");
        let inner = format!("{src}/inner.txt");
        view.read_with(cx, |app, _| assert_eq!(app.tree_cursor.as_deref(), Some(inner.as_str())));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert_eq!(app.active_file(), Some(inner.as_str())));
        view.update_in(cx, |app, window, cx| app.tree_focus.focus(window, cx));
        cx.simulate_keystrokes("left");
        view.read_with(cx, |app, _| assert_eq!(app.tree_cursor.as_deref(), Some(src.as_str())));
        cx.simulate_keystrokes("left");
        view.read_with(cx, |app, _| assert!(!app.file_trees[&root].expanded.contains(&src)));
    }

    #[gpui_kit::test]
    fn the_open_file_is_revealed_in_the_tree(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.workspace.clone();
        std::fs::create_dir_all(scratch.repo.join("src/deep")).unwrap();
        std::fs::write(scratch.repo.join("src/deep/file.txt"), "text\n").unwrap();
        let file = format!("{root}/src/deep/file.txt");
        view.update_in(cx, |app, window, cx| {
            app.run_command("sidebar.files", window, cx);
            app.open_file(&file, None, None, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert_eq!(app.active_file(), Some(file.as_str()));
            assert!(app.file_trees[&root].expanded.is_empty());
        });
        view.update(cx, |app, cx| app.reveal_active_file(cx));
        // Both directories are opened, and read so that the file shows.
        eventually(cx, "the file's directory is listed", |cx| {
            view.read_with(cx, |app, _| {
                let tree = &app.file_trees[&root];
                let (outer, inner) = (format!("{root}/src"), format!("{root}/src/deep"));
                tree.expanded.contains(&outer)
                    && tree.expanded.contains(&inner)
                    && tree
                        .children
                        .get(&inner)
                        .and_then(|listed| listed.as_ref().ok())
                        .is_some_and(|entries| entries.iter().any(|entry| entry.full_path == file))
            })
        });
    }

    #[gpui_kit::test]
    fn the_tree_marks_changes_makes_files_and_reverts(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let (root, notes) = (scratch.workspace.clone(), format!("{}/notes.txt", scratch.workspace));
        std::fs::write(&notes, "one\nTWO\n").unwrap();
        std::fs::write(scratch.repo.join("extra.txt"), "new\n").unwrap();

        view.update_in(cx, |app, window, cx| app.run_command("sidebar.files", window, cx));
        let badge = |file: &str, cx: &mut gpui_kit::VisualTestContext| {
            let path = format!("{root}/{file}");
            view.read_with(cx, |app, _| app.file_trees[&root].badges.get(&path).copied())
        };
        eventually(cx, "the changes are marked", |cx| {
            badge("notes.txt", cx) == Some('M') && badge("extra.txt", cx) == Some('U')
        });
        let entry = |name: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                let listed = app.file_trees[&root].children[&root].as_ref().unwrap();
                listed.iter().find(|entry| entry.name == name).cloned().unwrap()
            })
        };

        // New File beside a file: named in a dialog, made, and opened.
        let beside = entry("notes.txt", cx);
        view.update_in(cx, |app, window, cx| app.open_new_entry(&beside, false, window, cx));
        cx.run_until_parked();
        cx.simulate_input("made.txt");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the new file is open", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none()
                    && app.current_pane().and_then(|pane| pane.selected_tab()).is_some_and(|tab| {
                        tab.kind == PaneTabKind::Editor
                            && tab.editor_file_path.as_deref() == Some(&format!("{root}/made.txt"))
                    })
            })
        });
        assert!(scratch.repo.join("made.txt").exists());
        eventually(cx, "the new file is marked", |cx| badge("made.txt", cx) == Some('U'));

        // A name that is taken is refused, and the dialog stays.
        view.update_in(cx, |app, window, cx| app.open_new_entry(&beside, false, window, cx));
        cx.run_until_parked();
        cx.simulate_input("made.txt");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the dialog says why", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|state| state.error.is_some())
            })
        });
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        // Revert puts a changed file back, once agreed to.
        view.update_in(cx, |app, window, cx| app.revert_entry(beside.clone(), window, cx));
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Revert");
        eventually(cx, "the file is as committed", |cx| {
            std::fs::read_to_string(&notes).unwrap() == "one\ntwo\n"
                && badge("notes.txt", cx).is_none()
        });
    }
}
