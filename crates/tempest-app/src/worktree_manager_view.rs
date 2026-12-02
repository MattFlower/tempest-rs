//! The Worktree Manager: a repository's worktrees with the disk each takes
//! and the state of its branch's pull request, and a way to delete them.
//!
//! Sizes, branches and pull requests are found off the main thread; the
//! view shows what came back. Deleting is asked of the app, which removes
//! the worktree as Archive does, its tabs and terminals with it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, EventEmitter, Hsla, SharedString, Window, div, px};
use parking_lot::Mutex;
use tempest_core::disk_usage::{directory_size, format_size};
use tempest_core::pr::Tools;
use tempest_core::pr::detail::{BranchPr, PrState, branch_prs};
use tempest_core::worktree::{SourceRepo, Worktree, WorktreeManager, holds};

use crate::theme;

pub enum WorktreeManagerEvent {
    /// Ask before deleting this worktree, then delete it.
    Delete(Worktree),
    /// Go to this worktree's tabs.
    Open(String),
    Close,
}

/// What GitHub said about the repository's pull requests.
enum PrLookup {
    Loading,
    Ready(HashMap<String, BranchPr>),
    /// Why there are none to show: no GitHub remote, no `gh`, not logged in.
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    /// The repository's own checkout first, then by name.
    Name,
    /// Largest first: what is worth deleting.
    Size,
}

pub struct WorktreeManagerView {
    repo: SourceRepo,
    manager: Arc<Mutex<WorktreeManager>>,
    tools: Tools,
    worktrees: Vec<Worktree>,
    /// By worktree path. Missing while it is being measured.
    sizes: HashMap<String, u64>,
    /// By worktree path: the latest measurement asked for. A size that
    /// comes back for another (an earlier one, or a worktree since gone)
    /// is dropped.
    tickets: HashMap<String, u64>,
    next_ticket: u64,
    /// By worktree path. `None` for a detached head; missing until read.
    branches: HashMap<String, Option<String>>,
    prs: PrLookup,
    sort: SortBy,
    /// Bumped by Refresh, so that answers to an earlier look are dropped.
    generation: u64,
    /// Set to stop the measuring thread of the current look.
    stop_measuring: Arc<AtomicBool>,
}

impl EventEmitter<WorktreeManagerEvent> for WorktreeManagerView {}

impl Drop for WorktreeManagerView {
    fn drop(&mut self) {
        self.stop_measuring.store(true, Ordering::Relaxed);
    }
}

