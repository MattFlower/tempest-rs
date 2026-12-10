//! The Session Manager's place in the app: opening it over the window as
//! the Worktree Manager opens, telling it which terminals the app's tabs
//! show, and going to the tab of one clicked in it.

use std::collections::HashMap;

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};

use super::AppView;
use super::worktree_manager::Managing;
use crate::session_manager_view::{Links, SessionManagerEvent, SessionManagerView, TabPlace};

impl AppView {
    /// Open the Session Manager, or close it.
    pub(super) fn toggle_session_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_manager_view().is_some() {
            self.close_managing(window, cx);
        } else {
            self.open_session_manager(window, cx);
        }
    }

    /// Show the Session Manager in place of what the window showed before.
    pub(super) fn open_session_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_manager_view().is_some() {
            return;
        }
        // Other full-window overlays cover the same place: one at a time.
        self.pr_triage_open = false;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        let own = self.core.read(cx).host.as_ref().map(|host| host.client().clone());
        let links = self.session_links(cx);
        let name = tempest_hc::session_name();
        let view = cx.new(|cx| SessionManagerView::new(own, name, links, cx));
        cx.subscribe_in(&view, window, |this, _, event: &SessionManagerEvent, window, cx| {
            match event {
                SessionManagerEvent::Go(terminal_id) => {
                    this.close_managing(window, cx);
                    // At the next frame, as a click on a notification is.
                    this.focus_terminal(terminal_id.clone(), cx);
                }
                SessionManagerEvent::Close => this.close_managing(window, cx),
            }
        })
        .detach();
        self.managing = Some(Managing::Sessions(view));
        // Keys go nowhere hidden, such as a terminal behind the manager.
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Keep the Session Manager on the app's tabs and worktrees.
    pub(super) fn sync_session_manager(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.session_manager_view() {
            let links = self.session_links(cx);
            view.update(cx, |view, cx| view.set_links(links, cx));
        }
    }

    /// Which terminals the app's tabs show, which terminal it follows for
    /// each tab id, and the worktrees it has.
    fn session_links(&self, cx: &gpui_kit::App) -> Links {
        let core = self.core.read(cx);
        let mut tabs = HashMap::new();
        for (path, tree) in core.all_trees() {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if let Some(id) = &tab.terminal_id {
                        let place = TabPlace {
                            worktree: path.to_owned(),
                            tab: tab.label.clone(),
                            run_pane: false,
                        };
                        tabs.insert(id.clone(), place);
                    }
                }
            }
        }
        for (path, id, label) in core.run_terminals() {
            let place =
                TabPlace { worktree: path.to_owned(), tab: label.to_owned(), run_pane: true };
            tabs.insert(id.to_owned(), place);
        }
        let followed =
            core.hosted.iter().map(|(id, hosted)| (id.clone(), hosted.address.clone())).collect();
        let repo_names: HashMap<&str, &str> =
            core.repos.iter().map(|repo| (repo.id.as_str(), repo.name.as_str())).collect();
        let worktrees = core
            .worktrees
            .iter()
            .flat_map(|(repo_id, worktrees)| {
                let repo = repo_names.get(repo_id.as_str()).copied().unwrap_or_default();
                worktrees.iter().map(move |worktree| {
                    let name = if worktree.name == "default" || worktree.path == worktree.repo_path
                    {
                        repo.to_owned()
                    } else {
                        format!("{repo} / {}", worktree.name)
                    };
                    (worktree.path.clone(), name)
                })
            })
            .collect();
        Links { tabs, followed, worktrees }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::{TestAppContext, point, px};
    use tempest_core::pane::default_worktree_tab;
    use tempest_core::types::PaneTabKind;
    use tempest_hc::{HcTerminal, labels};

    use super::super::test_support::app_on_repo;
    use crate::session_manager_view::{CoreListing, SessionManagerEvent, Standing};

    #[gpui_kit::test]
    fn a_terminal_a_tab_shows_is_a_click_from_its_tab(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        // The worktree's first tab, then a second in front of it.
        let (pane_id, first) = view.read_with(cx, |app, cx| {
            let pane = app.current_pane(cx).unwrap();
            (pane.id.clone(), pane.tabs[0].clone())
        });
        view.update_in(cx, |app, window, cx| {
            app.add_tab(&pane_id, default_worktree_tab(Some(PaneTabKind::Shell)), window, cx)
        });
        cx.run_until_parked();
        let id = first.terminal_id.clone().expect("a shell has a terminal");
        assert_ne!(
            view.read_with(cx, |app, cx| app.current_pane(cx).unwrap().selected_tab_id.clone()),
            Some(first.id.clone())
        );

        view.update_in(cx, |app, window, cx| app.run_command("session-manager", window, cx));
        let manager = view.read_with(cx, |app, _| app.session_manager_view().expect("open"));
        let labelled = |pairs: &[(&str, &str)]| HcTerminal {
            address: "t1".into(),
            state: "live".into(),
            labels: pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            ..HcTerminal::default()
        };
        let ours = labelled(&[
            (labels::OWNER, "1"),
            (labels::TERMINAL, &id),
            (labels::WORKTREE, &worktree),
            (labels::KIND, "shell"),
        ]);
        let mut gone = labelled(&[
            (labels::OWNER, "1"),
            (labels::TERMINAL, "elsewhere"),
            (labels::WORKTREE, "/no/such/worktree"),
        ]);
        gone.address = "t2".into();
        manager.update(cx, |manager, cx| {
            manager.set_cores(
                vec![CoreListing {
                    name: "scratch".into(),
                    socket: PathBuf::new(),
                    own: true,
                    terminals: Ok(vec![ours, gone]),
                }],
                cx,
            )
        });
        cx.run_until_parked();
        manager.read_with(cx, |manager, _| {
            let rows = manager.rows();
            let row = |address: &str| rows.iter().find(|r| r.terminal.address == address).unwrap();
            assert!(
                matches!(&row("t1").standing, Standing::InTab(place) if place.worktree == worktree)
            );
            assert!(matches!(row("t2").standing, Standing::Orphaned(_)));
        });

        manager.update(cx, |_, cx| cx.emit(SessionManagerEvent::Go(id.clone())));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.managing.is_none(), "going to a tab puts the manager away");
            assert_eq!(app.selected.as_deref(), Some(worktree.as_str()));
            let pane = app.current_pane(cx).unwrap();
            assert_eq!(pane.selected_tab_id.as_deref(), Some(first.id.as_str()));
        });

        // Its command toggles it; the Worktree Manager's swaps it for that one.
        view.update_in(cx, |app, window, cx| app.run_command("session-manager", window, cx));
        assert!(view.read_with(cx, |app, _| app.session_manager_view().is_some()));
        view.update_in(cx, |app, window, cx| app.run_command("worktree-manager", window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.session_manager_view().is_none() && app.worktree_manager_view().is_some())
        });
        view.update_in(cx, |app, window, cx| app.run_command("session-manager", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("session-manager", window, cx));
        assert!(view.read_with(cx, |app, _| app.managing.is_none()));
    }

    #[gpui_kit::test]
    fn the_list_scrolls_under_column_heads_that_stay_put(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("session-manager", window, cx));
        let manager = view.read_with(cx, |app, _| app.session_manager_view().expect("open"));
        let many = (0..60)
            .map(|n| HcTerminal {
                address: format!("t{n}"),
                state: "live".into(),
                ..HcTerminal::default()
            })
            .collect();
        manager.update(cx, |manager, cx| {
            manager.set_cores(
                vec![CoreListing {
                    name: "scratch".into(),
                    socket: PathBuf::new(),
                    own: true,
                    terminals: Ok(many),
                }],
                cx,
            )
        });
        cx.run_until_parked();
        let heads = cx.debug_bounds("session-manager-heads").expect("column heads drawn");
        let band = cx.debug_bounds("session-core-scratch").expect("core band drawn");
        let room = manager.read_with(cx, |manager, _| manager.scroll().max_offset().y);
        assert!(room > px(0.), "sixty terminals overflow the window, so the list scrolls");

        manager.update(cx, |manager, cx| {
            manager.scroll().set_offset(point(px(0.), px(-200.)));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("session-manager-heads"), Some(heads), "the heads stay put");
        let moved = cx.debug_bounds("session-core-scratch");
        assert!(moved.is_none_or(|b| b.origin.y < band.origin.y), "the list moved under them");
    }
}
