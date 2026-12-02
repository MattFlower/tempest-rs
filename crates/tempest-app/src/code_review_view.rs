//! Code Review: the pull requests waiting on the user across GitHub, and
//! for the one that is chosen its summary, its changes, and the means to
//! review, merge or hand it on.
//!
//! Everything that asks GitHub runs `gh` on a background executor.

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, ClickEvent, Context, Entity, EventEmitter, Hsla,
    KeyDownEvent, ListAlignment, ListOffset, ListState, PromptLevel, SharedString, WeakEntity,
    Window, div, list, px,
};
use tempest_core::attention::elapsed;
use tempest_core::diff::RowKind;
use tempest_core::pr::Tools;
use tempest_core::pr::review::{
    self, AssignedThreads, CheckState, Detail, DetailState, DiffSide, FileThreadCounts,
    FileThreads, ListedPr, Lists, LocalRepo, MergeMethod, Mergeable, NewLineComment, ReviewEvent,
    ReviewThread, ReviewerState,
};
use tempest_core::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_core::types::PaneTabKind;

use crate::theme;
use crate::vcs_view::{
    DiffScroll, PreparedDiff, PreparedRow, button, file_row, prepare_patch_diff, section,
    split_row, unified_row, wrap_diff_h_scroll,
};

const LIST_WIDTH: f32 = 340.;
/// How long the lists are good for before they are fetched again.
const LISTS_FRESH: Duration = Duration::from_secs(60);
const TOAST_TIME: Duration = Duration::from_secs(4);

pub enum CodeReviewEvent {
    /// Open this address in a browser.
    OpenUrl(String),
    /// Go to the worktree that has the pull request checked out.
    ShowWorktree(String),
    /// Make a worktree for reviewing a pull request of this repository.
    CheckOut { repo_id: String, slug: String, number: u64 },
    /// Start an agent in the pull request's worktree with this prompt.
    AskAgent { worktree: String, kind: PaneTabKind, label: String, prompt: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Summary,
    Changes,
}

/// A pull request by where it is.
type PrRef = (String, String, u64);

struct ShownDiff {
    files: Vec<Arc<DiffFile>>,
    selected: usize,
    /// Prepared paint-ready rows, pairs, word marks and syntax colours per
    /// file, computed on demand off the main thread and keyed to the theme.
    prepared: Vec<Option<PreparedDiff>>,
    /// Horizontal scroll state for the selected file's diff.
    scroll: DiffScroll,
    /// The head commit SHA this diff snapshot was fetched at.
    head_oid: String,
}

/// Cached thread assignment and per-row placement for the active Changes view,
/// keyed so horizontal scroll repaints never rescan rows or threads.
#[derive(Clone, PartialEq, Eq)]
struct ThreadLayoutKey {
    diff_request: u64,
    threads_request: u64,
    selected: usize,
    side_by_side: bool,
    prepared_ready: bool,
    showing_orphaned: bool,
    file_count: usize,
    thread_count: usize,
}

struct CachedThreadLayout {
    key: ThreadLayoutKey,
    assigned: Rc<AssignedThreads>,
    file_counts: Rc<Vec<FileThreadCounts>>,
    orphaned_counts: FileThreadCounts,
    placed: Rc<FileThreads>,
}

/// Which inline comment box is open in the Changes view.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InlineComposer {
    /// Posting a new review comment on a line of a diff file at `commit_id`.
    NewLine { path: String, side: DiffSide, line: u64, commit_id: String },
    /// Replying to an existing review thread.
    Reply { thread_id: String, comment_id: u64 },
}

pub struct CodeReviewView {
    tools: Tools,
    window: AnyWindowHandle,
    repos: Vec<LocalRepo>,
    lists: Option<Lists>,
    lists_at: Option<Instant>,
    loading_lists: bool,
    filter: Entity<InputState>,
    selected: Option<PrRef>,
    detail: Option<Result<Detail, String>>,
    page: Page,
    diff: Option<Result<ShownDiff, String>>,
    threads: Option<Result<Rc<Vec<ReviewThread>>, String>>,
    diff_list: ListState,
    comment: Entity<TextareaState>,
    inline_comment: Entity<TextareaState>,
    composer: Option<InlineComposer>,
    /// Incremented whenever the inline composer target opens, switches or closes.
    composer_gen: u64,
    /// The list item index currently holding the inline composer, for O(1) remeasurement.
    composer_item: Option<usize>,
    /// Viewing threads whose paths are no longer in the diff.
    showing_orphaned: bool,
    /// Cached thread assignment and row placement for the selected file.
    thread_cache: Option<CachedThreadLayout>,
    /// Resolved threads the user has opened, by their GraphQL id.
    expanded_resolved: Rc<HashSet<String>>,
    reviewer: Entity<InputState>,
    /// What to ask an agent about the pull request; empty asks for a review.
    question: Entity<InputState>,
    busy: Option<&'static str>,
    toast: Option<(String, bool)>,
    toast_count: u64,
    /// Count requests, so an answer about another pull request is ignored.
    request: u64,
    /// Counts the diffs asked for, so that only the latest is shown.
    diff_request: u64,
    /// Counts the review-thread fetches, so only the latest is shown.
    threads_request: u64,
    /// The diff is shown as two columns.
    side_by_side: bool,
    /// An input to empty once the action under way has succeeded.
    clear_when_done: Option<Typed>,
    /// The theme in which cached diffs were prepared; a change invalidates them.
    theme_light: bool,
}

impl EventEmitter<CodeReviewEvent> for CodeReviewView {}

/// Allow only `http://` and `https://` URLs with a non-empty host and no
/// control characters, matching tempest2's PR Markdown link policy.
fn safe_http_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let rest = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        &trimmed[8..]
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else {
        return None;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (!host.is_empty() && !host.chars().any(char::is_whitespace)).then_some(trimmed)
}

fn open_safe_markdown_link(url: &SharedString, _: &ClickEvent, _: &mut Window, cx: &mut App) {
    if let Some(safe) = safe_http_url(url.as_ref()) {
        cx.open_url(safe);
    }
}

/// How long ago, in few characters: `now`, `5m`, `3h`, `2d`.
fn short_age(timestamp: &str, now: u64) -> String {
    match parse_iso8601(timestamp) {
        Some(then) if then >= 0 && now.saturating_sub(then as u64) < 60_000 => "now".to_owned(),
        Some(then) if then >= 0 => elapsed(then as u64, now),
        _ => String::new(),
    }
}

fn state_label(state: DetailState) -> (&'static str, Hsla) {
    match state {
        DetailState::Open => ("Open", theme::green()),
        DetailState::Draft => ("Draft", theme::overlay()),
        DetailState::Merged => ("Merged", theme::mauve()),
        DetailState::Closed => ("Closed", theme::red()),
    }
}

fn check_mark(state: CheckState) -> (&'static str, Hsla) {
    match state {
        CheckState::Failure => ("✗", theme::red()),
        CheckState::Pending => ("•", theme::yellow()),
        CheckState::Success => ("✓", theme::green()),
        CheckState::Neutral | CheckState::Skipped => ("–", theme::overlay()),
    }
}

/// One of the two places text is typed to be sent.
#[derive(Clone, Copy)]
enum Typed {
    Comment,
    Reviewer,
}

