//! Browser tabs: making their pages, and keeping each tab's address and
//! label as the page moves.

use std::collections::HashSet;
use std::path::PathBuf;

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::config::PathResolver;
use tempest_core::pane::{EditorType, PaneNode, PaneTab};
use tempest_core::pr;
use tempest_core::types::PaneTabKind;

use super::AppView;
use crate::browser_view::{BrowserView, BrowserViewEvent};

impl AppView {
    /// Open an address in a new browser tab of the pane in front. An
    /// empty address opens a tab waiting for one.
    pub(super) fn open_in_browser_tab(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) else {
            // No workspace to put a tab in: the default browser will do.
            if !url.is_empty() {
                cx.open_url(url);
            }
            return;
        };
        let mut tab = PaneTab::new(PaneTabKind::Browser, "Browser");
        tab.browser_url = Some(url.to_owned());
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Show the selected workspace's repository on GitHub.
    pub(super) fn open_repo_in_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo_path = self.selected.as_deref().and_then(|path| {
            let workspace =
                self.workspaces.values().flatten().find(|workspace| workspace.path == path)?;
            Some(PathBuf::from(&workspace.repo_path))
        });
        let Some(repo_path) = repo_path else {
            return;
        };
        let tools = pr::Tools::new(&self.config, &PathResolver::default());
        cx.spawn_in(window, async move |this, cx| {
            let slug = cx
                .background_executor()
                .spawn(async move { pr::review::repo_slugs(&tools, &repo_path).into_iter().next() })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match slug {
                Some(slug) => {
                    this.open_in_browser_tab(&format!("https://github.com/{slug}"), window, cx)
                }
                None => {
                    this.notice = Some("This repository has no GitHub remote.".to_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Make the page of each browser tab that is in front, and drop the
    /// pages of tabs that are gone.
    pub(super) fn sync_browsers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (workspace, terminal, url) in std::mem::take(&mut self.pages_to_show) {
            self.show_page(&workspace, &terminal, &url, window, cx);
        }
        let open: HashSet<String> = self
            .trees
            .values()
            .flat_map(PaneNode::all_panes)
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| is_page_tab(tab.kind))
            .map(|tab| tab.id.clone())
            .collect();
        self.browsers.retain(|tab_id, _| open.contains(tab_id));
        let in_front: Vec<PaneTab> = match self.current_tree() {
            Some((_, tree)) => tree
                .all_panes()
                .into_iter()
                .filter_map(|pane| pane.selected_tab())
                .filter(|tab| is_page_tab(tab.kind) && !self.browsers.contains_key(&tab.id))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        for tab in in_front {
            let previews = self.paths.markdown_previews_dir();
            let view = match (tab.kind, &tab.markdown_file_path, &tab.image_file_path) {
                (PaneTabKind::MarkdownViewer, Some(file), _) => {
                    let file = PathBuf::from(file);
                    cx.new(|cx| BrowserView::viewer(file, true, &previews, window, cx))
                }
                (PaneTabKind::ImageViewer, _, Some(file)) => {
                    let file = PathBuf::from(file);
                    cx.new(|cx| BrowserView::viewer(file, false, &previews, window, cx))
                }
                _ => {
                    let url = tab.browser_url.clone().unwrap_or_default();
                    cx.new(|cx| BrowserView::new(&url, window, cx))
                }
            };
            let is_browser = tab.kind == PaneTabKind::Browser;
            // A browser keeps bookmarks for the repository it is opened in.
            let repo_path = self.selected.as_ref().and_then(|path| {
                let workspace =
                    self.workspaces.values().flatten().find(|workspace| &workspace.path == path)?;
                Some(workspace.repo_path.clone())
            });
            if let (true, Some(repo_path)) = (is_browser, repo_path) {
                let dir = self.paths.bookmarks_dir();
                view.update(cx, |view, cx| view.set_bookmark_store(dir, repo_path, cx));
            }
            let tab_id = tab.id.clone();
            cx.subscribe_in(
                &view,
                window,
                move |this, view, event: &BrowserViewEvent, window, cx| {
                    match event {
                        // A viewer's tab is named after its file, not its page.
                        BrowserViewEvent::Changed if is_browser => {
                            let (url, label) = {
                                let view = view.read(cx);
                                (view.url().to_owned(), view.label())
                            };
                            this.browser_moved(&tab_id, url, label, cx);
                        }
                        BrowserViewEvent::Changed => {}
                        BrowserViewEvent::OpenExternally(url) => cx.open_url(url),
                        BrowserViewEvent::EditFile(file) => {
                            let kind = if this.builtin_editor_is_default() {
                                EditorType::BuiltIn
                            } else {
                                EditorType::Neovim
                            };
                            this.open_file(&file.clone(), None, Some(kind), window, cx);
                        }
                    }
                },
            )
            .detach();
            self.browsers.insert(tab.id, view);
        }
    }

    /// A page went somewhere: its tab remembers where, and is named after it.
    fn browser_moved(&mut self, tab_id: &str, url: String, label: String, cx: &mut Context<Self>) {
        let found = self.trees.iter().find_map(|(path, tree)| {
            let pane = tree.all_panes().into_iter().find(|pane| {
                pane.tabs.iter().any(|tab| {
                    tab.id == tab_id
                        && (tab.browser_url.as_deref() != Some(&url) || tab.label != label)
                })
            })?;
            Some((path.clone(), pane.id.clone()))
        });
        let Some((path, pane_id)) = found else {
            return;
        };
        let Some(tree) = self.trees.get(&path) else {
            return;
        };
        let tree = tree.updating_pane(&pane_id, &|pane| {
            let mut pane = pane.clone();
            if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                tab.browser_url = Some(url.clone());
                tab.label = label.clone();
            }
            pane
        });
        self.trees.insert(path.clone(), tree);
        self.save_tree(&path, cx);
        cx.notify();
    }

    /// An agent asked for a page to be shown: reload the tab that has it,
    /// or give it a tab. The tab goes in front only in a pane other than
    /// the agent's own, so the agent's terminal is never covered.
    fn show_page(
        &mut self,
        workspace: &str,
        terminal: &str,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tree) = self.trees.get(workspace) else {
            return;
        };
        let panes = tree.all_panes();
        let existing = panes
            .iter()
            .flat_map(|pane| &pane.tabs)
            .find(|tab| tab.kind == PaneTabKind::Browser && tab.browser_url.as_deref() == Some(url))
            .map(|tab| tab.id.clone());
        if let Some(tab_id) = existing {
            // A tab whose page has not been made yet loads the new contents when it is.
            if let Some(view) = self.browsers.get(&tab_id).cloned() {
                view.update(cx, |view, cx| view.navigate(url, window, cx));
            }
            return;
        }
        let holds_agent = |pane: &&&tempest_core::pane::Pane| {
            pane.tabs.iter().any(|tab| tab.terminal_id.as_deref() == Some(terminal))
        };
        let beside = panes.iter().find(|pane| !holds_agent(pane)).map(|pane| pane.id.clone());
        let Some(pane_id) = beside.clone().or_else(|| panes.first().map(|pane| pane.id.clone()))
        else {
            return;
        };
        let mut tab = PaneTab::new(PaneTabKind::Browser, "Page");
        tab.browser_url = Some(url.to_owned());
        let in_front = beside.is_some();
        let tree = tree.updating_pane(&pane_id, &|pane| {
            let mut pane = pane.clone();
            if in_front {
                pane.selected_tab_id = Some(tab.id.clone());
            }
            pane.tabs.push(tab.clone());
            pane
        });
        self.trees.insert(workspace.to_owned(), tree);
        self.save_tree(workspace, cx);
        if !in_front {
            self.notice = Some("The agent's page is in a new “Page” tab.".to_owned());
        }
        cx.notify();
    }

    /// Show a markdown file or an image in its viewer, in the tab that
    /// already has it or in a new one.
    pub(super) fn open_in_viewer(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, tree)) = self.current_tree() else {
            return;
        };
        let shows = |tab: &PaneTab| {
            tab.markdown_file_path.as_deref() == Some(path)
                || tab.image_file_path.as_deref() == Some(path)
        };
        let existing = tree.all_panes().into_iter().find_map(|pane| {
            let tab = pane.tabs.iter().find(|tab| is_page_tab(tab.kind) && shows(tab))?;
            Some((pane.id.clone(), tab.id.clone()))
        });
        if let Some((pane_id, tab_id)) = existing {
            return self.select_tab(&pane_id, &tab_id, window, cx);
        }
        let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) else {
            return;
        };
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        let tab = if tempest_core::files::is_markdown_file(path) {
            let mut tab = PaneTab::new(PaneTabKind::MarkdownViewer, name);
            tab.markdown_file_path = Some(path.to_owned());
            tab
        } else {
            let mut tab = PaneTab::new(PaneTabKind::ImageViewer, name);
            tab.image_file_path = Some(path.to_owned());
            tab
        };
        self.add_tab(&pane_id, tab, window, cx);
    }
}

/// The kinds of tab whose content is a page.
fn is_page_tab(kind: PaneTabKind) -> bool {
    matches!(kind, PaneTabKind::Browser | PaneTabKind::MarkdownViewer | PaneTabKind::ImageViewer)
}
