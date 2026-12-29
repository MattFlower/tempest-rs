//! Change Reviews screen: browse every Change Review that ran for a worktree
//! (whether invoked via MCP, CLI, or the app), watch in-progress reviews live,
//! inspect findings (Fix, Ask first, and optionally Withheld), and open file
//! links at the exact point in time the review originally ran.
//!
//! All disk reads, git lookups, and tree-sitter syntax highlighting run off
//! the main thread.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, EventEmitter, HighlightStyle, Hsla, ScrollHandle, ScrollStrategy,
    SharedString, StyledText, UniformListScrollHandle, Window, div, px, relative, uniform_list,
};
use tempest_core::attention::elapsed;
use tempest_core::change_review::page::{
    asked_about, found_by, reviewers_line, serious_if_left, stages_text, written_at,
};
use tempest_core::change_review::progress::{
    ReviewProgress, ReviewStage, ReviewerTaskProgress, TaskState, list_active_reviews, list_reports,
};
use tempest_core::change_review::scope::relative_path;
use tempest_core::change_review::snapshot::{
    FileSnapshotOrigin, ResolvedReviewFile, load_file_at_review, parse_source_location,
};
use tempest_core::change_review::{Finding, Harm, ReviewReport, Severity, Tier};
use tempest_core::config::Paths;
use tempest_core::diff::{RowKind, expand_tabs_text};
use tempest_core::time::now_ms;
use tempest_core::worktree::{SourceRepo, Worktree};

use tempest_ui::diff_render::{DiffScroll, colour_lines, wrap_diff_h_scroll};
use tempest_ui::theme;

const POLL_IDLE: Duration = Duration::from_secs(3);
const POLL_ACTIVE: Duration = Duration::from_millis(1200);
const CODE_ROW_HEIGHT: f32 = 19.;
const LIST_WIDTH: f32 = 288.;

