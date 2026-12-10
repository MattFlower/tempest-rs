//! The file tree in the sidebar: the current worktree's files, kept up
//! to date as they change on disk. Listing and watching happen off the
//! main thread; this holds what was last listed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Pixels, Point, SharedString, Window, anchored, deferred, div, px,
};
use tempest_core::config::PathResolver;
use tempest_core::file_tree::{self, DirEntry, FsError, TreeWatcher};
use tempest_core::hosts;
use tempest_core::pr::Tools;
use tempest_core::types::VcsType;
use tempest_core::vcs::git_changes::{ChangeType, GitChanges};
use tempest_core::vcs::jj_changes::JjChanges;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Icon, Sizable as _};

use super::AppView;
use super::core::AppCore;
use crate::host_fs::{HostFs, RemoteGit};
use crate::theme;

/// How often an open file tree on an SSH host refreshes while visible.
const REMOTE_TREE_REFRESH: Duration = Duration::from_secs(5);

/// One worktree's tree, as far as it has been opened.
pub(super) struct FileTree {
    /// Directories whose children are shown.
    pub(super) expanded: HashSet<String>,
    /// The children of each directory listed so far, or why it could not be.
    pub(super) children: HashMap<String, Result<Vec<DirEntry>, String>>,
    /// Kept so the worktree goes on being watched; dropping it stops that.
    _watcher: Option<TreeWatcher>,
    /// What version control says of each changed file, by full path:
    /// M, A, D, R, or U for one it does not know.
    pub(super) badges: HashMap<String, char>,
    /// The badges are being worked out; and whether to do so again after.
    reading_badges: bool,
    badges_stale: bool,
    /// Latest listing request id per directory, so older out-of-order
    /// background listings cannot overwrite newer results.
    dir_requests: HashMap<String, u64>,
    next_dir_request: u64,
}

impl FileTree {
    fn next_request_for(&mut self, dir: &str) -> u64 {
        self.next_dir_request = self.next_dir_request.wrapping_add(1);
        let id = self.next_dir_request;
        self.dir_requests.insert(dir.to_owned(), id);
        id
    }

    fn is_current_request(&self, dir: &str, id: u64) -> bool {
        self.dir_requests.get(dir).copied() == Some(id)
    }
}

/// The menu shown by right-clicking a file or folder.
pub(super) struct FileMenu {
    pub position: Point<Pixels>,
    pub worktree: String,
    pub entry: DirEntry,
}