impl CodeReviewView {
    pub fn new(
        tools: Tools,
        repos: Vec<LocalRepo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter, or paste a pull request's address")
        });
        cx.subscribe(&filter, |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            // A pull request named outright is opened, listed or not.
            InputEvent::PressEnter { .. } => {
                if let Some(named) = review::parse_pr_reference(&input.read(cx).value()) {
                    this.select(named, cx);
                }
            }
            _ => {}
        })
        .detach();
        let comment = cx.new(|cx| TextareaState::new(window, cx).placeholder("Leave a comment"));
        let inline_comment =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Add a comment…"));
        let reviewer = cx.new(|cx| InputState::new(window, cx).placeholder("user or org/team"));
        let question = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Ask about this pull request, or leave empty for a review")
        });
        cx.subscribe(&reviewer, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_reviewer(cx);
            }
        })
        .detach();
        let mut view = Self {
            tools,
            window: window.window_handle(),
            repos,
            lists: None,
            lists_at: None,
            loading_lists: false,
            filter,
            selected: None,
            detail: None,
            page: Page::Summary,
            diff: None,
            threads: None,
            diff_list: ListState::new(0, ListAlignment::Top, px(600.)),
            comment,
            inline_comment,
            composer: None,
            composer_gen: 0,
            composer_item: None,
            showing_orphaned: false,
            thread_cache: None,
            expanded_resolved: Rc::default(),
            reviewer,
            question,
            busy: None,
            toast: None,
            toast_count: 0,
            request: 0,
            diff_request: 0,
            threads_request: 0,
            // Development aid, for screenshots: TEMPEST_REVIEW_SPLIT=1.
            side_by_side: std::env::var_os("TEMPEST_REVIEW_SPLIT").is_some(),
            clear_when_done: None,
            theme_light: theme::is_light(),
        };
        view.load_lists(cx);
        // Development aid, for screenshots: TEMPEST_REVIEW_SELECT=owner/repo#12
        // opens a pull request, and TEMPEST_REVIEW_PAGE=changes its diff.
        if let Some(named) = std::env::var("TEMPEST_REVIEW_SELECT")
            .ok()
            .and_then(|text| review::parse_pr_reference(&text))
        {
            view.select(named, cx);
            if std::env::var("TEMPEST_REVIEW_PAGE").as_deref() == Ok("changes") {
                view.show_page(Page::Changes, cx);
            }
        }
        view
    }

    /// The repositories and worktrees on this machine, as they are now.
    /// Where the chosen pull request is checked out is worked out again
    /// when they change.
    pub fn set_repos(&mut self, repos: Vec<LocalRepo>, cx: &mut Context<Self>) {
        if self.repos == repos {
            return;
        }
        self.repos = repos;
        if matches!(self.detail, Some(Ok(_))) {
            self.load_detail(cx);
        }
    }

    /// The tab came to the front: fetch the lists again if they are old.
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        if self.lists_at.is_none_or(|at| at.elapsed() >= LISTS_FRESH) {
            self.load_lists(cx);
        }
    }

    fn load_lists(&mut self, cx: &mut Context<Self>) {
        if self.loading_lists {
            return;
        }
        self.loading_lists = true;
        let tools = self.tools.clone();
        cx.spawn(async move |this, cx| {
            let lists =
                cx.background_executor().spawn(async move { review::fetch_lists(&tools) }).await;
            let _ = this.update(cx, |this, cx| {
                this.loading_lists = false;
                // A failed fetch does not replace lists that were read before.
                if lists.error.is_none() || this.lists.is_none() {
                    this.lists_at = lists.error.is_none().then(Instant::now);
                    this.lists = Some(lists);
                } else if let Some(error) = lists.error {
                    this.show_toast(error, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Show a pull request's changes.
    pub fn open_changes(&mut self, pr: PrRef, cx: &mut Context<Self>) {
        self.select(pr, cx);
        self.show_page(Page::Changes, cx);
    }

    fn select(&mut self, pr: PrRef, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&pr) {
            return;
        }
        self.selected = Some(pr);
        self.detail = None;
        self.diff = None;
        self.threads = None;
        self.composer = None;
        self.composer_gen += 1;
        self.composer_item = None;
        self.showing_orphaned = false;
        self.thread_cache = None;
        self.expanded_resolved = Rc::default();
        self.diff_list.reset(0);
        self.page = Page::Summary;
        self.load_detail(cx);
    }

    fn load_detail(&mut self, cx: &mut Context<Self>) {
        self.request += 1;
        let request = self.request;
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let (tools, repos) = (self.tools.clone(), self.repos.clone());
        cx.spawn(async move |this, cx| {
            let detail = cx
                .background_executor()
                .spawn(async move { review::fetch_detail(&tools, &repos, &owner, &repo, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.request == request {
                    let head_moved = matches!(
                        (&detail, &this.diff),
                        (Ok(detail), Some(Ok(shown)))
                            if !shown.head_oid.is_empty()
                                && !detail.head_ref_oid.is_empty()
                                && shown.head_oid != detail.head_ref_oid
                    );
                    this.detail = Some(detail);
                    if head_moved {
                        // The branch moved since this diff snapshot was fetched:
                        // drop the stale diff/threads so comments cannot attach to old lines.
                        this.diff = None;
                        this.threads = None;
                        this.composer = None;
                        this.composer_gen += 1;
                        this.composer_item = None;
                        this.thread_cache = None;
                        this.diff_list.reset(0);
                        if this.page == Page::Changes {
                            this.load_diff(cx);
                            this.load_threads(cx);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        // A diff or thread list that could not be fetched is asked for again.
        if page == Page::Changes {
            if !matches!(self.diff, Some(Ok(_))) {
                self.load_diff(cx);
            }
            if !matches!(self.threads, Some(Ok(_))) {
                self.load_threads(cx);
            }
        }
        cx.notify();
    }

    /// How many items the variable-height diff list holds for the selected
    /// file: slot 0 for unplaced/outdated threads, then one slot per row or pair.
    fn diff_item_count(&self) -> usize {
        if self.showing_orphaned {
            return 0;
        }
        let Some(Ok(shown)) = &self.diff else {
            return 0;
        };
        let Some(selected) = shown.files.len().checked_sub(1).map(|last| shown.selected.min(last))
        else {
            return 0;
        };
        let file = &shown.files[selected];
        if file.binary || file.rows.is_empty() {
            return 0;
        }
        let Some(prepared) = shown.prepared.get(selected).and_then(Option::as_ref) else {
            return 0;
        };
        1 + if self.side_by_side { prepared.pairs.len() } else { prepared.rows.len() }
    }

    fn reset_diff_list(&mut self) {
        self.diff_list.reset(self.diff_item_count());
    }

    fn remeasure_diff_item(&mut self, item: usize) {
        let count = self.diff_item_count();
        if item < count {
            self.diff_list.remeasure_items(item..item + 1);
        }
    }

    fn remeasure_diff_all(&mut self) {
        let count = self.diff_item_count();
        if count > 0 {
            self.diff_list.remeasure_items(0..count);
        }
    }

    /// Ensure the cached thread assignment and selected-file row placement are
    /// up to date. Runs only when diff, threads, selection or layout changes,
    /// so horizontal scroll repaints stay O(1).
    fn ensure_thread_cache(&mut self) {
        let Some(Ok(shown)) = &self.diff else {
            self.thread_cache = None;
            return;
        };
        let threads: &[ReviewThread] = match &self.threads {
            Some(Ok(threads)) => threads.as_slice(),
            _ => &[],
        };
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let prepared_ready = shown.prepared.get(selected).and_then(Option::as_ref).is_some();
        let key = ThreadLayoutKey {
            diff_request: self.diff_request,
            threads_request: self.threads_request,
            selected,
            side_by_side: self.side_by_side,
            prepared_ready,
            showing_orphaned: self.showing_orphaned,
            file_count: shown.files.len(),
            thread_count: threads.len(),
        };
        if self.thread_cache.as_ref().is_some_and(|cache| cache.key == key) {
            return;
        }
        let raw_files: Vec<DiffFile> = shown.files.iter().map(|f| (**f).clone()).collect();
        let assigned = review::assign_threads_to_files(threads, &raw_files);
        let file_counts: Vec<FileThreadCounts> = assigned
            .by_file
            .iter()
            .map(|indices| review::count_assigned_threads(threads, indices))
            .collect();
        let orphaned_counts = review::count_assigned_threads(threads, &assigned.orphaned);
        let placed = if self.showing_orphaned {
            FileThreads { by_row: Default::default(), unplaced: assigned.orphaned.clone() }
        } else if let Some(indices) = assigned.by_file.get(selected) {
            let file = &shown.files[selected];
            if file.binary || file.rows.is_empty() {
                FileThreads { by_row: Default::default(), unplaced: indices.clone() }
            } else if self.side_by_side {
                if let Some(prepared) = shown.prepared.get(selected).and_then(Option::as_ref) {
                    let pair_lines: Vec<(Option<usize>, Option<usize>)> = prepared
                        .pairs
                        .iter()
                        .map(|(left, right)| {
                            (
                                left.as_ref()
                                    .filter(|r| r.kind != RowKind::Gap)
                                    .and_then(|r| r.old_line),
                                right
                                    .as_ref()
                                    .filter(|r| r.kind != RowKind::Gap)
                                    .and_then(|r| r.new_line),
                            )
                        })
                        .collect();
                    review::place_assigned_threads_split_lines(threads, indices, &pair_lines)
                } else {
                    FileThreads::default()
                }
            } else {
                review::place_assigned_threads_unified(threads, indices, &file.rows)
            }
        } else {
            FileThreads::default()
        };
        self.thread_cache = Some(CachedThreadLayout {
            key,
            assigned: Rc::new(assigned),
            file_counts: Rc::new(file_counts),
            orphaned_counts,
            placed: Rc::new(placed),
        });
    }

    /// Resolve which list item index currently holds `self.composer` (after a
    /// layout toggle or cache rebuild), if any.
    fn resolve_composer_item(&self) -> Option<usize> {
        let composer = self.composer.as_ref()?;
        let shown = self.diff.as_ref()?.as_ref().ok()?;
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let file = shown.files.get(selected)?;
        let prepared = shown.prepared.get(selected).and_then(Option::as_ref)?;
        match composer {
            InlineComposer::NewLine { path, side, line, .. } => {
                if path != &file.path {
                    return None;
                }
                let row_index = if self.side_by_side {
                    prepared.pairs.iter().position(|(left, right)| match side {
                        DiffSide::Left => left.as_ref().is_some_and(|r| {
                            r.kind == RowKind::Removed && r.old_line == Some(*line as usize)
                        }),
                        DiffSide::Right => right.as_ref().is_some_and(|r| {
                            r.kind != RowKind::Gap && r.new_line == Some(*line as usize)
                        }),
                    })?
                } else {
                    prepared.rows.iter().position(|row| {
                        review::comment_target_for_line(row.kind, row.old_line, row.new_line)
                            == Some((*side, *line))
                    })?
                };
                Some(row_index + 1)
            }
            InlineComposer::Reply { thread_id, .. } => {
                let threads = self.threads.as_ref()?.as_ref().ok()?;
                let thread_index = threads.iter().position(|t| &t.id == thread_id)?;
                let placed = &self.thread_cache.as_ref()?.placed;
                if placed.unplaced.contains(&thread_index) {
                    return Some(0);
                }
                placed.by_row.iter().find_map(|(&row_index, indices)| {
                    indices.contains(&thread_index).then_some(row_index + 1)
                })
            }
        }
    }

    /// Logical `(side, line)` anchor of a diff list item in the current layout.
    fn item_line_anchor(&self, item_ix: usize) -> Option<(DiffSide, usize)> {
        let row_index = item_ix.checked_sub(1)?;
        let shown = self.diff.as_ref()?.as_ref().ok()?;
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let prepared = shown.prepared.get(selected).and_then(Option::as_ref)?;
        if self.side_by_side {
            let (left, right) = prepared.pairs.get(row_index)?;
            right
                .as_ref()
                .filter(|r| r.kind != RowKind::Gap)
                .and_then(|r| r.new_line.map(|n| (DiffSide::Right, n)))
                .or_else(|| {
                    left.as_ref()
                        .filter(|r| r.kind != RowKind::Gap)
                        .and_then(|r| r.old_line.map(|n| (DiffSide::Left, n)))
                })
        } else {
            let row = prepared.rows.get(row_index)?;
            review::comment_target_for_line(row.kind, row.old_line, row.new_line)
                .map(|(side, line)| (side, line as usize))
        }
    }

    /// Find the diff list item index for a logical `(side, line)` in the current layout.
    fn item_for_line_anchor(&self, side: DiffSide, line: usize) -> Option<usize> {
        let shown = self.diff.as_ref()?.as_ref().ok()?;
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let prepared = shown.prepared.get(selected).and_then(Option::as_ref)?;
        let row_index = if self.side_by_side {
            prepared.pairs.iter().position(|(left, right)| match side {
                DiffSide::Left => left
                    .as_ref()
                    .is_some_and(|r| r.kind != RowKind::Gap && r.old_line == Some(line)),
                DiffSide::Right => right
                    .as_ref()
                    .is_some_and(|r| r.kind != RowKind::Gap && r.new_line == Some(line)),
            })?
        } else {
            prepared.rows.iter().position(|row| match side {
                DiffSide::Left => row.kind != RowKind::Added && row.old_line == Some(line),
                DiffSide::Right => row.kind != RowKind::Removed && row.new_line == Some(line),
            })?
        };
        Some(row_index + 1)
    }

    fn toggle_diff_layout(&mut self, cx: &mut Context<Self>) {
        let top = self.diff_list.logical_scroll_top();
        let anchor = self.item_line_anchor(top.item_ix);
        self.side_by_side = !self.side_by_side;
        self.thread_cache = None;
        self.ensure_thread_cache();
        self.reset_diff_list();
        self.composer_item = self.resolve_composer_item();
        if let Some((side, line)) = anchor
            && let Some(new_item) = self.item_for_line_anchor(side, line)
        {
            self.diff_list
                .scroll_to(ListOffset { item_ix: new_item, offset_in_item: top.offset_in_item });
        }
        cx.notify();
    }

    fn load_diff(&mut self, cx: &mut Context<Self>) {
        // Its own count: reading the details again (which every change to
        // the worktrees does) must not throw away a diff on its way.
        self.diff_request += 1;
        let request = self.diff_request;
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let wanted = self.selected.clone();
        let tools = self.tools.clone();
        let is_light = theme::is_light();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    // Bind the fetched diff to a verified head commit SHA so
                    // comments cannot be posted against a revision that moved
                    // while the diff was in flight.
                    let mut attempts = 0;
                    let (head_oid, diff) = loop {
                        let before = review::fetch_head_oid(&tools, &owner, &repo, number)?;
                        let diff = review::fetch_diff(&tools, &owner, &repo, number)?;
                        let after = review::fetch_head_oid(&tools, &owner, &repo, number)?;
                        if before == after {
                            break (before, diff);
                        }
                        attempts += 1;
                        if attempts >= 2 {
                            return Err(
                                "The pull request changed while loading its diff; try again."
                                    .to_owned(),
                            );
                        }
                    };
                    let files: Vec<Arc<DiffFile>> =
                        parse_unified_diff_raw(&diff).into_iter().map(Arc::new).collect();
                    let first = files.first().filter(|file| !file.binary).map(|file| {
                        prepare_patch_diff(
                            &file.path,
                            file.old_path.as_deref(),
                            &file.rows,
                            is_light,
                        )
                    });
                    Ok::<_, String>((head_oid, files, first))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request || this.selected != wanted {
                    return;
                }
                let current_light = theme::is_light();
                let mut needs_reprepare = false;
                this.diff = Some(loaded.map(|(head_oid, files, first)| {
                    let mut prepared = vec![None; files.len()];
                    if let Some(first) = first {
                        if first.is_light == current_light {
                            prepared[0] = Some(first.into());
                        } else {
                            needs_reprepare = true;
                        }
                    }
                    ShownDiff {
                        files,
                        selected: 0,
                        prepared,
                        scroll: DiffScroll::default(),
                        head_oid,
                    }
                }));
                this.showing_orphaned = false;
                this.thread_cache = None;
                if needs_reprepare {
                    this.prepare_diff_file(0, cx);
                }
                this.reset_diff_list();
                cx.notify();
            });
        })
        .detach();
    }

    fn select_diff_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let needs_prepare = {
            let Some(Ok(shown)) = &mut self.diff else {
                return;
            };
            let Some(file) = shown.files.get(index) else {
                return;
            };
            if !self.showing_orphaned && shown.selected == index {
                return;
            }
            shown.selected = index;
            shown.scroll.reset();
            let current_light = theme::is_light();
            !file.binary
                && !file.rows.is_empty()
                && shown
                    .prepared
                    .get(index)
                    .is_none_or(|slot| slot.as_ref().is_none_or(|p| p.is_light != current_light))
        };
        self.showing_orphaned = false;
        self.composer = None;
        self.composer_gen += 1;
        self.composer_item = None;
        self.thread_cache = None;
        self.reset_diff_list();
        if needs_prepare {
            self.prepare_diff_file(index, cx);
        }
        cx.notify();
    }

    fn select_orphaned_threads(&mut self, cx: &mut Context<Self>) {
        if self.showing_orphaned {
            return;
        }
        self.showing_orphaned = true;
        self.composer = None;
        self.composer_gen += 1;
        self.composer_item = None;
        self.thread_cache = None;
        self.diff_list.reset(0);
        cx.notify();
    }

    /// Prepare one patch file (word marks, split alignment, syntax colours,
    /// tab expansion and merged highlight runs) off the main thread.
    fn prepare_diff_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let Some(file) = shown.files.get(index).cloned() else {
            return;
        };
        if file.binary || file.rows.is_empty() {
            return;
        }
        let request = self.diff_request;
        let is_light = theme::is_light();
        cx.spawn(async move |this, cx| {
            let parts = cx
                .background_executor()
                .spawn(async move {
                    prepare_patch_diff(&file.path, file.old_path.as_deref(), &file.rows, is_light)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request || parts.is_light != theme::is_light() {
                    return;
                }
                let mut selected_ready = false;
                if let Some(Ok(shown)) = &mut this.diff
                    && let Some(slot) = shown.prepared.get_mut(index)
                {
                    *slot = Some(parts.into());
                    selected_ready = shown.selected == index;
                }
                if selected_ready {
                    this.thread_cache = None;
                    // Preserve scroll position on theme-only recolouring when
                    // the item count did not change.
                    let expected = this.diff_item_count();
                    if this.diff_list.item_count() != expected {
                        this.diff_list.reset(expected);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn load_threads(&mut self, cx: &mut Context<Self>) {
        self.threads_request += 1;
        let request = self.threads_request;
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let wanted = self.selected.clone();
        let tools = self.tools.clone();
        cx.spawn(async move |this, cx| {
            let threads = cx
                .background_executor()
                .spawn(async move { review::fetch_review_threads(&tools, &owner, &repo, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.threads_request != request || this.selected != wanted {
                    return;
                }
                this.threads = Some(threads.map(Rc::new));
                this.thread_cache = None;
                this.remeasure_diff_all();
                cx.notify();
            });
        })
        .detach();
    }

    fn open_composer(
        &mut self,
        target: InlineComposer,
        item: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let same = self.composer.as_ref() == Some(&target);
        if same {
            if self.inline_comment.read(cx).value().trim().is_empty() {
                self.close_composer(cx);
                return;
            }
            self.inline_comment.update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        let previous = self.composer_item.replace(item);
        self.composer = Some(target);
        self.composer_gen += 1;
        self.inline_comment.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        if let Some(old) = previous {
            self.remeasure_diff_item(old);
        }
        self.remeasure_diff_item(item);
        cx.notify();
    }

    fn close_composer(&mut self, cx: &mut Context<Self>) {
        let item = self.composer_item.take().or_else(|| self.resolve_composer_item());
        self.composer = None;
        self.composer_gen += 1;
        if let Some(item) = item {
            self.remeasure_diff_item(item);
        }
        cx.notify();
    }

    fn toggle_resolved(&mut self, thread_id: String, item: usize, cx: &mut Context<Self>) {
        let expanded = Rc::make_mut(&mut self.expanded_resolved);
        if !expanded.remove(&thread_id) {
            expanded.insert(thread_id);
        }
        self.remeasure_diff_item(item);
        cx.notify();
    }

    fn submit_inline_comment(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let (Some(wanted), Some(target)) = (self.selected.clone(), self.composer.clone()) else {
            return;
        };
        let body = self.inline_comment.read(cx).value().to_string();
        if body.trim().is_empty() {
            return self.show_toast("A comment is required.", true, cx);
        }
        enum Post {
            Line(NewLineComment),
            Reply { comment_id: u64, body: String },
        }
        let submitted_gen = self.composer_gen;
        let submitted_body = body.clone();
        let (owner, repo, number) = wanted.clone();
        let tools = self.tools.clone();
        let (label, done, post) = match target {
            InlineComposer::NewLine { path, side, line, commit_id } => {
                if !review::is_commit_oid(&commit_id) {
                    return self.show_toast("Missing the commit to comment on.", true, cx);
                }
                let comment = NewLineComment { commit_id, path, line, side, body };
                ("Posting comment…", "Comment posted", Post::Line(comment))
            }
            InlineComposer::Reply { comment_id, .. } => {
                ("Posting reply…", "Reply posted", Post::Reply { comment_id, body })
            }
        };
        self.busy = Some(label);
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    match post {
                        Post::Line(comment) => {
                            review::add_line_comment(&tools, &owner, &repo, number, &comment)
                        }
                        Post::Reply { comment_id, body } => review::reply_to_comment(
                            &tools, &owner, &repo, number, comment_id, &body,
                        ),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                let still_selected = this.selected.as_ref() == Some(&wanted);
                match outcome {
                    Ok(()) => {
                        if still_selected {
                            let same_draft = this.composer_gen == submitted_gen
                                && this.inline_comment.read(cx).value() == submitted_body;
                            if same_draft {
                                let input = this.inline_comment.clone();
                                let _ = this.window.update(cx, |_, window, cx| {
                                    input.update(cx, |input, cx| input.set_value("", window, cx));
                                });
                                this.close_composer(cx);
                            }
                            this.load_threads(cx);
                        }
                        this.show_toast(done, false, cx);
                    }
                    Err(error) => this.show_toast(error, true, cx),
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn show_toast(&mut self, text: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.toast = Some((text.into(), is_error));
        self.toast_count += 1;
        let count = self.toast_count;
        if !is_error {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TOAST_TIME).await;
                let _ = this.update(cx, |this, cx| {
                    if this.toast_count == count {
                        this.toast = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Do something to the chosen pull request, say how it went, and read
    /// it and the lists again.
    fn act(
        &mut self,
        label: &'static str,
        done: impl Into<String>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Tools, &str, &str, u64) -> Result<(), String> + Send + 'static,
    ) {
        let Some((owner, repo, number)) = self.selected.clone().filter(|_| self.busy.is_none())
        else {
            return;
        };
        self.busy = Some(label);
        let (tools, done) = (self.tools.clone(), done.into());
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { work(&tools, &owner, &repo, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                // What was typed is kept until it has really been sent.
                let sent = this.clear_when_done.take();
                match outcome {
                    Ok(()) => {
                        let (comment, reviewer) = (this.comment.clone(), this.reviewer.clone());
                        let _ = this.window.update(cx, |_, window, cx| match sent {
                            Some(Typed::Comment) => {
                                comment.update(cx, |input, cx| input.set_value("", window, cx))
                            }
                            Some(Typed::Reviewer) => {
                                reviewer.update(cx, |input, cx| input.set_value("", window, cx))
                            }
                            None => {}
                        });
                        this.show_toast(done, false, cx)
                    }
                    Err(error) => this.show_toast(error, true, cx),
                }
                this.lists_at = None;
                this.load_lists(cx);
                this.load_detail(cx);
                // A merge or a push changes what the diff is.
                this.diff = None;
                this.threads = None;
                this.thread_cache = None;
                this.diff_list.reset(0);
                if this.page == Page::Changes {
                    this.load_diff(cx);
                    this.load_threads(cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn submit_review(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        let body = self.comment.read(cx).value().to_string();
        if event != ReviewEvent::Approve && body.trim().is_empty() {
            return self.show_toast("A comment is required.", true, cx);
        }
        let done = match event {
            ReviewEvent::Approve => "Approved",
            ReviewEvent::RequestChanges => "Changes requested",
            ReviewEvent::Comment => "Comment posted",
        };
        if self.busy.is_some() || self.selected.is_none() {
            return;
        }
        self.clear_when_done = Some(Typed::Comment);
        self.act("Submitting the review…", done, cx, move |tools, owner, repo, number| {
            review::submit_review(tools, owner, repo, number, event, &body)
        });
    }

    fn add_reviewer(&mut self, cx: &mut Context<Self>) {
        let login = self.reviewer.read(cx).value().trim().to_owned();
        if login.is_empty() {
            return;
        }
        if self.busy.is_some() || self.selected.is_none() {
            return;
        }
        self.clear_when_done = Some(Typed::Reviewer);
        let done = format!("Review requested from {login}");
        self.act("Requesting a review…", done, cx, move |tools, owner, repo, number| {
            review::add_reviewer(tools, owner, repo, number, &login)
        });
    }

    fn confirm_merge(&mut self, method: MergeMethod, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Ok(detail)) = &self.detail else {
            return;
        };
        let (head, name) = (
            detail.head_ref_oid.clone(),
            format!("{}/{}#{}", detail.owner, detail.repo, detail.number),
        );
        let how = match method {
            MergeMethod::Merge => "a merge commit",
            MergeMethod::Squash => "squashing",
            MergeMethod::Rebase => "rebasing",
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Merge {name}?"),
            Some(&format!(
                "“{}” will be merged into {} by {how}.",
                detail.title, detail.base_ref_name
            )),
            &["Merge", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.act("Merging…", "Merged", cx, move |tools, owner, repo, number| {
                    review::merge(tools, owner, repo, number, method, &head)
                });
            });
        })
        .detach();
    }

    // --- Rendering ---

    fn render_lists(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.filter.read(cx).value().to_string();
        let now = now_ms();
        let mut list = div().id("review-lists").flex_1().overflow_y_scroll().pb_2();
        match &self.lists {
            None => {
                list = list.child(
                    div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("Loading…"),
                );
            }
            Some(lists) => {
                if let Some(error) = &lists.error {
                    list = list.child(
                        div()
                            .p_3()
                            .text_size(px(12.))
                            .text_color(theme::red())
                            .child(error.clone()),
                    );
                }
                let groups = [
                    ("Needs my review", &lists.needs_my_review),
                    ("Needs my team's review", &lists.needs_team_review),
                    ("Mine", &lists.authored),
                ];
                for (title, prs) in groups {
                    let shown = review::filter_prs(prs, &query);
                    list =
                        list.child(section(format!("{}  {}", title.to_uppercase(), shown.len())));
                    if shown.is_empty() {
                        list = list.child(
                            div()
                                .px_3()
                                .py_1()
                                .text_size(px(12.))
                                .text_color(theme::overlay())
                                .child("None"),
                        );
                    }
                    for pr in shown {
                        list = list.child(self.pr_row(title, pr, now, cx));
                    }
                }
            }
        }
        div()
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .p_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(&self.filter).appearance(false)),
                    )
                    .child(
                        button("review-refresh", if self.loading_lists { "…" } else { "Refresh" })
                            .on_click(cx.listener(|this, _, _, cx| this.load_lists(cx))),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    fn pr_row(&self, group: &str, pr: &ListedPr, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let named: PrRef = (pr.owner.clone(), pr.repo.clone(), pr.number);
        let selected = self.selected.as_ref() == Some(&named);
        let mut detail = format!("{}/{}#{} · {}", pr.owner, pr.repo, pr.number, pr.author);
        if pr.is_draft {
            detail.push_str(" · draft");
        }
        div()
            .id(SharedString::from(format!("{group}-{}/{}#{}", pr.owner, pr.repo, pr.number)))
            .mx_1()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |row| row.bg(theme::surface1()))
            .hover(|style| style.bg(theme::surface0()))
            .on_click(cx.listener(move |this, _, _, cx| this.select(named.clone(), cx)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().flex_1().truncate().child(pr.title.clone()))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(short_age(&pr.updated_at, now)),
                    ),
            )
            .child(div().truncate().text_size(px(11.)).text_color(theme::overlay()).child(detail))
            .into_any_element()
    }

    fn render_summary(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let mine = detail.viewer_login.as_deref() == Some(detail.author.as_str());
        let open = matches!(detail.state, DetailState::Open | DetailState::Draft);
        let mut body =
            div().id("review-summary").flex_1().overflow_y_scroll().p_4().flex().flex_col().gap_3();

        // Where it is checked out here.
        if let Some(local) = &detail.local {
            let mut asking = None;
            let line = match (&local.worktree_path, local.up_to_date) {
                (Some(_), Some(false)) => {
                    format!("Checked out in {}, behind the pull request", local.repo_name)
                }
                (Some(_), _) => format!("Checked out in {}", local.repo_name),
                (None, _) => {
                    format!("{} is in Tempest; no worktree has this pull request", local.repo_name)
                }
            };
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(12.))
                .text_color(theme::subtext())
                .child(line);
            if let Some(path) = local.worktree_path.clone() {
                let shown = path.clone();
                row = row.child(button("review-worktree", "Go to Worktree").on_click(cx.listener(
                    move |_, _, _, cx| cx.emit(CodeReviewEvent::ShowWorktree(shown.clone())),
                )));
                // An agent can be asked once the work is here to look at.
                let mut ask = div().flex().items_center().gap_2().child(
                    div()
                        .flex_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&self.question).appearance(false)),
                );
                let agents = [
                    ("review-ask-claude", "Ask Claude", PaneTabKind::Claude),
                    ("review-ask-codex", "Ask Codex", PaneTabKind::Codex),
                    ("review-ask-pi", "Ask Pi", PaneTabKind::Pi),
                ];
                for (id, label, kind) in agents {
                    let (worktree, detail) = (path.clone(), detail.clone());
                    ask = ask.child(button(id, label).on_click(cx.listener(
                        move |this, _, window, cx| {
                            let question = this.question.read(cx).value().to_string();
                            this.question.update(cx, |input, cx| input.set_value("", window, cx));
                            cx.emit(CodeReviewEvent::AskAgent {
                                worktree: worktree.clone(),
                                kind,
                                label: format!("PR #{}", detail.number),
                                prompt: review::agent_prompt(&detail, &question),
                            });
                        },
                    )));
                }
                asking = Some(ask);
            } else {
                let (repo_id, number) = (local.repo_id.clone(), detail.number);
                let slug = format!("{}/{}", detail.owner, detail.repo);
                row = row.child(button("review-check-out", "Check Out").on_click(cx.listener(
                    move |_, _, _, cx| {
                        cx.emit(CodeReviewEvent::CheckOut {
                            repo_id: repo_id.clone(),
                            slug: slug.clone(),
                            number,
                        })
                    },
                )));
            }
            body = body.child(row).children(asking);
        }

        // Merge state.
        let merge_note = match detail.mergeable {
            Mergeable::Conflicting => {
                Some(("This branch has conflicts that must be resolved.", theme::red()))
            }
            Mergeable::Unknown if open => {
                Some(("GitHub has not yet said whether this can be merged.", theme::overlay()))
            }
            _ => None,
        };
        if let Some((text, color)) = merge_note {
            body = body.child(div().text_size(px(12.)).text_color(color).child(text));
        }

        // Reviewers
        let mut reviewers =
            div().flex().flex_col().gap_1().child(section("REVIEWERS".into()).px_0());
        if detail.reviewers.is_empty() {
            reviewers = reviewers
                .child(div().text_size(px(12.)).text_color(theme::overlay()).child("No reviewers"));
        }
        for reviewer in &detail.reviewers {
            let (state, color) = match reviewer.state {
                ReviewerState::Requested => ("requested", theme::overlay()),
                ReviewerState::Approved => ("approved", theme::green()),
                ReviewerState::ChangesRequested => ("changes requested", theme::red()),
                ReviewerState::Commented => ("commented", theme::subtext()),
                ReviewerState::Dismissed => ("dismissed", theme::overlay()),
            };
            reviewers = reviewers.child(
                div()
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().child(if reviewer.is_team {
                        format!("{} (team)", reviewer.login)
                    } else {
                        reviewer.login.clone()
                    }))
                    .child(div().text_color(color).child(state)),
            );
        }
        if open {
            reviewers = reviewers.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .w(px(220.))
                            .rounded_sm()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(&self.reviewer).appearance(false)),
                    )
                    .child(
                        button("review-add-reviewer", "Request Review")
                            .on_click(cx.listener(|this, _, _, cx| this.add_reviewer(cx))),
                    ),
            );
        }
        body = body.child(reviewers);

        // Checks
        if !detail.checks.is_empty() {
            let mut checks = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(section(format!("CHECKS  {}", detail.checks.len())).px_0());
            for (index, check) in detail.checks.iter().enumerate() {
                let (mark, color) = check_mark(check.state);
                let mut row = div()
                    .id(index)
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().w(px(12.)).flex_none().text_color(color).child(mark))
                    .child(div().truncate().child(check.name.clone()))
                    .children(
                        check
                            .workflow
                            .clone()
                            .map(|workflow| div().text_color(theme::overlay()).child(workflow)),
                    );
                if let Some(url) = check.url.clone() {
                    row = row.cursor_pointer().on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(CodeReviewEvent::OpenUrl(url.clone()))
                    }));
                }
                checks = checks.child(row);
            }
            body = body.child(checks);
        }

        // Description
        body = body.child(
            div().flex().flex_col().gap_1().child(section("DESCRIPTION".into()).px_0()).child(
                if detail.body.trim().is_empty() {
                    div().text_size(px(12.)).text_color(theme::overlay()).child("No description")
                } else {
                    // Written in markdown, and read as it.
                    div().text_size(px(13.)).child(
                        gpui_kit::component::text::TextView::markdown(
                            "review-description",
                            detail.body.trim().to_owned(),
                        )
                        .selectable(true)
                        .on_link_click(open_safe_markdown_link),
                    )
                },
            ),
        );

        // Review, and for the author, what to do with it.
        if open {
            let review = |id: &'static str, label: &'static str, event: ReviewEvent| {
                button(id, label)
                    .on_click(cx.listener(move |this, _, _, cx| this.submit_review(event, cx)))
            };
            let mut actions = div().flex().flex_wrap().items_center().gap_1();
            if !mine {
                actions = actions
                    .child(review("review-approve", "Approve", ReviewEvent::Approve))
                    .child(review(
                        "review-request-changes",
                        "Request Changes",
                        ReviewEvent::RequestChanges,
                    ));
            }
            actions = actions.child(review("review-comment", "Comment", ReviewEvent::Comment));
            if detail.state == DetailState::Draft && mine {
                actions = actions.child(button("review-ready", "Ready for Review").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.act(
                            "Marking ready…",
                            "Ready for review",
                            cx,
                            |tools, owner, repo, number| {
                                review::mark_ready(tools, owner, repo, number)
                            },
                        )
                    }),
                ));
            }
            if detail.state == DetailState::Open && detail.mergeable != Mergeable::Conflicting {
                for (id, label, method) in [
                    ("review-squash", "Squash and Merge", MergeMethod::Squash),
                    ("review-merge", "Merge", MergeMethod::Merge),
                    ("review-rebase", "Rebase and Merge", MergeMethod::Rebase),
                ] {
                    actions = actions.child(button(id, label).on_click(cx.listener(
                        move |this, _, window, cx| this.confirm_merge(method, window, cx),
                    )));
                }
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("REVIEW".into()).px_0())
                    .child(
                        div()
                            .h(px(90.))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .overflow_hidden()
                            .child(Textarea::new(&self.comment).appearance(false).h(px(90.))),
                    )
                    .child(actions),
            );
        }
        body.into_any_element()
    }

    fn render_changes(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: String, color: Hsla| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let shown = match &self.diff {
            None => return note("Loading the diff…".into(), theme::overlay()),
            Some(Err(error)) => return note(error.clone(), theme::red()),
            Some(Ok(shown)) => shown,
        };
        let threads: Rc<Vec<ReviewThread>> = match &self.threads {
            Some(Ok(threads)) => threads.clone(),
            _ => Rc::new(Vec::new()),
        };
        let cache = self.thread_cache.as_ref();
        let orphaned = cache.map(|c| c.assigned.orphaned.clone()).unwrap_or_default();
        let orphaned_counts = cache.map(|c| c.orphaned_counts).unwrap_or_default();
        if shown.files.is_empty() && orphaned.is_empty() {
            return note("No changes".into(), theme::overlay());
        }
        let showing_orphaned =
            self.showing_orphaned || (shown.files.is_empty() && !orphaned.is_empty());
        let mut files = div()
            .id("review-files")
            .w(px(260.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme::surface0())
            .py_1();
        for (index, file) in shown.files.iter().enumerate() {
            let counts = cache.and_then(|c| c.file_counts.get(index).copied()).unwrap_or_default();
            files = files.child(
                file_row(
                    format!("review-file-{index}"),
                    &file.path,
                    file.status,
                    !showing_orphaned && index == shown.selected,
                )
                .when(counts.total > 0, |row| {
                    let (shown_count, color) = if counts.unresolved > 0 {
                        (counts.unresolved, theme::blue())
                    } else {
                        (counts.total, theme::overlay())
                    };
                    row.child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(10.))
                            .text_color(color)
                            .child(shown_count.to_string()),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_diff_file(index, cx);
                })),
            );
        }
        if !orphaned.is_empty() {
            let (shown_count, color) = if orphaned_counts.unresolved > 0 {
                (orphaned_counts.unresolved, theme::blue())
            } else {
                (orphaned_counts.total, theme::overlay())
            };
            files = files.child(
                div()
                    .id("review-file-orphaned")
                    .debug_selector(|| "review-file-orphaned".to_owned())
                    .mx_1()
                    .px_2()
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .when(showing_orphaned, |row| row.bg(theme::surface1()))
                    .hover(|style| style.bg(theme::surface0()))
                    .on_click(cx.listener(|this, _, _, cx| this.select_orphaned_threads(cx)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme::subtext())
                            .child("Other commented files"),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(10.))
                            .text_color(color)
                            .child(shown_count.to_string()),
                    ),
            );
        }

        let placed: Rc<FileThreads> =
            cache.map(|c| c.placed.clone()).unwrap_or_else(|| Rc::new(FileThreads::default()));

        if showing_orphaned {
            let ctx = DiffRenderContext {
                file_path: Rc::<str>::from(""),
                commit_id: Rc::<str>::from(shown.head_oid.as_str()),
                threads: threads.clone(),
                placed: Rc::new(FileThreads { by_row: Default::default(), unplaced: orphaned }),
                expanded_resolved: self.expanded_resolved.clone(),
                composer: self.composer.clone(),
                inline_comment: self.inline_comment.clone(),
                can_comment: false,
                busy: self.busy.is_some(),
                h_scroll: 0.,
                now: now_ms(),
                view: cx.weak_entity(),
            };
            let mut list_box = div()
                .id("review-orphaned-threads")
                .size_full()
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .flex()
                .flex_col()
                .gap_2();
            for &thread_index in &ctx.placed.unplaced {
                list_box = list_box.child(render_thread_card(thread_index, 0, true, true, &ctx));
            }
            return div()
                .size_full()
                .flex()
                .child(files)
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(
                            div()
                                .h(px(28.))
                                .flex_none()
                                .px_3()
                                .flex()
                                .items_center()
                                .gap_3()
                                .border_b_1()
                                .border_color(theme::surface0())
                                .text_size(px(12.))
                                .child("Comments on files not in the current diff"),
                        )
                        .child(div().flex_1().overflow_hidden().child(list_box)),
                )
                .into_any_element();
        }

        let selected = shown.selected.min(shown.files.len() - 1);
        let file = &shown.files[selected];
        let file_counts =
            cache.and_then(|c| c.file_counts.get(selected).copied()).unwrap_or_default();
        let detail_matches_diff = match &self.detail {
            Some(Ok(detail)) if !detail.head_ref_oid.is_empty() => {
                detail.head_ref_oid == shown.head_oid
            }
            _ => true,
        };
        let can_comment = review::is_commit_oid(&shown.head_oid) && detail_matches_diff;
        let ctx = DiffRenderContext {
            file_path: Rc::<str>::from(file.path.as_str()),
            commit_id: Rc::<str>::from(shown.head_oid.as_str()),
            threads: threads.clone(),
            placed: placed.clone(),
            expanded_resolved: self.expanded_resolved.clone(),
            composer: self.composer.clone(),
            inline_comment: self.inline_comment.clone(),
            can_comment,
            busy: self.busy.is_some(),
            h_scroll: shown.scroll.offset(),
            now: now_ms(),
            view: cx.weak_entity(),
        };
        let body: AnyElement = if file.binary || file.rows.is_empty() {
            let empty_note = if file.binary { "Binary file" } else { "No lines changed" };
            if placed.unplaced.is_empty() {
                note(empty_note.into(), theme::overlay())
            } else {
                div()
                    .id("review-zero-hunk-threads")
                    .size_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(render_unplaced_threads(&ctx))
                    .child(
                        div()
                            .p_4()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child(empty_note),
                    )
                    .into_any_element()
            }
        } else if let Some(prepared) = shown.prepared.get(selected).and_then(Option::as_ref) {
            let mut diff_list = if self.side_by_side {
                let pairs = prepared.pairs.clone();
                list(self.diff_list.clone(), move |item_index, _, _| {
                    if item_index == 0 {
                        return render_unplaced_threads(&ctx);
                    }
                    let row_index = item_index - 1;
                    let Some(pair) = pairs.get(row_index) else {
                        return div().into_any_element();
                    };
                    render_split_item(item_index, row_index, pair, &ctx)
                })
            } else {
                let rows = prepared.rows.clone();
                list(self.diff_list.clone(), move |item_index, _, _| {
                    if item_index == 0 {
                        return render_unplaced_threads(&ctx);
                    }
                    let row_index = item_index - 1;
                    let Some(row) = rows.get(row_index) else {
                        return div().into_any_element();
                    };
                    render_unified_item(item_index, row_index, row, &ctx)
                })
            }
            .size_full();
            // Horizontal scroll belongs to the diff viewer; keep the list strictly vertical.
            diff_list.style().restrict_scroll_to_axis = Some(true);
            wrap_diff_h_scroll(
                diff_list.into_any_element(),
                shown.scroll.clone(),
                prepared.max_cols,
                self.side_by_side,
                if self.side_by_side { 44. } else { 22. },
            )
        } else {
            note("Loading…".into(), theme::overlay())
        };
        let mut title = file.path.clone();
        if let Some(old) = &file.old_path {
            title = format!("{old} → {title}");
        }
        let thread_summary = match &self.threads {
            Some(Err(_)) => Some(("Comments failed to load".to_owned(), theme::red(), true)),
            Some(Ok(_)) if file_counts.total > 0 => {
                let word = if file_counts.total == 1 { "thread" } else { "threads" };
                let label = if file_counts.unresolved > 0
                    && file_counts.unresolved < file_counts.total
                {
                    format!("{} unresolved / {} {word}", file_counts.unresolved, file_counts.total)
                } else {
                    format!("{} {word}", file_counts.total)
                };
                let color =
                    if file_counts.unresolved > 0 { theme::blue() } else { theme::overlay() };
                Some((label, color, false))
            }
            _ => None,
        };
        div()
            .size_full()
            .flex()
            .child(files)
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .h(px(28.))
                            .flex_none()
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .border_b_1()
                            .border_color(theme::surface0())
                            .text_size(px(12.))
                            .child(div().truncate().child(title))
                            .child(
                                div()
                                    .text_color(theme::green())
                                    .child(format!("+{}", file.additions)),
                            )
                            .child(
                                div()
                                    .text_color(theme::red())
                                    .child(format!("−{}", file.deletions)),
                            )
                            .children(thread_summary.map(|(text, color, retry)| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(11.))
                                    .text_color(color)
                                    .child(text)
                                    .when(retry, |row| {
                                        row.child(button("review-threads-retry", "Retry").on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.load_threads(cx);
                                            }),
                                        ))
                                    })
                            }))
                            .child(div().flex_1())
                            .child(
                                button(
                                    "review-diff-layout",
                                    if self.side_by_side { "Unified" } else { "Split" },
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.toggle_diff_layout(cx);
                                    },
                                )),
                            ),
                    )
                    .child(div().flex_1().overflow_hidden().child(body)),
            )
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: String, color: Hsla| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let detail = match (&self.selected, &self.detail) {
            (None, _) => return note("Select a pull request".into(), theme::overlay()),
            (Some(_), None) => return note("Loading…".into(), theme::overlay()),
            (Some(_), Some(Err(error))) => return note(error.clone(), theme::red()),
            (Some(_), Some(Ok(detail))) => detail,
        };
        let (state, color) = state_label(detail.state);
        let url = detail.url.clone();
        let page = |id: &'static str, label: String, page: Page| {
            let on = self.page == page;
            button(id, label)
                .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                .on_click(cx.listener(move |this, _, _, cx| this.show_page(page, cx)))
        };
        let header = div()
            .flex_none()
            .px_4()
            .pt_3()
            .pb_2()
            .flex()
            .flex_col()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().truncate().text_size(px(15.)).child(detail.title.clone()))
                    .children(self.busy.map(|busy| {
                        div().text_size(px(12.)).text_color(theme::overlay()).child(busy)
                    }))
                    .child(button("review-open", "Open in Browser").on_click(cx.listener(
                        move |_, _, _, cx| cx.emit(CodeReviewEvent::OpenUrl(url.clone())),
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().text_color(color).child(state))
                    .child(div().text_color(theme::subtext()).child(format!(
                        "{}/{}#{} · {} wants to merge {} into {}",
                        detail.owner,
                        detail.repo,
                        detail.number,
                        detail.author,
                        detail.head_ref_name,
                        detail.base_ref_name
                    )))
                    .children(detail.labels.iter().map(|(name, _)| {
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(name.clone())
                    })),
            )
            .child(
                div()
                    .pt_1()
                    .flex()
                    .gap_1()
                    .child(page("review-page-summary", "Summary".into(), Page::Summary))
                    .child(page(
                        "review-page-changes",
                        format!(
                            "Changes  {} files  +{} −{}",
                            detail.changed_files, detail.additions, detail.deletions
                        ),
                        Page::Changes,
                    )),
            );
        let body = match self.page {
            Page::Summary => self.render_summary(detail, cx),
            Page::Changes => self.render_changes(cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().overflow_hidden().child(body))
            .into_any_element()
    }
}

