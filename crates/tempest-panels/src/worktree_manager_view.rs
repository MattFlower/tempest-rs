//! The Worktree Manager: every repository's worktrees with the disk each
//! takes, when it was made and last committed to, and the state of its
//! branch's pull request, and a way to delete them.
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
use gpui_kit::{
    AnyElement, Context, EventEmitter, Hsla, ScrollHandle, SharedString, Window, div, px,
};
use parking_lot::Mutex;
use tempest_core::disk_usage::{directory_size, format_size};
use tempest_core::pr::Tools;
use tempest_core::pr::detail::{BranchPr, PrState, branch_prs};
use tempest_core::time::local_date;
use tempest_core::worktree::{SourceRepo, Worktree, WorktreeManager, holds};

use tempest_ui::theme;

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
    /// Newest directory first.
    Created,
    /// Most recently committed to first.
    LastCommit,
}

/// One repository and its worktrees, in the order the sidebar has them.
struct RepoGroup {
    repo: SourceRepo,
    worktrees: Vec<Worktree>,
    prs: PrLookup,
}

/// What is read about a worktree besides its size.
#[derive(Clone, Default)]
struct Details {
    /// `Some(None)` for a detached head, `None` when it could not be read.
    branch: Option<Option<String>>,
    /// When its directory was made, in seconds since the epoch.
    created: Option<i64>,
    /// When its latest commit was made, in seconds since the epoch.
    last_commit: Option<i64>,
}

pub struct WorktreeManagerView {
    groups: Vec<RepoGroup>,
    manager: Arc<Mutex<WorktreeManager>>,
    tools: Tools,
    /// By worktree path. Missing while it is being measured.
    sizes: HashMap<String, u64>,
    /// By worktree path: the latest measurement asked for. A size that
    /// comes back for another (an earlier one, or a worktree since gone)
    /// is dropped.
    tickets: HashMap<String, u64>,
    next_ticket: u64,
    /// By worktree path. Missing until read.
    details: HashMap<String, Details>,
    sort: SortBy,
    /// Bumped by Refresh, so that answers to an earlier look are dropped.
    generation: u64,
    /// Set to stop the measuring thread of the current look.
    stop_measuring: Arc<AtomicBool>,
    scroll: ScrollHandle,
    /// The repository to bring to the top of the list at the next paint.
    scroll_to_repo: Option<String>,
}

impl EventEmitter<WorktreeManagerEvent> for WorktreeManagerView {}

impl Drop for WorktreeManagerView {
    fn drop(&mut self) {
        self.stop_measuring.store(true, Ordering::Relaxed);
    }
}