impl AppCore {
    /// Ensure a worktree's file tree is loaded and watched (once per worktree
    /// across all open windows).
    pub(super) fn show_files_for(&mut self, root: String, cx: &mut Context<Self>) {
        if let Some((machine, _)) = hosts::parse_host_path(&root) {
            let machine = machine.to_owned();
            if !self.file_trees.contains_key(&root) {
                let remembered: Vec<String> = self
                    .remembered_directories
                    .get(&root)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|dir| hosts::host_relative_path(&root, dir).is_some())
                    .collect();
                self.file_trees.insert(
                    root.clone(),
                    FileTree {
                        expanded: remembered.into_iter().collect(),
                        children: HashMap::new(),
                        _watcher: None,
                        badges: HashMap::new(),
                        reading_badges: false,
                        badges_stale: false,
                        dir_requests: HashMap::new(),
                        next_dir_request: 0,
                    },
                );
                let worktree = root.clone();
                cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(REMOTE_TREE_REFRESH).await;
                        let alive = this.update(cx, |this, cx| {
                            if !this.file_trees.contains_key(&worktree) {
                                return false;
                            }
                            let visible = this.windows.iter().any(|w| {
                                w.worktree.as_deref() == Some(worktree.as_str())
                                    && w.view
                                        .read_with(cx, |app, _| {
                                            app.sidebar_visible
                                                && !app.is_window_covered()
                                                && app.sidebar_mode == super::SidebarMode::Files
                                        })
                                        .unwrap_or(false)
                            });
                            let connected =
                                this.machines.iter().any(|m| m.name == machine && m.is_connected());
                            if visible && connected {
                                this.refresh_host_tree(&worktree, cx);
                            }
                            true
                        });
                        if !matches!(alive, Ok(true)) {
                            return;
                        }
                    }
                })
                .detach();
            }
            self.refresh_host_tree(&root, cx);
            cx.notify();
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
                    expanded: remembered.iter().cloned().collect(),
                    children: HashMap::new(),
                    _watcher: watcher,
                    badges: HashMap::new(),
                    reading_badges: false,
                    badges_stale: false,
                    dir_requests: HashMap::new(),
                    next_dir_request: 0,
                },
            );
            let worktree = root.clone();
            cx.spawn(async move |this, cx| {
                use futures::StreamExt;
                while let Some(dir) = heard.next().await {
                    let dir = dir.to_string_lossy().into_owned();
                    let alive = this.update(cx, |this, cx| {
                        let listed = this
                            .file_trees
                            .get(&worktree)
                            .is_some_and(|tree| tree.children.contains_key(&dir));
                        if listed {
                            this.list_directory(&worktree, &dir, cx);
                        }
                        this.read_file_badges(&worktree, cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            })
            .detach();
            self.list_directory(&root, &root, cx);
            for dir in &remembered {
                self.list_directory(&root, dir, cx);
            }
        }
        self.read_file_badges(&root, cx);
        cx.notify();
    }

    /// Re-list the root and currently expanded directories of a host tree,
    /// along with its Git badges. Lists directories sequentially inside one
    /// background task so refreshing a deeply expanded tree never exhausts
    /// herdr-core's concurrent `exec` slots, and tags each request with a
    /// sequence number so out-of-order responses cannot overwrite newer state.
    pub(super) fn refresh_host_tree(&mut self, worktree: &str, cx: &mut Context<Self>) {
        let Some((machine, remote_root)) = hosts::parse_host_path(worktree) else {
            return;
        };
        let (machine, remote_root) = (machine.to_owned(), remote_root.to_owned());
        let requests: Vec<(String, String, u64)> = {
            let Some(tree) = self.file_trees.get_mut(worktree) else {
                return;
            };
            let mut invalid = Vec::new();
            let mut valid: Vec<String> = Vec::new();
            for dir in &tree.expanded {
                if hosts::host_relative_path(worktree, dir).is_some() {
                    valid.push(dir.clone());
                } else {
                    invalid.push(dir.clone());
                }
            }
            for dir in invalid {
                tree.expanded.remove(&dir);
                tree.children.remove(&dir);
            }
            valid.sort();
            std::iter::once(worktree.to_owned())
                .chain(valid)
                .filter_map(|dir| {
                    let (_, remote_dir) = hosts::parse_host_path(&dir)?;
                    let remote_dir = remote_dir.to_owned();
                    let req_id = tree.next_request_for(&dir);
                    Some((dir, remote_dir, req_id))
                })
                .collect()
        };
        let host = self.host.clone();
        let root = worktree.to_owned();
        cx.spawn(async move |this, cx| {
            for (dir, remote_dir, req_id) in requests {
                let still_current = this
                    .update(cx, |this, _| {
                        this.file_trees
                            .get(&root)
                            .is_some_and(|tree| tree.is_current_request(&dir, req_id))
                    })
                    .unwrap_or(false);
                if !still_current {
                    continue;
                }
                let host_for_bg = host.clone();
                let machine = machine.clone();
                let remote_root = remote_root.clone();
                let listed: Result<Vec<DirEntry>, FsError> = cx
                    .background_executor()
                    .spawn(async move {
                        let Some(host) = host_for_bg else {
                            return Err(FsError::Other(
                                "Files on another machine need herdr-core (hc), which is not running here."
                                    .to_owned(),
                            ));
                        };
                        HostFs::new(host.client().clone(), machine)
                            .list_dir(&remote_dir, &remote_root)
                    })
                    .await;
                let failed_without_host = host.is_none();
                let keep_going = this
                    .update(cx, |this, cx| {
                        let Some(tree) = this.file_trees.get_mut(&root) else {
                            return false;
                        };
                        if !tree.is_current_request(&dir, req_id) {
                            return true;
                        }
                        let gone =
                            matches!(listed, Err(FsError::NotFound | FsError::NotADirectory));
                        if gone && dir != root {
                            tree.expanded.remove(&dir);
                            tree.children.remove(&dir);
                        } else {
                            tree.children
                                .insert(dir, listed.map_err(|error| error.to_string()));
                        }
                        cx.notify();
                        !failed_without_host
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
        self.read_file_badges(worktree, cx);
    }

    /// Re-list one directory and its worktree's badges if the tree is loaded.
    pub(super) fn refresh_directory(&mut self, worktree: &str, dir: &str, cx: &mut Context<Self>) {
        if self.file_trees.contains_key(worktree) {
            self.list_directory(worktree, dir, cx);
            self.read_file_badges(worktree, cx);
        }
    }

    /// Ask version control which files have changed, to mark them in the
    /// tree. One question at a time; changes meanwhile ask once more.
    pub(super) fn read_file_badges(&mut self, worktree: &str, cx: &mut Context<Self>) {
        let host_target = hosts::parse_host_path(worktree)
            .map(|(machine, there)| (machine.to_owned(), there.to_owned()));
        let vcs = self.worktree_vcs(worktree);
        let Some(tree) = self.file_trees.get_mut(worktree) else {
            return;
        };
        if tree.reading_badges {
            tree.badges_stale = true;
            return;
        }
        if host_target.is_some() && self.host.is_none() {
            return;
        }
        tree.reading_badges = true;
        let host = self.host.clone();
        let tools = Tools::new(&self.config, &PathResolver::default());
        let root = worktree.to_owned();
        cx.spawn(async move |this, cx| {
            let root_for_bg = root.clone();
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
                    if let Some((machine, remote_root)) = host_target {
                        let host = host?;
                        let remote_git =
                            RemoteGit::new(host.client().clone(), machine, remote_root);
                        let changed = GitChanges::on_host(&remote_git).status().ok()?.files;
                        return Some(
                            changed
                                .into_iter()
                                .map(|file| {
                                    (
                                        hosts::join_host_path(&root_for_bg, &file.path),
                                        letter(file.change_type),
                                    )
                                })
                                .collect::<HashMap<String, char>>(),
                        );
                    }
                    let dir = PathBuf::from(&root_for_bg);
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
    pub(super) fn revert_entry(
        &mut self,
        worktree: &str,
        entry: DirEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = worktree.to_owned();
        let host_target = hosts::parse_host_path(&root)
            .map(|(machine, there)| (machine.to_owned(), there.to_owned()));
        let Some(relative) = (if host_target.is_some() {
            hosts::host_relative_path(&root, &entry.full_path).map(str::to_owned)
        } else {
            entry.full_path.strip_prefix(&format!("{root}/")).map(str::to_owned)
        }) else {
            return;
        };
        let vcs = self.worktree_vcs(&root);
        let (tools, host) = (Tools::new(&self.config, &PathResolver::default()), self.host.clone());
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
            let is_host = host_target.is_some();
            let dir = PathBuf::from(&root);
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    if let Some((machine, remote_root)) = host_target {
                        let Some(host) = host else {
                            return Err("herdr-core is not running".to_owned());
                        };
                        let remote_git =
                            RemoteGit::new(host.client().clone(), machine, remote_root);
                        return GitChanges::on_host(&remote_git)
                            .revert(&[relative])
                            .map_err(|error| error.to_string());
                    }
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
                if is_host && let Some(parent) = hosts::host_parent_dir(&entry.full_path) {
                    this.refresh_directory(&root, &parent, cx);
                } else {
                    this.read_file_badges(&root, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Read a directory's children in the background and show them.
    pub(super) fn list_directory(&mut self, worktree: &str, dir: &str, cx: &mut Context<Self>) {
        let host_target = if let Some((machine, remote_root)) = hosts::parse_host_path(worktree) {
            let valid = hosts::parse_host_path(dir).filter(|(dir_machine, _)| {
                *dir_machine == machine
                    && (dir == worktree || hosts::host_relative_path(worktree, dir).is_some())
            });
            let Some((_, remote_dir)) = valid else {
                if let Some(tree) = self.file_trees.get_mut(worktree) {
                    tree.expanded.remove(dir);
                    tree.children.remove(dir);
                }
                return;
            };
            Some((machine.to_owned(), remote_root.to_owned(), remote_dir.to_owned()))
        } else {
            None
        };
        let request_id = self.file_trees.get_mut(worktree).map(|tree| tree.next_request_for(dir));
        let host = self.host.clone();
        let (worktree, dir) = (worktree.to_owned(), dir.to_owned());
        cx.spawn(async move |this, cx| {
            let (root, target) = (worktree.clone(), dir.clone());
            let listed: Result<Vec<DirEntry>, FsError> = cx
                .background_executor()
                .spawn(async move {
                    if let Some((machine, remote_root, remote_dir)) = host_target {
                        let Some(host) = host else {
                            return Err(FsError::Other(
                                "Files on another machine need herdr-core (hc), which is not running here."
                                    .to_owned(),
                            ));
                        };
                        return HostFs::new(host.client().clone(), machine)
                            .list_dir(&remote_dir, &remote_root);
                    }
                    file_tree::list_dir(Path::new(&target), Some(Path::new(&root)))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tree) = this.file_trees.get_mut(&worktree) {
                    if request_id.is_some_and(|id| !tree.is_current_request(&dir, id)) {
                        return;
                    }
                    // A directory that has gone is no longer expanded. A
                    // transient host error keeps the expanded set intact.
                    let gone = matches!(listed, Err(FsError::NotFound | FsError::NotADirectory));
                    if gone && dir != worktree {
                        tree.expanded.remove(&dir);
                        tree.children.remove(&dir);
                    } else {
                        tree.children.insert(dir, listed.map_err(|error| error.to_string()));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn toggle_directory(&mut self, worktree: &str, dir: &str, cx: &mut Context<Self>) {
        let Some(tree) = self.file_trees.get_mut(worktree) else {
            return;
        };
        if !tree.expanded.remove(dir) {
            tree.expanded.insert(dir.to_owned());
            if !tree.children.contains_key(dir) {
                self.list_directory(worktree, dir, cx);
            }
        }
        // Remembered for the next run.
        self.save_layout(cx);
        cx.notify();
    }

    /// The directories open in each worktree's tree, to be remembered:
    /// those of the trees shown this run, and for the rest what was
    /// remembered before. A tree's are capped, so that the file stays small.
    pub(super) fn open_directories(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        const MOST: usize = 200;
        let mut all = self.remembered_directories.clone();
        for (worktree, tree) in &self.file_trees {
            let mut open: Vec<String> = tree.expanded.iter().cloned().collect();
            open.sort();
            open.truncate(MOST);
            if open.is_empty() {
                all.remove(worktree);
            } else {
                all.insert(worktree.clone(), open);
            }
        }
        all
    }
}

impl AppView {
    /// Show the files of the current worktree in the sidebar, starting to
    /// watch it if this is the first time.
    pub(super) fn show_files(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        if self.selected_cloud().is_some() {
            return;
        }
        self.core.update(cx, |core, cx| core.show_files_for(root, cx));
    }

    pub(super) fn toggle_directory(&mut self, worktree: &str, dir: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.toggle_directory(worktree, dir, cx));
    }

    pub(super) fn refresh_host_tree(&mut self, worktree: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.refresh_host_tree(worktree, cx));
    }

    pub(super) fn refresh_directory(&mut self, worktree: &str, dir: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.refresh_directory(worktree, dir, cx));
    }

    /// Move a file or folder to the Trash, once the user has agreed.
    /// Ask for the name of a new file or folder: inside the directory
    /// that was clicked, or beside the file that was.
    pub(super) fn open_new_entry(
        &mut self,
        entry: &DirEntry,
        folder: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_menu = None;
        let dir = if entry.is_directory {
            entry.full_path.clone()
        } else if let Some(parent) = hosts::host_parent_dir(&entry.full_path) {
            parent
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

    pub(super) fn delete_entry(
        &mut self,
        worktree: &str,
        entry: DirEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Never the worktree itself, whatever asked.
        let root = worktree.to_owned();
        if root == entry.full_path {
            return;
        }
        let what = if entry.is_directory { "folder and everything in it" } else { "file" };
        if let Some((machine, remote_path)) = hosts::parse_host_path(&entry.full_path) {
            let Some((root_machine, remote_root)) = hosts::parse_host_path(&root) else {
                return;
            };
            if root_machine != machine
                || hosts::host_relative_path(&root, &entry.full_path).is_none()
            {
                return;
            }
            let (machine, remote_path, remote_root) =
                (machine.to_owned(), remote_path.to_owned(), remote_root.to_owned());
            let host = self.core.read(cx).host.clone();
            let answer = window.prompt(
                gpui_kit::PromptLevel::Warning,
                &format!("Delete “{}” permanently?", entry.name),
                Some(&format!("The {what} on {machine} will be removed and cannot be recovered.")),
                &["Delete", "Cancel"],
                cx,
            );
            cx.spawn(async move |this, cx| {
                if answer.await != Ok(0) {
                    return;
                }
                let outcome = cx
                    .background_executor()
                    .spawn(async move {
                        let Some(host) = host else {
                            return Err(FsError::Other("herdr-core is not running".to_owned()));
                        };
                        HostFs::new(host.client().clone(), machine)
                            .delete_entry(&remote_path, &remote_root)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| match outcome {
                    Ok(()) => {
                        if let Some(parent) = hosts::host_parent_dir(&entry.full_path) {
                            this.refresh_directory(&root, &parent, cx);
                        } else {
                            this.refresh_host_tree(&root, cx);
                        }
                    }
                    Err(error) => {
                        this.notice = Some(format!("Could not delete {}: {error}", entry.name));
                        cx.notify();
                    }
                });
            })
            .detach();
            return;
        }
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
        worktree: &str,
        dir: &str,
        depth: usize,
        rows: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) {
        let indent = px(8. + depth as f32 * 14.);
        let (entries, expanded_set, badges) = {
            let core = self.core.read(cx);
            let Some(tree) = core.file_trees.get(worktree) else {
                return;
            };
            match tree.children.get(dir) {
                Some(Ok(entries)) => (entries.clone(), tree.expanded.clone(), tree.badges.clone()),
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
            }
        };
        let active = self.active_file(cx).map(str::to_owned);
        let under_keys = self.tree_cursor.as_deref();
        for entry in &entries {
            let expanded = entry.is_directory && expanded_set.contains(&entry.full_path);
            let marker = match (entry.is_directory, expanded) {
                (true, true) => Some(IconName::ChevronDown),
                (true, false) => Some(IconName::ChevronRight),
                (false, _) => None,
            };
            let (click_worktree, clicked) = (worktree.to_owned(), entry.clone());
            let (menu_worktree, menu_entry) = (worktree.to_owned(), entry.clone());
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
                    .when(active.as_deref() == Some(entry.full_path.as_str()), |row| {
                        row.bg(theme::surface0())
                    })
                    // Where the keys are, while the tree has them.
                    .when(under_keys == Some(entry.full_path.as_str()), |row| {
                        row.bg(theme::surface1())
                    })
                    .hover(|style| style.bg(theme::surface0()))
                    // Dragged onto a terminal, the path is typed there (after
                    // TerminalView checks that machine identity matches).
                    .on_drag(
                        crate::terminal_view::DraggedFile(entry.full_path.clone()),
                        |file, _, _, cx| {
                            let path = hosts::parse_host_path(&file.0)
                                .map_or(file.0.as_str(), |(_, there)| there);
                            let name = path.rsplit('/').next().unwrap_or(path).to_owned();
                            cx.new(|_| crate::terminal_view::DraggedFileLabel(name))
                        },
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tree_cursor = Some(clicked.full_path.clone());
                        if clicked.is_directory {
                            // A directory keeps the keys in the tree; a file
                            // takes them with it to its tab.
                            this.tree_focus.focus(window, cx);
                            this.toggle_directory(&click_worktree, &clicked.full_path, cx);
                        } else {
                            this.open_file(&clicked.full_path, None, None, window, cx);
                        }
                    }))
                    .on_mouse_down(
                        gpui_kit::MouseButton::Right,
                        cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            this.file_menu = Some(FileMenu {
                                position: event.position,
                                worktree: menu_worktree.clone(),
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
                    .children(badges.get(&entry.full_path).map(|badge| {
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
                self.render_entries(worktree, &entry.full_path, depth + 1, rows, cx);
            }
        }
    }

    /// The file the tab in front shows, if it shows one.
    fn active_file<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        let tab = self.current_pane(cx)?.selected_tab()?;
        tab.editor_file_path
            .as_deref()
            .or(tab.markdown_file_path.as_deref())
            .or(tab.image_file_path.as_deref())
    }

    /// Open the tree down to the file in the tab in front.
    pub(super) fn reveal_active_file(&mut self, cx: &mut Context<Self>) {
        let (Some(root), Some(file)) =
            (self.selected.clone(), self.active_file(cx).map(str::to_owned))
        else {
            return;
        };
        let is_host = hosts::is_host_path(&root);
        let Some(inside) = (if is_host {
            hosts::host_relative_path(&root, &file).map(str::to_owned)
        } else {
            file.strip_prefix(&format!("{root}/")).map(str::to_owned)
        }) else {
            return;
        };
        // Nothing outside the worktree is opened up.
        if inside.split('/').any(|part| part == "..") {
            return;
        }
        // Every directory between the worktree and the file.
        let mut dir = root.clone();
        let mut ancestors = Vec::new();
        for part in inside
            .split('/')
            .collect::<Vec<_>>()
            .split_last()
            .map(|(_, dirs)| dirs)
            .unwrap_or_default()
        {
            dir = if is_host { hosts::join_host_path(&dir, part) } else { format!("{dir}/{part}") };
            ancestors.push(dir.clone());
        }
        self.core.update(cx, |core, cx| {
            let mut unlisted = Vec::new();
            if let Some(tree) = core.file_trees.get_mut(&root) {
                for dir in ancestors {
                    tree.expanded.insert(dir.clone());
                    if !tree.children.contains_key(&dir) {
                        unlisted.push(dir);
                    }
                }
            }
            for dir in unlisted {
                core.list_directory(&root, &dir, cx);
            }
            cx.notify();
        });
        self.save_layout(cx);
        cx.notify();
    }

    /// The entries the tree shows, top to bottom, each with the directory
    /// it is in.
    fn visible_entries(&self, worktree: &str, cx: &App) -> Vec<(String, DirEntry)> {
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
        if let Some(tree) = self.core.read(cx).file_trees.get(worktree) {
            walk(tree, worktree, &mut shown);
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
        let Some(worktree) = self.selected.clone() else {
            return;
        };
        let shown = self.visible_entries(&worktree, cx);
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
                .core
                .read(cx)
                .file_trees
                .get(&worktree)
                .is_some_and(|t| t.expanded.contains(&entry.full_path));
        let move_to = |this: &mut Self, index: usize| {
            this.tree_cursor = shown.get(index).map(|(_, entry)| entry.full_path.clone());
        };
        match key {
            "down" => move_to(self, (at + 1).min(shown.len() - 1)),
            "up" => move_to(self, at.saturating_sub(1)),
            "right" if entry.is_directory && !expanded => {
                self.toggle_directory(&worktree, &entry.full_path, cx)
            }
            // Into an open directory: to its first entry, if it has one.
            "right" if entry.is_directory => {
                if shown.get(at + 1).is_some_and(|(parent, _)| *parent == entry.full_path) {
                    move_to(self, at + 1);
                }
            }
            "left" if expanded => self.toggle_directory(&worktree, &entry.full_path, cx),
            // Out of a directory, to the directory itself.
            "left" if parent != worktree => self.tree_cursor = Some(parent),
            "enter" | "space" if entry.is_directory => {
                self.toggle_directory(&worktree, &entry.full_path, cx)
            }
            "enter" => self.open_file(&entry.full_path, None, None, window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The sidebar's file tree for the current worktree.
    pub(super) fn render_file_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = Vec::new();
        let title = match &self.selected {
            Some(_) if self.selected_cloud().is_some() => {
                rows.push(
                    div()
                        .p_2()
                        .text_color(theme::overlay())
                        .child("This session's files are in the cloud.")
                        .into_any_element(),
                );
                "FILES".to_owned()
            }
            Some(root) => {
                self.render_entries(root, root, 0, &mut rows, cx);
                root.rsplit('/').find(|part| !part.is_empty()).unwrap_or("FILES").to_uppercase()
            }
            None => {
                rows.push(
                    div()
                        .p_2()
                        .text_color(theme::overlay())
                        .child("No worktree selected.")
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
                    .when(self.selected_host().is_some(), |header| {
                        header.child(
                            Button::new("files-refresh")
                                .ghost()
                                .xsmall()
                                .icon(IconName::RefreshCw)
                                .tooltip("Refresh")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(root) = this.selected.clone() {
                                        this.refresh_host_tree(&root, cx);
                                    }
                                })),
                        )
                    })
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
                    // On the empty part, the menu is the worktree's own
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
                                worktree: root.clone(),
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
        let (delete_worktree, revert_worktree) = (menu.worktree.clone(), menu.worktree.clone());
        let is_worktree = menu.worktree == menu.entry.full_path;
        let is_host = hosts::is_host_path(&menu.entry.full_path);
        // Only a file version control sees a change in can be reverted.
        let changed = self
            .core
            .read(cx)
            .file_trees
            .get(&menu.worktree)
            .is_some_and(|tree| tree.badges.contains_key(&menu.entry.full_path));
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
            .when(!is_host, |list| {
                list.child(item("file-reveal", crate::native::REVEAL_LABEL, false).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.file_menu = None;
                        cx.reveal_path(Path::new(&reveal.full_path));
                        cx.notify();
                    }),
                ))
            })
            .child(item("file-copy-path", "Copy Path", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.file_menu = None;
                    let copied = hosts::parse_host_path(&copy.full_path)
                        .map_or_else(|| copy.full_path.clone(), |(_, there)| there.to_owned());
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copied));
                    cx.notify();
                },
            )))
            .when(changed, |list| {
                list.child(item("file-revert", "Revert…", true).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.file_menu = None;
                        this.core.update(cx, |core, cx| {
                            core.revert_entry(&revert_worktree, revert.clone(), window, cx);
                        });
                    },
                )))
            })
            // The worktree's own directory is not to be thrown away from here.
            .when(!is_worktree, |list| {
                list.child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1())).child(
                    item(
                        "file-delete",
                        if is_host { "Delete Permanently…" } else { "Move to Trash…" },
                        true,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.file_menu = None;
                        this.delete_entry(&delete_worktree, delete.clone(), window, cx);
                    })),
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
        let root = scratch.worktree.clone();
        std::fs::create_dir_all(scratch.repo.join("src/deep")).unwrap();
        let (src, deep, gone) =
            (format!("{root}/src"), format!("{root}/src/deep"), format!("{root}/gone"));
        // As a layout read from disk would have it.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.remembered_directories =
                    [(root.clone(), vec![src.clone(), deep.clone(), gone.clone()])].into();
            });
            app.run_command("sidebar.files", window, cx);
        });
        eventually(cx, "what was open is listed again", |cx| {
            view.read_with(cx, |app, cx| {
                let tree = &app.core.read(cx).file_trees[&root];
                [&src, &deep].iter().all(|dir| tree.children.contains_key(*dir))
                    && tree.expanded.contains(&deep)
                    && !tree.expanded.contains(&gone)
            })
        });
        // What is remembered next is what is open, less what was not there.
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).open_directories()[&root], [src.clone(), deep.clone()]);
        });
        view.update(cx, |app, cx| app.toggle_directory(&root, &deep, cx));
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).open_directories()[&root], [src])
        });
    }

    #[gpui_kit::test]
    fn the_arrows_move_through_the_tree(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.worktree.clone();
        std::fs::create_dir_all(scratch.repo.join("src")).unwrap();
        std::fs::write(scratch.repo.join("src/inner.txt"), "text\n").unwrap();
        view.update_in(cx, |app, window, cx| {
            app.run_command("sidebar.files", window, cx);
            app.tree_focus.focus(window, cx);
        });
        let listed = |dir: String, cx: &mut gpui_kit::VisualTestContext| {
            eventually(cx, "the directory is listed", |cx| {
                view.read_with(cx, |app, cx| {
                    app.core
                        .read(cx)
                        .file_trees
                        .get(&root)
                        .is_some_and(|tree| tree.children.contains_key(&dir))
                })
            });
        };
        listed(root.clone(), cx);
        let src = format!("{root}/src");
        // Down from nothing starts at the top; on to the directory.
        let names = view.read_with(cx, |app, cx| app.visible_entries(&root, cx));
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
        view.read_with(cx, |app, cx| assert_eq!(app.active_file(cx), Some(inner.as_str())));
        view.update_in(cx, |app, window, cx| app.tree_focus.focus(window, cx));
        cx.simulate_keystrokes("left");
        view.read_with(cx, |app, _| assert_eq!(app.tree_cursor.as_deref(), Some(src.as_str())));
        cx.simulate_keystrokes("left");
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).file_trees[&root].expanded.contains(&src))
        });
    }

    #[gpui_kit::test]
    fn the_open_file_is_revealed_in_the_tree(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.worktree.clone();
        std::fs::create_dir_all(scratch.repo.join("src/deep")).unwrap();
        std::fs::write(scratch.repo.join("src/deep/file.txt"), "text\n").unwrap();
        let file = format!("{root}/src/deep/file.txt");
        view.update_in(cx, |app, window, cx| {
            app.run_command("sidebar.files", window, cx);
            app.open_file(&file, None, None, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.active_file(cx), Some(file.as_str()));
            assert!(app.core.read(cx).file_trees[&root].expanded.is_empty());
        });
        view.update(cx, |app, cx| app.reveal_active_file(cx));
        // Both directories are opened, and read so that the file shows.
        eventually(cx, "the file's directory is listed", |cx| {
            view.read_with(cx, |app, cx| {
                let tree = &app.core.read(cx).file_trees[&root];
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
        let (root, notes) = (scratch.worktree.clone(), format!("{}/notes.txt", scratch.worktree));
        std::fs::write(&notes, "one\nTWO\n").unwrap();
        std::fs::write(scratch.repo.join("extra.txt"), "new\n").unwrap();

        view.update_in(cx, |app, window, cx| app.run_command("sidebar.files", window, cx));
        let badge = |file: &str, cx: &mut gpui_kit::VisualTestContext| {
            let path = format!("{root}/{file}");
            view.read_with(cx, |app, cx| {
                app.core.read(cx).file_trees[&root].badges.get(&path).copied()
            })
        };
        eventually(cx, "the changes are marked", |cx| {
            badge("notes.txt", cx) == Some('M') && badge("extra.txt", cx) == Some('U')
        });
        let entry = |name: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let listed = app.core.read(cx).file_trees[&root].children[&root].as_ref().unwrap();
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
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && app.current_pane(cx).and_then(|pane| pane.selected_tab()).is_some_and(
                        |tab| {
                            tab.kind == PaneTabKind::Editor
                                && tab.editor_file_path.as_deref()
                                    == Some(&format!("{root}/made.txt"))
                        },
                    )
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
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| core.revert_entry(&root, beside.clone(), window, cx));
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Revert");
        eventually(cx, "the file is as committed", |cx| {
            std::fs::read_to_string(&notes).unwrap() == "one\ntwo\n"
                && badge("notes.txt", cx).is_none()
        });
    }
}