impl Render for CodeReviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_light = theme::is_light();
        if self.theme_light != is_light {
            self.theme_light = is_light;
            if let Some(Ok(shown)) = &mut self.diff {
                shown.prepared.fill(None);
                let selected = shown.selected;
                self.prepare_diff_file(selected, cx);
            }
        }
        let expected = self.diff_item_count();
        if self.diff_list.item_count() != expected {
            self.diff_list.reset(expected);
        }
        if self.page == Page::Changes {
            self.ensure_thread_cache();
        }
        div()
            .relative()
            .size_full()
            .flex()
            .bg(theme::base())
            .child(self.render_lists(cx))
            .child(div().flex_1().h_full().overflow_hidden().child(self.render_detail(cx)))
            .children(self.toast.clone().map(|(text, is_error)| {
                div()
                    .id("review-toast")
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .max_w(px(480.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(if is_error { theme::red() } else { theme::surface1() })
                    .bg(theme::surface0())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toast = None;
                        cx.notify();
                    }))
                    .child(text)
            }))
    }
}

/// Everything the virtualized diff list closure needs to draw rows, inline
/// review threads, and the inline comment/reply composer.
struct DiffRenderContext {
    file_path: Rc<str>,
    commit_id: Rc<str>,
    threads: Rc<Vec<ReviewThread>>,
    placed: Rc<FileThreads>,
    expanded_resolved: Rc<HashSet<String>>,
    composer: Option<InlineComposer>,
    inline_comment: Entity<TextareaState>,
    can_comment: bool,
    busy: bool,
    h_scroll: f32,
    now: u64,
    view: WeakEntity<CodeReviewView>,
}

