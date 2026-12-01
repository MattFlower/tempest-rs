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
                        BrowserViewEvent::Notice(text) => {
                            this.notice = Some(text.clone());
                            cx.notify();
                        }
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
            // A page made for the tab the user is on takes the keyboard,
            // as the tab's content does when it is chosen. A page made
            // elsewhere (an agent's, in the pane beside) leaves it alone.
            let current = self.current_pane().and_then(|pane| pane.selected_tab());
            if current.is_some_and(|current| current.id == tab.id) {
                self.refocus = true;
            }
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use gpui_kit::{Entity, TestAppContext, VisualTestContext};

    use super::super::AppView;
    use super::super::test_support::{app_on_repo, eventually};
    use crate::browser_view::{BrowserView, DownloadReply, PageEvent};

    /// A browser tab with no address, so nothing is asked of the network.
    /// (A test window has no page behind it either.)
    fn browser_tab(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Entity<BrowserView> {
        view.update_in(cx, |app, window, cx| app.run_command("new-browser", window, cx));
        eventually(cx, "the browser tab has its view", |cx| {
            view.read_with(cx, |app, _| app.browsers.len() == 1)
        });
        view.read_with(cx, |app, _| app.browsers.values().next().unwrap().clone())
    }

    /// A navigation's failure, as the page tells of it now.
    fn failure(browser: &BrowserView, address: &str, code: i64) -> PageEvent {
        PageEvent::Failed {
            url: address.to_owned(),
            domain: "NSURLErrorDomain".to_owned(),
            code,
            detail: "A server with the specified hostname could not be found.".to_owned(),
            navigation: browser.navigation(),
        }
    }

    fn address_focused(browser: &Entity<BrowserView>, cx: &mut VisualTestContext) -> bool {
        browser.update_in(cx, |browser, window, cx| browser.address_is_focused(window, cx))
    }

    #[gpui_kit::test]
    fn a_browser_pane_has_its_own_keys(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        // A new tab waits in its address field, so the keys apply at once.
        eventually(cx, "the address field has the keyboard", |cx| address_focused(&browser, cx));

        cx.simulate_keystrokes("cmd-=");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.1);
        cx.simulate_keystrokes("cmd-+");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.25);
        cx.simulate_keystrokes("cmd--");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.1);
        cx.simulate_keystrokes("cmd-0");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.);

        cx.simulate_keystrokes("cmd-f");
        assert!(browser.read_with(cx, |browser, _| browser.find_is_open()));
        assert!(!address_focused(&browser, cx));
        // Escape in the bar puts it away, and the pane keeps the keyboard.
        cx.simulate_keystrokes("escape");
        assert!(!browser.read_with(cx, |browser, _| browser.find_is_open()));
        cx.simulate_keystrokes("cmd-g");
        assert!(browser.read_with(cx, |browser, _| browser.find_is_open()));
        cx.simulate_keystrokes("cmd-l");
        assert!(address_focused(&browser, cx));
    }

    #[gpui_kit::test]
    fn reload_in_a_browser_pane_tries_a_failed_address_again(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        eventually(cx, "the address field has the keyboard", |cx| address_focused(&browser, cx));
        // A page that could not be reached is being shown.
        let address = "http://no-such-host.invalid/";
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(failure(browser, address, -1003), window, cx);
            // The page that says so arrives.
            browser.page_event(PageEvent::Committed, window, cx);
        });
        let failed = |cx: &mut VisualTestContext| {
            browser.read_with(cx, |browser, _| browser.failed_address().map(str::to_owned))
        };
        assert_eq!(failed(cx).as_deref(), Some(address));
        assert_eq!(browser.read_with(cx, |browser, _| browser.url().to_owned()), address);
        eventually(cx, "the tab remembers the address", |cx| {
            view.read_with(cx, |app, _| {
                let (_, tree) = app.current_tree().unwrap();
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .any(|tab| tab.browser_url.as_deref() == Some(address))
            })
        });
        // ⌘R tries the address again, here, rather than refreshing the
        // Git view as it does elsewhere in the app.
        cx.simulate_keystrokes("cmd-r");
        assert_eq!(failed(cx), None);
        assert_eq!(browser.read_with(cx, |browser, _| browser.url().to_owned()), address);
        // And any other page arriving ends the failure too.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(failure(browser, address, -1004), window, cx);
            browser.page_event(PageEvent::Committed, window, cx);
            browser.page_event(PageEvent::Committed, window, cx);
        });
        assert_eq!(failed(cx), None);
    }

    #[gpui_kit::test]
    fn an_error_that_is_no_failure_shows_nothing(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        browser.update_in(cx, |browser, window, cx| {
            // A load that was stopped, and one that became a download.
            for (domain, code) in [("NSURLErrorDomain", -999), ("WebKitErrorDomain", 102)] {
                browser.page_event(
                    PageEvent::Failed {
                        url: "http://127.0.0.1:1/".to_owned(),
                        domain: domain.to_owned(),
                        code,
                        detail: String::new(),
                        navigation: browser.navigation(),
                    },
                    window,
                    cx,
                );
            }
        });
        assert!(browser.read_with(cx, |browser, _| browser.failed_address().is_none()));
    }

    #[gpui_kit::test]
    fn a_failure_heard_late_does_not_take_the_place_of_a_newer_page(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let (gone, next) = ("http://no-such-host.invalid/", "http://127.0.0.1:1/next");
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate(gone, window, cx);
            // It fails, and before that is heard the user goes elsewhere.
            let late = failure(browser, gone, -1003);
            browser.navigate(next, window, cx);
            browser.page_event(late, window, cx);
        });
        browser.read_with(cx, |browser, _| {
            assert_eq!(browser.failed_address(), None);
            assert_eq!(browser.url(), next);
        });
        // The failure of what the pane is still going to is shown.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(failure(browser, next, -1004), window, cx);
        });
        assert_eq!(
            browser
                .read_with(cx, |browser, _| browser.failed_address().map(str::to_owned))
                .as_deref(),
            Some(next)
        );
    }

    #[gpui_kit::test]
    fn a_new_window_opens_where_it_is_if_it_is_a_page(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let ask = |address: &str, from: &str, cx: &mut VisualTestContext| {
            browser.update_in(cx, |browser, window, cx| {
                let (url, from) = (address.to_owned(), from.to_owned());
                browser.page_event(PageEvent::NewWindow { url, from, request: None }, window, cx);
                browser.url().to_owned()
            })
        };
        assert_eq!(ask("javascript:alert(1)", "http://127.0.0.1:1/", cx), "");
        assert_eq!(ask("file:///etc/passwd", "http://127.0.0.1:1/", cx), "");
        assert_eq!(ask("file:///tmp/b.html", "file:///tmp/a.html", cx), "file:///tmp/b.html");
        // The pane is showing a file now, but it is the frame that asks
        // that counts: a web page in a frame of it gets no file.
        assert_eq!(ask("file:///etc/passwd", "http://127.0.0.1:1/frame", cx), "file:///tmp/b.html");
        assert_eq!(ask("file:///etc/passwd", "about:srcdoc", cx), "file:///tmp/b.html");
        assert_eq!(ask("file:///etc/passwd", "", cx), "file:///tmp/b.html");
        let next = "http://127.0.0.1:1/next";
        assert_eq!(ask(next, "file:///tmp/b.html", cx), next);
    }

    #[gpui_kit::test]
    fn a_download_is_saved_under_a_name_of_its_own_and_told_of(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let downloads = scratch.config.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("report.pdf"), "already here").unwrap();
        browser.update(cx, |browser, _| browser.set_downloads_dir(downloads.clone()));

        let answers: Rc<RefCell<Vec<Option<PathBuf>>>> = Rc::default();
        let ask = |id: usize, cx: &mut VisualTestContext| {
            let heard = answers.clone();
            let reply = DownloadReply::new(move |path: Option<&Path>| {
                heard.borrow_mut().push(path.map(Path::to_owned))
            });
            browser.update_in(cx, |browser, window, cx| {
                let suggested = "../report.pdf".to_owned();
                browser.page_event(PageEvent::DownloadAsked { id, suggested, reply }, window, cx);
            });
        };
        // Another pane is saving a file here already, under a name that
        // differs from the next one free only in its case.
        let elsewhere = tempest_core::browser::DownloadPlaces::shared().hold(
            &downloads,
            "REPORT (1).PDF",
            |path| path.exists(),
        );
        assert_eq!(elsewhere.path(), downloads.join("REPORT (1).PDF"));
        // Two at once, for a name that is taken: each gets its own.
        ask(1, cx);
        ask(2, cx);
        eventually(cx, "both downloads are answered", |_| answers.borrow().len() == 2);
        let mut places = answers.borrow().clone();
        places.sort();
        assert_eq!(
            places,
            [Some(downloads.join("report (2).pdf")), Some(downloads.join("report (3).pdf"))]
        );
        // A place is held until its download ends, and then is free.
        let held = |name: &str| {
            let place =
                tempest_core::browser::DownloadPlaces::shared()
                    .hold(&downloads, name, |path| path.exists());
            place.path() != downloads.join(name)
        };
        assert!(held("Report (2).pdf"));
        drop(elsewhere);
        assert!(!held("report (1).pdf"));
        assert_eq!(std::fs::read_to_string(downloads.join("report.pdf")).unwrap(), "already here");

        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::DownloadFinished(1), window, cx)
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone()).unwrap();
        assert!(notice.starts_with("Saved “report ("), "{notice}");
        assert!(notice.contains(&downloads.to_string_lossy().into_owned()), "{notice}");
        browser.update_in(cx, |browser, window, cx| {
            let detail = "The network connection was lost.".to_owned();
            browser.page_event(PageEvent::DownloadFailed { id: 2, detail }, window, cx)
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone()).unwrap();
        assert!(notice.starts_with("Could not download “report ("), "{notice}");
        assert!(!held("report (2).pdf") && !held("report (3).pdf"));
    }
}