/// Events emitted from [`ChangeReviewView`] back to `AppView`.
#[derive(Clone, Debug)]
pub enum ChangeReviewViewEvent {
    /// Start a new change review for `worktree`.
    StartReview { worktree: String },
    /// Open the live worktree file in Tempest's editor at `line` (1-based).
    OpenCurrentFile { worktree: String, path: String, line: Option<u32> },
    /// Open the rendered Markdown report tab for `report`.
    OpenMarkdownReport { report: Box<ReviewReport> },
    /// Switch the app to `worktree` and close the screen.
    OpenWorktree(String),
    /// Close the Change Reviews screen.
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectedReview {
    Active(String),
    Report(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TierFilter {
    /// Fix + Ask first + Follow-ups (default).
    Shown,
    Fix,
    Ask,
    FollowUps,
    Withheld,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewMode {
    File,
    Diff,
}

#[derive(Clone)]
struct PreparedCodeLine {
    line_number: usize,
    text: SharedString,
    runs: Vec<(std::ops::Range<usize>, HighlightStyle)>,
    changed: bool,
}

#[derive(Clone)]
struct PreparedDiffLine {
    kind: RowKind,
    old_line: Option<usize>,
    new_line: Option<usize>,
    text: SharedString,
    runs: Vec<(std::ops::Range<usize>, HighlightStyle)>,
}

struct PreparedPreview {
    origin: FileSnapshotOrigin,
    truncated: bool,
    diff_truncated: bool,
    file_missing: bool,
    file_lines: Arc<Vec<PreparedCodeLine>>,
    file_max_cols: usize,
    diff_lines: Option<Arc<Vec<PreparedDiffLine>>>,
    diff_max_cols: usize,
    diff_target_index: Option<usize>,
}

enum PreviewState {
    Loading,
    Ready(PreparedPreview),
    Error(String),
}

struct FilePreview {
    review_id: String,
    worktree: String,
    finding_id: Option<String>,
    finding_title: Option<String>,
    path: String,
    target_line: Option<usize>,
    mode: PreviewMode,
    state: PreviewState,
    scroll: UniformListScrollHandle,
    h_scroll: DiffScroll,
}

/// Worktree choice listed in the selector dropdown.
#[derive(Clone, Debug)]
struct WorktreeChoice {
    path: String,
    label: String,
    repo_name: Option<String>,
    review_count: usize,
    running: bool,
}

pub struct ChangeReviewView {
    paths: Paths,
    repos: Vec<SourceRepo>,
    worktrees: HashMap<String, Vec<Worktree>>,
    /// `Some(path)` scopes to one worktree; `None` shows all worktrees.
    selected_worktree: Option<String>,
    active: Vec<ReviewProgress>,
    reports: Vec<ReviewReport>,
    /// Precomputed off-thread canonical keys (raw path -> canonical key) so
    /// main-thread filtering/rendering never calls `std::fs::canonicalize`.
    canonical_paths: HashMap<String, String>,
    /// Precomputed off-thread set of canonical keys whose directory exists on
    /// disk so rendering never calls `Path::is_dir`.
    existing_dirs: HashSet<String>,
    selected: Option<SelectedReview>,
    /// Review id requested before async loading finished; resolved against
    /// both `active` and `reports` once `refresh` completes.
    pending_select_id: Option<String>,
    tier_filter: TierFilter,
    preview: Option<FilePreview>,
    loading: bool,
    refresh_in_flight: bool,
    refresh_gen: u64,
    preview_gen: u64,
    list_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
}

impl EventEmitter<ChangeReviewViewEvent> for ChangeReviewView {}

fn short_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

fn source_badge(invoked_by: Option<&str>) -> Option<&'static str> {
    match invoked_by {
        Some("mcp") => Some("MCP"),
        Some("cli") => Some("CLI"),
        Some("app") => Some("App"),
        _ => None,
    }
}

fn format_elapsed_secs(started_at_ms: u64, now: u64) -> String {
    let secs = now.saturating_sub(started_at_ms) / 1000;
    if secs < 60 { format!("{secs}s") } else { format!("{}m {:02}s", secs / 60, secs % 60) }
}

fn relative_age(created_at_ms: u64, now: u64) -> String {
    if now.saturating_sub(created_at_ms) < 60_000 {
        "just now".to_owned()
    } else {
        format!("{} ago", elapsed(created_at_ms, now))
    }
}

fn severity_color(severity: Severity) -> Hsla {
    match severity {
        Severity::Blocker => theme::red(),
        Severity::Major => theme::yellow(),
        Severity::Minor => theme::blue(),
        Severity::Nit => theme::overlay(),
    }
}

fn tier_color(tier: Tier) -> Hsla {
    match tier {
        Tier::Fix => theme::red(),
        Tier::Ask => theme::yellow(),
        Tier::FollowUp => theme::blue(),
        Tier::Withheld => theme::overlay(),
    }
}

fn tier_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Fix => "FIX",
        Tier::Ask => "ASK FIRST",
        Tier::FollowUp => "FOLLOW-UP",
        Tier::Withheld => "WITHHELD",
    }
}

fn prepare_preview(resolved: ResolvedReviewFile, target_line: Option<usize>) -> PreparedPreview {
    let syntax = colour_lines(&resolved.path, &resolved.content);
    let mut changed_lines: BTreeSet<usize> = BTreeSet::new();
    if let Some(diff_file) = &resolved.diff {
        for row in &diff_file.rows {
            if row.kind == RowKind::Added
                && let Some(line) = row.new_line
            {
                changed_lines.insert(line);
            }
        }
    }

    let mut file_max_cols = 0usize;
    let file_lines: Vec<PreparedCodeLine> = if resolved.file_missing {
        Vec::new()
    } else {
        resolved
            .content
            .split('\n')
            .enumerate()
            .map(|(idx, raw_line)| {
                let line_no = idx + 1;
                let trimmed_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                let expanded = expand_tabs_text(trimmed_cr);
                file_max_cols = file_max_cols.max(expanded.chars().count());
                let runs = syntax
                    .get(idx)
                    .map(|cols| {
                        cols.iter()
                            .filter(|(range, _)| {
                                range.start < range.end
                                    && range.end <= expanded.len()
                                    && expanded.is_char_boundary(range.start)
                                    && expanded.is_char_boundary(range.end)
                            })
                            .map(|(range, colour)| {
                                (
                                    range.clone(),
                                    HighlightStyle { color: Some(*colour), ..Default::default() },
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                PreparedCodeLine {
                    line_number: line_no,
                    text: SharedString::from(expanded),
                    runs,
                    changed: changed_lines.contains(&line_no),
                }
            })
            .collect()
    };

    let mut diff_max_cols = 0usize;
    let (diff_lines, diff_target_index) = match &resolved.diff {
        Some(diff_file) if !diff_file.rows.is_empty() => {
            let mut target_idx = None;
            let mut rows = Vec::with_capacity(diff_file.rows.len());
            for (i, row) in diff_file.rows.iter().enumerate() {
                if let Some(want) = target_line
                    && target_idx.is_none()
                    && (row.new_line == Some(want)
                        || (resolved.file_missing && row.old_line == Some(want)))
                {
                    target_idx = Some(i);
                }
                let expanded = expand_tabs_text(&row.text);
                diff_max_cols = diff_max_cols.max(expanded.chars().count());
                let runs = match row.kind {
                    RowKind::Added | RowKind::Context => row
                        .new_line
                        .and_then(|ln| ln.checked_sub(1))
                        .and_then(|idx| syntax.get(idx))
                        .map(|cols| {
                            cols.iter()
                                .filter(|(range, _)| {
                                    range.start < range.end
                                        && range.end <= expanded.len()
                                        && expanded.is_char_boundary(range.start)
                                        && expanded.is_char_boundary(range.end)
                                })
                                .map(|(range, colour)| {
                                    (
                                        range.clone(),
                                        HighlightStyle {
                                            color: Some(*colour),
                                            ..Default::default()
                                        },
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                rows.push(PreparedDiffLine {
                    kind: row.kind,
                    old_line: row.old_line,
                    new_line: row.new_line,
                    text: SharedString::from(expanded),
                    runs,
                });
            }
            (Some(Arc::new(rows)), target_idx)
        }
        _ => (None, None),
    };

    PreparedPreview {
        origin: resolved.origin,
        truncated: resolved.truncated,
        diff_truncated: resolved.diff_truncated,
        file_missing: resolved.file_missing,
        file_lines: Arc::new(file_lines),
        file_max_cols,
        diff_lines,
        diff_max_cols,
        diff_target_index,
    }
}

impl ChangeReviewView {
    pub fn new(
        paths: Paths,
        selected_worktree: Option<String>,
        initial_review_id: Option<String>,
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            paths,
            repos: repos.to_vec(),
            worktrees: worktrees.clone(),
            selected_worktree,
            active: Vec::new(),
            reports: Vec::new(),
            canonical_paths: HashMap::new(),
            existing_dirs: HashSet::new(),
            selected: None,
            pending_select_id: initial_review_id,
            tier_filter: TierFilter::Shown,
            preview: None,
            loading: true,
            refresh_in_flight: false,
            refresh_gen: 0,
            preview_gen: 0,
            list_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
        };
        view.refresh(cx);
        // Poll periodically so MCP/CLI/app reviews show live stage updates and
        // appear immediately when finished.
        cx.spawn(async move |this, cx| {
            loop {
                let delay =
                    this.read_with(cx, |view, _| {
                        if view.active.is_empty() { POLL_IDLE } else { POLL_ACTIVE }
                    })
                    .unwrap_or(POLL_IDLE);
                cx.background_executor().timer(delay).await;
                if this
                    .update(cx, |view, cx| {
                        // Do not start a background poll while an earlier refresh
                        // is still running, or a slow load could be superseded on
                        // every tick and never finish.
                        if !view.refresh_in_flight {
                            view.refresh(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        view
    }

    pub fn close_preview(&mut self, cx: &mut Context<Self>) -> bool {
        if self.preview.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    /// The worktree currently targeted by this screen for starting a new review
    /// (matches the header's "Run Review" button).
    pub fn target_worktree_for_review(&self) -> Option<String> {
        self.selected_worktree.clone().or_else(|| match &self.selected {
            Some(SelectedReview::Report(id)) => {
                self.reports.iter().find(|r| r.id == *id).map(|r| r.worktree.clone())
            }
            Some(SelectedReview::Active(id)) => {
                self.active.iter().find(|a| a.id == *id).map(|a| a.worktree.clone())
            }
            None => None,
        })
    }

    /// Pure in-memory canonical lookup (zero filesystem syscalls on main thread).
    fn canonical_key<'a>(&'a self, path: &'a str) -> &'a str {
        let trimmed = path.trim_end_matches('/');
        self.canonical_paths
            .get(path)
            .or_else(|| self.canonical_paths.get(trimmed))
            .map(String::as_str)
            .unwrap_or(trimmed)
    }

    fn same_key(&self, a: &str, b: &str) -> bool {
        let a_trim = a.trim_end_matches('/');
        let b_trim = b.trim_end_matches('/');
        a_trim == b_trim || self.canonical_key(a_trim) == self.canonical_key(b_trim)
    }

    fn is_existing_dir(&self, path: &str) -> bool {
        self.existing_dirs.contains(self.canonical_key(path))
    }

    fn is_registered_worktree(&self, path: &str) -> bool {
        self.worktrees
            .values()
            .flatten()
            .any(|wt| !tempest_core::hosts::is_host_path(&wt.path) && self.same_key(&wt.path, path))
    }

    pub fn set_repos(
        &mut self,
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.repos != repos || self.worktrees != *worktrees;
        if !changed {
            return;
        }
        self.repos = repos.to_vec();
        self.worktrees = worktrees.clone();
        self.refresh(cx);
        cx.notify();
    }

    /// Focus the screen on a specific worktree (and optionally a specific review id).
    pub fn focus_worktree(
        &mut self,
        worktree: Option<String>,
        review_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.selected_worktree = worktree;
        self.pending_select_id = review_id.clone();
        self.tier_filter = TierFilter::Shown;
        if let Some(id) = review_id {
            if self.visible_active().iter().any(|a| a.id == id) {
                self.selected = Some(SelectedReview::Active(id));
                self.pending_select_id = None;
            } else if self.visible_reports().iter().any(|r| r.id == id) {
                self.selected = Some(SelectedReview::Report(id));
                self.pending_select_id = None;
            } else {
                self.selected = None;
            }
            self.preview = None;
        } else {
            self.selected = None;
            self.preview = None;
            self.ensure_selection();
        }
        self.refresh(cx);
        cx.notify();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        self.refresh_in_flight = true;
        let generation = self.refresh_gen;
        let paths = self.paths.clone();
        let mut known_paths: Vec<String> = self
            .worktrees
            .values()
            .flatten()
            .filter(|wt| !tempest_core::hosts::is_host_path(&wt.path))
            .map(|wt| wt.path.clone())
            .collect();
        if let Some(sel) = &self.selected_worktree {
            known_paths.push(sel.clone());
        }
        cx.spawn(async move |this, cx| {
            let (active, reports, canonical_paths, existing_dirs) = cx
                .background_executor()
                .spawn(async move {
                    let active = list_active_reviews(&paths, None);
                    let reports = list_reports(&paths, None);
                    let mut canonical_paths = HashMap::new();
                    let mut existing_dirs = HashSet::new();
                    let mut resolve_path = |raw: &str| {
                        let trimmed = raw.trim_end_matches('/');
                        if canonical_paths.contains_key(trimmed) {
                            return;
                        }
                        let key = match std::fs::canonicalize(trimmed) {
                            Ok(canon) => {
                                let s = canon.to_string_lossy().into_owned();
                                if canon.is_dir() {
                                    existing_dirs.insert(s.clone());
                                }
                                s
                            }
                            Err(_) => trimmed.to_owned(),
                        };
                        canonical_paths.insert(trimmed.to_owned(), key.clone());
                        if raw != trimmed {
                            canonical_paths.insert(raw.to_owned(), key);
                        }
                    };
                    for p in &known_paths {
                        resolve_path(p);
                    }
                    for run in &active {
                        resolve_path(&run.worktree);
                    }
                    for report in &reports {
                        resolve_path(&report.worktree);
                    }
                    (active, reports, canonical_paths, existing_dirs)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.refresh_gen != generation {
                    return;
                }
                view.refresh_in_flight = false;
                let prev_selected = view.selected.clone();
                let changed = view.loading
                    || view.active != active
                    || view.reports != reports
                    || view.canonical_paths != canonical_paths
                    || view.existing_dirs != existing_dirs;
                view.loading = false;
                view.active = active;
                view.reports = reports;
                view.canonical_paths = canonical_paths;
                view.existing_dirs = existing_dirs;
                // Resolve any pending explicit review id against both active runs
                // and completed reports (preferring active while it is still running).
                let pending_id = view.pending_select_id.take();
                let had_pending = pending_id.is_some();
                if let Some(wanted_id) = pending_id {
                    if view.visible_active().iter().any(|a| a.id == wanted_id) {
                        view.selected = Some(SelectedReview::Active(wanted_id));
                    } else if view.visible_reports().iter().any(|r| r.id == wanted_id) {
                        view.selected = Some(SelectedReview::Report(wanted_id));
                    }
                } else if let Some(SelectedReview::Active(id)) = &prev_selected
                    && !view.active.iter().any(|a| a.id == *id)
                    && view.reports.iter().any(|r| r.id == *id)
                {
                    // If an active review just finished and became a saved report,
                    // seamlessly keep it selected as the finished report.
                    view.selected = Some(SelectedReview::Report(id.clone()));
                }
                view.ensure_selection();
                if changed
                    || had_pending
                    || view.selected != prev_selected
                    || !view.active.is_empty()
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn visible_active(&self) -> Vec<&ReviewProgress> {
        self.active
            .iter()
            .filter(|a| {
                self.selected_worktree.as_deref().is_none_or(|wt| self.same_key(&a.worktree, wt))
            })
            .collect()
    }

    fn visible_reports(&self) -> Vec<&ReviewReport> {
        self.reports
            .iter()
            .filter(|r| {
                self.selected_worktree.as_deref().is_none_or(|wt| self.same_key(&r.worktree, wt))
            })
            .collect()
    }

    fn ensure_selection(&mut self) {
        let valid = match &self.selected {
            Some(SelectedReview::Active(id)) => self.visible_active().iter().any(|a| a.id == *id),
            Some(SelectedReview::Report(id)) => self.visible_reports().iter().any(|r| r.id == *id),
            None => false,
        };
        if valid {
            return;
        }
        if let Some(active) = self.visible_active().first() {
            self.selected = Some(SelectedReview::Active(active.id.clone()));
            self.preview = None;
        } else if let Some(report) = self.visible_reports().first() {
            self.selected = Some(SelectedReview::Report(report.id.clone()));
            self.preview = None;
        } else {
            self.selected = None;
            self.preview = None;
        }
    }

    fn worktree_choices(&self) -> Vec<WorktreeChoice> {
        let mut choices: Vec<WorktreeChoice> = Vec::new();
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut add_choice = |path: String, label: String, repo_name: Option<String>| {
            let key = self.canonical_key(&path).to_owned();
            if !seen_keys.insert(key) {
                return;
            }
            let review_count =
                self.reports.iter().filter(|r| self.same_key(&r.worktree, &path)).count();
            let running = self.active.iter().any(|a| self.same_key(&a.worktree, &path));
            choices.push(WorktreeChoice { path, label, repo_name, review_count, running });
        };

        // Registered local worktrees first, grouped by repository.
        for repo in &self.repos {
            if let Some(wts) = self.worktrees.get(&repo.id) {
                for wt in wts {
                    if tempest_core::hosts::is_host_path(&wt.path) {
                        continue;
                    }
                    add_choice(wt.path.clone(), wt.label().to_owned(), Some(repo.name.clone()));
                }
            }
        }
        // Any worktree present in active or historical reviews (e.g. archived worktrees).
        for active in &self.active {
            add_choice(active.worktree.clone(), short_name(&active.worktree), None);
        }
        for report in &self.reports {
            add_choice(report.worktree.clone(), short_name(&report.worktree), None);
        }
        choices
    }

    fn worktree_display_label(&self, path: &str) -> String {
        for repo in &self.repos {
            if let Some(wts) = self.worktrees.get(&repo.id)
                && let Some(wt) = wts.iter().find(|wt| self.same_key(&wt.path, path))
            {
                return format!("{} / {}", repo.name, wt.label());
            }
        }
        short_name(path)
    }

    /// Open the inline at-review-time file preview for `path` (and optional 1-based `line`).
    pub fn open_file_preview(
        &mut self,
        report: &ReviewReport,
        path: String,
        line: Option<usize>,
        finding_id: Option<String>,
        finding_title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let generation = self.preview_gen;
        let scroll = UniformListScrollHandle::new();
        self.preview = Some(FilePreview {
            review_id: report.id.clone(),
            worktree: report.worktree.clone(),
            finding_id,
            finding_title,
            path: path.clone(),
            target_line: line.filter(|l| *l > 0),
            mode: PreviewMode::File,
            state: PreviewState::Loading,
            scroll,
            h_scroll: DiffScroll::default(),
        });
        cx.notify();

        let paths = self.paths.clone();
        let report_owned = report.clone();
        let target_line = line.filter(|l| *l > 0);
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let resolved = load_file_at_review(&paths, &report_owned, &path)?;
                    Ok::<_, String>(prepare_preview(resolved, target_line))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.preview_gen != generation {
                    return;
                }
                if let Some(preview) = &mut view.preview {
                    match outcome {
                        Ok(prepared) => {
                            let use_diff = prepared.file_missing && prepared.diff_lines.is_some();
                            let target_idx = if use_diff {
                                preview.mode = PreviewMode::Diff;
                                prepared.diff_target_index
                            } else {
                                preview
                                    .target_line
                                    .and_then(|ln| ln.checked_sub(1))
                                    .filter(|&idx| idx < prepared.file_lines.len())
                            };
                            preview.state = PreviewState::Ready(prepared);
                            if let Some(idx) = target_idx {
                                preview.scroll.scroll_to_item(idx, ScrollStrategy::Center);
                            }
                        }
                        Err(err) => {
                            preview.state = PreviewState::Error(err);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_preview_mode(&mut self, mode: PreviewMode, cx: &mut Context<Self>) {
        if let Some(preview) = &mut self.preview {
            if preview.mode == mode {
                return;
            }
            preview.mode = mode;
            preview.h_scroll.reset();
            if let PreviewState::Ready(prepared) = &preview.state {
                match mode {
                    PreviewMode::File => {
                        if let Some(idx) = preview
                            .target_line
                            .and_then(|ln| ln.checked_sub(1))
                            .filter(|&i| i < prepared.file_lines.len())
                        {
                            preview.scroll.scroll_to_item(idx, ScrollStrategy::Center);
                        }
                    }
                    PreviewMode::Diff => {
                        if let Some(idx) = prepared.diff_target_index {
                            preview.scroll.scroll_to_item(idx, ScrollStrategy::Center);
                        }
                    }
                }
            }
            cx.notify();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_worktree(&self) -> Option<&str> {
        self.selected_worktree.as_deref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn report_count(&self) -> usize {
        self.visible_reports().len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn active_count(&self) -> usize {
        self.visible_active().len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_report_id(&self) -> Option<&str> {
        match &self.selected {
            Some(SelectedReview::Report(id)) => Some(id.as_str()),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_active_id(&self) -> Option<&str> {
        match &self.selected {
            Some(SelectedReview::Active(id)) => Some(id.as_str()),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn preview_summary(&self) -> Option<(String, Option<usize>, Option<String>)> {
        let preview = self.preview.as_ref()?;
        let origin = match &preview.state {
            PreviewState::Ready(ready) => Some(ready.origin.label()),
            _ => None,
        };
        Some((preview.path.clone(), preview.target_line, origin))
    }

    // --- Rendering ---

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let active_total = self.active.len();
        let review_worktree = self.target_worktree_for_review();
        let can_start = review_worktree.as_ref().is_some_and(|wt| {
            !self.active.iter().any(|a| self.same_key(&a.worktree, wt)) && self.is_existing_dir(wt)
        });

        let mut left = div()
            .flex()
            .items_center()
            .gap_2()
            .child(Icon::new(IconName::FileSearch).with_size(px(16.)).text_color(theme::blue()))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Change Reviews"),
            );
        if active_total > 0 {
            left = left.child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme::blue().opacity(0.18))
                    .text_size(px(11.))
                    .text_color(theme::blue())
                    .child(format!("{active_total} running")),
            );
        }

        let mut right = div().flex().items_center().gap_2();
        if let Some(wt) = review_worktree {
            right = right.child(
                Button::new("change-review-start-btn")
                    .debug_selector(|| "change-review-start-btn".to_owned())
                    .outline()
                    .small()
                    .icon(IconName::Play)
                    .label("Run Review")
                    .disabled(!can_start)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ChangeReviewViewEvent::StartReview { worktree: wt.clone() });
                    })),
            );
        }
        right = right
            .child(
                Button::new("change-review-refresh-btn")
                    .debug_selector(|| "change-review-refresh-btn".to_owned())
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh reviews")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("change-review-close-btn")
                    .debug_selector(|| "change-review-close-btn".to_owned())
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Close")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ChangeReviewViewEvent::Close))),
            );

        div()
            .h(px(44.))
            .flex_none()
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn render_worktree_selector(&self, cx: &mut Context<Self>) -> AnyElement {
        let choices = self.worktree_choices();
        let current_label = match &self.selected_worktree {
            Some(wt) => self.worktree_display_label(wt),
            None => format!("All worktrees ({})", self.reports.len()),
        };
        let total_reports = self.reports.len();
        let view = cx.entity().downgrade();
        let selected_wt_key =
            self.selected_worktree.as_deref().map(|wt| self.canonical_key(wt).to_owned());
        let choice_checked: Vec<bool> = choices
            .iter()
            .map(|c| selected_wt_key.as_deref().is_some_and(|k| self.canonical_key(&c.path) == k))
            .collect();
        let selected_wt_none = self.selected_worktree.is_none();

        div()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_size(px(10.)).text_color(theme::overlay()).child("WORKTREE"))
            .child(
                Button::new("change-review-worktree-picker")
                    .debug_selector(|| "change-review-worktree-picker".to_owned())
                    .outline()
                    .small()
                    .w_full()
                    .label(current_label)
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                        let all_view = view.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("All worktrees ({total_reports})"))
                                .checked(selected_wt_none)
                                .on_click(move |_, window, cx| {
                                    let all_view = all_view.clone();
                                    window.defer(cx, move |_, cx| {
                                        let _ = all_view.update(cx, |this, cx| {
                                            this.selected_worktree = None;
                                            this.selected = None;
                                            this.preview = None;
                                            this.ensure_selection();
                                            cx.notify();
                                        });
                                    });
                                }),
                        );
                        if !choices.is_empty() {
                            menu = menu.separator();
                        }
                        for (choice, &checked) in choices.iter().zip(choice_checked.iter()) {
                            let label = match &choice.repo_name {
                                Some(repo) => format!("{repo} / {}", choice.label),
                                None => choice.label.clone(),
                            };
                            let suffix = match (choice.running, choice.review_count) {
                                (true, 0) => " · running".to_owned(),
                                (true, n) => format!(" · running, {n}"),
                                (false, 0) => String::new(),
                                (false, n) => format!(" ({n})"),
                            };
                            let path = choice.path.clone();
                            let item_view = view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("{label}{suffix}"))
                                    .checked(checked)
                                    .on_click(move |_, window, cx| {
                                        let (item_view, path) = (item_view.clone(), path.clone());
                                        window.defer(cx, move |_, cx| {
                                            let _ = item_view.update(cx, |this, cx| {
                                                this.selected_worktree = Some(path);
                                                this.selected = None;
                                                this.preview = None;
                                                this.ensure_selection();
                                                cx.notify();
                                            });
                                        });
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let now = now_ms();
        let active = self.visible_active();
        let reports = self.visible_reports();
        let show_worktree_sub = self.selected_worktree.is_none();

        let mut list = div()
            .id("change-review-list")
            .track_scroll(&self.list_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_2();

        if !active.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .pb_1()
                    .text_size(px(10.))
                    .text_color(theme::blue())
                    .child(format!("IN PROGRESS ({})", active.len())),
            );
            for (idx, run) in active.iter().enumerate() {
                let is_selected = self.selected == Some(SelectedReview::Active(run.id.clone()));
                let id = run.id.clone();
                let pct = run.percent();
                let mut card = div()
                    .id(SharedString::from(format!("cr-active-row-{idx}")))
                    .debug_selector(move || format!("cr-active-row-{idx}"))
                    .mx_2()
                    .mb_1p5()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_selected { theme::blue() } else { theme::surface1() })
                    .bg(if is_selected { theme::surface0() } else { theme::mantle() })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(SelectedReview::Active(id.clone()));
                        this.preview = None;
                        cx.notify();
                    }));

                let mut top = div().flex().items_center().justify_between().gap_1().child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .child(div().size(px(7.)).flex_none().rounded_full().bg(theme::blue()))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .truncate()
                                .child(run.stage.label()),
                        ),
                );
                let mut right_meta = div().flex().items_center().gap_1().flex_none();
                if let Some(src) = run.source_label() {
                    right_meta = right_meta.child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface1())
                            .text_size(px(10.))
                            .text_color(theme::subtext())
                            .child(src.to_owned()),
                    );
                }
                right_meta = right_meta.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child(format_elapsed_secs(run.started_at_ms, now)),
                );
                top = top.child(right_meta);
                card = card.child(top);

                if show_worktree_sub {
                    card = card.child(
                        div()
                            .mt_0p5()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .truncate()
                            .child(short_name(&run.worktree)),
                    );
                }
                // Progress bar
                card = card.child(
                    div()
                        .mt_1p5()
                        .h(px(4.))
                        .w_full()
                        .rounded_full()
                        .overflow_hidden()
                        .bg(theme::surface1())
                        .child(
                            div().h_full().w(relative(run.progress_fraction())).bg(theme::blue()),
                        ),
                );
                card = card.child(
                    div()
                        .mt_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(10.))
                        .text_color(theme::overlay())
                        .child(run.detail.clone().unwrap_or_default())
                        .child(format!("{pct}%")),
                );
                list = list.child(card);
            }
        }

        list = list.child(
            div()
                .px_3()
                .pt_1()
                .pb_1()
                .text_size(px(10.))
                .text_color(theme::overlay())
                .child(format!("PAST REVIEWS ({})", reports.len())),
        );

        if self.loading && reports.is_empty() && active.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Loading reviews…"),
            );
        } else if reports.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("No completed reviews yet."),
            );
        } else {
            for (idx, report) in reports.iter().enumerate() {
                let is_selected = self.selected == Some(SelectedReview::Report(report.id.clone()));
                let id = report.id.clone();
                let fix = report.in_tier(Tier::Fix).count();
                let ask = report.in_tier(Tier::Ask).count();
                let follow_ups = report.in_tier(Tier::FollowUp).count();
                let withheld = report.in_tier(Tier::Withheld).count();

                let mut top = div().flex().items_center().justify_between().gap_1().child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .truncate()
                        .child(relative_age(report.created_at_ms, now)),
                );
                if let Some(src) = source_badge(report.invoked_by.as_deref()) {
                    top = top.child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface1())
                            .text_size(px(10.))
                            .text_color(theme::subtext())
                            .child(src),
                    );
                }

                let partial = report.reviewers.iter().any(|r| r.error.is_some());
                let mut badges = div().mt_1().flex().items_center().flex_wrap().gap_1p5();
                if fix == 0 && ask == 0 {
                    if partial {
                        badges = badges.child(
                            div()
                                .px_1p5()
                                .rounded_sm()
                                .bg(theme::yellow().opacity(0.18))
                                .text_size(px(10.))
                                .text_color(theme::yellow())
                                .child("Partial (0 found)"),
                        );
                    } else {
                        badges = badges.child(
                            div()
                                .px_1p5()
                                .rounded_sm()
                                .bg(theme::green().opacity(0.16))
                                .text_size(px(10.))
                                .text_color(theme::green())
                                .child("Clean"),
                        );
                    }
                } else {
                    if fix > 0 {
                        badges = badges.child(
                            div()
                                .px_1p5()
                                .rounded_sm()
                                .bg(theme::red().opacity(0.18))
                                .text_size(px(10.))
                                .text_color(theme::red())
                                .child(format!("{fix} fix")),
                        );
                    }
                    if ask > 0 {
                        badges = badges.child(
                            div()
                                .px_1p5()
                                .rounded_sm()
                                .bg(theme::yellow().opacity(0.18))
                                .text_size(px(10.))
                                .text_color(theme::yellow())
                                .child(format!("{ask} ask")),
                        );
                    }
                    if partial {
                        badges = badges.child(
                            div()
                                .px_1p5()
                                .rounded_sm()
                                .bg(theme::yellow().opacity(0.18))
                                .text_size(px(10.))
                                .text_color(theme::yellow())
                                .child("Partial"),
                        );
                    }
                }
                if follow_ups > 0 {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .rounded_sm()
                            .bg(theme::blue().opacity(0.18))
                            .text_size(px(10.))
                            .text_color(theme::blue())
                            .child(format!(
                                "{follow_ups} follow-up{}",
                                if follow_ups == 1 { "" } else { "s" }
                            )),
                    );
                }
                if withheld > 0 {
                    badges = badges.child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child(format!("+{withheld} withheld")),
                    );
                }

                let meta = format!(
                    "{} · {} {} (+{} −{})",
                    report.base_name,
                    report.files_changed,
                    if report.files_changed == 1 { "file" } else { "files" },
                    report.additions,
                    report.deletions,
                );

                let mut row = div()
                    .id(SharedString::from(format!("cr-report-row-{idx}")))
                    .debug_selector(move || format!("cr-report-row-{idx}"))
                    .mx_2()
                    .mb_1()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_selected { theme::blue() } else { theme::surface0() })
                    .bg(if is_selected { theme::surface0() } else { theme::crust() })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(SelectedReview::Report(id.clone()));
                        this.preview = None;
                        cx.notify();
                    }))
                    .child(top);
                if show_worktree_sub {
                    row = row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .truncate()
                            .child(short_name(&report.worktree)),
                    );
                }
                row = row
                    .child(
                        div()
                            .mt_0p5()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .truncate()
                            .child(meta),
                    )
                    .child(badges);
                list = list.child(row);
            }
        }

        div()
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::crust())
            .border_r_1()
            .border_color(theme::surface0())
            .child(self.render_worktree_selector(cx))
            .child(list)
            .into_any_element()
    }

    fn render_active_detail(&self, run: &ReviewProgress) -> AnyElement {
        let now = now_ms();
        let phases = ["Diff", "Review", "Pair", "Check"];
        let current_phase = run.stage.phase_index();

        let mut stepper = div().flex().items_center().gap_2();
        for (idx, label) in phases.iter().enumerate() {
            let done = idx < current_phase;
            let active = idx == current_phase;
            let (bg, fg, icon) = if done {
                (theme::green().opacity(0.18), theme::green(), Some(IconName::Check))
            } else if active {
                (theme::blue().opacity(0.20), theme::blue(), None)
            } else {
                (theme::surface0(), theme::overlay(), None)
            };
            let mut step = div()
                .flex_1()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(bg)
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(px(12.))
                .text_color(fg);
            if let Some(icon) = icon {
                step = step.child(Icon::new(icon).with_size(px(12.)));
            } else {
                step = step.child(div().size(px(7.)).rounded_full().bg(if active {
                    theme::blue()
                } else {
                    theme::surface1()
                }));
            }
            step = step.child((*label).to_owned());
            stepper = stepper.child(step);
        }

        let mut reviewers_box = div().flex().flex_col().gap_1p5();
        for task in &run.reviewers {
            reviewers_box = reviewers_box.child(Self::render_reviewer_task(task));
        }

        let mut header_badges = div().flex().items_center().gap_2();
        if let Some(src) = run.source_label() {
            header_badges = header_badges.child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme::surface0())
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(format!("Started via {src}")),
            );
        }
        header_badges = header_badges.child(
            div()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child(format!("Elapsed {}", format_elapsed_secs(run.started_at_ms, now))),
        );

        let mut content = div()
            .id("cr-active-detail")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_5()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(format!("Review in progress · {}", run.stage.label())),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::overlay())
                                    .child(run.worktree.clone()),
                            ),
                    )
                    .child(header_badges),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(12.))
                            .child(
                                div()
                                    .text_color(theme::subtext())
                                    .child(run.detail.clone().unwrap_or_default()),
                            )
                            .child(
                                div()
                                    .text_color(theme::blue())
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child(format!("{}%", run.percent())),
                            ),
                    )
                    .child(
                        div()
                            .h(px(8.))
                            .w_full()
                            .rounded_full()
                            .overflow_hidden()
                            .bg(theme::surface0())
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(run.progress_fraction()))
                                    .bg(theme::blue()),
                            ),
                    ),
            )
            .child(stepper);

        if !run.reviewers.is_empty() {
            content = content.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child("REVIEWERS"))
                    .child(reviewers_box),
            );
        }

        if run.check_total > 0
            && matches!(
                run.stage,
                ReviewStage::Checking | ReviewStage::CheckingReading | ReviewStage::WeighingHarm
            )
        {
            content = content.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface0())
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .child(format!(
                        "{}: {}/{} batches complete",
                        run.stage.label(),
                        run.check_completed.min(run.check_total),
                        run.check_total
                    )),
            );
        }

        content.into_any_element()
    }

    fn render_reviewer_task(task: &ReviewerTaskProgress) -> AnyElement {
        let (color, status_text) = match task.state {
            TaskState::Pending => (theme::overlay(), "Pending".to_owned()),
            TaskState::Running => (theme::blue(), "Running…".to_owned()),
            TaskState::Done => (
                theme::green(),
                format!(
                    "Done · {} {}",
                    task.reported,
                    if task.reported == 1 { "finding" } else { "findings" }
                ),
            ),
            TaskState::Failed => (
                theme::red(),
                task.error
                    .as_deref()
                    .map(|e| format!("Failed: {e}"))
                    .unwrap_or_else(|| "Failed".to_owned()),
            ),
        };
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(theme::mantle())
            .border_1()
            .border_color(theme::surface0())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(8.)).rounded_full().bg(color))
                    .child(div().text_size(px(12.)).child(task.label.clone())),
            )
            .child(div().text_size(px(11.)).text_color(color).truncate().child(status_text))
            .into_any_element()
    }

    fn render_report_detail(&self, report: &ReviewReport, cx: &mut Context<Self>) -> AnyElement {
        let now = now_ms();
        let fix_count = report.in_tier(Tier::Fix).count();
        let ask_count = report.in_tier(Tier::Ask).count();
        let follow_up_count = report.in_tier(Tier::FollowUp).count();
        let withheld_count = report.in_tier(Tier::Withheld).count();
        let total_count = report.findings.len();
        let short_base: String = report.base.chars().take(8).collect();
        let short_head: String = report.head.chars().take(8).collect();
        let reviewers_summary: Vec<String> = report
            .reviewers
            .iter()
            .map(|r| match &r.error {
                Some(_) => format!("{} (failed)", r.agent),
                None => format!("{} ({})", r.agent, r.reported),
            })
            .collect();

        let registered = self.is_registered_worktree(&report.worktree);
        let mut header_actions = div().flex().items_center().gap_1p5().flex_none();
        if registered {
            let report_for_md = report.clone();
            header_actions = header_actions.child(
                Button::new("cr-open-markdown")
                    .debug_selector(|| "cr-open-markdown".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::BookOpen)
                    .label("Markdown")
                    .tooltip("Open rendered Markdown report in a tab")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ChangeReviewViewEvent::OpenMarkdownReport {
                            report: Box::new(report_for_md.clone()),
                        });
                    })),
            );
            let wt_for_open = report.worktree.clone();
            header_actions = header_actions.child(
                Button::new("cr-open-worktree")
                    .debug_selector(|| "cr-open-worktree".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::Folder)
                    .label("Go to Worktree")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ChangeReviewViewEvent::OpenWorktree(wt_for_open.clone()));
                    })),
            );
        }

        let mut meta_pills = div().flex().items_center().flex_wrap().gap_2().text_size(px(11.));
        if let Some(src) = source_badge(report.invoked_by.as_deref()) {
            meta_pills = meta_pills.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme::blue().opacity(0.16))
                    .text_color(theme::blue())
                    .child(format!("via {src}")),
            );
        }
        meta_pills = meta_pills
            .child(
                div()
                    .text_color(theme::subtext())
                    .child(format!("{} ({short_base}) → {short_head}", report.base_name)),
            )
            .child(div().text_color(theme::overlay()).child(format!(
                "{} {}",
                report.files_changed,
                if report.files_changed == 1 { "file" } else { "files" }
            )))
            .child(div().text_color(theme::green()).child(format!("+{}", report.additions)))
            .child(div().text_color(theme::red()).child(format!("−{}", report.deletions)))
            .child(
                div().text_color(theme::overlay()).child(relative_age(report.created_at_ms, now)),
            );

        let mut reviewers_text =
            format!("Reviewers: {}", reviewers_line(report, &reviewers_summary));
        if let Some(stages) = stages_text(report) {
            reviewers_text.push_str(&format!(" · {stages}"));
        } else if let Some(checker) = &report.checker {
            reviewers_text.push_str(&format!(" · Checked by {checker}"));
        }
        // A re-review says what the round did; a whole review, why it was one.
        let round_text = tempest_core::change_review::page::round_text(report);

        // Filter bar
        let filter_pill = |id: &'static str,
                           label: String,
                           target: TierFilter,
                           active_filter: TierFilter,
                           cx: &mut Context<Self>| {
            let on = target == active_filter;
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_size(px(11.))
                .bg(if on { theme::surface1() } else { theme::mantle() })
                .text_color(if on { theme::text() } else { theme::overlay() })
                .hover(|s| s.bg(theme::surface0()).text_color(theme::text()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tier_filter = target;
                    cx.notify();
                }))
                .child(label)
        };

        let filter_bar = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_1p5()
            .child(filter_pill(
                "cr-filter-shown",
                format!("Shown ({})", fix_count + ask_count + follow_up_count),
                TierFilter::Shown,
                self.tier_filter,
                cx,
            ))
            .child(filter_pill(
                "cr-filter-fix",
                format!("Fix ({fix_count})"),
                TierFilter::Fix,
                self.tier_filter,
                cx,
            ))
            .child(filter_pill(
                "cr-filter-ask",
                format!("Ask first ({ask_count})"),
                TierFilter::Ask,
                self.tier_filter,
                cx,
            ))
            .child(filter_pill(
                "cr-filter-follow-ups",
                format!("Follow-ups ({follow_up_count})"),
                TierFilter::FollowUps,
                self.tier_filter,
                cx,
            ))
            .child(filter_pill(
                "cr-filter-withheld",
                format!("Withheld ({withheld_count})"),
                TierFilter::Withheld,
                self.tier_filter,
                cx,
            ))
            .child(filter_pill(
                "cr-filter-all",
                format!("All ({total_count})"),
                TierFilter::All,
                self.tier_filter,
                cx,
            ));

        let mut body = div()
            .id("cr-report-detail")
            .track_scroll(&self.detail_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_3();

        // Top summary card
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .pb_3()
                .border_b_1()
                .border_color(theme::surface0())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .truncate()
                                .child(self.worktree_display_label(&report.worktree)),
                        )
                        .child(header_actions),
                )
                .child(meta_pills)
                .child(div().text_size(px(11.)).text_color(theme::overlay()).child(reviewers_text))
                .children(round_text.map(|text| {
                    div()
                        .debug_selector(|| "change-review-round".to_owned())
                        .text_size(px(11.))
                        .text_color(theme::subtext())
                        .child(text)
                })),
        );

        // Request prompt passed to reviewers (especially helpful for MCP-triggered reviews)
        if let Some(req) = report.request.as_deref().filter(|s| !s.trim().is_empty()) {
            body = body.child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface0())
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child("REQUEST GIVEN TO REVIEWERS"),
                    )
                    .child(
                        div().text_size(px(12.)).text_color(theme::subtext()).child(req.to_owned()),
                    ),
            );
        }

        // Review notes
        for note in &report.notes {
            body = body.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.10))
                    .border_1()
                    .border_color(theme::yellow().opacity(0.28))
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(note.clone()),
            );
        }

        body = body.child(filter_bar);

        let filtered: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| match self.tier_filter {
                TierFilter::Shown => f.tier != Tier::Withheld,
                TierFilter::Fix => f.tier == Tier::Fix,
                TierFilter::Ask => f.tier == Tier::Ask,
                TierFilter::FollowUps => f.tier == Tier::FollowUp,
                TierFilter::Withheld => f.tier == Tier::Withheld,
                TierFilter::All => true,
            })
            .collect();

        if filtered.is_empty() {
            let partial = report.reviewers.iter().any(|r| r.error.is_some());
            let empty_msg = if fix_count == 0
                && ask_count == 0
                && self.tier_filter == TierFilter::Shown
            {
                match (partial, withheld_count) {
                    (true, 0) => "No findings from the one reviewer that finished.".to_owned(),
                    (true, n) => format!(
                        "No actionable findings from the one reviewer that finished ({n} withheld)."
                    ),
                    (false, 0) => {
                        "No findings. Nothing here needs fixing before a pull request.".to_owned()
                    }
                    (false, n) => format!(
                        "No actionable findings ({n} withheld). Nothing here needs fixing before a pull request."
                    ),
                }
            } else {
                "No findings match this filter.".to_owned()
            };
            body = body.child(
                div()
                    .py_6()
                    .px_4()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface0())
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(13.))
                    .text_color(theme::subtext())
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .with_size(px(16.))
                            .text_color(theme::green()),
                    )
                    .child(empty_msg),
            );
        } else {
            for (idx, finding) in filtered.iter().enumerate() {
                body = body.child(self.render_finding_card(idx, report, finding, cx));
            }
        }

        // Withheld summary footer when viewing Shown only
        if self.tier_filter == TierFilter::Shown {
            let counts = report.withheld_counts();
            if !counts.is_empty() {
                let parts: Vec<String> = counts
                    .iter()
                    .map(|(kind, count)| format!("{count} {}", kind.label()))
                    .collect();
                body = body.child(
                    div()
                        .pt_2()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child(format!("Withheld: {}", parts.join(", ")))
                        .child(
                            div()
                                .id("cr-show-withheld-link")
                                .cursor_pointer()
                                .text_color(theme::blue())
                                .hover(|s| s.underline())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.tier_filter = TierFilter::Withheld;
                                    cx.notify();
                                }))
                                .child("Inspect withheld"),
                        ),
                );
            }
        }

        body.into_any_element()
    }

    fn render_finding_card(
        &self,
        idx: usize,
        report: &ReviewReport,
        finding: &Finding,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_previewing = self.preview.as_ref().is_some_and(|p| {
            p.review_id == report.id && p.finding_id.as_deref() == Some(finding.id.as_str())
        });
        let place = if finding.line > 0 {
            format!("{}:{}", finding.file, finding.line)
        } else {
            finding.file.clone()
        };

        let mut badges = div().flex().items_center().flex_wrap().gap_1p5();
        badges = badges
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(tier_color(finding.tier).opacity(0.18))
                    .text_size(px(10.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(tier_color(finding.tier))
                    .child(tier_label(finding.tier)),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(severity_color(finding.severity).opacity(0.14))
                    .text_size(px(10.))
                    .text_color(severity_color(finding.severity))
                    .child(finding.severity.as_str()),
            )
            .child(div().text_size(px(11.)).text_color(theme::overlay()).child(finding.id.clone()));
        if finding.corroborated {
            badges = badges.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme::mauve().opacity(0.18))
                    .text_size(px(10.))
                    .text_color(theme::mauve())
                    .child("Both reviewers"),
            );
        }
        if finding.security {
            badges = badges.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme::red().opacity(0.18))
                    .text_size(px(10.))
                    .text_color(theme::red())
                    .child("Security"),
            );
        }
        if let Some(reason) = finding.withheld_as {
            badges = badges.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme::surface1())
                    .text_size(px(10.))
                    .text_color(theme::overlay())
                    .child(reason.label()),
            );
        }
        if matches!(finding.tier, Tier::Ask | Tier::FollowUp)
            && finding.check.as_ref().is_some_and(|c| c.harm == Harm::Serious)
        {
            badges = badges.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme::red().opacity(0.18))
                    .text_size(px(10.))
                    .text_color(theme::red())
                    .child("Serious if left"),
            );
        }

        // Clickable file link (opens file at review time) + quick open live file button
        let report_for_snap = report.clone();
        let snap_file = finding.file.clone();
        let snap_line = (finding.line > 0).then_some(finding.line);
        let snap_fid = Some(finding.id.clone());
        let snap_title = Some(finding.title.clone());

        let safe_live_rel = relative_path(Path::new(&report.worktree), &finding.file);
        let live_wt = report.worktree.clone();
        let live_line = (finding.line > 0).then_some(finding.line as u32);
        let can_open_live =
            safe_live_rel.is_some() && self.is_registered_worktree(&report.worktree);

        let mut file_row = div().flex().items_center().gap_1p5().child(
            div()
                .id(SharedString::from(format!("cr-finding-link-{idx}")))
                .debug_selector(move || format!("cr-finding-link-{idx}"))
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(theme::surface0())
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(11.))
                .text_color(theme::blue())
                .hover(|s| s.bg(theme::surface1()).underline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_file_preview(
                        &report_for_snap,
                        snap_file.clone(),
                        snap_line,
                        snap_fid.clone(),
                        snap_title.clone(),
                        cx,
                    );
                }))
                .child(Icon::new(IconName::FileCode).with_size(px(12.)))
                .child(place),
        );
        if can_open_live && let Some(live_file) = safe_live_rel {
            file_row = file_row.child(
                Button::new(SharedString::from(format!("cr-finding-live-{idx}")))
                    .debug_selector(move || format!("cr-finding-live-{idx}"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .tooltip("Open current file in editor")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ChangeReviewViewEvent::OpenCurrentFile {
                            worktree: live_wt.clone(),
                            path: live_file.clone(),
                            line: live_line,
                        });
                    })),
            );
        }

        let mut card = div()
            .id(SharedString::from(format!("cr-finding-card-{idx}")))
            .debug_selector(move || format!("cr-finding-card-{idx}"))
            .p_3()
            .rounded_md()
            .bg(theme::mantle())
            .border_1()
            .border_color(if is_previewing { theme::blue() } else { theme::surface0() })
            .flex()
            .flex_col()
            .gap_2()
            .child(badges)
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(finding.title.clone()),
            )
            .child(file_row);

        if !finding.failure_scenario.trim().is_empty() {
            card = card.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .child(finding.failure_scenario.clone()),
            );
        }

        if !finding.rule.trim().is_empty() {
            card = card.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(format!("Rule: {}", finding.rule.trim())),
            );
        }

        if finding.grounded && !finding.evidence.trim().is_empty() {
            card = card.child(
                div()
                    .p_2()
                    .rounded_sm()
                    .bg(theme::crust())
                    .border_1()
                    .border_color(theme::surface0())
                    .font_family("Menlo")
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(finding.evidence.clone()),
            );
        }

        let by = finding.reviewers.join(" and ");
        card = card.child(
            div().text_size(px(11.)).text_color(theme::overlay()).child(found_by(finding, &by)),
        );

        if let Some(check) = finding.check.as_ref().filter(|_| finding.tier == Tier::Ask) {
            let (quote, open) = asked_about(check);
            let mut ask_box = div()
                .p_2p5()
                .rounded_sm()
                .bg(theme::yellow().opacity(0.08))
                .border_l_2()
                .border_color(theme::yellow())
                .flex()
                .flex_col()
                .gap_1();
            if !quote.is_empty() {
                ask_box = ask_box.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text())
                        .child(format!("\"{quote}\"")),
                );
            }
            ask_box = ask_box.child(
                div().text_size(px(11.)).text_color(theme::subtext()).child(written_at(check)),
            );
            // If the checker cited a file path:line, make it clickable too!
            let raw_source = if open { &check.passage_source } else { &check.source };
            if let Some((src_path, src_line)) =
                parse_source_location(Path::new(&report.worktree), raw_source)
            {
                let cite_report = report.clone();
                let cite_label = match src_line {
                    Some(l) => format!("View cited source {src_path}:{l}"),
                    None => format!("View cited source {src_path}"),
                };
                ask_box = ask_box.child(
                    div()
                        .id(SharedString::from(format!("cr-cite-link-{idx}")))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(theme::blue())
                        .hover(|s| s.underline())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_file_preview(
                                &cite_report,
                                src_path.clone(),
                                src_line,
                                None,
                                None,
                                cx,
                            );
                        }))
                        .child(cite_label),
                );
            }
            if let Some(serious) = serious_if_left(check) {
                ask_box =
                    ask_box.child(div().text_size(px(11.)).text_color(theme::red()).child(serious));
            }
            card = card.child(ask_box);
        }

        card.into_any_element()
    }

    fn render_file_preview(&self, preview: &FilePreview, cx: &mut Context<Self>) -> AnyElement {
        let title = match preview.target_line {
            Some(line) => format!("{}:{line}", preview.path),
            None => preview.path.clone(),
        };
        let (origin_label, origin_color, has_diff, file_missing, truncation_note) =
            match &preview.state {
                PreviewState::Ready(ready) => {
                    let color = match ready.origin {
                        FileSnapshotOrigin::ReviewSnapshot => theme::green(),
                        FileSnapshotOrigin::GitCommit(_) => theme::blue(),
                        FileSnapshotOrigin::CurrentWorktree => theme::yellow(),
                        FileSnapshotOrigin::DeletedInReview => theme::red(),
                        FileSnapshotOrigin::DiffOnly => theme::yellow(),
                    };
                    let note = match preview.mode {
                        PreviewMode::File if ready.truncated => Some("File truncated (large file)"),
                        PreviewMode::File if ready.diff_truncated && ready.diff_lines.is_none() => {
                            Some("Review diff truncated (patch omitted)")
                        }
                        PreviewMode::Diff if ready.diff_truncated => {
                            Some("Diff truncated (snapshot size cap)")
                        }
                        _ => None,
                    };
                    (
                        Some(ready.origin.label()),
                        color,
                        ready.diff_lines.is_some(),
                        ready.file_missing,
                        note,
                    )
                }
                _ => (None, theme::overlay(), false, false, None),
            };

        let safe_live_rel = relative_path(Path::new(&preview.worktree), &preview.path);
        let live_wt = preview.worktree.clone();
        let live_line = preview.target_line.map(|l| l as u32);
        let can_open_live = !file_missing
            && safe_live_rel.is_some()
            && self.is_registered_worktree(&preview.worktree);

        let mut header_controls = div().flex().items_center().gap_1().flex_none();
        if has_diff && !file_missing {
            let file_on = preview.mode == PreviewMode::File;
            let diff_on = preview.mode == PreviewMode::Diff;
            header_controls = header_controls
                .child(
                    div()
                        .id("cr-preview-mode-file")
                        .debug_selector(|| "cr-preview-mode-file".to_owned())
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_size(px(11.))
                        .bg(if file_on { theme::surface1() } else { theme::surface0() })
                        .text_color(if file_on { theme::text() } else { theme::overlay() })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_preview_mode(PreviewMode::File, cx);
                        }))
                        .child("File"),
                )
                .child(
                    div()
                        .id("cr-preview-mode-diff")
                        .debug_selector(|| "cr-preview-mode-diff".to_owned())
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_size(px(11.))
                        .bg(if diff_on { theme::surface1() } else { theme::surface0() })
                        .text_color(if diff_on { theme::text() } else { theme::overlay() })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_preview_mode(PreviewMode::Diff, cx);
                        }))
                        .child("Diff"),
                );
        }
        if can_open_live && let Some(live_path) = safe_live_rel {
            header_controls = header_controls.child(
                Button::new("cr-preview-open-live")
                    .debug_selector(|| "cr-preview-open-live".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .label("Open Live")
                    .tooltip("Open current file in editor")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ChangeReviewViewEvent::OpenCurrentFile {
                            worktree: live_wt.clone(),
                            path: live_path.clone(),
                            line: live_line,
                        });
                    })),
            );
        }
        header_controls = header_controls.child(
            Button::new("cr-preview-close")
                .debug_selector(|| "cr-preview-close".to_owned())
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .tooltip("Close file preview")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview = None;
                    cx.notify();
                })),
        );

        let mut header = div()
            .px_3()
            .py_2()
            .flex_none()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                Icon::new(IconName::FileCode)
                                    .with_size(px(13.))
                                    .text_color(theme::blue()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .truncate()
                                    .child(title),
                            ),
                    )
                    .child(header_controls),
            );

        let mut sub_row = div().flex().items_center().gap_2().text_size(px(10.));
        if let Some(label) = origin_label {
            sub_row = sub_row.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(origin_color.opacity(0.16))
                    .text_color(origin_color)
                    .child(label),
            );
        }
        if let Some(note) = truncation_note {
            sub_row = sub_row.child(div().text_color(theme::yellow()).child(note));
        }
        if let (Some(fid), Some(ftitle)) = (&preview.finding_id, &preview.finding_title) {
            sub_row = sub_row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::overlay())
                    .child(format!("{fid}: {ftitle}")),
            );
        }
        header = header.child(sub_row);

        let content: AnyElement = match &preview.state {
            PreviewState::Loading => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("Loading file snapshot…")
                .into_any_element(),
            PreviewState::Error(err) => div()
                .flex_1()
                .p_4()
                .text_size(px(12.))
                .text_color(theme::red())
                .child(err.clone())
                .into_any_element(),
            PreviewState::Ready(ready) => match preview.mode {
                PreviewMode::Diff if ready.diff_lines.is_some() => {
                    let rows = ready.diff_lines.clone().unwrap();
                    let target_line = preview.target_line;
                    let deleted_file = ready.file_missing;
                    let h_offset = preview.h_scroll.offset();
                    let mut list =
                        uniform_list("cr-preview-diff-lines", rows.len(), move |range, _, _| {
                            range
                                .map(|idx| {
                                    let row = &rows[idx];
                                    let is_target = target_line.is_some()
                                        && ((row.new_line == target_line
                                            && row.kind != RowKind::Removed)
                                            || (deleted_file && row.old_line == target_line));
                                    let row_bg = if is_target {
                                        theme::yellow().opacity(0.22)
                                    } else {
                                        match row.kind {
                                            RowKind::Added => theme::green().opacity(0.12),
                                            RowKind::Removed => theme::red().opacity(0.12),
                                            RowKind::Gap => theme::mantle(),
                                            RowKind::Context => theme::base(),
                                        }
                                    };
                                    let prefix = match row.kind {
                                        RowKind::Added => "+",
                                        RowKind::Removed => "−",
                                        RowKind::Gap => "…",
                                        RowKind::Context => " ",
                                    };
                                    let prefix_color = match row.kind {
                                        RowKind::Added => theme::green(),
                                        RowKind::Removed => theme::red(),
                                        _ => theme::overlay(),
                                    };
                                    let old_s =
                                        row.old_line.map(|n| n.to_string()).unwrap_or_default();
                                    let new_s =
                                        row.new_line.map(|n| n.to_string()).unwrap_or_default();
                                    let text = if row.runs.is_empty() {
                                        div().child(row.text.clone()).into_any_element()
                                    } else {
                                        StyledText::new(row.text.clone())
                                            .with_highlights(row.runs.clone())
                                            .into_any_element()
                                    };
                                    div()
                                        .h(px(CODE_ROW_HEIGHT))
                                        .w_full()
                                        .bg(row_bg)
                                        .flex()
                                        .items_center()
                                        .font_family("Menlo")
                                        .text_size(px(11.5))
                                        .child(
                                            div()
                                                .w(px(38.))
                                                .pr_1()
                                                .flex_none()
                                                .text_right()
                                                .text_color(if is_target && deleted_file {
                                                    theme::yellow()
                                                } else {
                                                    theme::overlay()
                                                })
                                                .child(old_s),
                                        )
                                        .child(
                                            div()
                                                .w(px(38.))
                                                .pr_1()
                                                .flex_none()
                                                .text_right()
                                                .text_color(if is_target && !deleted_file {
                                                    theme::yellow()
                                                } else {
                                                    theme::overlay()
                                                })
                                                .child(new_s),
                                        )
                                        .child(
                                            div()
                                                .w(px(16.))
                                                .flex_none()
                                                .text_center()
                                                .text_color(prefix_color)
                                                .child(prefix),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .h_full()
                                                .flex()
                                                .items_center()
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .whitespace_nowrap()
                                                        .ml(px(-h_offset))
                                                        .child(text),
                                                ),
                                        )
                                })
                                .collect::<Vec<_>>()
                        })
                        .track_scroll(&preview.scroll)
                        .size_full();
                    list.style().restrict_scroll_to_axis = Some(true);
                    wrap_diff_h_scroll(
                        list.into_any_element(),
                        preview.h_scroll.clone(),
                        ready.diff_max_cols,
                        false,
                        0.,
                    )
                }
                _ => {
                    let lines = ready.file_lines.clone();
                    let target_line = preview.target_line;
                    let h_offset = preview.h_scroll.offset();
                    let mut list =
                        uniform_list("cr-preview-file-lines", lines.len(), move |range, _, _| {
                            range
                                .map(|idx| {
                                    let line = &lines[idx];
                                    let is_target = target_line == Some(line.line_number);
                                    let bg = if is_target {
                                        theme::yellow().opacity(0.22)
                                    } else if line.changed {
                                        theme::green().opacity(0.08)
                                    } else {
                                        theme::base()
                                    };
                                    let gutter_mark = if is_target {
                                        theme::yellow()
                                    } else if line.changed {
                                        theme::green()
                                    } else {
                                        theme::base().opacity(0.0)
                                    };
                                    let text = if line.runs.is_empty() {
                                        div().child(line.text.clone()).into_any_element()
                                    } else {
                                        StyledText::new(line.text.clone())
                                            .with_highlights(line.runs.clone())
                                            .into_any_element()
                                    };
                                    div()
                                        .h(px(CODE_ROW_HEIGHT))
                                        .w_full()
                                        .bg(bg)
                                        .flex()
                                        .items_center()
                                        .font_family("Menlo")
                                        .text_size(px(11.5))
                                        .child(div().w(px(3.)).h_full().flex_none().bg(gutter_mark))
                                        .child(
                                            div()
                                                .w(px(46.))
                                                .pr_2()
                                                .flex_none()
                                                .text_right()
                                                .text_color(if is_target {
                                                    theme::yellow()
                                                } else {
                                                    theme::overlay()
                                                })
                                                .child(line.line_number.to_string()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .h_full()
                                                .flex()
                                                .items_center()
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .whitespace_nowrap()
                                                        .ml(px(-h_offset))
                                                        .child(text),
                                                ),
                                        )
                                })
                                .collect::<Vec<_>>()
                        })
                        .track_scroll(&preview.scroll)
                        .size_full();
                    list.style().restrict_scroll_to_axis = Some(true);
                    wrap_diff_h_scroll(
                        list.into_any_element(),
                        preview.h_scroll.clone(),
                        ready.file_max_cols,
                        false,
                        0.,
                    )
                }
            },
        };

        div()
            .debug_selector(|| "cr-file-preview".to_owned())
            .w(relative(0.46))
            .min_w(px(340.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .border_l_1()
            .border_color(theme::surface0())
            .child(header)
            .child(div().flex_1().min_h_0().w_full().child(content))
            .into_any_element()
    }
}