fn gutter_spacer(gap: bool) -> gpui_kit::Div {
    div().w(px(22.)).h(px(18.)).flex_none().when(gap, |spacer| spacer.bg(theme::surface0()))
}

fn comment_gutter_button(
    id: String,
    target: InlineComposer,
    item_index: usize,
    active: bool,
    view: WeakEntity<CodeReviewView>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let selector = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector.clone())
        .w(px(22.))
        .h(px(18.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(if active { theme::blue() } else { theme::overlay() })
        .when(active, |btn| btn.bg(theme::surface0()))
        .hover(|style| style.bg(theme::surface0()).text_color(theme::blue()))
        .on_click(move |_, window, cx| {
            let target = target.clone();
            let _ = view.update(cx, |this, cx| this.open_composer(target, item_index, window, cx));
        })
        .child("+")
}

fn render_unplaced_threads(ctx: &DiffRenderContext) -> AnyElement {
    if ctx.placed.unplaced.is_empty() {
        return div().into_any_element();
    }
    let mut box_div = div()
        .w_full()
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .border_b_1()
        .border_color(theme::surface0())
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child("Comments outside current diff hunks"),
        );
    for &thread_index in &ctx.placed.unplaced {
        box_div = box_div.child(render_thread_card(thread_index, 0, true, false, ctx));
    }
    box_div.into_any_element()
}