impl WorktreeManagerView {
    /// `repos` are every repository, in sidebar order, and `worktrees`
    /// theirs by repository id.
    pub fn new(
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        manager: Arc<Mutex<WorktreeManager>>,
        tools: Tools,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            groups: Vec::new(),
            manager,
            tools,
            sizes: HashMap::new(),
            tickets: HashMap::new(),
            next_ticket: 0,
            details: HashMap::new(),
            sort: SortBy::Name,
            generation: 0,
            stop_measuring: Arc::new(AtomicBool::new(false)),
            scroll: ScrollHandle::new(),
            scroll_to_repo: None,
        };
        view.set_repos(repos, worktrees, cx);
        view
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn measured_count(&self) -> usize {
        self.sizes.len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn size_of(&self, path: &str) -> Option<u64> {
        self.sizes.get(path).copied()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn row_count(&self) -> usize {
        self.all_worktrees().count()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn repo_count(&self) -> usize {
        self.groups.len()
    }

    /// When the worktree's directory was made and its latest commit, once read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn dates_of(&self, path: &str) -> Option<(Option<i64>, Option<i64>)> {
        self.details.get(path).map(|details| (details.created, details.last_commit))
    }

    /// Bring a repository's worktrees to the top of the list.
    pub fn show_repo(&mut self, repo_id: &str, cx: &mut Context<Self>) {
        self.scroll_to_repo = Some(repo_id.to_owned());
        cx.notify();
    }

    fn all_worktrees(&self) -> impl Iterator<Item = &Worktree> {
        self.groups.iter().flat_map(|group| group.worktrees.iter())
    }

    /// Take the repositories and their worktrees as they now stand: one
    /// deleted here or outside Tempest goes, a new one is measured, a new
    /// repository has its pull requests looked up. Nothing is done when
    /// none of them has changed.
    ///
    /// This runs at every paint of the app, so finding nothing changed
    /// copies nothing.
    pub fn set_repos(
        &mut self,
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        cx: &mut Context<Self>,
    ) {
        let listed_for = |repo: &SourceRepo| worktrees.get(&repo.id).map_or(&[][..], Vec::as_slice);
        let unchanged = self.groups.len() == repos.len()
            && self.groups.iter().zip(repos).all(|(group, repo)| {
                let listed = listed_for(repo);
                group.repo.id == repo.id
                    && group.repo.name == repo.name
                    && group.repo.path == repo.path
                    && group.worktrees.len() == listed.len()
                    && group
                        .worktrees
                        .iter()
                        .zip(listed)
                        .all(|(old, new)| old.id == new.id && old.title == new.title)
            });
        if unchanged {
            return;
        }
        let repos: Vec<(SourceRepo, Vec<Worktree>)> =
            repos.iter().map(|repo| (repo.clone(), listed_for(repo).to_vec())).collect();
        let old_ids: Vec<String> = self.all_worktrees().map(|ws| ws.id.clone()).collect();
        let old_paths: Vec<String> = self.all_worktrees().map(|ws| ws.path.clone()).collect();
        let mut old_groups: HashMap<String, RepoGroup> =
            self.groups.drain(..).map(|group| (group.repo.id.clone(), group)).collect();
        let mut new_repos = Vec::new();
        for (repo, worktrees) in repos {
            let prs = match old_groups.remove(&repo.id) {
                Some(old) if old.repo.path == repo.path => old.prs,
                _ => {
                    new_repos.push(repo.clone());
                    PrLookup::Loading
                }
            };
            self.groups.push(RepoGroup { repo, worktrees, prs });
        }
        let all: Vec<Worktree> = self.all_worktrees().cloned().collect();
        let new: Vec<Worktree> =
            all.iter().filter(|ws| !old_ids.contains(&ws.id)).cloned().collect();
        let listed = |path: &String| all.iter().any(|ws| ws.path == *path);
        let removed: Vec<&String> = old_paths.iter().filter(|path| !listed(path)).collect();
        self.sizes.retain(|path, _| listed(path));
        self.tickets.retain(|path, _| listed(path));
        self.details.retain(|path, _| listed(path));
        // One that a new worktree is nested in was counted, or is being
        // counted, with it; one that held a worktree no longer listed was
        // counted without it, though its folder may still be there. Both
        // are measured again.
        let holding = all.iter().filter(|ws| {
            !new.iter().any(|added| added.id == ws.id)
                && (new.iter().any(|added| holds(&ws.path, &added.path))
                    || removed.iter().any(|gone| holds(&ws.path, gone)))
        });
        let mut to_measure = new.clone();
        to_measure.extend(holding.cloned());
        self.read_details(&new, cx);
        self.measure(&to_measure, cx);
        for repo in new_repos {
            self.load_prs(repo, cx);
        }
        cx.notify();
    }

    /// Look at everything again: sizes, branches, dates and pull requests.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.stop_measuring.store(true, Ordering::Relaxed);
        self.stop_measuring = Arc::new(AtomicBool::new(false));
        self.sizes.clear();
        self.tickets.clear();
        self.details.clear();
        for group in &mut self.groups {
            group.prs = PrLookup::Loading;
        }
        let all: Vec<Worktree> = self.all_worktrees().cloned().collect();
        self.read_details(&all, cx);
        self.measure(&all, cx);
        let repos: Vec<SourceRepo> = self.groups.iter().map(|group| group.repo.clone()).collect();
        for repo in repos {
            self.load_prs(repo, cx);
        }
        cx.notify();
    }

    /// Read each worktree's branch, when its directory was made and when
    /// it was last committed to. The manager is locked only to find the
    /// worktrees' providers; git and jj run without it.
    ///
    /// Each repository is read on its own, so a slow one holds up only its
    /// own rows.
    fn read_details(&mut self, worktrees: &[Worktree], cx: &mut Context<Self>) {
        let mut by_repo: Vec<(&str, Vec<String>)> = Vec::new();
        for worktree in worktrees {
            match by_repo.iter_mut().find(|(repo, _)| *repo == worktree.repo_path) {
                Some((_, paths)) => paths.push(worktree.path.clone()),
                None => by_repo.push((&worktree.repo_path, vec![worktree.path.clone()])),
            }
        }
        let by_repo: Vec<Vec<String>> = by_repo.into_iter().map(|(_, paths)| paths).collect();
        for paths in by_repo {
            self.read_repo_details(paths, cx);
        }
    }

    fn read_repo_details(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let generation = self.generation;
        let manager = self.manager.clone();
        cx.spawn(async move |this, cx| {
            let details = cx
                .background_executor()
                .spawn(async move {
                    let targets = manager.lock().sidebar_targets();
                    let mut found: Vec<(String, Details)> = targets
                        .into_iter()
                        .filter(|target| paths.contains(&target.worktree_path))
                        .map(|target| {
                            let details = Details {
                                branch: Some(target.branch()),
                                created: created_time(Path::new(&target.worktree_path)),
                                last_commit: target.last_commit_time(),
                            };
                            (target.worktree_path, details)
                        })
                        .collect();
                    // One the manager does not know (yet) is shown as read,
                    // its branch and last commit unknown.
                    for path in paths {
                        if !found.iter().any(|(known, _)| *known == path) {
                            let created = created_time(Path::new(&path));
                            found.push((path, Details { created, ..Details::default() }));
                        }
                    }
                    found
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.details.extend(details);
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
        let all: Vec<String> = self.all_worktrees().map(|ws| ws.path.clone()).collect();
        let mut jobs: Vec<(String, Vec<PathBuf>, u64)> = Vec::new();
        for worktree in worktrees {
            self.next_ticket += 1;
            let ticket = self.next_ticket;
            self.tickets.insert(worktree.path.clone(), ticket);
            self.sizes.remove(&worktree.path);
            let nested = all
                .iter()
                .filter(|other| holds(&worktree.path, other))
                .map(PathBuf::from)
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

    fn load_prs(&mut self, repo: SourceRepo, cx: &mut Context<Self>) {
        let generation = self.generation;
        let tools = self.tools.clone();
        let repo_path = PathBuf::from(&repo.path);
        cx.spawn(async move |this, cx| {
            let found =
                cx.background_executor().spawn(async move { branch_prs(&tools, &repo_path) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                let Some(group) = this.groups.iter_mut().find(|group| group.repo.id == repo.id)
                else {
                    return;
                };
                group.prs = match found {
                    Ok(prs) => PrLookup::Ready(prs),
                    Err(error) => PrLookup::Failed(error),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// A repository's worktrees in the order chosen.
    fn sorted<'a>(&self, worktrees: &'a [Worktree]) -> Vec<&'a Worktree> {
        let mut rows: Vec<&Worktree> = worktrees.iter().collect();
        let details = |ws: &Worktree| self.details.get(&ws.path);
        match self.sort {
            SortBy::Name => rows.sort_by_key(|ws| (!is_main(ws), ws.label().to_lowercase())),
            // Those still being measured go last, until they are.
            SortBy::Size => rows.sort_by_key(|ws| {
                std::cmp::Reverse(self.sizes.get(&ws.path).copied().unwrap_or(0))
            }),
            // Newest first; those not yet read, or without a date, last.
            SortBy::Created => rows.sort_by_key(|ws| {
                std::cmp::Reverse(details(ws).and_then(|details| details.created))
            }),
            SortBy::LastCommit => rows.sort_by_key(|ws| {
                std::cmp::Reverse(details(ws).and_then(|details| details.last_commit))
            }),
        }
        rows
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let worktrees: Vec<&Worktree> = self.all_worktrees().collect();
        let size = |ws: &Worktree| self.sizes.get(&ws.path).copied();
        let measured: u64 = worktrees.iter().filter_map(|ws| size(ws)).sum();
        let pending = worktrees.iter().filter(|ws| size(ws).is_none()).count();
        let removable: u64 =
            worktrees.iter().filter(|ws| !is_main(ws)).filter_map(|ws| size(ws)).sum();
        let repos = match self.groups.len() {
            1 => "1 repository".to_owned(),
            count => format!("{count} repositories"),
        };
        let count = match worktrees.len() {
            1 => "1 worktree".to_owned(),
            count => format!("{count} worktrees"),
        };
        let summary = if pending > 0 {
            format!("{repos} · {count} · {} so far, measuring {pending}…", format_size(measured))
        } else {
            format!(
                "{repos} · {count} · {} in all, {} outside the main checkouts",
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
                            .child("Worktree Manager"),
                    )
                    .child(
                        div()
                            .id("worktree-manager-summary")
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .child(summary),
                    ),
            )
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
            .child(div().w(px(DATE_WIDTH)).child(head(
                "sort-created",
                "Created",
                Some(SortBy::Created),
            )))
            .child(div().w(px(DATE_WIDTH)).child(head(
                "sort-last-commit",
                "Last commit",
                Some(SortBy::LastCommit),
            )))
            .child(div().w(px(SIZE_WIDTH)).flex().justify_end().child(head(
                "sort-size",
                "Size",
                Some(SortBy::Size),
            )))
            .child(div().w(px(ACTION_WIDTH)))
    }

    /// The band above a repository's worktrees: its name, how many it has
    /// and what they take.
    fn render_group_head(&self, group: &RepoGroup) -> AnyElement {
        let sizes: Vec<Option<u64>> =
            group.worktrees.iter().map(|ws| self.sizes.get(&ws.path).copied()).collect();
        let total: u64 = sizes.iter().flatten().sum();
        let pending = sizes.iter().any(Option::is_none);
        let count = match group.worktrees.len() {
            1 => "1 worktree".to_owned(),
            count => format!("{count} worktrees"),
        };
        let total =
            if pending { format!("{} so far…", format_size(total)) } else { format_size(total) };
        row_layout()
            .id(SharedString::from(format!("worktree-repo-{}", group.repo.id)))
            .pt_3()
            .pb_1p5()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::FolderGit2)
                            .with_size(px(14.))
                            .text_color(theme::subtext()),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(group.repo.name.clone()),
                    )
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(count))
                    .child(self.render_pr_failure(group)),
            )
            .child(
                div()
                    .w(px(SIZE_WIDTH))
                    .flex()
                    .justify_end()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .child(total),
            )
            .child(div().w(px(ACTION_WIDTH)))
            .into_any_element()
    }

    /// Why a repository's pull requests are not shown, if they are not.
    fn render_pr_failure(&self, group: &RepoGroup) -> impl IntoElement {
        div()
            .flex_1()
            .min_w_0()
            .text_size(px(11.))
            .text_color(theme::overlay())
            .truncate()
            .children(match &group.prs {
                PrLookup::Failed(error) => Some(format!("· Pull requests unavailable: {error}")),
                _ => None,
            })
    }

    fn render_row(
        &self,
        index: &str,
        worktree: &Worktree,
        prs: &PrLookup,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let main = is_main(worktree);
        let details = self.details.get(&worktree.path);
        let branch_text = match details.map(|details| &details.branch) {
            None => "…".to_owned(),
            Some(None) => "—".to_owned(),
            Some(Some(None)) => "detached".to_owned(),
            Some(Some(Some(name))) => name.clone(),
        };
        let branch = details.map(|details| details.branch.as_ref().and_then(Option::as_deref));
        let pr = self.render_pr(index, prs, branch, main, cx);
        let holder = self.all_worktrees().any(|other| holds(&worktree.path, &other.path));
        let size = match self.sizes.get(&worktree.path) {
            Some(bytes) => div().text_color(theme::text()).child(format_size(*bytes)),
            None => div().text_color(theme::overlay()).child("Measuring…"),
        };
        let date = |time: Option<Option<i64>>| render_date(time, now);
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
                            .child(div().truncate().child(match &worktree.title {
                                Some(title) => title.clone(),
                                None if main => "Main checkout".to_owned(),
                                None => worktree.name.clone(),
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
            .child(div().w(px(DATE_WIDTH)).pr_2().child(date(details.map(|d| d.created))))
            .child(div().w(px(DATE_WIDTH)).pr_2().child(date(details.map(|d| d.last_commit))))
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
        prs: &PrLookup,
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
        let prs = match prs {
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

const BRANCH_WIDTH: f32 = 200.;
const PR_WIDTH: f32 = 130.;
const DATE_WIDTH: f32 = 100.;
const SIZE_WIDTH: f32 = 96.;
const ACTION_WIDTH: f32 = 48.;

/// The repository's own checkout, which is never deleted from here.
fn is_main(worktree: &Worktree) -> bool {
    worktree.name == "default" || worktree.path == worktree.repo_path
}

/// When a directory was made, in seconds since the epoch: its birth time,
/// which macOS keeps. `None` where the file system does not.
fn created_time(path: &Path) -> Option<i64> {
    let created = std::fs::metadata(path).ok()?.created().ok()?;
    let since = created.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_secs()).ok()
}

/// A date cell: how long ago, and the date beneath. Outer `None` while it
/// is being read, inner `None` when there is none.
fn render_date(time: Option<Option<i64>>, now: i64) -> AnyElement {
    let quiet = |text: &str| {
        div()
            .text_size(px(12.))
            .text_color(theme::overlay())
            .child(text.to_owned())
            .into_any_element()
    };
    let seconds = match time {
        None => return quiet("…"),
        Some(None) => return quiet("—"),
        Some(Some(seconds)) => seconds,
    };
    let ago = tempest_core::attention::elapsed(
        u64::try_from(seconds).unwrap_or(0) * 1000,
        u64::try_from(now).unwrap_or(0) * 1000,
    );
    div()
        .flex()
        .flex_col()
        .child(div().text_size(px(12.)).text_color(theme::subtext()).child(format!("{ago} ago")))
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(local_date(seconds).unwrap_or_default()),
        )
        .into_any_element()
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
        let now = (tempest_core::time::now_ms() / 1000) as i64;
        let mut rows: Vec<AnyElement> = Vec::new();
        let scroll_to = self.scroll_to_repo.take();
        for group in &self.groups {
            if scroll_to.as_deref() == Some(group.repo.id.as_str()) {
                self.scroll.scroll_to_top_of_item(rows.len());
            }
            rows.push(self.render_group_head(group));
            // Keyed by the worktree, not its place, which moves as sizes come in.
            for worktree in self.sorted(&group.worktrees) {
                rows.push(self.render_row(&worktree.id, worktree, &group.prs, now, cx));
            }
        }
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
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .when(self.groups.is_empty(), |list| {
                        list.child(
                            div()
                                .p_4()
                                .text_size(px(12.))
                                .text_color(theme::overlay())
                                .child("No repositories have been added."),
                        )
                    }),
            )
    }
}