impl WorktreeManagerView {
    pub fn new(
        repo: SourceRepo,
        worktrees: Vec<Worktree>,
        manager: Arc<Mutex<WorktreeManager>>,
        tools: Tools,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            repo,
            manager,
            tools,
            worktrees: Vec::new(),
            sizes: HashMap::new(),
            tickets: HashMap::new(),
            next_ticket: 0,
            branches: HashMap::new(),
            prs: PrLookup::Loading,
            sort: SortBy::Name,
            generation: 0,
            stop_measuring: Arc::new(AtomicBool::new(false)),
        };
        view.set_worktrees(worktrees, cx);
        view.load_prs(cx);
        view
    }

    pub fn repo_id(&self) -> &str {
        &self.repo.id
    }

    #[cfg(test)]
    pub fn measured_count(&self) -> usize {
        self.sizes.len()
    }

    #[cfg(test)]
    pub fn size_of(&self, path: &str) -> Option<u64> {
        self.sizes.get(path).copied()
    }

    #[cfg(test)]
    pub fn row_count(&self) -> usize {
        self.worktrees.len()
    }

    /// Take the repository's worktrees as they now stand: one deleted here
    /// or outside Tempest goes, a new one is measured. Nothing is done when
    /// they have not changed.
    pub fn set_worktrees(&mut self, worktrees: Vec<Worktree>, cx: &mut Context<Self>) {
        let ids = |list: &[Worktree]| list.iter().map(|ws| ws.id.clone()).collect::<Vec<_>>();
        if ids(&worktrees) == ids(&self.worktrees) {
            return;
        }
        let new: Vec<Worktree> = worktrees
            .iter()
            .filter(|ws| !self.worktrees.iter().any(|old| old.id == ws.id))
            .cloned()
            .collect();
        let listed = |path: &String| worktrees.iter().any(|ws| ws.path == *path);
        self.sizes.retain(|path, _| listed(path));
        self.tickets.retain(|path, _| listed(path));
        self.branches.retain(|path, _| listed(path));
        // One that a new worktree is nested in was counted, or is being
        // counted, with it: it is measured again.
        let holding = worktrees.iter().filter(|ws| {
            !new.iter().any(|added| added.id == ws.id)
                && new.iter().any(|added| holds(&ws.path, &added.path))
        });
        let mut to_measure = new.clone();
        to_measure.extend(holding.cloned());
        self.worktrees = worktrees;
        self.read_branches(&new, cx);
        self.measure(&to_measure, cx);
        cx.notify();
    }

    /// Look at everything again: sizes, branches and pull requests.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.stop_measuring.store(true, Ordering::Relaxed);
        self.stop_measuring = Arc::new(AtomicBool::new(false));
        self.sizes.clear();
        self.tickets.clear();
        self.branches.clear();
        self.prs = PrLookup::Loading;
        let all = self.worktrees.clone();
        self.read_branches(&all, cx);
        self.measure(&all, cx);
        self.load_prs(cx);
        cx.notify();
    }

    /// Read each worktree's branch. The manager is locked only to find the
    /// worktrees' providers; git and jj run without it.
    fn read_branches(&mut self, worktrees: &[Worktree], cx: &mut Context<Self>) {
        if worktrees.is_empty() {
            return;
        }
        let generation = self.generation;
        let paths: Vec<String> = worktrees.iter().map(|ws| ws.path.clone()).collect();
        let manager = self.manager.clone();
        cx.spawn(async move |this, cx| {
            let branches = cx
                .background_executor()
                .spawn(async move {
                    let targets = manager.lock().sidebar_targets();
                    targets
                        .into_iter()
                        .filter(|target| paths.contains(&target.worktree_path))
                        .map(|target| (target.worktree_path.clone(), target.branch()))
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.branches.extend(branches);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Measure each worktree, leaving out any other worktree nested inside
    /// it (Claude Code puts its worktrees in the repository's own
    /// `.claude/worktrees`), which is counted on its own.
    ///
    /// Sizes can take a while (a `target` or `node_modules` holds many
    /// files), so they are measured one after another on a thread of their
    /// own, which stops once the view is closed or refreshed.
    fn measure(&mut self, worktrees: &[Worktree], cx: &mut Context<Self>) {
        let mut jobs: Vec<(String, Vec<PathBuf>, u64)> = Vec::new();
        for worktree in worktrees {
            self.next_ticket += 1;
            let ticket = self.next_ticket;
            self.tickets.insert(worktree.path.clone(), ticket);
            self.sizes.remove(&worktree.path);
            let nested = self
                .worktrees
                .iter()
                .filter(|other| holds(&worktree.path, &other.path))
                .map(|other| PathBuf::from(&other.path))
                .collect();
            jobs.push((worktree.path.clone(), nested, ticket));
        }
        if jobs.is_empty() {
            return;
        }
        let stop = self.stop_measuring.clone();
        let (sender, mut sizes) = futures::channel::mpsc::unbounded();
        let spawned = std::thread::Builder::new().name("worktree-sizes".into()).spawn(move || {
            for (path, nested, ticket) in jobs {
                let Some(size) = directory_size(Path::new(&path), &nested, &stop) else {
                    return;
                };
                if sender.unbounded_send((path, ticket, size)).is_err() {
                    return;
                }
            }
        });
        if spawned.is_err() {
            return;
        }
        cx.spawn(async move |this, cx| {
            while let Some((path, ticket, size)) = sizes.next().await {
                let open = this.update(cx, |this, cx| {
                    if this.tickets.get(&path) == Some(&ticket) {
                        this.sizes.insert(path, size);
                        cx.notify();
                    }
                });
                if open.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn load_prs(&mut self, cx: &mut Context<Self>) {
        let generation = self.generation;
        let tools = self.tools.clone();
        let repo_path = PathBuf::from(&self.repo.path);
        cx.spawn(async move |this, cx| {
            let found =
                cx.background_executor().spawn(async move { branch_prs(&tools, &repo_path) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.prs = match found {
                        Ok(prs) => PrLookup::Ready(prs),
                        Err(error) => PrLookup::Failed(error),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The worktrees in the order chosen.
    fn sorted(&self) -> Vec<&Worktree> {
        let mut rows: Vec<&Worktree> = self.worktrees.iter().collect();
        match self.sort {
            SortBy::Name => rows.sort_by_key(|ws| (!is_main(ws), ws.name.to_lowercase())),
            // Those still being measured go last, until they are.
            SortBy::Size => rows.sort_by_key(|ws| {
                std::cmp::Reverse(self.sizes.get(&ws.path).copied().unwrap_or(0))
            }),
        }
        rows
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let size = |ws: &Worktree| self.sizes.get(&ws.path).copied();
        let measured: u64 = self.worktrees.iter().filter_map(size).sum();
        let pending = self.worktrees.iter().filter(|ws| size(ws).is_none()).count();
        let removable: u64 = self
            .worktrees
            .iter()
            .filter(|ws| !is_main(ws))
            .filter_map(|ws| self.sizes.get(&ws.path))
            .sum();
        let summary = if pending > 0 {
            format!(
                "{} worktrees · {} so far, measuring {pending}…",
                self.worktrees.len(),
                format_size(measured)
            )
        } else {
            format!(
                "{} worktrees · {} in all, {} outside the main checkout",
                self.worktrees.len(),
                format_size(measured),
                format_size(removable)
            )
        };
        div()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(theme::surface0())
            .child(Icon::new(IconName::HardDrive).with_size(px(18.)).text_color(theme::subtext()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(format!("Worktrees of {}", self.repo.name)),
                    )
                    .child(
                        div()
                            .id("worktree-manager-summary")
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .child(summary),
                    ),
            )
            .children(match &self.prs {
                PrLookup::Failed(error) => Some(
                    div()
                        .max_w(px(320.))
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .truncate()
                        .child(format!("Pull requests unavailable: {error}")),
                ),
                _ => None,
            })
            .child(
                Button::new("worktree-manager-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Measure again")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("worktree-manager-close")
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Close Worktree Manager")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(WorktreeManagerEvent::Close))),
            )
    }

    fn render_column_heads(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let head = |id: &'static str, text: &'static str, sort: Option<SortBy>| {
            let active = sort == Some(self.sort);
            div()
                .id(id)
                .text_size(px(11.))
                .text_color(if active { theme::text() } else { theme::overlay() })
                .when_some(sort, |head, sort| {
                    head.cursor_pointer().hover(|style| style.text_color(theme::text())).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.sort = sort;
                            cx.notify();
                        }),
                    )
                })
                .child(if active { format!("{text} ▾") } else { text.to_owned() })
        };
        row_layout()
            .py_1p5()
            .border_b_1()
            .border_color(theme::surface0())
            .child(div().flex_1().min_w_0().child(head(
                "sort-name",
                "Worktree",
                Some(SortBy::Name),
            )))
            .child(div().w(px(BRANCH_WIDTH)).child(head("head-branch", "Branch", None)))
            .child(div().w(px(PR_WIDTH)).child(head("head-pr", "Pull request", None)))
            .child(div().w(px(SIZE_WIDTH)).flex().justify_end().child(head(
                "sort-size",
                "Size",
                Some(SortBy::Size),
            )))
            .child(div().w(px(ACTION_WIDTH)))
    }

    fn render_row(&self, index: &str, worktree: &Worktree, cx: &mut Context<Self>) -> AnyElement {
        let main = is_main(worktree);
        let branch = self.branches.get(&worktree.path);
        let branch_text = match branch {
            None => "…".to_owned(),
            Some(None) => "detached".to_owned(),
            Some(Some(name)) => name.clone(),
        };
        let pr = self.render_pr(index, branch.map(|branch| branch.as_deref()), main, cx);
        let holder = self.worktrees.iter().any(|other| holds(&worktree.path, &other.path));
        let size = match self.sizes.get(&worktree.path) {
            Some(bytes) => div().text_color(theme::text()).child(format_size(*bytes)),
            None => div().text_color(theme::overlay()).child("Measuring…"),
        };
        let open_path = worktree.path.clone();
        let target = worktree.clone();
        row_layout()
            .id(SharedString::from(format!("worktree-row-{index}")))
            .py_2()
            .border_b_1()
            .border_color(theme::surface0())
            .hover(|style| style.bg(theme::mantle()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(SharedString::from(format!("worktree-open-{index}")))
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .text_size(px(13.))
                            .hover(|style| style.text_color(theme::blue()))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(WorktreeManagerEvent::Open(open_path.clone()))
                            }))
                            .child(div().truncate().child(if main {
                                "Main checkout".to_owned()
                            } else {
                                worktree.name.clone()
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .truncate()
                            .child(worktree.path.clone()),
                    ),
            )
            .child(
                div()
                    .w(px(BRANCH_WIDTH))
                    .pr_2()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .truncate()
                    .child(branch_text),
            )
            .child(div().w(px(PR_WIDTH)).pr_2().child(pr))
            .child(div().w(px(SIZE_WIDTH)).flex().justify_end().text_size(px(12.)).child(size))
            .child(
                div().w(px(ACTION_WIDTH)).flex().justify_end().child(
                    Button::new(SharedString::from(format!("worktree-delete-{index}")))
                        .ghost()
                        .small()
                        .icon(IconName::Trash)
                        .disabled(main || holder)
                        .tooltip(if main {
                            "The repository's own checkout cannot be deleted"
                        } else if holder {
                            "Holds other worktrees: delete those first"
                        } else {
                            "Delete worktree…"
                        })
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(WorktreeManagerEvent::Delete(target.clone()))
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_pr(
        &self,
        index: &str,
        // Outer `None` while the branch is still being read.
        branch: Option<Option<&str>>,
        main: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let quiet = |text: &str| {
            div()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child(text.to_owned())
                .into_any_element()
        };
        let prs = match &self.prs {
            PrLookup::Loading => return quiet("…"),
            PrLookup::Failed(_) => return quiet("—"),
            PrLookup::Ready(prs) => prs,
        };
        if branch.is_none() && !main {
            return quiet("…");
        }
        let Some(pr) = branch.flatten().filter(|_| !main).and_then(|branch| prs.get(branch)) else {
            return quiet("None");
        };
        let (label, colour) = state_badge(pr.state);
        let url = pr.url.clone();
        let title = pr.title.clone();
        div()
            .id(SharedString::from(format!("worktree-pr-{index}")))
            .flex()
            .items_center()
            .gap_1p5()
            .cursor_pointer()
            .text_size(px(12.))
            .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url)))
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(title.clone()).build(window, cx)
            })
            .child(
                div()
                    .px_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(colour)
                    .text_color(colour)
                    .text_size(px(11.))
                    .child(label),
            )
            .child(
                div()
                    .text_color(theme::subtext())
                    .hover(|style| style.text_color(theme::blue()))
                    .child(format!("#{}", pr.number)),
            )
            .into_any_element()
    }
}

const BRANCH_WIDTH: f32 = 220.;
const PR_WIDTH: f32 = 150.;
const SIZE_WIDTH: f32 = 96.;
const ACTION_WIDTH: f32 = 48.;

/// The repository's own checkout, which is never deleted from here.
fn is_main(worktree: &Worktree) -> bool {
    worktree.name == "default" || worktree.path == worktree.repo_path
}

fn row_layout() -> gpui_kit::Div {
    div().w_full().flex().items_center().px_4()
}

fn state_badge(state: PrState) -> (&'static str, Hsla) {
    match state {
        PrState::Open => ("Open", theme::green()),
        PrState::Draft => ("Draft", theme::overlay()),
        PrState::Merged => ("Merged", theme::mauve()),
        PrState::Closed => ("Closed", theme::red()),
    }
}

impl Render for WorktreeManagerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<AnyElement> = self
            .sorted()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>()
            .iter()
            // Keyed by the worktree, not its place, which moves as sizes come in.
            .map(|worktree| self.render_row(&worktree.id, worktree, cx))
            .collect();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .child(self.render_header(cx))
            .child(self.render_column_heads(cx))
            .child(
                div()
                    .id("worktree-manager-rows")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .when(self.worktrees.is_empty(), |list| {
                        list.child(
                            div()
                                .p_4()
                                .text_size(px(12.))
                                .text_color(theme::overlay())
                                .child("This repository has no worktrees."),
                        )
                    }),
            )
    }
}