fn render_unified_item(
    item_index: usize,
    row_index: usize,
    row: &PreparedRow,
    ctx: &DiffRenderContext,
) -> AnyElement {
    let target = review::comment_target_for_line(row.kind, row.old_line, row.new_line);
    let active_composer = target.and_then(|(side, line)| {
        let wanted = InlineComposer::NewLine {
            path: ctx.file_path.to_string(),
            side,
            line,
            commit_id: ctx.commit_id.to_string(),
        };
        (ctx.composer.as_ref() == Some(&wanted)).then_some((side, line))
    });
    let gutter: AnyElement = match target {
        Some((side, line)) if ctx.can_comment => comment_gutter_button(
            format!("review-add-{row_index}-{}", side.as_str()),
            InlineComposer::NewLine {
                path: ctx.file_path.to_string(),
                side,
                line,
                commit_id: ctx.commit_id.to_string(),
            },
            item_index,
            active_composer.is_some(),
            ctx.view.clone(),
        )
        .into_any_element(),
        _ => gutter_spacer(row.kind == RowKind::Gap).into_any_element(),
    };
    let line_bar = div().w_full().flex().items_center().child(gutter).child(
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .font_family("Menlo")
            .child(unified_row(row, ctx.h_scroll)),
    );
    let attached = ctx.placed.by_row.get(&row_index);
    if attached.is_none() && active_composer.is_none() {
        return line_bar.into_any_element();
    }
    let mut column = div().w_full().flex().flex_col().child(line_bar);
    if let Some(indices) = attached {
        for &thread_index in indices {
            column = column.child(render_thread_card(thread_index, item_index, false, false, ctx));
        }
    }
    if let Some((side, line)) = active_composer {
        column = column.child(render_inline_composer(
            format!("review-composer-{row_index}-{}", side.as_str()),
            format!("Comment on {}line {line}", if side == DiffSide::Left { "old " } else { "" }),
            "Comment",
            ctx,
        ));
    }
    column.into_any_element()
}