impl Render for ChangeReviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let main_detail: AnyElement = match &self.selected {
            Some(SelectedReview::Active(id)) => self
                .active
                .iter()
                .find(|a| a.id == *id)
                .map(|run| self.render_active_detail(run))
                .unwrap_or_else(|| div().flex_1().into_any_element()),
            Some(SelectedReview::Report(id)) => self
                .reports
                .iter()
                .find(|r| r.id == *id)
                .cloned()
                .map(|report| self.render_report_detail(&report, cx))
                .unwrap_or_else(|| div().flex_1().into_any_element()),
            None if self.loading || self.pending_select_id.is_some() => div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .p_6()
                .text_color(theme::overlay())
                .child(Icon::new(IconName::FileSearch).with_size(px(28.)))
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(theme::subtext())
                        .child("Loading change reviews…"),
                )
                .into_any_element(),
            None => {
                let mut empty = div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_6()
                    .text_color(theme::overlay())
                    .child(Icon::new(IconName::FileSearch).with_size(px(28.)))
                    .child(
                        div()
                            .text_size(px(14.))
                            .text_color(theme::subtext())
                            .child("No change reviews yet"),
                    )
                    .child(
                        div().text_size(px(12.)).child(
                            "Run a review from here, via `tempest review`, or through an agent's MCP tool.",
                        ),
                    );
                if let Some(wt) = self.selected_worktree.clone().filter(|w| self.is_existing_dir(w))
                {
                    empty = empty.child(
                        div().pt_2().child(
                            Button::new("cr-empty-run")
                                .outline()
                                .small()
                                .icon(IconName::Play)
                                .label("Review Changes Now")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ChangeReviewViewEvent::StartReview {
                                        worktree: wt.clone(),
                                    });
                                })),
                        ),
                    );
                }
                empty.into_any_element()
            }
        };

        let mut workspace = div()
            .flex_1()
            .min_h_0()
            .flex()
            .child(self.render_sidebar(cx))
            .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(main_detail));
        if let Some(preview) = &self.preview {
            workspace = workspace.child(self.render_file_preview(preview, cx));
        }

        div()
            .debug_selector(|| "change-review-view".to_owned())
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .text_color(theme::text())
            .child(self.render_header(cx))
            .child(workspace)
    }
}
