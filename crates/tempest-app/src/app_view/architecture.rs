//! The Architecture overlay in `AppView`: a repository's module policy and
//! ratchet, the Gardener's queue, and the review of its surviving worktrees.
//! It opens over the window right of the activity bar, like Change Reviews.
//!
//! The screen is about the worktree in front. A Gardener worktree is about
//! its repository: choosing one (here or under Gardening in the sidebar)
//! opens its two-minute review instead of its tabs.

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, SharedString, Window, div, px};
use tempest_core::arch::config::GardenerConfig;
use tempest_core::arch::gardener::is_gardener_worktree;
use tempest_core::pane::PaneTab;
use tempest_core::types::PaneTabKind;
use tempest_core::worktree::Worktree;

use super::AppView;
use crate::architecture_view::{ArchitectureView, ArchitectureViewEvent};
use crate::theme;

/// Commands that leave Architecture open: those that do not show anything it
/// covers (the worktree, sidebar, Session panel, or Run pane).
pub(super) fn keeps_architecture(command_id: &str) -> bool {
    matches!(
        command_id,
        "architecture.open"
            | "palette.toggle"
            | "palette.files"
            | "palette.worktrees"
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

/// What the screen is about for the worktree at `path` in `repo_path`: the
/// repository and its survivor for a Gardener worktree, else the worktree.
pub(super) fn architecture_target(path: &str, repo_path: &str) -> (String, Option<String>) {
    if is_gardener_worktree(path) {
        (repo_path.to_owned(), Some(path.to_owned()))
    } else {
        (path.to_owned(), None)
    }
}

impl AppView {
    pub(super) fn toggle_architecture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.architecture.is_some() {
            self.close_architecture(window, cx);
        } else {
            self.open_architecture_for_selected(window, cx);
        }
    }

    pub(super) fn open_architecture_for_selected(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.selected.clone() else {
            self.notice = Some("Choose a worktree to see its architecture.".to_owned());
            cx.notify();
            return;
        };
        if !tempest_core::cloud_worktrees::is_local_path(&selected) {
            self.notice = Some(
                "Architecture works on worktrees on this Mac; run tempest arch on the host."
                    .to_owned(),
            );
            cx.notify();
            return;
        }
        let repo_path = self
            .core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .find(|w| w.path == selected)
            .map(|w| w.repo_path.clone())
            .unwrap_or_else(|| selected.clone());
        let (root, survivor) = architecture_target(&selected, &repo_path);
        self.open_architecture(root, survivor, window, cx);
    }

    /// The repository (primary checkout) the worktree at `path` belongs to.
    fn repository_of(&self, path: &str, cx: &Context<Self>) -> String {
        self.core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .find(|w| w.path == path)
            .map(|w| w.repo_path.clone())
            .unwrap_or_else(|| path.to_owned())
    }

    /// A survivor's worktree was removed (applied or dismissed): end what ran
    /// there, and move every window that showed it to another worktree.
    fn gardener_worktree_removed(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let own_id = self.window_id.clone();
        let others = self.core.update(cx, |core, cx| {
            core.forget_worktree(path, cx);
            for list in core.worktrees.values_mut() {
                list.retain(|w| w.path != path);
            }
            core.refresh_worktrees(cx);
            core.refresh_gardening(cx);
            // Detached windows of the worktree have nothing left to show:
            // close them, as removing a host worktree does.
            let detached: Vec<_> = core
                .windows
                .iter()
                .filter(|w| w.id != own_id && w.detached && w.worktree.as_deref() == Some(path))
                .map(|w| (w.id.clone(), w.handle))
                .collect();
            for (id, handle) in detached {
                if core.window_count() > 1 {
                    core.unregister_window(&id, cx);
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, w, _| w.remove_window());
                    });
                }
            }
            cx.notify();
            core.windows
                .iter()
                .filter(|w| w.id != own_id && !w.detached && w.worktree.as_deref() == Some(path))
                .map(|w| (w.handle, w.view.clone()))
                .collect::<Vec<_>>()
        });
        if self.selected.as_deref() == Some(path) {
            self.selected = None;
            self.detached = false;
            match self.core.read(cx).next_free_worktree() {
                Some(next) => self.select_worktree(&next, window, cx),
                None => self.sync_window_record(cx),
            }
        }
        for (handle, view) in others {
            let path = path.to_owned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_win, cx| {
                    let _ = view.update(cx, |app, cx| {
                        if app.selected.as_deref() == Some(path.as_str()) {
                            app.selected = None;
                            match app.core.read(cx).next_free_worktree() {
                                Some(next) => app.select_worktree(&next, other_win, cx),
                                None => app.sync_window_record(cx),
                            }
                        }
                        cx.notify();
                    });
                });
            });
        }
        cx.notify();
    }

    /// Open Architecture on `root`, at the review of `survivor` if given.
    pub(super) fn open_architecture(
        &mut self,
        root: String,
        survivor: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let repo = self.repository_of(&root, cx);
        if let Some(view) = self.architecture.clone() {
            view.update(cx, |view, cx| {
                view.set_root(root, repo, cx);
                if let Some(tree) = survivor {
                    view.open_survivor(tree, cx);
                }
            });
            self.focus.focus(window, cx);
            cx.notify();
            return;
        }
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;

        let paths = self.core.read(cx).paths.clone();
        let view = cx.new(|cx| {
            let mut view = ArchitectureView::new(paths, root, repo, window, cx);
            if let Some(tree) = survivor {
                view.open_survivor(tree, cx);
            }
            view
        });
        cx.subscribe_in(
            &view,
            window,
            |this, emitter, event: &ArchitectureViewEvent, window, cx| {
                match event {
                    ArchitectureViewEvent::OpenFile { worktree, path, line } => {
                        this.open_change_review_live_file(worktree, path, *line, window, cx);
                    }
                    ArchitectureViewEvent::OpenWorktree(path) => {
                        this.open_change_review_worktree(path, window, cx);
                    }
                    ArchitectureViewEvent::WorktreesChanged => {
                        this.core.update(cx, |core, cx| {
                            core.refresh_worktrees(cx);
                            core.refresh_gardening(cx);
                        });
                    }
                    ArchitectureViewEvent::SurvivorFinished { tree, outcome } => {
                        if outcome.is_ok() {
                            this.gardener_worktree_removed(tree, window, cx);
                        }
                        // Closed meanwhile: the screen cannot say how it went.
                        if this.architecture.as_ref() != Some(emitter) {
                            this.notice = Some(match outcome {
                                Ok(message) => message.clone(),
                                Err(e) => format!("The Gardener survivor was left as it was: {e}"),
                            });
                            cx.notify();
                        }
                    }
                    ArchitectureViewEvent::PopOutDiagram { title, mermaid } => {
                        this.pop_out_architecture_diagram(
                            title.clone(),
                            mermaid.clone(),
                            window,
                            cx,
                        );
                    }
                    ArchitectureViewEvent::Close => this.close_architecture(window, cx),
                }
            },
        )
        .detach();
        self.architecture = Some(view);
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Show the dependency graph as a page (zoom and pan included) in a
    /// browser tab of a window of its own. The page is written off the main
    /// thread. Where the tab cannot have a window of its own (it would be
    /// the worktree's only tab), it stays here and Architecture closes so
    /// it can be seen.
    pub(super) fn pop_out_architecture_diagram(
        &mut self,
        title: String,
        mermaid: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.core.read(cx).paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let written = cx
                .background_executor()
                .spawn(async move {
                    crate::pr_review_view::write_mermaid_page(&paths, &title, &mermaid)
                        .map(|url| (url, title))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let (url, title) = match written {
                    Ok(page) => page,
                    Err(e) => {
                        this.notice = Some(e);
                        cx.notify();
                        return;
                    }
                };
                let Some(pane_id) = this.current_pane(cx).map(|pane| pane.id.clone()) else {
                    cx.open_url(&url);
                    return;
                };
                let mut tab = PaneTab::new(PaneTabKind::Browser, &title);
                tab.browser_url = Some(url);
                let tab_id = tab.id.clone();
                this.add_tab(&pane_id, tab, window, cx);
                let win_id = this.window_id.clone();
                let moved = this.core.update(cx, |core, cx| {
                    core.move_tab_to_new_window(&win_id, &pane_id, &tab_id, None, cx)
                });
                if !moved {
                    this.close_architecture(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn close_architecture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.architecture.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }
}

impl AppView {
    /// The sidebar's Gardening group under a repository: its Gardener
    /// worktrees, apart from the feature worktrees, counted against the cap.
    /// Choosing one that survived opens its review; one still being worked
    /// on opens Architecture, which shows the run's progress.
    pub(super) fn render_gardening_group(
        &self,
        repo_path: &str,
        worktrees: &[&Worktree],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Until the background read lands, count what the sidebar knows.
        let (open, max) = match self.core.read(cx).gardening.get(repo_path) {
            Some(info) => (info.open, info.max_open),
            None => (worktrees.len(), GardenerConfig::default().max_open_worktrees),
        };
        let info = self.core.read(cx).gardening.get(repo_path).cloned().unwrap_or_default();
        let mut group = div().flex().flex_col().gap_0p5().child(
            div()
                .debug_selector(|| "sidebar-gardening".to_owned())
                .h(px(22.))
                .pl(px(26.))
                .pr_2()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme::overlay())
                .child(Icon::new(IconName::Sprout).with_size(px(11.)).text_color(theme::green()))
                .child(div().flex_1().child("GARDENING"))
                .child(format!("{open}/{max}")),
        );
        for worktree in worktrees {
            let survived = info.survived(&worktree.path);
            let path = worktree.path.clone();
            let repo = repo_path.to_owned();
            let showing = self
                .architecture
                .as_ref()
                .is_some_and(|v| v.read(cx).survivor_tree() == Some(path.as_str()));
            group =
                group.child(
                    div()
                        .id(SharedString::from(format!("gardening-{}", worktree.id)))
                        .debug_selector({
                            let id = worktree.id.clone();
                            move || format!("gardening-{id}")
                        })
                        .pl(px(26.))
                        .pr_2()
                        .py_1()
                        .flex()
                        .items_start()
                        .gap_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .when(showing, |row| row.bg(theme::surface0()))
                        .hover(|style| style.bg(theme::surface0()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let survivor = survived.then(|| path.clone());
                            this.open_architecture(repo.clone(), survivor, window, cx);
                        }))
                        .child(div().w(px(14.)).h(px(18.)).flex_none().flex().items_center().child(
                            Icon::new(IconName::Sprout).with_size(px(12.)).text_color(
                                if survived { theme::green() } else { theme::overlay() },
                            ),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .h(px(18.))
                                        .text_size(px(13.))
                                        .text_color(theme::subtext1())
                                        .truncate()
                                        .child(worktree.label().to_owned()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(if survived {
                                            theme::green()
                                        } else {
                                            theme::overlay()
                                        })
                                        .child(if survived {
                                            "Ready for review"
                                        } else {
                                            "Gardener working…"
                                        }),
                                ),
                        ),
                );
        }
        group.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gardener_worktrees_open_their_repository_at_the_review() {
        let tree = "/w/repo/arch-6f1e0c1a-8d2b-4c39-9a57-2f0d7b0f3e11";
        assert_eq!(
            architecture_target(tree, "/code/repo"),
            ("/code/repo".to_owned(), Some(tree.to_owned()))
        );
        assert_eq!(
            architecture_target("/w/repo/feature", "/code/repo"),
            ("/w/repo/feature".to_owned(), None)
        );
    }

    #[gpui_kit::test]
    fn gardener_worktrees_are_grouped_and_open_their_review(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually, git};
        let (scratch, view, cx) = app_on_repo(cx);
        let out = |dir: &std::path::Path, args: &[&str]| {
            let done =
                std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
            String::from_utf8(done.stdout).unwrap().trim().to_owned()
        };
        // A worktree the Gardener left after all five gates, with its receipt.
        let run = "6f1e0c1a-8d2b-4c39-9a57-2f0d7b0f3e11";
        let base = out(&scratch.repo, &["rev-parse", "HEAD"]);
        let branch = format!("tempest-gardener/{}-{}-{run}", &base[..12], "0123456789abcdef");
        let dir = scratch._dir.path().canonicalize().unwrap().join(format!("arch-{run}"));
        git(&scratch.repo, &["worktree", "add", "-q", "-b", &branch, &dir.to_string_lossy()]);
        let admin = std::path::PathBuf::from(out(&dir, &["rev-parse", "--absolute-git-dir"]));
        let receipt = serde_json::json!({
            "branch": branch, "tree": out(&dir, &["write-tree"]), "base": base,
            "title": "Delete the old helper", "commit": null,
            "candidate": {
                "candidate_id": "0123456789abcdef0123", "signal_kind": "DeleteDead",
                "files": ["notes.txt"], "files_hash": "h", "subject": "notes.txt",
                "symbol": null, "line": null, "evidence": "Unused.", "recent_commits": 1,
                "caller_fanout": 0, "score": 3.0, "reference_checklist": [],
            },
        });
        std::fs::write(admin.join("tempest-gardener-survivor.json"), receipt.to_string()).unwrap();
        let tree = dir.to_string_lossy().into_owned();
        view.update(cx, |app, cx| app.refresh_worktrees(cx));
        eventually(cx, "the survivor is known", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.gardening.values().any(|g| g.survived(&tree) && g.open == 1 && g.max_open == 2)
            })
        });
        let id = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == tree)
                .unwrap()
                .id
                .clone()
        });
        cx.run_until_parked();
        // Listed under Gardening, not among the feature worktrees.
        assert!(cx.debug_bounds("sidebar-gardening").is_some());
        let plain: &'static str = Box::leak(format!("worktree-{id}").into_boxed_str());
        assert!(cx.debug_bounds(plain).is_none());
        let row: &'static str = Box::leak(format!("gardening-{id}").into_boxed_str());
        let at = cx.debug_bounds(row).expect("the Gardening row is drawn").center();
        cx.simulate_click(at, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let screen = app.architecture.as_ref().expect("Architecture is open");
            assert_eq!(screen.read(cx).survivor_tree(), Some(tree.as_str()));
            assert_eq!(screen.read(cx).root(), scratch.worktree);
            assert!(app.is_window_covered());
        });
        // Worktree Search takes it away, even to the worktree in front.
        view.update_in(cx, |app, window, cx| app.reveal_selected_worktree(window, cx));
        assert!(view.read_with(cx, |app, _| app.architecture.is_none()));
        view.update_in(cx, |app, window, cx| app.run_command("architecture.open", window, cx));
        assert!(view.read_with(cx, |app, _| app.architecture.is_some()));
        // ⌘W closes it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        assert!(view.read_with(cx, |app, _| app.architecture.is_none()));

        // Applied or dismissed while the window showed it: the worktree is
        // let go and the window moves to another one.
        view.update_in(cx, |app, window, cx| app.select_worktree(&tree, window, cx));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |app, _| app.selected.clone()), Some(tree.clone()));
        git(&scratch.repo, &["worktree", "remove", "--force", &tree]);
        view.update_in(cx, |app, window, cx| app.gardener_worktree_removed(&tree, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.selected.as_deref().is_some_and(|s| s != tree), "{:?}", app.selected);
            let core = app.core.read(cx);
            assert!(!core.trees.contains_key(&tree));
            assert!(!core.worktrees.values().flatten().any(|w| w.path == tree));
        });
    }

    #[test]
    fn architecture_stays_open_for_commands_that_show_nothing_it_covers() {
        assert!(keeps_architecture("palette.toggle"));
        assert!(keeps_architecture("palette.worktrees"));
        assert!(keeps_architecture("open-settings"));
        assert!(!keeps_architecture("vcs-view"));
        assert!(!keeps_architecture("new-terminal"));
    }
}