fn render_split_item(
    item_index: usize,
    row_index: usize,
    pair: &(Option<PreparedRow>, Option<PreparedRow>),
    ctx: &DiffRenderContext,
) -> AnyElement {
    // Match GitHub's posting rule: LEFT is for removed lines; context and
    // added lines are commented on RIGHT with the new-side line number.
    let left_line = pair
        .0
        .as_ref()
        .filter(|row| row.kind == RowKind::Removed)
        .and_then(|row| row.old_line.map(|n| n as u64));
    let right_line = pair
        .1
        .as_ref()
        .filter(|row| row.kind != RowKind::Gap)
        .and_then(|row| row.new_line.map(|n| n as u64));
    let is_gap = pair.0.as_ref().is_some_and(|row| row.kind == RowKind::Gap);
    let matches_composer = |side: DiffSide, line: Option<u64>| {
        let line = line?;
        let wanted = InlineComposer::NewLine {
            path: ctx.file_path.to_string(),
            side,
            line,
            commit_id: ctx.commit_id.to_string(),
        };
        (ctx.composer.as_ref() == Some(&wanted)).then_some((side, line))
    };
    let left_active = matches_composer(DiffSide::Left, left_line);
    let right_active = matches_composer(DiffSide::Right, right_line);
    let left_gutter: AnyElement = match left_line {
        Some(line) if ctx.can_comment => comment_gutter_button(
            format!("review-add-{row_index}-LEFT"),
            InlineComposer::NewLine {
                path: ctx.file_path.to_string(),
                side: DiffSide::Left,
                line,
                commit_id: ctx.commit_id.to_string(),
            },
            item_index,
            left_active.is_some(),
            ctx.view.clone(),
        )
        .into_any_element(),
        _ => gutter_spacer(is_gap).into_any_element(),
    };
    let right_gutter: AnyElement = match right_line {
        Some(line) if ctx.can_comment => comment_gutter_button(
            format!("review-add-{row_index}-RIGHT"),
            InlineComposer::NewLine {
                path: ctx.file_path.to_string(),
                side: DiffSide::Right,
                line,
                commit_id: ctx.commit_id.to_string(),
            },
            item_index,
            right_active.is_some(),
            ctx.view.clone(),
        )
        .into_any_element(),
        _ => gutter_spacer(is_gap).into_any_element(),
    };
    let line_bar = div()
        .w_full()
        .flex()
        .items_center()
        .child(left_gutter)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .font_family("Menlo")
                .child(split_row(pair, ctx.h_scroll)),
        )
        .child(right_gutter);
    let attached = ctx.placed.by_row.get(&row_index);
    let active_composer = left_active.or(right_active);
    if attached.is_none() && active_composer.is_none() {
        return line_bar.into_any_element();
    }
    let mut column = div().w_full().flex().flex_col().child(line_bar);
    if let Some(indices) = attached {
        for &thread_index in indices {
            column = column.child(render_thread_card(thread_index, item_index, false, false, ctx));
        }
    }
    if let Some((side, line)) = active_composer {
        column = column.child(render_inline_composer(
            format!("review-composer-{row_index}-{}", side.as_str()),
            format!("Comment on {}line {line}", if side == DiffSide::Left { "old " } else { "" }),
            "Comment",
            ctx,
        ));
    }
    column.into_any_element()
}

fn render_thread_card(
    thread_index: usize,
    item_index: usize,
    show_location: bool,
    show_path: bool,
    ctx: &DiffRenderContext,
) -> AnyElement {
    let Some(thread) = ctx.threads.get(thread_index) else {
        return div().into_any_element();
    };
    let thread_id = thread.id.clone();
    let expanded = !thread.is_resolved || ctx.expanded_resolved.contains(&thread.id);
    if !expanded {
        let first_author = thread
            .comments
            .first()
            .map(|c| c.author.as_str())
            .filter(|a| !a.is_empty())
            .unwrap_or("someone");
        let count = thread.comments.len();
        let prefix = if show_path { format!("{} · ", thread.path) } else { String::new() };
        let summary = format!(
            "{prefix}Resolved · {first_author} · {count} comment{}",
            if count == 1 { "" } else { "s" }
        );
        let view = ctx.view.clone();
        let selector = format!("review-thread-collapsed-{thread_index}");
        let toggle_id = selector.clone();
        return div()
            .id(SharedString::from(toggle_id))
            .debug_selector(move || selector.clone())
            .ml(px(26.))
            .mr_4()
            .my_1()
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(theme::overlay())
            .hover(|style| style.bg(theme::surface0()).text_color(theme::subtext()))
            .on_click(move |_, _, cx| {
                let id = thread_id.clone();
                let _ = view.update(cx, |this, cx| this.toggle_resolved(id, item_index, cx));
            })
            .child(summary)
            .child("Show")
            .into_any_element();
    }

    let card_selector = format!("review-thread-{thread_index}");
    let mut card = div()
        .id(SharedString::from(card_selector.clone()))
        .debug_selector(move || card_selector.clone())
        .ml(px(26.))
        .mr_4()
        .my_1()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .bg(theme::mantle())
        .flex()
        .flex_col()
        .overflow_hidden();

    let show_header = show_location
        || show_path
        || thread.is_resolved
        || thread.is_outdated
        || thread.side == DiffSide::Left;
    if show_header {
        let mut header = div()
            .px_3()
            .py_1()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(theme::surface0())
            .bg(theme::crust())
            .text_size(px(11.));
        if show_path {
            header = header.child(div().text_color(theme::text()).child(thread.path.clone()));
        }
        if let Some(line) = thread.display_line() {
            let label = match thread.side {
                DiffSide::Left => format!("Old line {line}"),
                DiffSide::Right => format!("Line {line}"),
            };
            header = header.child(div().text_color(theme::subtext()).child(label));
        }
        if thread.is_outdated {
            header = header.child(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(theme::surface0())
                    .text_color(theme::yellow())
                    .child("Outdated"),
            );
        }
        if thread.is_resolved {
            let view = ctx.view.clone();
            let toggle_id = thread_id.clone();
            header = header
                .child(
                    div()
                        .px_1()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_color(theme::green())
                        .child("Resolved"),
                )
                .child(div().flex_1())
                .child(button(format!("review-thread-hide-{thread_index}"), "Hide").on_click(
                    move |_, _, cx| {
                        let id = toggle_id.clone();
                        let _ =
                            view.update(cx, |this, cx| this.toggle_resolved(id, item_index, cx));
                    },
                ));
        }
        card = card.child(header);
    }

    for (comment_index, comment) in thread.comments.iter().enumerate() {
        let author = if comment.author.is_empty() { "unknown" } else { comment.author.as_str() };
        let age = short_age(&comment.created_at, ctx.now);
        let mut entry = div()
            .px_3()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .when(comment_index > 0, |entry| entry.border_t_1().border_color(theme::surface0()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .child(div().text_color(theme::text()).child(author.to_owned()))
                    .when(!age.is_empty(), |meta| {
                        meta.child(div().text_color(theme::overlay()).child(age))
                    }),
            );
        if comment.body.trim().is_empty() {
            entry =
                entry.child(div().text_size(px(12.)).text_color(theme::overlay()).child("No text"));
        } else {
            entry = entry.child(
                div().text_size(px(12.)).child(
                    gpui_kit::component::text::TextView::markdown(
                        SharedString::from(format!(
                            "review-comment-{thread_index}-{comment_index}"
                        )),
                        comment.body.trim().to_owned(),
                    )
                    .selectable(true)
                    .on_link_click(open_safe_markdown_link),
                ),
            );
        }
        card = card.child(entry);
    }

    let replying = matches!(
        &ctx.composer,
        Some(InlineComposer::Reply { thread_id: active, .. }) if active == &thread.id
    );
    if replying {
        card = card.child(div().border_t_1().border_color(theme::surface0()).p_2().child(
            render_inline_composer_inner(
                format!("review-reply-composer-{thread_index}"),
                "Reply to thread".into(),
                "Reply",
                ctx,
            ),
        ));
    } else if let Some(comment_id) = thread.reply_to_id() {
        let view = ctx.view.clone();
        let selector = format!("review-reply-{thread_index}");
        let btn_id = selector.clone();
        card = card.child(
            div().px_3().py_1p5().border_t_1().border_color(theme::surface0()).flex().child(
                button(btn_id, "Reply").debug_selector(move || selector.clone()).on_click(
                    move |_, window, cx| {
                        let target =
                            InlineComposer::Reply { thread_id: thread_id.clone(), comment_id };
                        let _ = view.update(cx, |this, cx| {
                            this.open_composer(target, item_index, window, cx)
                        });
                    },
                ),
            ),
        );
    }

    card.into_any_element()
}

fn render_inline_composer(
    id: String,
    heading: String,
    submit_label: &'static str,
    ctx: &DiffRenderContext,
) -> AnyElement {
    div()
        .ml(px(26.))
        .mr_4()
        .my_1()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(theme::blue())
        .bg(theme::mantle())
        .child(render_inline_composer_inner(id, heading, submit_label, ctx))
        .into_any_element()
}

fn render_inline_composer_inner(
    id: String,
    heading: String,
    submit_label: &'static str,
    ctx: &DiffRenderContext,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let view_keys = ctx.view.clone();
    let view_cancel = ctx.view.clone();
    let view_submit = ctx.view.clone();
    let submit_id = format!("{id}-submit");
    let submit_selector = submit_id.clone();
    let cancel_id = format!("{id}-cancel");
    let cancel_selector = cancel_id.clone();
    let composer_selector = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || composer_selector.clone())
        .flex()
        .flex_col()
        .gap_2()
        .on_key_down(move |event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                let _ = view_keys.update(cx, |this, cx| this.close_composer(cx));
                cx.stop_propagation();
            } else if event.keystroke.key == "enter"
                && (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
            {
                let _ = view_keys.update(cx, |this, cx| this.submit_inline_comment(cx));
                cx.stop_propagation();
            }
        })
        .child(div().text_size(px(11.)).text_color(theme::subtext()).child(heading))
        .child(
            div()
                .h(px(72.))
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .bg(theme::base())
                .overflow_hidden()
                .child(Textarea::new(&ctx.inline_comment).appearance(false).h(px(72.))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .child(
                    button(cancel_id, "Cancel")
                        .debug_selector(move || cancel_selector.clone())
                        .on_click(move |_, _, cx| {
                            let _ = view_cancel.update(cx, |this, cx| this.close_composer(cx));
                        }),
                )
                .child(
                    button(submit_id, if ctx.busy { "Posting…" } else { submit_label })
                        .debug_selector(move || submit_selector.clone())
                        .when(!ctx.busy, |btn| btn.bg(theme::surface1()).text_color(theme::text()))
                        .on_click(move |_, _, cx| {
                            let _ =
                                view_submit.update(cx, |this, cx| this.submit_inline_comment(cx));
                        }),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Focusable;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn ages_are_short() {
        let now = 1_767_323_045_000; // 2026-01-02T03:04:05Z
        assert_eq!(short_age("2026-01-02T03:03:35Z", now), "now");
        assert_eq!(short_age("2026-01-02T01:04:05Z", now), "2h");
        assert_eq!(short_age("2025-12-26T03:04:05Z", now), "7d");
        assert_eq!(short_age("", now), "");
    }

    #[test]
    fn safe_http_url_allows_only_http_and_https() {
        assert_eq!(safe_http_url("https://github.com/o/r"), Some("https://github.com/o/r"));
        assert_eq!(
            safe_http_url("  http://example.com/path?a=1  "),
            Some("http://example.com/path?a=1")
        );
        assert_eq!(safe_http_url("HTTPS://Example.COM/ok"), Some("HTTPS://Example.COM/ok"));
        assert_eq!(safe_http_url("file:///etc/passwd"), None);
        assert_eq!(safe_http_url("javascript:alert(1)"), None);
        assert_eq!(safe_http_url("ssh://git@github.com/o/r"), None);
        assert_eq!(safe_http_url("https://"), None);
        assert_eq!(safe_http_url("https:///no-host"), None);
        assert_eq!(safe_http_url("https://example.com/a\nb"), None);
        assert_eq!(safe_http_url("/relative/path"), None);
    }

    #[gpui_kit::test]
    fn code_review_diff_colours_patches_and_scrolls_horizontally(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point};
        use tempest_core::config::PathResolver;
        use tempest_core::vcs::Tool;

        cx.update(gpui_kit::init);
        let resolver = PathResolver::default();
        let tools = Tools {
            git: Tool::new("git", Some("/nonexistent/git".into()), resolver.clone()),
            jj: Tool::new("jj", Some("/nonexistent/jj".into()), resolver.clone()),
            gh: Tool::new("gh", Some("/nonexistent/gh".into()), resolver),
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| CodeReviewView::new(tools, Vec::new(), window, cx));
        cx.run_until_parked();

        let long_pad = "z".repeat(260);
        let patch = format!(
            "diff --git a/src/a.rs b/src/a.rs\n\
             --- a/src/a.rs\n\
             +++ b/src/a.rs\n\
             @@ -1,3 +1,3 @@\n\
             \x20fn alpha() {{\n\
             -    let old_name = \"{long_pad}\";\n\
             +    let new_name = \"{long_pad}\";\n\
             \x20}}\n\
             diff --git a/src/b.rs b/src/b.rs\n\
             --- a/src/b.rs\n\
             +++ b/src/b.rs\n\
             @@ -5,2 +5,2 @@\n\
             -fn beta(x: i32) {{}}\n\
             +fn beta(y: i32) {{}}\n"
        );
        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(&patch).into_iter().map(Arc::new).collect();
        let first_prepared: PreparedDiff = prepare_patch_diff(
            &files[0].path,
            files[0].old_path.as_deref(),
            &files[0].rows,
            theme::is_light(),
        )
        .into();
        let prepared = vec![Some(first_prepared), None];

        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 1));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 1,
                title: "Test PR".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/1".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "feat".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "abc".into(),
                is_cross_repository: false,
                additions: 2,
                deletions: 2,
                changed_files: 2,
                mergeable: Mergeable::Mergeable,
                review_decision: None,
                reviewers: Vec::new(),
                checks: Vec::new(),
                labels: Vec::new(),
                viewer_login: None,
                local: None,
            }));
            view.page = Page::Changes;
            view.diff = Some(Ok(ShownDiff {
                head_oid: "abc".into(),
                files,
                selected: 0,
                prepared,
                scroll: DiffScroll::default(),
            }));
            cx.notify();
        });
        cx.run_until_parked();

        // File 0 overflows horizontally and scrolls on horizontal wheel.
        let body = cx.debug_bounds("diff-body").expect("code review diff body drawn");
        assert!(cx.debug_bounds("diff-h-scrollbar").is_some());
        cx.simulate_event(ScrollEvent {
            position: body.center(),
            delta: ScrollDelta::Pixels(point(px(-150.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap().as_ref().unwrap();
            assert!(shown.scroll.offset() > 100.);
            assert!(shown.prepared[0].is_some());
            assert!(shown.prepared[1].is_none());
        });

        // Selecting file 1 resets horizontal scroll and prepares its patch off the main thread.
        view.update(cx, |view, cx| view.select_diff_file(1, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(shown.selected, 1);
            assert_eq!(shown.scroll.offset(), 0.);
            let second = shown.prepared[1].as_ref().expect("second file's patch prepared");
            assert!(!second.is_light);
            assert!(second.rows.iter().any(|r| !r.runs.is_empty()));
        });

        // A theme mismatch (cached light colours while dark is active) invalidates
        // all cached slots and re-prepares the selected file off the main thread.
        view.update(cx, |view, cx| {
            view.theme_light = true;
            if let Some(Ok(shown)) = &mut view.diff {
                if let Some(slot) = shown.prepared[0].as_mut() {
                    slot.is_light = true;
                }
                if let Some(slot) = shown.prepared[1].as_mut() {
                    slot.is_light = true;
                }
            }
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap().as_ref().unwrap();
            assert!(!view.theme_light);
            assert!(shown.prepared[0].is_none(), "stale light cache invalidated");
            assert!(shown.prepared[1].as_ref().is_some_and(|p| !p.is_light));
        });
    }

    fn eventually(
        cx: &mut gpui_kit::VisualTestContext,
        what: &str,
        mut ready: impl FnMut(&mut gpui_kit::VisualTestContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for: {what}");
    }

    /// A stand-in `gh` script that serves one PR's detail, diff and review
    /// threads, and logs posted line comments and replies to disk.
    struct FakeGh {
        dir: tempfile::TempDir,
        tools: Tools,
    }

    impl FakeGh {
        fn new(fail_posts: bool) -> Self {
            Self::with_options(fail_posts, 0)
        }

        fn with_post_delay_ms(delay_ms: u64) -> Self {
            Self::with_options(false, delay_ms)
        }

        fn with_options(fail_posts: bool, delay_ms: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let threads_file = root.join("threads.json");
            let post_log = root.join("post.log");
            let initial_threads = serde_json::json!({
                "data": {
                    "repository": {
                        "pullRequest": {
                            "reviewThreads": {
                                "nodes": [
                                    {
                                        "id": "PRRT_open",
                                        "path": "src/a.rs",
                                        "line": 2,
                                        "originalLine": 2,
                                        "diffSide": "RIGHT",
                                        "isResolved": false,
                                        "isOutdated": false,
                                        "comments": {
                                            "nodes": [
                                                {
                                                    "id": "PRRC_1",
                                                    "databaseId": 101,
                                                    "author": {"login": "ann"},
                                                    "body": "Please double check this",
                                                    "createdAt": "2026-01-01T00:00:00Z",
                                                    "url": "https://github.com/o/r/pull/7#discussion_r101"
                                                }
                                            ]
                                        }
                                    },
                                    {
                                        "id": "PRRT_resolved",
                                        "path": "src/a.rs",
                                        "line": 1,
                                        "originalLine": 1,
                                        "diffSide": "RIGHT",
                                        "isResolved": true,
                                        "isOutdated": false,
                                        "comments": {
                                            "nodes": [
                                                {
                                                    "id": "PRRC_2",
                                                    "databaseId": 102,
                                                    "author": {"login": "bob"},
                                                    "body": "Already fixed",
                                                    "createdAt": "2026-01-01T00:00:00Z",
                                                    "url": ""
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            });
            std::fs::write(&threads_file, initial_threads.to_string()).unwrap();

            let detail = serde_json::json!({
                "number": 7,
                "title": "Fix it",
                "body": "Body",
                "url": "https://github.com/o/r/pull/7",
                "state": "OPEN",
                "isDraft": false,
                "author": {"login": "ann"},
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z",
                "headRefName": "fix-it",
                "baseRefName": "main",
                "headRefOid": "0123456789abcdef0123",
                "isCrossRepository": false,
                "additions": 1,
                "deletions": 1,
                "changedFiles": 1,
                "mergeable": "MERGEABLE",
                "reviewDecision": null,
                "reviewRequests": [],
                "latestReviews": [],
                "statusCheckRollup": [],
                "labels": []
            });
            let detail_file = root.join("detail.json");
            std::fs::write(&detail_file, detail.to_string()).unwrap();

            let diff_file = root.join("pr.diff");
            std::fs::write(
                &diff_file,
                "diff --git a/src/a.rs b/src/a.rs\n\
                 --- a/src/a.rs\n\
                 +++ b/src/a.rs\n\
                 @@ -1,3 +1,3 @@\n\
                  one\n\
                 -two\n\
                 +TWO\n\
                  three\n",
            )
            .unwrap();

            let delay = if delay_ms > 0 {
                format!("sleep {:0.3}\n", delay_ms as f64 / 1000.0)
            } else {
                String::new()
            };
            let post_behavior = if fail_posts {
                format!("{delay}echo 'GitHub refused the comment' >&2; exit 1")
            } else {
                format!(
                    "{delay}printf '%s\\n' \"$2\" > '{}'\ncat >> '{}'\necho '{{}}'",
                    post_log.display(),
                    post_log.display()
                )
            };

            let script = format!(
                "#!/bin/sh\n\
                 case \"$1 $2\" in\n\
                   'search prs') echo '[]' ;;\n\
                   'pr view') cat '{}' ;;\n\
                   'pr diff') cat '{}' ;;\n\
                   'api user') echo 'me' ;;\n\
                   'api graphql') cat '{}' ;;\n\
                   api\\ repos/*/pulls/*/comments*) {post_behavior} ;;\n\
                   *) echo \"unexpected: $*\" >&2; exit 1 ;;\n\
                 esac\n",
                detail_file.display(),
                diff_file.display(),
                threads_file.display(),
            );
            let gh = root.join("gh");
            std::fs::write(&gh, script).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let config = tempest_core::config::AppConfig {
                gh_path: Some(gh.to_string_lossy().into_owned()),
                ..Default::default()
            };
            let tools = Tools::new(&config, &tempest_core::config::PathResolver::default());
            Self { dir, tools }
        }

        fn post_log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("post.log")).unwrap_or_default()
        }
    }

    #[gpui_kit::test]
    fn changes_view_shows_threads_and_posts_line_comments_and_replies(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "detail, diff and threads load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_)))
                    && matches!(view.diff, Some(Ok(_)))
                    && matches!(view.threads, Some(Ok(_)))
            })
        });

        // Open thread is shown in full; resolved thread starts collapsed.
        assert!(cx.debug_bounds("review-thread-0").is_some());
        assert!(cx.debug_bounds("review-thread-collapsed-1").is_some());
        assert!(cx.debug_bounds("review-thread-1").is_none());

        // Clicking the collapsed bar opens the resolved thread.
        let collapsed = cx.debug_bounds("review-thread-collapsed-1").unwrap().center();
        cx.simulate_click(collapsed, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-thread-1").is_some());

        // Clicking Reply opens the inline reply composer and posts to /replies.
        let reply_btn = cx.debug_bounds("review-reply-0").unwrap().center();
        cx.simulate_click(reply_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-reply-composer-0").is_some());
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("@ann checked and fixed", window, cx));
        });
        let submit_reply = cx.debug_bounds("review-reply-composer-0-submit").unwrap().center();
        cx.simulate_click(submit_reply, gpui_kit::Modifiers::default());
        eventually(cx, "reply posts and clears composer", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.composer.is_none())
        });
        let log = gh.post_log();
        assert!(log.starts_with("repos/o/r/pulls/7/comments/101/replies\n"), "{log}");
        assert!(log.contains("@ann checked and fixed"), "{log}");
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.toast.as_ref().map(|(t, e)| (t.as_str(), *e)),
                Some(("Reply posted", false))
            );
        });

        // Clicking `+` on a removed line (row 2, LEFT side) posts a LEFT line comment.
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        cx.simulate_click(add_left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-composer-2-LEFT").is_some());
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Why remove this?", window, cx));
        });
        let submit_comment = cx.debug_bounds("review-composer-2-LEFT-submit").unwrap().center();
        cx.simulate_click(submit_comment, gpui_kit::Modifiers::default());
        eventually(cx, "line comment posts and clears composer", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.composer.is_none())
        });
        let log = gh.post_log();
        let (endpoint, body) = log.split_once('\n').unwrap();
        assert_eq!(endpoint, "repos/o/r/pulls/7/comments");
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "body": "Why remove this?",
                "commit_id": "0123456789abcdef0123",
                "path": "src/a.rs",
                "line": 2,
                "side": "LEFT",
            })
        );
    }

    #[gpui_kit::test]
    fn failed_inline_comment_keeps_the_draft_and_shows_the_error(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(true);
        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "detail and diff load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_))) && matches!(view.diff, Some(Ok(_)))
            })
        });

        let add_right = cx.debug_bounds("review-add-3-RIGHT").unwrap().center();
        cx.simulate_click(add_right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Keep this text", window, cx));
        });
        let submit = cx.debug_bounds("review-composer-3-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, gpui_kit::Modifiers::default());
        eventually(cx, "error toast appears", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.toast.is_some())
        });
        view.read_with(cx, |view, cx| {
            let (text, is_error) = view.toast.as_ref().expect("error toast");
            assert!(is_error);
            assert!(text.contains("GitHub refused the comment"), "{text}");
            assert!(view.composer.is_some(), "composer stays open on failure");
            assert_eq!(view.inline_comment.read(cx).value(), "Keep this text");
        });

        // Cancel closes the composer cleanly.
        let cancel = cx.debug_bounds("review-composer-3-RIGHT-cancel").unwrap().center();
        cx.simulate_click(cancel, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.composer.is_none()));
    }

    #[gpui_kit::test]
    fn split_view_and_outdated_threads_can_be_viewed_and_commented(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        // Add an outdated thread so slot 0 renders it too.
        let threads_path = gh.dir.path().join("threads.json");
        let mut threads_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&threads_path).unwrap()).unwrap();
        threads_json["data"]["repository"]["pullRequest"]["reviewThreads"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": "PRRT_outdated",
                "path": "src/a.rs",
                "line": null,
                "originalLine": 9,
                "diffSide": "RIGHT",
                "isResolved": false,
                "isOutdated": true,
                "comments": {
                    "nodes": [
                        {
                            "id": "PRRC_3",
                            "databaseId": 103,
                            "author": {"login": "cy"},
                            "body": "Old comment",
                            "createdAt": "2026-01-01T00:00:00Z",
                            "url": ""
                        }
                    ]
                }
            }));
        std::fs::write(&threads_path, threads_json.to_string()).unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.side_by_side = true;
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "split diff and threads load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_)))
                    && matches!(view.diff, Some(Ok(_)))
                    && matches!(view.threads, Some(Ok(_)))
            })
        });

        // Outdated thread appears in slot 0, and open thread appears on its split pair.
        assert!(cx.debug_bounds("review-thread-2").is_some());
        assert!(cx.debug_bounds("review-thread-0").is_some());

        // In split mode, pair 2 has both old line 2 (LEFT) and new line 2 (RIGHT).
        let add_right = cx.debug_bounds("review-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add_right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-composer-2-RIGHT").is_some());
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Split right comment", window, cx));
        });
        let submit = cx.debug_bounds("review-composer-2-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, gpui_kit::Modifiers::default());
        eventually(cx, "split line comment posts", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.composer.is_none())
        });
        let log = gh.post_log();
        let (endpoint, body) = log.split_once('\n').unwrap();
        assert_eq!(endpoint, "repos/o/r/pulls/7/comments");
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["line"], 2);
        assert_eq!(payload["side"], "RIGHT");
        assert_eq!(payload["body"], "Split right comment");
    }

    #[gpui_kit::test]
    fn switching_inline_composers_via_click_clears_and_focuses(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "detail, diff and threads load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_)))
                    && matches!(view.diff, Some(Ok(_)))
                    && matches!(view.threads, Some(Ok(_)))
            })
        });

        // Click `+` on row 2 (LEFT), type a draft, then switch to row 3 (RIGHT) via click.
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        cx.simulate_click(add_left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert!(view.inline_comment.read(cx).focus_handle(cx).is_focused(window));
            view.inline_comment.update(cx, |input, cx| input.set_value("Stale draft", window, cx));
        });

        let add_right = cx.debug_bounds("review-add-3-RIGHT").unwrap().center();
        cx.simulate_click(add_right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-composer-3-RIGHT").is_some());
        view.read_with(cx, |view, cx| {
            assert_eq!(view.inline_comment.read(cx).value(), "");
        });
        view.update_in(cx, |view, window, cx| {
            assert!(view.inline_comment.read(cx).focus_handle(cx).is_focused(window));
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Another draft", window, cx));
        });

        // Clicking Reply on a thread clears the previous line draft and focuses the reply input.
        let reply_btn = cx.debug_bounds("review-reply-0").unwrap().center();
        cx.simulate_click(reply_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-reply-composer-0").is_some());
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.inline_comment.read(cx).value(), "");
            assert!(view.inline_comment.read(cx).focus_handle(cx).is_focused(window));
        });
    }

    #[gpui_kit::test]
    fn delayed_post_does_not_clobber_reopened_or_edited_draft(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::with_post_delay_ms(200);
        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "detail, diff and threads load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_)))
                    && matches!(view.diff, Some(Ok(_)))
                    && matches!(view.threads, Some(Ok(_)))
            })
        });

        // Open row 2 composer and submit while the fake `gh` sleeps.
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        cx.simulate_click(add_left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("First comment", window, cx));
        });
        let submit = cx.debug_bounds("review-composer-2-LEFT-submit").unwrap().center();
        cx.simulate_click(submit, gpui_kit::Modifiers::default());
        cx.run_until_parked();

        // While the first post is still in flight, switch to row 3 and type a new draft.
        let add_right = cx.debug_bounds("review-add-3-RIGHT").unwrap().center();
        cx.simulate_click(add_right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Second draft in progress", window, cx));
        });

        eventually(cx, "first post completes", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.toast.is_some())
        });

        // The second composer and its typed text must remain untouched.
        assert!(cx.debug_bounds("review-composer-3-RIGHT").is_some());
        view.read_with(cx, |view, cx| {
            assert_eq!(view.inline_comment.read(cx).value(), "Second draft in progress");
        });
    }

    #[gpui_kit::test]
    fn binary_and_orphaned_threads_are_visible_and_commentable(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        std::fs::write(
            gh.dir.path().join("pr.diff"),
            "diff --git a/img.png b/img.png\n\
             Binary files /dev/null and b/img.png differ\n",
        )
        .unwrap();
        let threads_json = serde_json::json!({
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "nodes": [
                                {
                                    "id": "PRRT_bin",
                                    "path": "img.png",
                                    "line": null,
                                    "originalLine": null,
                                    "diffSide": "RIGHT",
                                    "isResolved": false,
                                    "isOutdated": false,
                                    "comments": {
                                        "nodes": [
                                            {
                                                "id": "PRRC_bin",
                                                "fullDatabaseId": "5000000001",
                                                "author": {"login": "ann"},
                                                "body": "Compress this PNG",
                                                "createdAt": "2026-01-01T00:00:00Z",
                                                "url": ""
                                            }
                                        ]
                                    }
                                },
                                {
                                    "id": "PRRT_orphan",
                                    "path": "removed_before_force_push.rs",
                                    "line": null,
                                    "originalLine": 12,
                                    "diffSide": "RIGHT",
                                    "isResolved": false,
                                    "isOutdated": true,
                                    "comments": {
                                        "nodes": [
                                            {
                                                "id": "PRRC_orphan",
                                                "fullDatabaseId": "5000000002",
                                                "author": {"login": "bob"},
                                                "body": "Thread from an earlier push",
                                                "createdAt": "2026-01-01T00:00:00Z",
                                                "url": ""
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        std::fs::write(gh.dir.path().join("threads.json"), threads_json.to_string()).unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "binary diff and threads load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_)))
                    && matches!(view.diff, Some(Ok(_)))
                    && matches!(view.threads, Some(Ok(_)))
            })
        });

        // Binary file displays its thread card despite having zero text hunks.
        assert!(cx.debug_bounds("review-thread-0").is_some());

        // Orphaned thread is reachable via the "Other commented files" row and supports replies.
        let orphan_row = cx.debug_bounds("review-file-orphaned").unwrap().center();
        cx.simulate_click(orphan_row, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-thread-1").is_some());

        let reply_btn = cx.debug_bounds("review-reply-1").unwrap().center();
        cx.simulate_click(reply_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Replied on orphan", window, cx));
        });
        let submit = cx.debug_bounds("review-reply-composer-1-submit").unwrap().center();
        cx.simulate_click(submit, gpui_kit::Modifiers::default());
        eventually(cx, "orphan reply posts", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.composer.is_none())
        });
        let log = gh.post_log();
        assert!(log.starts_with("repos/o/r/pulls/7/comments/5000000002/replies\n"), "{log}");
    }

    #[gpui_kit::test]
    fn split_context_row_with_unequal_lines_only_allows_right_comments(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        std::fs::write(
            gh.dir.path().join("pr.diff"),
            "diff --git a/src/a.rs b/src/a.rs\n\
             --- a/src/a.rs\n\
             +++ b/src/a.rs\n\
             @@ -10,2 +20,2 @@\n\
              context_line\n\
             +added_line\n",
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            CodeReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| {
            view.side_by_side = true;
            view.open_changes(("o".into(), "r".into(), 7), cx);
        });
        eventually(cx, "split diff loads", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.detail, Some(Ok(_)))
                    && matches!(view.diff, Some(Ok(_)))
                    && matches!(view.threads, Some(Ok(_)))
            })
        });

        // Row 1 is the context row (old line 10, new line 20). GitHub expects RIGHT + new line.
        assert!(cx.debug_bounds("review-add-1-LEFT").is_none());
        let add_right = cx.debug_bounds("review-add-1-RIGHT").unwrap().center();
        cx.simulate_click(add_right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Context comment", window, cx));
        });
        let submit = cx.debug_bounds("review-composer-1-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, gpui_kit::Modifiers::default());
        eventually(cx, "context comment posts", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none() && view.composer.is_none())
        });
        let log = gh.post_log();
        let (_, body) = log.split_once('\n').unwrap();
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["line"], 20);
        assert_eq!(payload["side"], "RIGHT");
    }
}
