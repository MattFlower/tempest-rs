//! PR Review: the pull requests waiting on the user across GitHub, and
//! for the one that is chosen its overview, its guide, its changes, and the
//! means to review, merge or hand it on.
//!
//! Everything that asks GitHub runs `gh` on a background executor.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, Selectable as _, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle,
    Focusable, Hsla, KeyDownEvent, ListAlignment, ListOffset, ListState, MouseButton, PromptLevel,
    ScrollHandle, SharedString, WeakEntity, Window, div, list, point, px,
};
use tempest_core::attention::elapsed;
use tempest_core::change_review::{Severity, Tier, round_text};
use tempest_core::config::{AppConfig, Paths};
use tempest_core::diff::{Row, RowKind};
use tempest_core::html_preview::{HtmlDiffSides, HtmlPreviewMode};
use tempest_core::markdown_diff::{self, DiffBlock};
use tempest_core::pr::Tools;
use tempest_core::pr::context::{self, DiffGap, EXPAND_CHUNK_LINES, ExpandedDiff, LineRange};
use tempest_core::pr::review::{
    self, AgingTier, AssignedThreads, ChecksRollup, Detail, DetailState, DiffSide,
    FileThreadCounts, FileThreads, ListScope, ListedPr, Lists, LocalRepo, MergeMethod, Mergeable,
    NewLineComment, PendingReviewComment, PrTriage, ReviewEvent, ReviewThread, ReviewerState,
};
use tempest_core::pr::review_sessions::{self, ReviewSessions};
use tempest_core::pr::review_state::{
    self, FileDigest, FileReviewStatus, InterdiffSummary, PrReviewState, ReviewTelemetryEvent,
};
use tempest_core::pr::signals::{
    self, DiffSignals, FileCategory, MoveDirection, MovedSpan, RepoFamiliarity,
};
use tempest_core::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use tempest_core::pr_auto_review::{
    AutoReviewMode, AutoReviewPrKey, AutoReviewPrMeta, AutoReviewRequestMode, AutoReviewRun,
    AutoReviewTrigger, DraftReviewComment, Eligibility, SkipReason, default_summary_for_selected,
    evaluate_eligibility, pr_key as auto_review_pr_key,
};
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_core::types::PaneTabKind;

use tempest_core::pr::understanding::{CommandRunner, CritiqueFinding, ProcessRunner};

use crate::pr_review_guide::NoteCallbacks;
use tempest_ui::ai_context_view::{self, AiContext, History};
use tempest_ui::diff_comments_ui::{
    comment_card_frame, gutter_add_button, gutter_spacer, inline_composer_inner_with_action,
    inline_composer_outer, unplaced_banner,
};
use tempest_ui::diff_render::{
    DiffScroll, PreparedDiff, PreparedRow, prepare_patch_diff, split_row, unified_row,
    wrap_diff_h_scroll,
};
use tempest_ui::html_preview_view::{self, HtmlSurfaceKey, HtmlWebSurface};
use tempest_ui::markdown_diff_view;
use tempest_ui::theme;
use tempest_ui::widgets::{button, file_row, section};

mod auto_review;
mod checks;
mod chrome;
mod monitor;
mod workbench;

use auto_review::AutoReviewPanelState;
pub use auto_review::{InProgressReviewInfo, PrAutoReviewSnapshot};
use checks::ChecksPanelState;
pub use checks::{CheckAgentTarget, UnconfirmedCheckLaunch};
use monitor::MonitorPanelState;
pub use monitor::PrMonitorContext;
pub use workbench::write_mermaid_page;
use workbench::{PlacedNote, Workbench};

const LIST_WIDTH: f32 = 340.;
/// Width of the `?` (ask about this line) button beside each `+`.
const ASK_GUTTER: f32 = 16.;
/// How long the lists are good for before they are fetched again.
const LISTS_FRESH: Duration = Duration::from_secs(60);
const TOAST_TIME: Duration = Duration::from_secs(4);
/// Minimum time on a file before recording a dwell telemetry event.
const MIN_DWELL: Duration = Duration::from_millis(500);

pub enum PrReviewEvent {
    /// Open this address in a Tempest browser tab.
    OpenUrl(String),
    /// Open this address in the system default browser (⌘-click).
    OpenExternally(String),
    /// Go to the worktree that has the pull request checked out.
    ShowWorktree(String),
    /// Make a worktree for reviewing a pull request of this repository.
    /// When `stay_in_review` is true, PR Review remains open after checkout so
    /// the user can immediately send a failing check to an agent.
    CheckOut { repo_id: String, slug: String, number: u64, stay_in_review: bool },
    /// Send a manual failing-check message to a running or new agent in the
    /// pull request's worktree, recording the check runs so Auto-fix does not
    /// resend them.
    SendCheckFix {
        worktree: String,
        target: CheckAgentTarget,
        pr_url: String,
        pr_number: u64,
        head_oid: String,
        check_run_keys: Vec<String>,
        message: String,
        submission_id: u64,
        draft_rev: u64,
    },
    /// User explicitly confirmed delivery for an unconfirmed new-agent launch
    /// (recording manual receipts and releasing the in-flight send lock).
    ConfirmCheckFixLaunch { terminal_id: String },
    /// User dismissed an unconfirmed new-agent launch without recording receipts
    /// (releasing the in-flight send lock so they or Auto-fix can retry).
    DismissCheckFixLaunch { terminal_id: String },
    /// Ask an agent in the pull request's worktree. When `link_session` is
    /// true, the session already started for this pull request (`pr`, as
    /// `review_sessions::pr_key` makes it) is sent `follow_up`, or resumed
    /// with it, and any new session becomes the pull request's linked
    /// session. When `fresh` is true a new session always starts with
    /// `prompt`; when `link_session` is false it neither reuses nor replaces
    /// the pull request's linked session.
    AskAgent {
        worktree: String,
        kind: PaneTabKind,
        label: String,
        pr: String,
        prompt: String,
        follow_up: String,
        fresh: bool,
        link_session: bool,
    },
    /// Re-run failed GitHub Actions workflow runs for this pull request (shared
    /// across windows in `AppCore` so two windows cannot dispatch duplicates).
    RerunFailedChecks {
        owner: String,
        repo: String,
        number: u64,
        head_oid: String,
        selected_checks: Vec<tempest_core::pr::review::Check>,
        run_ids: Vec<u64>,
    },
    /// Request `AppView` to push fresh `pr_watch`, sending locks, and running
    /// worktree agents into this PR Review view (e.g. after `detail` loads).
    SyncCheckContext,
    /// Open a file from the PR's local worktree in Tempest's editor.
    OpenFile { worktree: String, path: String, line: Option<usize>, builtin_only: bool },
    /// Show a Mermaid diagram (the guide's) in a browser tab.
    OpenMermaid { title: String, diagram: String },
    /// Persist the opt-in background guide pre-build setting in `config.json`.
    SetGuidePrebuild(bool),
    /// Persist the opt-in PR Review and Change Review statistics setting in `config.json`.
    SetReviewTelemetryEnabled(bool),
    /// Export a redacted PR Review & Change Review statistics bundle and reveal it.
    ExportReviewStats,
    /// Which repositories are ignored and whether only recent pull
    /// requests are listed changed in the sidebar; to be saved.
    SetListScope { ignored_repos: Vec<String>, recent_only: bool },
    /// Start or stop the PR review-comment monitor for the user's own checked-out PR.
    TogglePrMonitor {
        worktree: String,
        owner: String,
        repo: String,
        number: u64,
        url: String,
        enable: bool,
    },
    /// Force an immediate poll for a monitored pull request ("Check now").
    PollPrMonitorNow { worktree: String },
    /// Approve and post a draft reply to GitHub.
    ApprovePrDraft { draft_id: String },
    /// Save an edited draft reply's text.
    UpdatePrDraftText { draft_id: String, text: String },
    /// Dismiss a draft reply (optionally flagging abandon).
    DismissPrDraft { draft_id: String, abandon: bool },
    /// Fresh detail loaded for a pull request in PR Review, so `AppCore` can
    /// keep `pr_statuses` in sync and run PR defaults / Auto-fix immediately.
    DetailLoaded(Box<Detail>),
    /// A pull request was merged from PR Review, so `AppCore` can refresh its
    /// status and immediately re-check sibling open PRs in the same repository
    /// for newly introduced merge conflicts.
    PrMerged { owner: String, repo: String, number: u64 },
    /// Merging a pull request in PR Review failed with an explicit git merge
    /// conflict, so `AppCore` can immediately re-poll the PR (including REST
    /// mergeability probing) for Auto-fix.
    MergeConflict { owner: String, repo: String, number: u64 },
    /// Switch to the PR Triage screen.
    OpenTriage,
    /// Manually start an auto-review (fresh or incremental re-review) on a PR.
    StartAutoReview {
        owner: String,
        repo: String,
        number: u64,
        mode: AutoReviewRequestMode,
        head_oid: Option<String>,
    },
    /// Cancel an in-progress auto-review for a PR.
    CancelAutoReview { owner: String, repo: String, number: u64 },
    /// Toggle whether an auto-review finding (Fix or Ask Human) is selected to be posted.
    ToggleAutoReviewFinding {
        owner: String,
        repo: String,
        number: u64,
        run_id: String,
        finding_id: String,
        selected: bool,
    },
    /// Bulk select or deselect findings in an auto-review run.
    SelectAutoReviewFindings {
        owner: String,
        repo: String,
        number: u64,
        run_id: String,
        include_ask: bool,
        select: bool,
    },
    /// Save an edited comment body for one finding before posting.
    UpdateAutoReviewCommentBody {
        owner: String,
        repo: String,
        number: u64,
        run_id: String,
        finding_id: String,
        body: String,
    },
    /// Approve and post selected auto-review comments to GitHub.
    PostAutoReview {
        owner: String,
        repo: String,
        number: u64,
        run_id: String,
        event: ReviewEvent,
        summary_body: String,
    },
    /// Open Settings → PR Auto-Review.
    OpenAutoReviewSettings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Guide,
    Changes,
    AutoReview,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileFilter {
    All,
    Unviewed,
    Changed,
}

/// One visible slot in the virtualized diff list (after slot 0's unplaced threads).
#[derive(Clone, Debug, PartialEq, Eq)]
enum DisplaySlot {
    /// A real row (unified) or pair (split) index into the active `PreparedDiff`.
    Row(usize),
    /// A collapsed block of pure, unedited moved lines with a link to its peer.
    FoldedMove(MovedSpan),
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

/// Cached full-file text and progressive context-expansion state for one file
/// in the active diff snapshot.
struct FileContextState {
    /// Full new-side file text at `head_oid`, loaded locally or via GitHub.
    full_text: Arc<String>,
    /// Revealed 1-based new-file line ranges (auto-expanded short methods plus
    /// user-clicked gap expansions).
    revealed: Vec<LineRange>,
    /// Current expanded rows and gap metadata built from `full_text`.
    expanded: ExpandedDiff,
    /// Prepared rows/pairs/syntax colours for `expanded.rows`, keyed to theme.
    prepared: PreparedDiff,
    /// Whether `Full File` mode is showing all lines (preserving `revealed`
    /// if toggled back off).
    full_file: bool,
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
    fold_moves: bool,
    expanded_moves_gen: u64,
    context_gen: u64,
    composer_gen: u64,
    notes_gen: u64,
}

struct CachedThreadLayout {
    key: ThreadLayoutKey,
    assigned: Rc<AssignedThreads>,
    file_counts: Rc<Vec<FileThreadCounts>>,
    orphaned_counts: FileThreadCounts,
    placed: Rc<FileThreads>,
    slots: Rc<Vec<DisplaySlot>>,
    /// The guide's notes for the selected file, by the row they sit on.
    notes: Rc<HashMap<usize, Vec<PlacedNote>>>,
    /// Its notes whose line the diff does not show, drawn in slot 0.
    unplaced_notes: Rc<Vec<PlacedNote>>,
    /// Original diff lines GitHub allows inline PR review comments on.
    commentable_lines: Rc<HashSet<(DiffSide, u64)>>,
    /// Structured gap metadata keyed by display row index (`row_index` in
    /// unified mode, `pair_index` in split mode).
    gaps_by_row: Rc<HashMap<usize, DiffGap>>,
}

/// Which inline comment box is open in the Changes view.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InlineComposer {
    /// Posting a new review comment on a line of a diff file at `commit_id`.
    NewLine { path: String, side: DiffSide, line: u64, commit_id: String },
    /// Replying to an existing review thread.
    Reply { thread_id: String, comment_id: u64 },
}

pub struct PrReviewView {
    tools: Tools,
    paths: Option<Paths>,
    window: AnyWindowHandle,
    focus: FocusHandle,
    repos: Vec<LocalRepo>,
    /// Counts changes to `repos`, so an in-flight detail fetch can re-run local
    /// checkout resolution against the latest repositories once it lands.
    repos_gen: u64,
    lists: Option<Lists>,
    lists_at: Option<Instant>,
    loading_lists: bool,
    /// Counts changes of scope, so lists fetched for an earlier one are
    /// fetched again.
    scope_gen: u64,
    /// Cached triage signals (CI rollup, mergeability, approvals) per PR for the sidebar.
    triage: HashMap<PrRef, PrTriage>,
    triage_request: u64,
    /// Hide drafts, failing CI, conflicts, and already-approved PRs from review queues.
    queue_ready_only: bool,
    /// Hide draft PRs across the sidebar queue.
    queue_hide_drafts: bool,
    /// Collapse the 340px PR queue sidebar so diffs and context have room to breathe.
    list_collapsed: bool,
    filter: Entity<InputState>,
    selected: Option<PrRef>,
    detail: Option<Result<Detail, String>>,
    page: Page,
    diff: Option<Result<ShownDiff, String>>,
    threads: Option<Result<Rc<Vec<ReviewThread>>, String>>,
    overview_scroll: ScrollHandle,
    guide_scroll: ScrollHandle,
    orphaned_scroll: ScrollHandle,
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
    /// Cached thread assignment, row placement, and display slots for the selected file.
    thread_cache: Option<CachedThreadLayout>,
    /// Resolved threads the user has opened, by their GraphQL id.
    expanded_resolved: Rc<HashSet<String>>,
    reviewer: Entity<InputState>,
    /// What to ask an agent about the pull request; empty asks for a review.
    question: Entity<InputState>,
    /// Which agents already have a session for a pull request, so asking
    /// again continues it.
    review_sessions: ReviewSessions,
    /// Ask in a new session even where one has been started already.
    ask_fresh: bool,
    busy: Option<&'static str>,
    toast: Option<(String, bool)>,
    toast_count: u64,
    /// Count requests, so an answer about another pull request is ignored.
    request: u64,
    /// Counts local checkout resolution runs for the currently selected PR.
    local_request: u64,
    /// Counts the diffs asked for, so that only the latest is shown.
    diff_request: u64,
    /// Counts the review-thread fetches, so only the latest is shown.
    threads_request: u64,
    /// Counts git familiarity queries so stale results are dropped.
    familiarity_request: u64,
    /// The diff is shown as two columns.
    side_by_side: bool,
    /// The theme in which cached diffs were prepared; a change invalidates them.
    theme_light: bool,
    // --- Phase 0: Deterministic understanding & local review state ---
    file_filter: FileFilter,
    /// Optional category filter in Changes (`None` = all categories).
    category_filter: Option<FileCategory>,
    /// Which diff-size bucket the headline diff counts show (`None` = Total).
    /// Defaults to `Implementation`; clicking alternates with `Total`.
    diff_scope: Option<FileCategory>,
    show_mechanical: bool,
    fold_moves: bool,
    expanded_moves: HashSet<(usize, usize)>,
    expanded_moves_gen: u64,
    file_contexts: HashMap<usize, FileContextState>,
    file_context_failed: HashSet<usize>,
    context_gen: u64,
    loading_context: Option<usize>,
    /// Markdown and HTML files are shown rendered, not as text.
    rendered_preview: bool,
    /// Each Markdown file's rendered changes by file index, once worked out.
    markdown_diffs: HashMap<usize, Result<Rc<Vec<DiffBlock>>, String>>,
    loading_markdown: Option<usize>,
    markdown_scroll: ScrollHandle,
    /// Each HTML file's prepared sandboxed before/after markup by file index.
    html_diffs: HashMap<usize, Result<Rc<HtmlDiffSides>, String>>,
    loading_html: HashSet<usize>,
    html_preview_mode: HtmlPreviewMode,
    html_surface_after: Option<HtmlWebSurface>,
    html_surface_before: Option<HtmlWebSurface>,
    html_open_url_tx: futures::channel::mpsc::UnboundedSender<String>,
    digests: Vec<FileDigest>,
    signals: DiffSignals,
    review_state: Option<PrReviewState>,
    /// True once `review_state` for the selected PR has been hydrated from disk
    /// (or initialized by `load_diff`), preventing pre-load mutations like
    /// `pin_answer` from overwriting or shadowing persisted state.
    review_state_loaded: bool,
    /// Strictly FIFO runner for `PrReviewState` disk reads/writes so saves,
    /// switched-PR prunes, and diff reloads cannot reorder or clobber each other.
    review_state_io: ReviewStateIo,
    interdiff: InterdiffSummary,
    familiarity: Option<RepoFamiliarity>,
    diff_search: Entity<InputState>,
    diff_search_open: bool,
    diff_search_matches: Vec<usize>,
    diff_search_current: usize,
    /// Local agent transcript history for this PR's worktree (collapsed by default).
    ai: AiContext,
    show_ai_context: bool,
    /// Active `(pr_slug, file_path, file_category, started_at)` for local-only dwell telemetry.
    dwell: Option<(String, String, Option<String>, Instant)>,
    /// Pending `(file, line, side)` to scroll to once a target file finishes
    /// preparing (e.g. from move jump). With no side, the new side's line is
    /// preferred.
    pending_scroll_line: Option<(usize, usize, Option<DiffSide>)>,
    /// A critique finding to add to the review once the diff has loaded.
    pending_critique: Option<CritiqueFinding>,
    /// Compact bar for jotting beta notes & copying a redacted debrief from a work machine.
    feedback_open: bool,
    feedback_note: Entity<InputState>,
    /// Slide-down review bar in the PR header (accessible from Overview, Guide, and Changes).
    review_bar_open: bool,
    /// Slide-down checks panel triggered by clicking the header checks triage pill.
    checks_bar_open: bool,
    checks: ChecksPanelState,
    monitor: MonitorPanelState,
    auto_review: AutoReviewPanelState,
    // --- Comprehension workbench: guide, Ask, blast radius, post-pass ---
    config: AppConfig,
    lsp: Option<tempest_lsp::registry::Registry>,
    /// Runs the headless agents; tests put a stand-in here.
    agent_runner: Arc<dyn CommandRunner>,
    /// The question typed into the Ask drawer (Enter asks it).
    ask_input: Entity<InputState>,
    workbench: Workbench,
    weak_self: WeakEntity<Self>,
}

impl EventEmitter<PrReviewEvent> for PrReviewView {}

impl Focusable for PrReviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

pub use tempest_ui::widgets::{open_safe_markdown_link, safe_http_url};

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

/// Strictly FIFO background runner for `PrReviewState` disk I/O so saves,
/// switched-PR prunes, and loads execute in the exact order they were queued
/// without blocking the main thread.
#[derive(Clone, Default)]
struct ReviewStateIo {
    queue: Arc<std::sync::Mutex<ReviewStateIoQueue>>,
}

#[derive(Default)]
struct ReviewStateIoQueue {
    running: bool,
    jobs: std::collections::VecDeque<Box<dyn FnOnce() + Send>>,
}

impl ReviewStateIo {
    fn enqueue(
        &self,
        executor: &gpui_kit::BackgroundExecutor,
        job: impl FnOnce() + Send + 'static,
    ) {
        let should_spawn = {
            let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            state.jobs.push_back(Box::new(job));
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if should_spawn {
            let queue = self.queue.clone();
            executor
                .spawn(async move {
                    loop {
                        let next = {
                            let mut state = queue.lock().unwrap_or_else(|e| e.into_inner());
                            match state.jobs.pop_front() {
                                Some(job) => Some(job),
                                None => {
                                    state.running = false;
                                    None
                                }
                            }
                        };
                        match next {
                            Some(job) => job(),
                            None => break,
                        }
                    }
                })
                .detach();
        }
    }

    fn run<T: Send + 'static>(
        &self,
        executor: &gpui_kit::BackgroundExecutor,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> impl std::future::Future<Output = Option<T>> {
        let (tx, rx) = futures::channel::oneshot::channel();
        self.enqueue(executor, move || {
            let _ = tx.send(job());
        });
        async move { rx.await.ok() }
    }
}

/// Merge additions made in memory before `load_diff` finished hydrating the
/// PR's persisted `PrReviewState` (e.g. pinning an Ask answer from a cached guide).
fn merge_unhydrated_review_state(disk: &mut PrReviewState, local: PrReviewState) -> bool {
    let mut changed = false;
    for hunk in local.viewed_hunks {
        if disk.viewed_hunks.insert(hunk) {
            changed = true;
        }
    }
    for note in local.pinned_notes {
        if !disk.pinned_notes.iter().any(|n| n.id == note.id) {
            disk.pinned_notes.push(note);
            changed = true;
        }
    }
    for comment in local.pending_comments {
        if !disk.pending_comments.iter().any(|c| c.id == comment.id) {
            disk.pending_comments.push(comment);
            changed = true;
        }
    }
    if changed {
        disk.updated_at_ms = disk.updated_at_ms.max(local.updated_at_ms);
    }
    changed
}

/// Snapshot of what an in-flight PR action submitted, so completion only
/// clears what was actually sent and leaves anything edited or queued since.
enum ClearWhenDone {
    Review {
        /// Exact summary body captured when the submit started.
        body: String,
        /// Ids of the queued inline comments that were included in the submit.
        pending_ids: HashSet<String>,
    },
    Reviewer {
        /// Trimmed reviewer login captured when the request started.
        login: String,
    },
    Merge,
}

impl PrReviewView {
    fn open_url_event(url: &str, event: &ClickEvent) -> Option<PrReviewEvent> {
        let safe = safe_http_url(url)?.to_owned();
        Some(if tempest_ui::keys::command_held(&event.modifiers()) {
            PrReviewEvent::OpenExternally(safe)
        } else {
            PrReviewEvent::OpenUrl(safe)
        })
    }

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
        let diff_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find in diff… (Enter next)"));
        let feedback_note = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Beta note on this PR (what helped or confused you)…")
        });
        cx.subscribe(&feedback_note, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_beta_feedback(cx);
            }
        })
        .detach();
        cx.subscribe(&diff_search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => this.recompute_diff_search(cx),
            InputEvent::PressEnter { .. } => this.step_diff_search(1, cx),
            _ => {}
        })
        .detach();
        cx.subscribe(&reviewer, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_reviewer(cx);
            }
        })
        .detach();
        let ask_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Ask about this code… (Enter asks)"));
        cx.subscribe(&ask_input, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.submit_ask(cx);
            }
        })
        .detach();
        let checks = ChecksPanelState::new(window, cx);
        let monitor = MonitorPanelState::new(window, cx);
        let auto_review = AutoReviewPanelState::new(window, cx);
        let (html_open_url_tx, mut html_open_url_rx) =
            futures::channel::mpsc::unbounded::<String>();
        cx.spawn(async move |_this, cx| {
            use futures::StreamExt as _;
            while let Some(url) = html_open_url_rx.next().await {
                cx.update(|cx| {
                    if let Some(safe) = safe_http_url(&url) {
                        cx.open_url(safe);
                    }
                });
            }
        })
        .detach();
        let mut view = Self {
            tools,
            paths: None,
            window: window.window_handle(),
            focus: cx.focus_handle(),
            repos,
            repos_gen: 0,
            lists: None,
            lists_at: None,
            loading_lists: false,
            scope_gen: 0,
            triage: HashMap::new(),
            triage_request: 0,
            queue_ready_only: false,
            queue_hide_drafts: false,
            list_collapsed: false,
            filter,
            selected: None,
            detail: None,
            page: Page::Overview,
            diff: None,
            threads: None,
            overview_scroll: ScrollHandle::new(),
            guide_scroll: ScrollHandle::new(),
            orphaned_scroll: ScrollHandle::new(),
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
            review_sessions: ReviewSessions::default(),
            ask_fresh: false,
            busy: None,
            toast: None,
            toast_count: 0,
            request: 0,
            local_request: 0,
            diff_request: 0,
            threads_request: 0,
            familiarity_request: 0,
            // Development aid, for screenshots: TEMPEST_REVIEW_SPLIT=1.
            side_by_side: std::env::var_os("TEMPEST_REVIEW_SPLIT").is_some(),
            theme_light: theme::is_light(),
            file_filter: FileFilter::All,
            category_filter: None,
            diff_scope: Some(FileCategory::Implementation),
            show_mechanical: false,
            fold_moves: true,
            expanded_moves: HashSet::new(),
            expanded_moves_gen: 0,
            file_contexts: HashMap::new(),
            file_context_failed: HashSet::new(),
            context_gen: 0,
            loading_context: None,
            rendered_preview: std::env::var_os("TEMPEST_REVIEW_MARKDOWN").is_some()
                || std::env::var_os("TEMPEST_REVIEW_HTML").is_some(),
            markdown_diffs: HashMap::new(),
            loading_markdown: None,
            markdown_scroll: ScrollHandle::new(),
            html_diffs: HashMap::new(),
            loading_html: HashSet::new(),
            html_preview_mode: HtmlPreviewMode::After,
            html_surface_after: None,
            html_surface_before: None,
            html_open_url_tx,
            digests: Vec::new(),
            signals: DiffSignals::default(),
            review_state: None,
            review_state_loaded: false,
            review_state_io: ReviewStateIo::default(),
            interdiff: InterdiffSummary::default(),
            familiarity: None,
            diff_search,
            diff_search_open: false,
            diff_search_matches: Vec::new(),
            diff_search_current: 0,
            ai: AiContext::new(None),
            show_ai_context: false,
            dwell: None,
            pending_scroll_line: None,
            pending_critique: None,
            feedback_open: false,
            feedback_note,
            review_bar_open: false,
            checks_bar_open: false,
            checks,
            monitor,
            auto_review,
            config: AppConfig::default(),
            lsp: None,
            agent_runner: Arc::new(ProcessRunner),
            ask_input,
            workbench: Workbench::default(),
            weak_self: cx.weak_entity(),
        };
        view.load_lists(cx);
        // Development aid, for screenshots: TEMPEST_REVIEW_SELECT=owner/repo#12
        // opens a pull request, TEMPEST_REVIEW_PAGE=changes its diff, and
        // TEMPEST_REVIEW_BAR=1 the Submit Review bar.
        if let Some(named) = std::env::var("TEMPEST_REVIEW_SELECT")
            .ok()
            .and_then(|text| review::parse_pr_reference(&text))
        {
            view.select(named, cx);
            match std::env::var("TEMPEST_REVIEW_PAGE").as_deref() {
                Ok("changes") => view.show_page(Page::Changes, cx),
                Ok("auto-review") => view.show_page(Page::AutoReview, cx),
                _ => {}
            }
            view.review_bar_open = std::env::var_os("TEMPEST_REVIEW_BAR").is_some();
        }
        view
    }

    /// Attach Tempest's data directory for persistent review state & local telemetry.
    pub fn with_paths(mut self, paths: Paths) -> Self {
        self.paths = Some(paths);
        self
    }

    /// Attach local agent transcript history for collapsed AI Context on checked-out PRs.
    pub fn with_history(mut self, history: History) -> Self {
        self.ai = AiContext::new(Some(history));
        self
    }

    /// Attach the settings agents are run with (where their CLIs are, their
    /// Keychain variables).
    pub fn with_config(mut self, config: AppConfig) -> Self {
        self.config = config;
        self.workbench.agents_resolved = false;
        self
    }

    /// The sessions started from PR Review, as they now are.
    pub fn set_review_sessions(&mut self, sessions: ReviewSessions, cx: &mut Context<Self>) {
        if self.review_sessions != sessions {
            self.review_sessions = sessions;
            cx.notify();
        }
    }

    /// Attach the language servers, which make the blast radius exact.
    pub fn with_lsp(mut self, registry: tempest_lsp::registry::Registry) -> Self {
        self.lsp = Some(registry);
        self
    }

    /// The settings changed: agents are looked for again.
    pub fn set_config(&mut self, config: &AppConfig, cx: &mut Context<Self>) {
        if &self.config == config {
            return;
        }
        let scope_changed = self.config.pr_review_ignored_repos != config.pr_review_ignored_repos
            || self.config.pr_review_recent_only != config.pr_review_recent_only;
        let before = self.list_scope();
        self.config = config.clone();
        if scope_changed {
            self.apply_list_scope(&before, cx);
        }
        self.resolve_guide_agents(cx);
    }

    /// Which pull requests the lists leave out, as the settings say now.
    fn list_scope(&self) -> ListScope {
        ListScope::new(
            self.config.pr_review_ignored_repos.as_deref().unwrap_or_default(),
            self.config.pr_review_recent_only == Some(true),
            now_ms(),
        )
    }

    /// The ignored repositories or the recent-only choice changed: drop what
    /// is now left out at once, and fetch again for what may now be let in.
    fn apply_list_scope(&mut self, before: &ListScope, cx: &mut Context<Self>) {
        let scope = self.list_scope();
        self.scope_gen += 1;
        if let Some(lists) = &mut self.lists {
            lists.retain_in(&scope);
        }
        // Signals on their way may be for a repository now ignored.
        self.triage_request += 1;
        self.triage.retain(|(owner, repo, _), _| !scope.is_ignored(owner, repo));
        // A pull request from a repository just ignored is not kept open;
        // one opened on purpose from an ignored repository stays.
        if self.selected.as_ref().is_some_and(|(owner, repo, _)| {
            scope.is_ignored(owner, repo) && !before.is_ignored(owner, repo)
        }) {
            self.deselect(cx);
        }
        self.load_lists(cx);
        cx.notify();
    }

    /// Change the scope from the sidebar, and have it saved.
    fn set_list_scope(
        &mut self,
        ignored_repos: Vec<String>,
        recent_only: bool,
        cx: &mut Context<Self>,
    ) {
        let before = self.list_scope();
        self.config.pr_review_ignored_repos =
            (!ignored_repos.is_empty()).then(|| ignored_repos.clone());
        self.config.pr_review_recent_only = recent_only.then_some(true);
        cx.emit(PrReviewEvent::SetListScope { ignored_repos, recent_only });
        self.apply_list_scope(&before, cx);
    }

    fn ignore_repo(&mut self, owner: &str, repo: &str, cx: &mut Context<Self>) {
        let mut ignored = self.config.pr_review_ignored_repos.clone().unwrap_or_default();
        let slug = format!("{owner}/{repo}");
        if ignored.iter().any(|seen| seen.eq_ignore_ascii_case(&slug)) {
            return;
        }
        ignored.push(slug.clone());
        ignored.sort_by_key(|slug| slug.to_ascii_lowercase());
        let recent_only = self.config.pr_review_recent_only == Some(true);
        self.set_list_scope(ignored, recent_only, cx);
        self.show_toast(format!("Ignoring {slug}"), false, cx);
    }

    fn unignore_repo(&mut self, slug: &str, cx: &mut Context<Self>) {
        let mut ignored = self.config.pr_review_ignored_repos.clone().unwrap_or_default();
        ignored.retain(|seen| !seen.eq_ignore_ascii_case(slug));
        let recent_only = self.config.pr_review_recent_only == Some(true);
        self.set_list_scope(ignored, recent_only, cx);
    }

    /// The language servers came up (or went away).
    pub fn set_lsp(&mut self, registry: Option<tempest_lsp::registry::Registry>) {
        self.lsp = registry;
    }

    /// Called when the PR Review overlay is hidden; flushes any active dwell timing.
    pub fn closed(&mut self, cx: &mut Context<Self>) {
        self.flush_dwell(cx);
        self.checks.cancel_log_load();
    }

    /// The repositories and worktrees on this machine, as they are now.
    /// Where the chosen pull request is checked out is worked out locally
    /// when they change, without discarding an in-flight GitHub detail fetch.
    pub fn set_repos(&mut self, repos: Vec<LocalRepo>, cx: &mut Context<Self>) {
        if self.repos == repos {
            return;
        }
        self.repos = repos;
        self.repos_gen += 1;
        if matches!(self.detail, Some(Ok(_))) {
            self.refresh_local(cx);
        }
    }

    /// Recompute `detail.local` against the latest `self.repos` without
    /// re-fetching the pull request from GitHub or re-emitting `DetailLoaded`
    /// (which would re-trigger watch polls even though GitHub status did not change).
    fn refresh_local(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(detail)) = self.detail.as_ref().cloned() else {
            return;
        };
        let selected = self.selected.clone();
        self.local_request += 1;
        let local_request = self.local_request;
        let request = self.request;
        let (tools, repos) = (self.tools.clone(), self.repos.clone());
        cx.spawn(async move |this, cx| {
            let local = cx
                .background_executor()
                .spawn(async move { review::find_local(&tools, &repos, &detail) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.local_request != local_request
                    || this.request != request
                    || this.selected != selected
                {
                    return;
                }
                if let Some(Ok(detail)) = this.detail.as_mut() {
                    if detail.local == local {
                        return;
                    }
                    detail.local = local;
                    this.reconcile_checks_after_detail_refresh(false, cx);
                    if matches!(this.diff, Some(Ok(_))) {
                        this.load_familiarity(cx);
                        this.sync_ai_context_marks(cx);
                        this.reset_blast_radius();
                        this.load_blast_radius(cx);
                    }
                    cx.emit(PrReviewEvent::SyncCheckContext);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn reset_blast_radius(&mut self) {
        self.workbench.blast_request += 1;
        self.workbench.blast_radius_loading = false;
        self.workbench.blast_radius = None;
        self.workbench.blast_radius_head = None;
        self.workbench.lsp_blast_loaded.clear();
        self.workbench.lsp_blast_loading = None;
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
            // Read when the fetch starts, not when it is asked for: the
            // settings are attached after the first one is.
            let Ok((scope, scope_gen)) =
                this.read_with(cx, |this, _| (this.list_scope(), this.scope_gen))
            else {
                return;
            };
            let mut lists = cx
                .background_executor()
                .spawn(async move { review::fetch_lists(&tools, &scope) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.loading_lists = false;
                if this.scope_gen != scope_gen {
                    // The scope changed on the way: this answer is for the
                    // old one. Fetch again; meanwhile show what it admits.
                    lists.retain_in(&this.list_scope());
                    if lists.error.is_none() {
                        this.lists = Some(lists);
                    }
                    this.load_lists(cx);
                    cx.notify();
                    return;
                }
                // A failed fetch does not replace lists that were read before.
                if lists.error.is_none() || this.lists.is_none() {
                    this.lists_at = lists.error.is_none().then(Instant::now);
                    this.lists = Some(lists);
                    this.load_triage(cx);
                } else if let Some(error) = lists.error {
                    this.show_toast(error, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_triage(&mut self, cx: &mut Context<Self>) {
        let Some(lists) = &self.lists else {
            return;
        };
        let prs: Vec<PrRef> = lists
            .needs_my_review
            .iter()
            .chain(lists.needs_team_review.iter())
            .chain(lists.authored.iter())
            .map(|pr| (pr.owner.clone(), pr.repo.clone(), pr.number))
            .collect();
        if prs.is_empty() {
            return;
        }
        self.triage_request += 1;
        let request = self.triage_request;
        let tools = self.tools.clone();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move { review::fetch_triage_batch(&tools, &prs) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.triage_request != request {
                    return;
                }
                if !fetched.is_empty() {
                    this.triage.extend(fetched);
                }
                this.maybe_start_prebuild(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Show a pull request's overview in PR Review, always reloading fresh
    /// detail and diff even when the same PR was previously selected.
    pub fn open_pr(&mut self, pr: PrRef, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&pr) {
            self.deselect(cx);
        }
        self.select(pr, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_pr(&self) -> Option<&PrRef> {
        self.selected.as_ref()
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
        self.flush_dwell(cx);
        self.selected = Some(pr);
        self.detail = None;
        self.diff = None;
        self.threads = None;
        self.composer = None;
        self.composer_gen += 1;
        self.composer_item = None;
        self.showing_orphaned = false;
        self.review_bar_open = false;
        self.checks_bar_open = false;
        self.checks.reset();
        self.thread_cache = None;
        self.expanded_resolved = Rc::default();
        self.overview_scroll.set_offset(point(px(0.), px(0.)));
        self.guide_scroll.set_offset(point(px(0.), px(0.)));
        self.auto_review.scroll.set_offset(point(px(0.), px(0.)));
        self.orphaned_scroll.set_offset(point(px(0.), px(0.)));
        self.diff_list.reset(0);
        self.page = Page::Overview;
        self.sync_auto_review_summary_if_needed(cx);
        self.file_filter = FileFilter::All;
        self.category_filter = None;
        self.show_mechanical = false;
        self.expanded_moves.clear();
        self.expanded_moves_gen += 1;
        self.file_contexts.clear();
        self.file_context_failed.clear();
        self.context_gen += 1;
        self.markdown_diffs.clear();
        self.loading_markdown = None;
        self.html_diffs.clear();
        self.loading_html.clear();
        self.clear_html_surfaces();
        self.loading_context = None;
        self.digests.clear();
        self.signals = DiffSignals::default();
        self.review_state = None;
        self.review_state_loaded = false;
        self.interdiff = InterdiffSummary::default();
        self.familiarity = None;
        self.familiarity_request += 1;
        self.diff_search_open = false;
        self.diff_search_matches.clear();
        self.diff_search_current = 0;
        self.show_ai_context = false;
        self.ai.stale();
        self.pending_scroll_line = None;
        self.pending_critique = None;
        self.workbench.reset();
        if let Some(pr) = self.selected.as_ref()
            && let Some(error) = self.workbench.guide_error(pr).map(str::to_owned)
        {
            self.workbench.guide = Some(Err(error));
        }
        if !self.workbench.agents_resolved {
            self.workbench.agents_resolved = true;
            self.resolve_guide_agents(cx);
        }
        self.load_cached_guide(cx);
        self.load_detail(cx);
        self.load_diff(cx);
    }

    /// Show no pull request, dropping any answer still on its way about the
    /// one that was shown. [`Self::select`] sets the rest up afresh.
    fn deselect(&mut self, cx: &mut Context<Self>) {
        self.flush_dwell(cx);
        self.selected = None;
        self.detail = None;
        self.request += 1;
        self.local_request += 1;
        self.diff = None;
        self.threads = None;
        self.composer = None;
        self.composer_gen += 1;
        self.composer_item = None;
        self.review_bar_open = false;
        self.checks_bar_open = false;
        self.checks.reset();
        self.thread_cache = None;
        self.diff_list.reset(0);
        self.page = Page::Overview;
        self.request += 1;
        self.diff_request += 1;
        self.threads_request += 1;
        self.familiarity_request += 1;
        self.review_state = None;
        self.ai.stale();
        self.workbench.reset();
    }

    fn toggle_diff_scope(&mut self, cx: &mut Context<Self>) {
        let next = if self.diff_scope == Some(FileCategory::Implementation) {
            None
        } else {
            Some(FileCategory::Implementation)
        };
        self.set_diff_scope(next, cx);
    }

    fn set_diff_scope(&mut self, scope: Option<FileCategory>, cx: &mut Context<Self>) {
        if self.diff_scope != scope {
            self.diff_scope = scope;
            let value = match scope {
                Some(cat) => cat.label().to_ascii_lowercase(),
                None => "all".to_owned(),
            };
            self.record_diff_option("scope", value, cx);
        }
        cx.notify();
    }

    fn load_detail(&mut self, cx: &mut Context<Self>) {
        self.request += 1;
        self.local_request += 1;
        let request = self.request;
        let mut repos_gen = self.repos_gen;
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let (tools, repos) = (self.tools.clone(), self.repos.clone());
        cx.spawn(async move |this, cx| {
            let mut detail = cx
                .background_executor()
                .spawn(async move { review::fetch_detail(&tools, &repos, &owner, &repo, number) })
                .await;
            // If `repos` changed while the GitHub fetch was in flight, re-run
            // `find_local` against the latest repositories BEFORE publishing
            // `detail`, so a removed checkout is never exposed even briefly.
            loop {
                let recheck = this
                    .read_with(cx, |this, _| {
                        if this.request != request || this.repos_gen == repos_gen {
                            return None;
                        }
                        detail.as_ref().ok().map(|d| {
                            (this.repos_gen, this.tools.clone(), this.repos.clone(), d.clone())
                        })
                    })
                    .ok()
                    .flatten();
                let Some((latest_gen, latest_tools, latest_repos, d)) = recheck else {
                    break;
                };
                let refreshed = cx
                    .background_executor()
                    .spawn(async move { review::find_local(&latest_tools, &latest_repos, &d) })
                    .await;
                if let Ok(d) = &mut detail {
                    d.local = refreshed;
                }
                repos_gen = latest_gen;
            }
            let _ = this.update(cx, |this, cx| {
                if this.request == request {
                    let local_changed = matches!(
                        (&detail, &this.detail),
                        (Ok(new_detail), Some(Ok(old_detail)))
                            if old_detail.local != new_detail.local
                    );
                    let detail_head_moved = matches!(
                        (&detail, &this.detail),
                        (Ok(new_detail), Some(Ok(old_detail)))
                            if !old_detail.head_ref_oid.is_empty()
                                && !new_detail.head_ref_oid.is_empty()
                                && old_detail.head_ref_oid != new_detail.head_ref_oid
                    );
                    let head_moved = matches!(
                        (&detail, &this.diff),
                        (Ok(detail), Some(Ok(shown)))
                            if !shown.head_oid.is_empty()
                                && !detail.head_ref_oid.is_empty()
                                && shown.head_oid != detail.head_ref_oid
                    );
                    let mut loaded_detail = None;
                    if let Ok(detail) = &detail {
                        let key = (detail.owner.clone(), detail.repo.clone(), detail.number);
                        let mut updated = PrTriage::from_detail(detail);
                        // Preserve the richer GraphQL REVIEW_REQUESTED / READY_FOR_REVIEW
                        // waiting timestamp if we already fetched it in the sidebar batch.
                        if !updated.is_draft
                            && let Some(prev) = this.triage.get(&key)
                            && prev.waiting_since.is_some()
                        {
                            updated.waiting_since = prev.waiting_since.clone();
                        }
                        this.triage.insert(key, updated);
                        loaded_detail = Some(detail.clone());
                    }
                    this.detail = Some(detail);
                    this.reconcile_checks_after_detail_refresh(detail_head_moved || head_moved, cx);
                    if head_moved {
                        // The branch moved since this diff snapshot was fetched:
                        // drop the stale diff/threads so comments cannot attach to old lines.
                        this.diff = None;
                        this.threads = None;
                        this.composer = None;
                        this.composer_gen += 1;
                        this.composer_item = None;
                        this.thread_cache = None;
                        this.file_contexts.clear();
                        this.file_context_failed.clear();
                        this.context_gen += 1;
                        this.markdown_diffs.clear();
                        this.loading_markdown = None;
                        this.html_diffs.clear();
                        this.loading_html.clear();
                        this.clear_html_surfaces();
                        this.loading_context = None;
                        this.diff_list.reset(0);
                        if this.page == Page::Changes {
                            this.load_diff(cx);
                            this.load_threads(cx);
                        }
                    } else if matches!(this.diff, Some(Ok(_))) {
                        this.load_familiarity(cx);
                        this.sync_ai_context_marks(cx);
                        if local_changed {
                            this.reset_blast_radius();
                            this.load_blast_radius(cx);
                        } else if this.workbench.blast_radius.is_none() {
                            this.load_blast_radius(cx);
                        }
                    }
                    if let Some(loaded) = loaded_detail {
                        if matches!(loaded.state, DetailState::Open | DetailState::Draft)
                            && loaded.mergeable == Mergeable::Unknown
                            && !loaded.head_ref_oid.is_empty()
                            && !loaded.base_ref_name.is_empty()
                        {
                            this.schedule_unknown_mergeable_followup(
                                request,
                                (loaded.owner.clone(), loaded.repo.clone(), loaded.number),
                                loaded.head_ref_oid.clone(),
                                loaded.base_ref_name.clone(),
                                cx,
                            );
                        }
                        cx.emit(PrReviewEvent::DetailLoaded(Box::new(loaded)));
                    }
                    cx.emit(PrReviewEvent::SyncCheckContext);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn schedule_unknown_mergeable_followup(
        &mut self,
        request: u64,
        pr: PrRef,
        head_oid: String,
        base_ref: String,
        cx: &mut Context<Self>,
    ) {
        const RETRY_DELAY: Duration = Duration::from_millis(2500);
        const MAX_RETRIES: usize = 3;
        let (owner, repo, number) = pr;
        let tools = self.tools.clone();
        cx.spawn(async move |this, cx| {
            for _ in 0..MAX_RETRIES {
                cx.background_executor().timer(RETRY_DELAY).await;
                let still_unknown = this
                    .read_with(cx, |this, _| {
                        this.request == request
                            && matches!(
                                &this.detail,
                                Some(Ok(d))
                                    if matches!(d.state, DetailState::Open | DetailState::Draft)
                                        && d.mergeable == Mergeable::Unknown
                                        && d.head_ref_oid == head_oid
                                        && d.base_ref_name == base_ref
                            )
                    })
                    .unwrap_or(false);
                if !still_unknown {
                    break;
                }
                let (tools_run, owner_run, repo_run, head_run, base_run) = (
                    tools.clone(),
                    owner.clone(),
                    repo.clone(),
                    head_oid.clone(),
                    base_ref.clone(),
                );
                let resolved = cx
                    .background_executor()
                    .spawn(async move {
                        review::probe_rest_mergeable(
                            &tools_run,
                            &owner_run,
                            &repo_run,
                            number,
                            Some(head_run.as_str()),
                            Some(base_run.as_str()),
                        )
                    })
                    .await;
                if resolved == Mergeable::Unknown {
                    continue;
                }
                let _ = this.update(cx, |this, cx| {
                    if this.request != request {
                        return;
                    }
                    let mut updated_detail = None;
                    if let Some(Ok(d)) = &mut this.detail
                        && matches!(d.state, DetailState::Open | DetailState::Draft)
                        && d.mergeable == Mergeable::Unknown
                        && d.head_ref_oid == head_oid
                        && d.base_ref_name == base_ref
                    {
                        d.mergeable = resolved;
                        let key = (d.owner.clone(), d.repo.clone(), d.number);
                        if let Some(t) = this.triage.get_mut(&key) {
                            t.mergeable = resolved;
                        }
                        updated_detail = Some(d.clone());
                    }
                    if let Some(d) = updated_detail {
                        if resolved == Mergeable::Conflicting {
                            cx.emit(PrReviewEvent::DetailLoaded(Box::new(d)));
                        }
                        cx.notify();
                    }
                });
                break;
            }
        })
        .detach();
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        let page =
            if page == Page::Guide && !self.has_guide_page() { Page::Overview } else { page };
        if self.page == Page::Changes && page != Page::Changes {
            self.flush_dwell(cx);
        }
        self.page = page;
        // A diff or thread list that could not be fetched is asked for again.
        if page == Page::Changes {
            if !matches!(self.diff, Some(Ok(_))) {
                self.load_diff(cx);
            } else {
                self.start_dwell();
            }
            if !matches!(self.threads, Some(Ok(_))) {
                self.load_threads(cx);
            }
        }
        cx.notify();
    }

    fn current_pr_slug(&self) -> Option<String> {
        self.selected.as_ref().map(|(o, r, n)| format!("{o}/{r}#{n}"))
    }

    fn local_repo_path(&self) -> Option<PathBuf> {
        let Some(Ok(detail)) = &self.detail else {
            return None;
        };
        let local = detail.local.as_ref()?;
        self.repos.iter().find(|r| r.id == local.repo_id).map(|r| PathBuf::from(&r.path))
    }

    pub fn local_worktree_path(&self) -> Option<String> {
        let Some(Ok(detail)) = &self.detail else {
            return None;
        };
        detail.local.as_ref().and_then(|l| l.worktree_path.clone())
    }

    pub(super) fn review_telemetry_enabled(&self) -> bool {
        self.config.review_telemetry_enabled()
    }

    pub(super) fn record_telemetry(&self, event: ReviewTelemetryEvent, cx: &mut Context<Self>) {
        if !self.review_telemetry_enabled() {
            return;
        }
        let Some(paths) = self.paths.clone() else {
            return;
        };
        cx.background_executor()
            .spawn(async move {
                let _ = review_state::append_telemetry(&paths, &event);
            })
            .detach();
    }

    pub(super) fn record_diff_option(
        &self,
        option: &'static str,
        value: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::DiffOptionToggled {
                    pr,
                    option: option.to_owned(),
                    value: value.into(),
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
    }

    fn flush_dwell(&mut self, cx: &mut Context<Self>) {
        let Some((pr, path, file_category, started)) = self.dwell.take() else {
            return;
        };
        let elapsed = started.elapsed();
        if elapsed < MIN_DWELL {
            return;
        }
        self.record_telemetry(
            ReviewTelemetryEvent::FileDwell {
                pr,
                path,
                duration_ms: elapsed.as_millis() as u64,
                file_category,
                ts_ms: now_ms(),
            },
            cx,
        );
    }

    fn start_dwell(&mut self) {
        if self.page != Page::Changes || self.showing_orphaned {
            return;
        }
        let Some(pr) = self.current_pr_slug() else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let Some(file) = shown.files.get(shown.selected) else {
            return;
        };
        let category = if self.signals.is_mechanical(shown.selected) {
            Some("mechanical".to_owned())
        } else {
            self.signals.categories.get(shown.selected).map(|c| c.label().to_ascii_lowercase())
        };
        self.dwell = Some((pr, file.path.clone(), category, Instant::now()));
    }

    fn is_full_file_active(&self, selected: usize) -> bool {
        self.file_contexts
            .get(&selected)
            .is_some_and(|ctx| ctx.full_file && ctx.prepared.is_light == theme::is_light())
    }

    fn active_prepared(&self, selected: usize) -> Option<&PreparedDiff> {
        if let Some(ctx) = self.file_contexts.get(&selected)
            && ctx.prepared.is_light == theme::is_light()
        {
            return Some(&ctx.prepared);
        }
        let Some(Ok(shown)) = &self.diff else {
            return None;
        };
        shown.prepared.get(selected).and_then(Option::as_ref)
    }

    fn active_rows(&self, selected: usize) -> Option<&[Row]> {
        if let Some(ctx) = self.file_contexts.get(&selected)
            && ctx.prepared.is_light == theme::is_light()
        {
            return Some(ctx.expanded.rows.as_slice());
        }
        let Some(Ok(shown)) = &self.diff else {
            return None;
        };
        shown.files.get(selected).map(|f| f.rows.as_slice())
    }

    /// How many items the variable-height diff list holds for the selected
    /// file: slot 0 for unplaced/outdated threads, then one slot per visible
    /// row or folded pure-move block.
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
        let Some(prepared) = self.active_prepared(selected) else {
            return 0;
        };
        if let Some(cache) = &self.thread_cache
            && cache.key.selected == selected
            && cache.key.side_by_side == self.side_by_side
            && cache.key.fold_moves == self.fold_moves
            && cache.key.expanded_moves_gen == self.expanded_moves_gen
            && cache.key.context_gen == self.context_gen
        {
            return 1 + cache.slots.len();
        }
        1 + if self.side_by_side { prepared.pairs.len() } else { prepared.rows.len() }
    }

    fn reset_diff_list(&mut self) {
        self.ensure_thread_cache();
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

    /// Ensure the cached thread assignment, row placement, and display slots are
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
        let prepared_ready = self.active_prepared(selected).is_some();
        let key = ThreadLayoutKey {
            diff_request: self.diff_request,
            threads_request: self.threads_request,
            selected,
            side_by_side: self.side_by_side,
            prepared_ready,
            showing_orphaned: self.showing_orphaned,
            file_count: shown.files.len(),
            thread_count: threads.len(),
            fold_moves: self.fold_moves,
            expanded_moves_gen: self.expanded_moves_gen,
            context_gen: self.context_gen,
            composer_gen: self.composer_gen,
            notes_gen: self.workbench.notes_gen,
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
                if let Some(prepared) = self.active_prepared(selected) {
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
            } else if let Some(rows) = self.active_rows(selected) {
                review::place_assigned_threads_unified(threads, indices, rows)
            } else {
                FileThreads::default()
            }
        } else {
            FileThreads::default()
        };

        let (notes, unplaced_notes) = self.place_notes(selected);
        let slots = self.build_display_slots(selected, &placed, &notes);

        let mut commentable_lines = HashSet::new();
        if let Some(file) = shown.files.get(selected) {
            for row in &file.rows {
                if let Some(target) =
                    review::comment_target_for_line(row.kind, row.old_line, row.new_line)
                {
                    commentable_lines.insert(target);
                }
            }
        }

        let mut gaps_by_row = HashMap::new();
        if let Some(ctx) = self.file_contexts.get(&selected)
            && ctx.prepared.is_light == theme::is_light()
            && !ctx.expanded.gaps.is_empty()
        {
            if self.side_by_side {
                let mut gap_iter = ctx.expanded.gaps.iter();
                for (pair_idx, (left, _)) in ctx.prepared.pairs.iter().enumerate() {
                    if let Some(row) = left
                        && row.kind == RowKind::Gap
                        && !row.text.starts_with('\\')
                        && let Some(gap) = gap_iter.next()
                    {
                        gaps_by_row.insert(pair_idx, gap.clone());
                    }
                }
            } else {
                for gap in &ctx.expanded.gaps {
                    gaps_by_row.insert(gap.row_index, gap.clone());
                }
            }
        }

        self.thread_cache = Some(CachedThreadLayout {
            key,
            assigned: Rc::new(assigned),
            file_counts: Rc::new(file_counts),
            orphaned_counts,
            placed: Rc::new(placed),
            slots: Rc::new(slots),
            notes: Rc::new(notes),
            unplaced_notes: Rc::new(unplaced_notes),
            commentable_lines: Rc::new(commentable_lines),
            gaps_by_row: Rc::new(gaps_by_row),
        });
    }

    fn build_display_slots(
        &self,
        selected: usize,
        placed: &FileThreads,
        notes: &HashMap<usize, Vec<PlacedNote>>,
    ) -> Vec<DisplaySlot> {
        let Some(prepared) = self.active_prepared(selected) else {
            return Vec::new();
        };
        let Some(Ok(shown)) = &self.diff else {
            return Vec::new();
        };
        let Some(file) = shown.files.get(selected) else {
            return Vec::new();
        };
        let composer_line = match &self.composer {
            Some(InlineComposer::NewLine { path, side, line, .. }) if path == &file.path => {
                Some((*side, *line as usize))
            }
            _ => None,
        };
        let spans = if self.fold_moves && !self.is_full_file_active(selected) {
            self.signals.moved_spans.get(selected).map(Vec::as_slice).unwrap_or(&[])
        } else {
            &[]
        };

        if !self.side_by_side {
            let total = prepared.rows.len();
            if spans.is_empty() {
                return (0..total).map(DisplaySlot::Row).collect();
            }
            let active_rows = self.active_rows(selected);
            let mut by_start: HashMap<usize, (&MovedSpan, usize)> = HashMap::new();
            for span in spans {
                if self.expanded_moves.contains(&(selected, span.start_row)) {
                    continue;
                }
                let mapped_start = if let Some(active) = active_rows
                    && active.len() != file.rows.len()
                {
                    let Some(mapped) = remap_moved_span_start(&file.rows, active, span) else {
                        continue;
                    };
                    mapped
                } else {
                    span.start_row
                };
                by_start.insert(mapped_start, (span, mapped_start + span.line_count));
            }
            let mut out = Vec::with_capacity(total);
            let mut row_idx = 0;
            while row_idx < total {
                if let Some(&(span, mapped_end)) = by_start.get(&row_idx)
                    && mapped_end <= total
                {
                    let has_thread_or_composer = (row_idx..mapped_end).any(|r| {
                        placed.by_row.contains_key(&r)
                            || notes.contains_key(&r)
                            || composer_line.is_some_and(|(side, line)| {
                                let row = &prepared.rows[r];
                                review::comment_target_for_line(
                                    row.kind,
                                    row.old_line,
                                    row.new_line,
                                )
                                .is_some_and(|(s, l)| s == side && l as usize == line)
                            })
                    });
                    if !has_thread_or_composer {
                        out.push(DisplaySlot::FoldedMove(span.clone()));
                        row_idx = mapped_end;
                        continue;
                    }
                }
                out.push(DisplaySlot::Row(row_idx));
                row_idx += 1;
            }
            out
        } else {
            let total = prepared.pairs.len();
            if spans.is_empty() {
                return (0..total).map(DisplaySlot::Row).collect();
            }
            // In split mode, only fold pure-side runs whose line numbers match an
            // unexpanded MovedSpan and have no opposite-side edits or attached threads.
            let mut out = Vec::with_capacity(total);
            let mut idx = 0;
            while idx < total {
                let mut folded = None;
                for span in spans {
                    if self.expanded_moves.contains(&(selected, span.start_row))
                        || idx + span.line_count > total
                    {
                        continue;
                    }
                    let matches_run = (0..span.line_count).all(|offset| {
                        let pair_idx = idx + offset;
                        if placed.by_row.contains_key(&pair_idx) || notes.contains_key(&pair_idx) {
                            return false;
                        }
                        let src_row = file.rows.get(span.start_row + offset);
                        let (left, right) = &prepared.pairs[pair_idx];
                        match (span.direction, src_row) {
                            (MoveDirection::MovedTo, Some(r)) => {
                                right.is_none()
                                    && left.as_ref().is_some_and(|l| {
                                        l.kind == RowKind::Removed
                                            && l.old_line == r.old_line
                                            && composer_line
                                                != l.old_line.map(|n| (DiffSide::Left, n))
                                    })
                            }
                            (MoveDirection::MovedFrom, Some(r)) => {
                                left.is_none()
                                    && right.as_ref().is_some_and(|rr| {
                                        rr.kind == RowKind::Added
                                            && rr.new_line == r.new_line
                                            && composer_line
                                                != rr.new_line.map(|n| (DiffSide::Right, n))
                                    })
                            }
                            _ => false,
                        }
                    });
                    if matches_run {
                        folded = Some(span.clone());
                        break;
                    }
                }
                if let Some(span) = folded {
                    idx += span.line_count;
                    out.push(DisplaySlot::FoldedMove(span));
                } else {
                    out.push(DisplaySlot::Row(idx));
                    idx += 1;
                }
            }
            out
        }
    }

    fn item_for_underlying_row(&self, row_index: usize) -> Option<usize> {
        if let Some(cache) = &self.thread_cache {
            cache
                .slots
                .iter()
                .position(|slot| matches!(slot, DisplaySlot::Row(r) if *r == row_index))
                .map(|slot_idx| slot_idx + 1)
        } else {
            Some(row_index + 1)
        }
    }

    /// Resolve which list item index currently holds `self.composer` (after a
    /// layout toggle or cache rebuild), if any.
    fn resolve_composer_item(&self) -> Option<usize> {
        let composer = self.composer.as_ref()?;
        let shown = self.diff.as_ref()?.as_ref().ok()?;
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let file = shown.files.get(selected)?;
        let prepared = self.active_prepared(selected)?;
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
                self.item_for_underlying_row(row_index)
            }
            InlineComposer::Reply { thread_id, .. } => {
                let threads = self.threads.as_ref()?.as_ref().ok()?;
                let thread_index = threads.iter().position(|t| &t.id == thread_id)?;
                let placed = &self.thread_cache.as_ref()?.placed;
                if placed.unplaced.contains(&thread_index) {
                    return Some(0);
                }
                let row_index = placed.by_row.iter().find_map(|(&row_index, indices)| {
                    indices.contains(&thread_index).then_some(row_index)
                })?;
                self.item_for_underlying_row(row_index)
            }
        }
    }

    /// Logical `(side, line)` anchor of a diff list item in the current layout.
    fn item_line_anchor(&self, item_ix: usize) -> Option<(DiffSide, usize)> {
        let slot_index = item_ix.checked_sub(1)?;
        let row_index = match self.thread_cache.as_ref()?.slots.get(slot_index)? {
            DisplaySlot::Row(r) => *r,
            DisplaySlot::FoldedMove(_) => return None,
        };
        let shown = self.diff.as_ref()?.as_ref().ok()?;
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let prepared = self.active_prepared(selected)?;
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
        let prepared = self.active_prepared(selected)?;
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
        self.item_for_underlying_row(row_index)
    }

    fn toggle_diff_layout(&mut self, cx: &mut Context<Self>) {
        let top = self.diff_list.logical_scroll_top();
        let anchor = self.item_line_anchor(top.item_ix);
        self.side_by_side = !self.side_by_side;
        self.record_diff_option("layout", if self.side_by_side { "split" } else { "unified" }, cx);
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
        if self.diff_search_open {
            self.recompute_diff_search(cx);
        }
        cx.notify();
    }

    fn load_diff(&mut self, cx: &mut Context<Self>) {
        // Its own count: reading the details again (which every change to
        // the worktrees does) must not throw away a diff on its way.
        self.diff_request += 1;
        let request = self.diff_request;
        let Some(wanted) = self.selected.clone() else {
            return;
        };
        let (owner, repo, number) = wanted.clone();
        let tools = self.tools.clone();
        let paths = self.paths.clone();
        let telemetry_enabled = self.review_telemetry_enabled();
        let is_light = theme::is_light();
        let diff_started = Instant::now();
        let need_load_state = !self.review_state_loaded
            || self
                .review_state
                .as_ref()
                .is_none_or(|s| s.owner != owner || s.repo != repo || s.number != number);
        let state_io = self.review_state_io.clone();
        let state_paths = self.paths.clone();
        let state_wanted = wanted.clone();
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
                    let raw_files = parse_unified_diff_raw(&diff);
                    let diff_text: Arc<str> = Arc::from(diff.as_str());
                    // A guide built before (for this head or an earlier one).
                    let cached_guide = paths.as_ref().and_then(|p| {
                        tempest_core::pr::understanding::load_latest_cached_guide(
                            p, &owner, &repo, number,
                        )
                    });
                    let digests: Vec<FileDigest> =
                        raw_files.iter().map(review_state::digest_file).collect();
                    let signals = signals::analyze_diff(&raw_files);
                    let now = now_ms();
                    if telemetry_enabled && let Some(p) = &paths {
                        let mechanical_files =
                            signals.mechanical.iter().filter(|m| m.is_some()).count();
                        let pure_move_files =
                            signals.moved_spans.iter().filter(|s| !s.is_empty()).count();
                        let _ = review_state::append_telemetry(
                            p,
                            &ReviewTelemetryEvent::PrOpened {
                                pr: format!("{owner}/{repo}#{number}"),
                                head_oid: head_oid.clone(),
                                file_count: raw_files.len(),
                                logic_lines: signals.stats.logic_lines_to_read,
                                total_lines: signals.stats.total_changed_lines,
                                mechanical_files,
                                pure_move_files,
                                diff_load_ms: Some(diff_started.elapsed().as_millis() as u64),
                                cached_guide_hit: Some(cached_guide.is_some()),
                                ts_ms: now,
                            },
                        );
                    }
                    let files: Vec<Arc<DiffFile>> = raw_files.into_iter().map(Arc::new).collect();
                    let first = files.first().filter(|file| !file.binary).map(|file| {
                        prepare_patch_diff(
                            &file.path,
                            file.old_path.as_deref(),
                            &file.rows,
                            is_light,
                        )
                    });
                    Ok::<_, String>((
                        head_oid,
                        files,
                        first,
                        digests,
                        signals,
                        diff_text,
                        cached_guide,
                    ))
                })
                .await;
            // Read persisted review state through the serialized I/O queue so any
            // earlier save or switched-PR prune lands on disk before we read it.
            let loaded_state = if need_load_state && loaded.is_ok() {
                let (owner, repo, number) = state_wanted;
                state_io
                    .run(cx.background_executor(), move || {
                        state_paths
                            .as_ref()
                            .map(|p| review_state::load_state(p, &owner, &repo, number))
                            .unwrap_or_else(|| PrReviewState::new(&owner, &repo, number))
                    })
                    .await
            } else {
                None
            };
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request || this.selected.as_ref() != Some(&wanted) {
                    return;
                }
                let (ref owner, ref repo, number) = wanted;
                let current_light = theme::is_light();
                let mut needs_reprepare = false;
                match loaded {
                    Ok((head_oid, files, first, digests, signals, diff_text, cached_guide)) => {
                        let mut prepared = vec![None; files.len()];
                        if let Some(first) = first {
                            if first.is_light == current_light {
                                prepared[0] = Some(first.into());
                            } else {
                                needs_reprepare = true;
                            }
                        }
                        this.digests = digests;
                        this.signals = signals;
                        let same_pr_state = this.review_state.as_ref().is_some_and(|s| {
                            s.owner == *owner && s.repo == *repo && s.number == number
                        });
                        if this.review_state_loaded && same_pr_state {
                            // Keep the authoritative in-memory state across diff reloads so
                            // drafts or viewed marks changed while the diff was in flight
                            // (or before a background save landed) are never overwritten.
                            if let Some(state) = &mut this.review_state {
                                let (interdiff, dirty) =
                                    state.evaluate_interdiff(&head_oid, &this.digests, now_ms());
                                this.interdiff = interdiff;
                                if dirty {
                                    this.persist_review_state(cx);
                                }
                            }
                        } else {
                            let mut state = loaded_state
                                .unwrap_or_else(|| PrReviewState::new(owner, repo, number));
                            let mut merged = false;
                            if same_pr_state && let Some(local) = this.review_state.take() {
                                merged = merge_unhydrated_review_state(&mut state, local);
                            }
                            let (interdiff, dirty) =
                                state.evaluate_interdiff(&head_oid, &this.digests, now_ms());
                            this.review_state = Some(state);
                            this.review_state_loaded = true;
                            this.interdiff = interdiff;
                            if merged || dirty {
                                this.persist_review_state(cx);
                            }
                        }
                        this.file_contexts.clear();
                        this.file_context_failed.clear();
                        this.context_gen += 1;
                        this.markdown_diffs.clear();
                        this.loading_markdown = None;
                        this.html_diffs.clear();
                        this.loading_html.clear();
                        this.clear_html_surfaces();
                        this.loading_context = None;
                        this.expanded_moves.clear();
                        this.expanded_moves_gen += 1;
                        let current_head = head_oid.clone();
                        this.diff = Some(Ok(ShownDiff {
                            files,
                            selected: 0,
                            prepared,
                            scroll: DiffScroll::default(),
                            head_oid,
                        }));
                        this.workbench.diff_text = diff_text;
                        if let Some(guide) = cached_guide {
                            let newer = this
                                .workbench
                                .loaded_guide()
                                .is_none_or(|shown| guide.generated_at_ms > shown.generated_at_ms);
                            let current = guide.head_oid == current_head;
                            // The brief may have been read before the head was known.
                            if newer || (current && !this.workbench.sidebar_settled) {
                                this.set_guide(guide, current, cx);
                            }
                        } else if !this.workbench.sidebar_settled
                            && let Some(shown) = this.workbench.loaded_guide()
                            && shown.head_oid == current_head
                            && !shown.chapters.is_empty()
                        {
                            this.workbench.sidebar_mode = workbench::SidebarMode::Guided;
                            this.workbench.sidebar_settled = true;
                        }
                        this.load_familiarity(cx);
                        this.sync_ai_context_marks(cx);
                        this.load_blast_radius(cx);
                        this.start_dwell();
                    }
                    Err(error) => {
                        this.diff = Some(Err(error));
                        this.pending_critique = None;
                    }
                }
                this.showing_orphaned = false;
                this.thread_cache = None;
                if needs_reprepare {
                    this.prepare_diff_file(0, cx);
                }
                this.reset_diff_list();
                if this.workbench.guided() && this.workbench.pending_jump.is_none() {
                    this.open_first_chapter_file(cx);
                }
                if let Some(Ok(shown)) = &this.diff {
                    let selected = shown.selected;
                    this.ensure_file_context(selected, false, false, cx);
                }
                this.apply_pending_jump(cx);
                this.ensure_rendered_preview(cx);
                cx.notify();
            });
            // A critique finding the reviewer added before the diff was
            // there: add it now (which needs the window, for its text).
            let window = this
                .update(cx, |this, _| this.pending_critique.is_some().then_some(this.window))
                .ok()
                .flatten();
            if let Some(window) = window {
                let _ = cx.update_window(window, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        if matches!(this.diff, Some(Ok(_)))
                            && let Some(finding) = this.pending_critique.take()
                        {
                            this.add_critique_to_review(finding, window, cx);
                        }
                    });
                });
            }
        })
        .detach();
    }

    fn load_familiarity(&mut self, cx: &mut Context<Self>) {
        let Some(repo_path) = self.local_repo_path() else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        if shown.files.is_empty() {
            return;
        }
        self.familiarity_request += 1;
        let request = self.familiarity_request;
        let wanted = self.selected.clone();
        let tools = self.tools.clone();
        let paths: Vec<String> = shown.files.iter().map(|f| f.path.clone()).collect();
        cx.spawn(async move |this, cx| {
            let fam = cx
                .background_executor()
                .spawn(async move { signals::fetch_git_familiarity(&tools, &repo_path, &paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.familiarity_request != request || this.selected != wanted {
                    return;
                }
                this.familiarity = fam;
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_ai_context_marks(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = self.local_worktree_path() else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let base = PathBuf::from(&worktree);
        let full_paths: Vec<String> =
            shown.files.iter().map(|f| base.join(&f.path).to_string_lossy().into_owned()).collect();
        ai_context_view::mark(self, cx, |view| &mut view.ai, full_paths, worktree);
    }

    fn load_selected_ai_context(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = self.local_worktree_path() else {
            return;
        };
        if !self.show_ai_context {
            return;
        }
        let file_path = self.diff.as_ref().and_then(|d| d.as_ref().ok()).and_then(|shown| {
            let file = shown.files.get(shown.selected)?;
            Some(PathBuf::from(&worktree).join(&file.path).to_string_lossy().into_owned())
        });
        ai_context_view::load(self, cx, |view| &mut view.ai, file_path, worktree);
    }

    fn toggle_ai_context(&mut self, cx: &mut Context<Self>) {
        self.show_ai_context = !self.show_ai_context;
        self.record_diff_option("ai_context", if self.show_ai_context { "on" } else { "off" }, cx);
        if self.show_ai_context {
            self.load_selected_ai_context(cx);
        }
        cx.notify();
    }

    fn persist_review_state(&self, cx: &mut Context<Self>) {
        // Wait until the selected PR's persisted state has been hydrated before
        // overwriting disk (load_diff will merge and save any earlier mutations).
        if !self.review_state_loaded {
            return;
        }
        let (Some(paths), Some(state)) = (self.paths.clone(), self.review_state.clone()) else {
            return;
        };
        self.review_state_io.enqueue(cx.background_executor(), move || {
            let _ = review_state::save_state(&paths, &state);
        });
    }

    fn refresh_interdiff_in_place(&mut self) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let head_oid = shown.head_oid.clone();
        if let Some(state) = &mut self.review_state {
            let (summary, _) = state.evaluate_interdiff(&head_oid, &self.digests, now_ms());
            self.interdiff = summary;
        }
    }

    fn toggle_viewed(&mut self, file_index: usize, cx: &mut Context<Self>) {
        let Some(digest) = self.digests.get(file_index).cloned() else {
            return;
        };
        let state = self.review_state.get_or_insert_with(|| {
            let (o, r, n) = self.selected.clone().unwrap_or_default();
            PrReviewState::new(&o, &r, n)
        });
        let now = now_ms();
        let viewed = state.toggle_file_viewed(&digest, now);
        self.refresh_interdiff_in_place();
        self.persist_review_state(cx);
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::FileViewedToggled {
                    pr,
                    path: digest.path,
                    viewed,
                    ts_ms: now,
                },
                cx,
            );
        }
        cx.notify();
    }

    fn acknowledge_interdiff(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let head_oid = shown.head_oid.clone();
        let changed = self.interdiff.changed_files;
        if let Some(state) = &mut self.review_state {
            state.acknowledge_head(&head_oid, &self.digests, now_ms());
        }
        self.refresh_interdiff_in_place();
        if self.file_filter == FileFilter::Changed {
            self.file_filter = FileFilter::All;
        }
        self.persist_review_state(cx);
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::InterdiffAcknowledged {
                    pr,
                    changed_files: changed,
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
        cx.notify();
    }

    fn expand_move_span(&mut self, file_index: usize, start_row: usize, cx: &mut Context<Self>) {
        self.expanded_moves.insert((file_index, start_row));
        self.expanded_moves_gen += 1;
        self.thread_cache = None;
        self.reset_diff_list();
        cx.notify();
    }

    fn toggle_fold_moves(&mut self, cx: &mut Context<Self>) {
        self.fold_moves = !self.fold_moves;
        self.record_diff_option("fold_moves", if self.fold_moves { "on" } else { "off" }, cx);
        self.thread_cache = None;
        self.reset_diff_list();
        cx.notify();
    }

    /// Show Markdown and HTML files rendered, or as text again.
    fn toggle_rendered_preview(&mut self, cx: &mut Context<Self>) {
        self.rendered_preview = !self.rendered_preview;
        let option =
            if self.selected_html_file().is_some() { "rendered_html" } else { "rendered_markdown" };
        self.record_diff_option(option, if self.rendered_preview { "on" } else { "off" }, cx);
        if self.rendered_preview {
            if self.is_selected_rendered_now() {
                self.diff_search_open = false;
                self.diff_search_matches.clear();
            }
            self.ensure_rendered_preview(cx);
        } else {
            self.clear_html_surfaces();
        }
        cx.notify();
    }

    pub(super) fn is_file_rendered_at(&self, file_index: usize) -> bool {
        let Some(Ok(shown)) = &self.diff else {
            return false;
        };
        let Some(file) = shown.files.get(file_index) else {
            return false;
        };
        (markdown_diff_view::offers_rendered(&file.path, file.binary) && !file.rows.is_empty())
            || Self::html_file_offered(file)
    }

    fn is_selected_rendered_now(&self) -> bool {
        self.rendered_preview
            && (self.selected_markdown_file().is_some() || self.selected_html_file().is_some())
    }

    fn html_file_offered(file: &DiffFile) -> bool {
        use tempest_core::vcs::git_changes::ChangeType;
        html_preview_view::offers_rendered(&file.path, file.binary)
            && (!file.rows.is_empty()
                || !matches!(
                    file.status,
                    ChangeType::Added | ChangeType::Deleted | ChangeType::Untracked
                ))
    }

    /// The file shown, when it is Markdown that can be read rendered.
    fn selected_markdown_file(&self) -> Option<(usize, Arc<DiffFile>)> {
        let Some(Ok(shown)) = &self.diff else {
            return None;
        };
        if self.showing_orphaned || shown.files.is_empty() {
            return None;
        }
        let selected = shown.selected.min(shown.files.len() - 1);
        let file = &shown.files[selected];
        (markdown_diff_view::offers_rendered(&file.path, file.binary) && !file.rows.is_empty())
            .then(|| (selected, file.clone()))
    }

    /// The file shown, when it is HTML that can be previewed rendered.
    fn selected_html_file(&self) -> Option<(usize, Arc<DiffFile>)> {
        let Some(Ok(shown)) = &self.diff else {
            return None;
        };
        if self.showing_orphaned || shown.files.is_empty() {
            return None;
        }
        let selected = shown.selected.min(shown.files.len() - 1);
        let file = &shown.files[selected];
        Self::html_file_offered(file).then(|| (selected, file.clone()))
    }

    fn ensure_rendered_preview(&mut self, cx: &mut Context<Self>) {
        if !self.rendered_preview {
            return;
        }
        self.ensure_markdown_diff(cx);
        self.ensure_html_diff(cx);
    }

    /// Work out the rendered changes of the Markdown file shown, if they
    /// are to be shown and are not known yet: both sides in full, from the
    /// patch itself when it adds or deletes the whole file, otherwise from
    /// the head commit (in a local clone, or else from GitHub).
    fn ensure_markdown_diff(&mut self, cx: &mut Context<Self>) {
        if !self.rendered_preview {
            return;
        }
        let Some((selected, file)) = self.selected_markdown_file() else {
            return;
        };
        if self.markdown_diffs.contains_key(&selected) || self.loading_markdown == Some(selected) {
            return;
        }
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let head_oid = shown.head_oid.clone();
        let Some((owner, repo, _)) = self.selected.clone() else {
            return;
        };
        let repo_path = self.local_repo_path();
        // A checkout that is behind would show other text than the diff's.
        let up_to_date = matches!(
            &self.detail,
            Some(Ok(detail)) if detail.local.as_ref().is_some_and(|l| l.up_to_date == Some(true))
        );
        let worktree = self.local_worktree_path().filter(|_| up_to_date).map(PathBuf::from);
        let cached_full_text = self.file_contexts.get(&selected).map(|ctx| ctx.full_text.clone());
        let tools = self.tools.clone();
        let request = self.diff_request;
        self.loading_markdown = Some(selected);
        cx.spawn(async move |this, cx| {
            let blocks = cx
                .background_executor()
                .spawn(async move {
                    use tempest_core::vcs::git_changes::ChangeType;
                    let rows = match file.status {
                        ChangeType::Added | ChangeType::Deleted | ChangeType::Untracked => {
                            file.rows.clone()
                        }
                        _ => {
                            let text = match cached_full_text {
                                Some(cached) => (*cached).clone(),
                                None => {
                                    let local = repo_path.as_deref().and_then(|repo_path| {
                                        signals::read_local_file_at_head(
                                            &tools,
                                            repo_path,
                                            worktree.as_deref(),
                                            &head_oid,
                                            &file.path,
                                        )
                                    });
                                    match local {
                                        Some(text) => text,
                                        None => review::fetch_file_at(
                                            &tools, &owner, &repo, &head_oid, &file.path,
                                        )?,
                                    }
                                }
                            };
                            signals::expand_diff_with_full_context(&file, &text)
                        }
                    };
                    let (old, new) = markdown_diff::sides_from_rows(&rows);
                    Ok(markdown_diff::diff_blocks(&old, &new))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.loading_markdown == Some(selected) {
                    this.loading_markdown = None;
                }
                if this.diff_request != request {
                    return;
                }
                this.markdown_diffs.insert(selected, blocks.map(Rc::new));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Load and sandbox both sides of the selected HTML file off the main
    /// thread: from the patch itself when the file was added or deleted,
    /// otherwise by expanding the patch with the head file (reusing any
    /// already-loaded full context, then local git/worktree, then GitHub).
    fn ensure_html_diff(&mut self, cx: &mut Context<Self>) {
        if !self.rendered_preview {
            return;
        }
        let Some((selected, file)) = self.selected_html_file() else {
            return;
        };
        if matches!(self.html_diffs.get(&selected), Some(Ok(_)))
            || self.loading_html.contains(&selected)
        {
            return;
        }
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let needs_full_head = !matches!(
            file.status,
            tempest_core::vcs::git_changes::ChangeType::Added
                | tempest_core::vcs::git_changes::ChangeType::Deleted
                | tempest_core::vcs::git_changes::ChangeType::Untracked
        );
        let cached_full_text = self.file_contexts.get(&selected).map(|ctx| ctx.full_text.clone());
        // If `ensure_file_context` is already fetching this exact file's head
        // text, wait for it instead of issuing a duplicate local/GitHub read;
        // `ensure_file_context` calls `ensure_html_diff` when it settles.
        if needs_full_head && cached_full_text.is_none() && self.loading_context == Some(selected) {
            self.html_diffs.remove(&selected);
            cx.notify();
            return;
        }
        let head_oid = shown.head_oid.clone();
        let Some((owner, repo, _)) = self.selected.clone() else {
            return;
        };
        let repo_path = self.local_repo_path();
        let up_to_date = matches!(
            &self.detail,
            Some(Ok(detail)) if detail.local.as_ref().is_some_and(|l| l.up_to_date == Some(true))
        );
        let worktree = self.local_worktree_path().filter(|_| up_to_date).map(PathBuf::from);
        let tools = self.tools.clone();
        let request = self.diff_request;
        self.html_diffs.remove(&selected);
        self.loading_html.insert(selected);
        cx.spawn(async move |this, cx| {
            let sides = cx
                .background_executor()
                .spawn(async move {
                    use tempest_core::html_preview::MAX_HTML_PREVIEW_BYTES;
                    use tempest_core::vcs::git_changes::ChangeType;
                    match file.status {
                        ChangeType::Added | ChangeType::Deleted | ChangeType::Untracked => {
                            HtmlDiffSides::from_rows(file.status, &file.rows)
                        }
                        _ => {
                            let text = match cached_full_text {
                                Some(cached) => (*cached).clone(),
                                None => {
                                    let local = repo_path.as_deref().and_then(|repo_path| {
                                        signals::read_local_file_at_head(
                                            &tools,
                                            repo_path,
                                            worktree.as_deref(),
                                            &head_oid,
                                            &file.path,
                                        )
                                    });
                                    match local {
                                        Some(text) => text,
                                        None => review::fetch_file_at(
                                            &tools, &owner, &repo, &head_oid, &file.path,
                                        )?,
                                    }
                                }
                            };
                            if text.len() > MAX_HTML_PREVIEW_BYTES {
                                return Err(
                                    "HTML file is too large to render (over 5 MB).".to_owned()
                                );
                            }
                            if file.rows.is_empty() {
                                return HtmlDiffSides::from_unchanged(&text);
                            }
                            let rows = signals::expand_diff_with_full_context(&file, &text);
                            HtmlDiffSides::from_rows(file.status, &rows)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.loading_html.remove(&selected);
                if this.diff_request != request {
                    return;
                }
                if sides.is_ok() || !matches!(this.html_diffs.get(&selected), Some(Ok(_))) {
                    this.html_diffs.insert(selected, sides.map(Rc::new));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn clear_html_surfaces(&mut self) {
        self.html_surface_after = None;
        self.html_surface_before = None;
    }

    /// Keep the sandboxed HTML preview surfaces synchronized with the active
    /// HTML file and mode, releasing them when no rendered HTML file is shown.
    fn sync_html_surfaces(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active =
            (self.page == Page::Changes && self.rendered_preview && !self.showing_orphaned)
                .then(|| {
                    let (selected, _) = self.selected_html_file()?;
                    let sides = self.html_diffs.get(&selected)?.as_ref().ok()?.clone();
                    Some((selected, sides))
                })
                .flatten();

        let Some((selected, sides)) = active else {
            self.clear_html_surfaces();
            return;
        };

        let mode = sides.effective_mode(self.html_preview_mode);
        let need_after = matches!(mode, HtmlPreviewMode::After | HtmlPreviewMode::SideBySide);
        let need_before = matches!(mode, HtmlPreviewMode::Before | HtmlPreviewMode::SideBySide);

        if need_after && let Some(after_html) = sides.after.as_deref() {
            let surface = self.html_surface_after.get_or_insert_with(|| {
                HtmlWebSurface::new(self.html_open_url_tx.clone(), window, cx)
            });
            surface.ensure_window(window, cx);
            surface.load_if_needed(
                HtmlSurfaceKey {
                    diff_request: self.diff_request,
                    file_index: selected,
                    is_after: true,
                },
                after_html,
            );
        } else if sides.after.is_none() {
            self.html_surface_after = None;
        }

        if need_before && let Some(before_html) = sides.before.as_deref() {
            let surface = self.html_surface_before.get_or_insert_with(|| {
                HtmlWebSurface::new(self.html_open_url_tx.clone(), window, cx)
            });
            surface.ensure_window(window, cx);
            surface.load_if_needed(
                HtmlSurfaceKey {
                    diff_request: self.diff_request,
                    file_index: selected,
                    is_after: false,
                },
                before_html,
            );
        } else if sides.before.is_none() {
            self.html_surface_before = None;
        }
    }

    fn render_html_preview(&self, sides: &HtmlDiffSides, cx: &mut Context<Self>) -> AnyElement {
        let mode = sides.effective_mode(self.html_preview_mode);
        let mut bar = div()
            .h(px(30.))
            .flex_none()
            .px_3()
            .border_b_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(11.));

        if sides.has_both_sides() {
            let mode_pill = |id: &'static str, label: &'static str, target: HtmlPreviewMode| {
                chrome::seg_pill(id, label, mode == target).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if this.html_preview_mode != target {
                            this.html_preview_mode = target;
                            cx.notify();
                        }
                    },
                ))
            };
            bar = bar
                .child(mode_pill("review-html-mode-after", "After", HtmlPreviewMode::After))
                .child(mode_pill("review-html-mode-before", "Before", HtmlPreviewMode::Before))
                .child(mode_pill(
                    "review-html-mode-split",
                    "Side by Side",
                    HtmlPreviewMode::SideBySide,
                ));
        } else if sides.unchanged {
            bar = bar.child(div().text_color(theme::subtext()).child("Unchanged content"));
        } else if sides.after.is_some() {
            bar = bar.child(div().text_color(theme::green()).child("Added file"));
        } else if sides.before.is_some() {
            bar = bar.child(div().text_color(theme::red()).child("Deleted file"));
        }

        bar = bar.child(div().flex_1()).child(
            div()
                .text_color(theme::overlay())
                .child("Sandboxed preview · scripts & external resources blocked"),
        );

        let pane = |surface: Option<&HtmlWebSurface>, selector: &'static str| -> AnyElement {
            match surface {
                Some(surface) => surface.element(selector),
                None => div().size_full().min_h_0().into_any_element(),
            }
        };

        let content: AnyElement = match mode {
            HtmlPreviewMode::After => {
                pane(self.html_surface_after.as_ref(), "html-preview-pane-after")
            }
            HtmlPreviewMode::Before => {
                pane(self.html_surface_before.as_ref(), "html-preview-pane-before")
            }
            HtmlPreviewMode::SideBySide => div()
                .size_full()
                .min_h_0()
                .flex()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .border_r_1()
                        .border_color(theme::surface0())
                        .child(
                            div()
                                .h(px(22.))
                                .flex_none()
                                .px_3()
                                .border_b_1()
                                .border_color(theme::surface0())
                                .flex()
                                .items_center()
                                .text_size(px(11.))
                                .text_color(theme::red())
                                .child("Before"),
                        )
                        .child(div().flex_1().min_h_0().w_full().child(pane(
                            self.html_surface_before.as_ref(),
                            "html-preview-pane-before",
                        ))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(22.))
                                .flex_none()
                                .px_3()
                                .border_b_1()
                                .border_color(theme::surface0())
                                .flex()
                                .items_center()
                                .text_size(px(11.))
                                .text_color(theme::green())
                                .child("After"),
                        )
                        .child(div().flex_1().min_h_0().w_full().child(pane(
                            self.html_surface_after.as_ref(),
                            "html-preview-pane-after",
                        ))),
                )
                .into_any_element(),
        };

        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .debug_selector(|| "html-preview-container".to_owned())
            .child(bar)
            .child(div().flex_1().min_h_0().w_full().overflow_hidden().child(content))
            .into_any_element()
    }

    /// Load full new-side file text for `file_index` (local git / up-to-date
    /// worktree first, falling back to GitHub `contents` API), compute initial
    /// short-method auto-expansions and gap metadata, and prepare the expanded
    /// diff off the main thread.
    fn ensure_file_context(
        &mut self,
        file_index: usize,
        activate_full: bool,
        manual: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let Some(file) = shown.files.get(file_index).cloned() else {
            return;
        };
        if !context::is_expandable_file(&file) {
            return;
        }
        let is_light = theme::is_light();
        if let Some(existing) = self.file_contexts.get(&file_index)
            && existing.prepared.is_light == is_light
        {
            if activate_full && !existing.full_file {
                self.rebuild_file_context(file_index, true, None, cx);
            }
            return;
        }
        if !manual && self.file_context_failed.contains(&file_index) {
            return;
        }
        if self.loading_context == Some(file_index) {
            return;
        }
        let Some((owner, repo, _)) = self.selected.clone() else {
            return;
        };
        let repo_path = self.local_repo_path();
        let up_to_date = matches!(
            &self.detail,
            Some(Ok(detail)) if detail.local.as_ref().is_some_and(|l| l.up_to_date == Some(true))
        );
        let worktree = self.local_worktree_path().filter(|_| up_to_date).map(PathBuf::from);
        let head_oid = shown.head_oid.clone();
        let tools = self.tools.clone();
        let request = self.diff_request;
        // If we already cached `full_text` and only need theme recolouring, reuse it.
        let cached_text = self
            .file_contexts
            .get(&file_index)
            .map(|c| (c.full_text.clone(), c.revealed.clone(), activate_full || c.full_file));
        self.loading_context = Some(file_index);
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move {
                    let (full_text, revealed, full_file) = match cached_text {
                        Some(cached) => cached,
                        None => {
                            let local = repo_path.as_deref().and_then(|repo_path| {
                                signals::read_local_file_at_head(
                                    &tools,
                                    repo_path,
                                    worktree.as_deref(),
                                    &head_oid,
                                    &file.path,
                                )
                            });
                            let text = match local {
                                Some(text) => text,
                                None => review::fetch_file_at(
                                    &tools, &owner, &repo, &head_oid, &file.path,
                                )
                                .ok()?,
                            };
                            let revealed = context::auto_revealed_ranges(&file, &text);
                            (Arc::new(text), revealed, activate_full)
                        }
                    };
                    let expanded =
                        context::build_expanded_diff(&file, &full_text, &revealed, full_file);
                    let parts = prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &expanded.rows,
                        is_light,
                    );
                    Some((full_text, revealed, expanded, parts, full_file))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.loading_context == Some(file_index) {
                    this.loading_context = None;
                }
                if this.diff_request != request {
                    return;
                }
                if let Some((full_text, revealed, expanded, parts, full_file)) = built
                    && parts.is_light == theme::is_light()
                {
                    let is_selected = matches!(
                        &this.diff,
                        Some(Ok(s)) if !this.showing_orphaned && s.selected == file_index
                    );
                    let top = is_selected.then(|| this.diff_list.logical_scroll_top());
                    let anchor = top
                        .filter(|t| t.item_ix > 0)
                        .and_then(|t| this.item_line_anchor(t.item_ix));
                    this.file_contexts.insert(
                        file_index,
                        FileContextState {
                            full_text,
                            revealed,
                            expanded,
                            prepared: parts.into(),
                            full_file,
                        },
                    );
                    this.file_context_failed.remove(&file_index);
                    if matches!(this.html_diffs.get(&file_index), Some(Err(_))) {
                        this.html_diffs.remove(&file_index);
                    }
                    this.context_gen += 1;
                    if is_selected {
                        this.thread_cache = None;
                        this.reset_diff_list();
                        this.composer_item = this.resolve_composer_item();
                        if this.pending_scroll_line.is_some() {
                            this.apply_pending_scroll_line();
                        } else if let (Some(top), Some((side, line))) = (top, anchor)
                            && let Some(new_item) = this.item_for_line_anchor(side, line)
                        {
                            this.diff_list.scroll_to(ListOffset {
                                item_ix: new_item,
                                offset_in_item: top.offset_in_item,
                            });
                        }
                        if this.diff_search_open {
                            this.recompute_diff_search(cx);
                        }
                        if this.rendered_preview {
                            this.ensure_html_diff(cx);
                        }
                    }
                } else {
                    this.file_context_failed.insert(file_index);
                    if manual {
                        this.show_toast(
                            "Could not load full file context for this commit.",
                            true,
                            cx,
                        );
                    }
                    let is_selected = matches!(
                        &this.diff,
                        Some(Ok(s)) if !this.showing_orphaned && s.selected == file_index
                    );
                    if is_selected
                        && this.rendered_preview
                        && !matches!(this.html_diffs.get(&file_index), Some(Ok(_)))
                    {
                        this.ensure_html_diff(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Rebuild an already-loaded file's expanded diff off the main thread after
    /// changing `revealed` ranges or toggling `full_file`.
    fn rebuild_file_context(
        &mut self,
        file_index: usize,
        full_file: bool,
        scroll_to_line: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let Some(file) = shown.files.get(file_index).cloned() else {
            return;
        };
        let Some(existing) = self.file_contexts.get(&file_index) else {
            return;
        };
        let full_text = existing.full_text.clone();
        let revealed = existing.revealed.clone();
        let request = self.diff_request;
        let is_light = theme::is_light();
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move {
                    let expanded =
                        context::build_expanded_diff(&file, &full_text, &revealed, full_file);
                    let parts = prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &expanded.rows,
                        is_light,
                    );
                    (full_text, revealed, expanded, parts)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request || built.3.is_light != theme::is_light() {
                    return;
                }
                let is_selected = matches!(
                    &this.diff,
                    Some(Ok(s)) if !this.showing_orphaned && s.selected == file_index
                );
                let top = is_selected.then(|| this.diff_list.logical_scroll_top());
                let anchor =
                    top.filter(|t| t.item_ix > 0).and_then(|t| this.item_line_anchor(t.item_ix));
                let (full_text, revealed, expanded, parts) = built;
                this.file_contexts.insert(
                    file_index,
                    FileContextState {
                        full_text,
                        revealed,
                        expanded,
                        prepared: parts.into(),
                        full_file,
                    },
                );
                this.context_gen += 1;
                if is_selected {
                    this.thread_cache = None;
                    this.reset_diff_list();
                    this.composer_item = this.resolve_composer_item();
                    if let Some(target_line) = scroll_to_line
                        && let Some(item_ix) =
                            this.item_for_line_anchor(DiffSide::Right, target_line)
                    {
                        this.diff_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
                    } else if let (Some(top), Some((side, line))) = (top, anchor)
                        && let Some(new_item) = this.item_for_line_anchor(side, line)
                    {
                        this.diff_list.scroll_to(ListOffset {
                            item_ix: new_item,
                            offset_in_item: top.offset_in_item,
                        });
                    }
                    if this.diff_search_open {
                        this.recompute_diff_search(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reveal an additional range of hidden context lines in `file_index`
    /// (for example `↑ Top of <method>`, `↑ 20`, `↓ 20`, or `All`).
    fn expand_context_range(
        &mut self,
        file_index: usize,
        range: LineRange,
        scroll_to_line: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some(existing) = self.file_contexts.get_mut(&file_index) else {
            self.ensure_file_context(file_index, false, true, cx);
            return;
        };
        context::add_revealed_range(&mut existing.revealed, range);
        self.rebuild_file_context(file_index, false, scroll_to_line, cx);
    }

    fn toggle_full_context(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        if let Some(existing) = self.file_contexts.get(&selected)
            && existing.prepared.is_light == theme::is_light()
        {
            let next_full = !existing.full_file;
            self.record_diff_option("full_context", if next_full { "on" } else { "off" }, cx);
            self.rebuild_file_context(selected, next_full, None, cx);
            return;
        }
        self.record_diff_option("full_context", "on", cx);
        self.ensure_file_context(selected, true, true, cx);
    }

    fn jump_to_file_line(
        &mut self,
        file_index: usize,
        line: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if line.is_some() && self.rendered_preview && self.is_file_rendered_at(file_index) {
            self.rendered_preview = false;
            self.clear_html_surfaces();
        }
        self.pending_scroll_line = line.map(|l| (file_index, l, None));
        let already_selected =
            matches!(&self.diff, Some(Ok(s)) if !self.showing_orphaned && s.selected == file_index);
        if !already_selected {
            self.select_diff_file(file_index, cx);
        }
        self.apply_pending_scroll_line();
        cx.notify();
    }

    fn apply_pending_scroll_line(&mut self) {
        let Some((target_file, target_line, side)) = self.pending_scroll_line else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        if shown.selected != target_file || self.active_prepared(target_file).is_none() {
            return;
        }
        if self.is_selected_rendered_now() {
            self.rendered_preview = false;
            self.clear_html_surfaces();
        }
        self.ensure_thread_cache();
        let item = match side {
            Some(side) => self.item_for_line_anchor(side, target_line),
            None => self
                .item_for_line_anchor(DiffSide::Right, target_line)
                .or_else(|| self.item_for_line_anchor(DiffSide::Left, target_line)),
        };
        if let Some(item_ix) = item {
            self.diff_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
        }
        self.pending_scroll_line = None;
    }

    fn file_matches_filters(&self, index: usize) -> bool {
        let status =
            self.interdiff.file_statuses.get(index).copied().unwrap_or(FileReviewStatus::Unviewed);
        let status_ok = match self.file_filter {
            FileFilter::All => true,
            FileFilter::Unviewed => status != FileReviewStatus::Viewed,
            FileFilter::Changed => status == FileReviewStatus::ChangedSinceLastLook,
        };
        if !status_ok {
            return false;
        }
        if let Some(wanted) = self.category_filter {
            return self.signals.categories.get(index).copied() == Some(wanted);
        }
        true
    }

    fn visible_file_indices(&self) -> Vec<usize> {
        let Some(Ok(shown)) = &self.diff else {
            return Vec::new();
        };
        let mut normal = Vec::new();
        let mut mechanical = Vec::new();
        for idx in 0..shown.files.len() {
            if !self.file_matches_filters(idx) {
                continue;
            }
            if self.signals.is_mechanical(idx) {
                mechanical.push(idx);
            } else {
                normal.push(idx);
            }
        }
        if self.workbench.guided() {
            let (groups, others) = self.guided_groups(&normal);
            let mut ordered: Vec<usize> = Vec::new();
            for index in groups.into_iter().flat_map(|(_, files)| files).chain(others) {
                if !ordered.contains(&index) {
                    ordered.push(index);
                }
            }
            normal = ordered;
        }
        if self.show_mechanical || normal.is_empty() {
            normal.extend(mechanical);
        }
        normal
    }

    fn step_visible_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible = self.visible_file_indices();
        if visible.is_empty() {
            return;
        }
        let current = match &self.diff {
            Some(Ok(shown)) => shown.selected,
            _ => return,
        };
        let next = match visible.iter().position(|&i| i == current) {
            Some(pos) => {
                let target = (pos as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
                visible[target]
            }
            None => visible[0],
        };
        self.select_diff_file(next, cx);
    }

    fn jump_hunk(&mut self, forward: bool, cx: &mut Context<Self>) {
        let selected = match &self.diff {
            Some(Ok(shown)) if !shown.files.is_empty() => shown.selected.min(shown.files.len() - 1),
            _ => return,
        };
        self.ensure_thread_cache();
        let Some(prepared) = self.active_prepared(selected) else {
            return;
        };
        let Some(cache) = &self.thread_cache else {
            return;
        };
        let mut hunk_items = Vec::new();
        for (slot_idx, slot) in cache.slots.iter().enumerate() {
            let is_hunk = match slot {
                DisplaySlot::FoldedMove(_) => true,
                DisplaySlot::Row(r) => {
                    if self.side_by_side {
                        prepared.pairs.get(*r).is_some_and(|(l, r)| {
                            l.as_ref().is_some_and(|x| x.kind == RowKind::Gap)
                                || r.as_ref().is_some_and(|x| x.kind == RowKind::Gap)
                        })
                    } else {
                        prepared.rows.get(*r).is_some_and(|x| x.kind == RowKind::Gap)
                    }
                }
            };
            if is_hunk {
                hunk_items.push(slot_idx + 1);
            }
        }
        if hunk_items.is_empty() {
            return;
        }
        let top = self.diff_list.logical_scroll_top().item_ix;
        let target = if forward {
            hunk_items.iter().copied().find(|&ix| ix > top).or_else(|| hunk_items.first().copied())
        } else {
            hunk_items
                .iter()
                .rev()
                .copied()
                .find(|&ix| ix < top)
                .or_else(|| hunk_items.last().copied())
        };
        if let Some(item_ix) = target {
            self.diff_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
            cx.notify();
        }
    }

    fn open_current_file_in_editor(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = self.local_worktree_path() else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let Some(file) = shown.files.get(shown.selected) else {
            return;
        };
        let top = self.diff_list.logical_scroll_top();
        let line = self
            .item_line_anchor(top.item_ix)
            .map(|(_, l)| l)
            .or_else(|| file.rows.iter().find_map(|r| r.new_line));
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::EditorOpened {
                    pr,
                    path: file.path.clone(),
                    line,
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
        cx.emit(PrReviewEvent::OpenFile {
            worktree,
            path: file.path.clone(),
            line,
            builtin_only: false,
        });
    }

    fn recompute_diff_search(&mut self, cx: &mut Context<Self>) {
        self.diff_search_matches.clear();
        self.diff_search_current = 0;
        let query = self.diff_search.read(cx).value().to_lowercase();
        if query.is_empty() {
            cx.notify();
            return;
        }
        let selected = match &self.diff {
            Some(Ok(shown)) if !shown.files.is_empty() => shown.selected.min(shown.files.len() - 1),
            _ => return,
        };
        self.ensure_thread_cache();
        let Some(prepared) = self.active_prepared(selected) else {
            return;
        };
        let Some(cache) = &self.thread_cache else {
            return;
        };
        let mut matches = Vec::new();
        for (slot_idx, slot) in cache.slots.iter().enumerate() {
            let matched = match slot {
                DisplaySlot::FoldedMove(span) => span.peer_path.to_lowercase().contains(&query),
                DisplaySlot::Row(r) => {
                    if self.side_by_side {
                        prepared.pairs.get(*r).is_some_and(|(l, r)| {
                            l.as_ref().is_some_and(|x| x.text.to_lowercase().contains(&query))
                                || r.as_ref()
                                    .is_some_and(|x| x.text.to_lowercase().contains(&query))
                        })
                    } else {
                        prepared
                            .rows
                            .get(*r)
                            .is_some_and(|x| x.text.to_lowercase().contains(&query))
                    }
                }
            };
            if matched {
                matches.push(slot_idx + 1);
            }
        }
        self.diff_search_matches = matches;
        if let Some(&first) = self.diff_search_matches.first() {
            self.diff_list.scroll_to(ListOffset { item_ix: first, offset_in_item: px(0.) });
        }
        cx.notify();
    }

    fn step_diff_search(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.diff_search_matches.is_empty() {
            return;
        }
        let len = self.diff_search_matches.len() as isize;
        self.diff_search_current =
            ((self.diff_search_current as isize + delta).rem_euclid(len)) as usize;
        let item_ix = self.diff_search_matches[self.diff_search_current];
        self.diff_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
        cx.notify();
    }

    fn any_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.filter.read(cx).focus_handle(cx).is_focused(window)
            || self.comment.read(cx).focus_handle(cx).is_focused(window)
            || self.inline_comment.read(cx).focus_handle(cx).is_focused(window)
            || self.reviewer.read(cx).focus_handle(cx).is_focused(window)
            || self.question.read(cx).focus_handle(cx).is_focused(window)
            || self.diff_search.read(cx).focus_handle(cx).is_focused(window)
            || self.feedback_note.read(cx).focus_handle(cx).is_focused(window)
            || self.ask_input.read(cx).focus_handle(cx).is_focused(window)
            || self.checks_input_focused(window, cx)
    }

    fn save_beta_feedback(&mut self, cx: &mut Context<Self>) {
        let note = self.feedback_note.read(cx).value().trim().to_owned();
        if note.is_empty() {
            return;
        }
        let pr = self.current_pr_slug().unwrap_or_else(|| "general".to_owned());
        // Manual notes are written deliberately by the user even if automatic
        // statistics gathering is off.
        if let Some(paths) = self.paths.clone() {
            let event = ReviewTelemetryEvent::FeedbackNote { pr, note, ts_ms: now_ms() };
            cx.background_executor()
                .spawn(async move {
                    let _ = review_state::append_telemetry(&paths, &event);
                })
                .detach();
        }
        let input = self.feedback_note.clone();
        let _ = self.window.update(cx, |_, window, cx| {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        });
        self.show_toast("Beta note saved locally", false, cx);
    }

    fn copy_beta_debrief(&mut self, redact: bool, cx: &mut Context<Self>) {
        let Some(paths) = self.paths.clone() else {
            return self.show_toast("Telemetry storage is not configured.", true, cx);
        };
        cx.spawn(async move |this, cx| {
            let markdown = cx
                .background_executor()
                .spawn(async move {
                    review_state::summarize_telemetry_markdown(
                        &paths.review_telemetry_file(),
                        redact,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(markdown));
                let msg = if redact {
                    "Copied redacted beta debrief to clipboard"
                } else {
                    "Copied beta debrief to clipboard"
                };
                this.show_toast(msg, false, cx);
            });
        })
        .detach();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        let command = tempest_ui::keys::command_held(mods);
        if command && !mods.shift && !mods.alt && key == "b" {
            self.list_collapsed = !self.list_collapsed;
            cx.notify();
            return;
        }
        if command
            && !mods.shift
            && !mods.alt
            && key == "f"
            && self.checks_bar_open
            && self.checks.composer.is_none()
            && matches!(self.checks.log_state, checks::CheckLogState::Loaded { .. })
        {
            self.focus_check_log_search(window, cx);
            return;
        }
        if command
            && !mods.shift
            && !mods.alt
            && key == "f"
            && self.page == Page::Changes
            && !self.is_selected_rendered_now()
        {
            self.diff_search_open = true;
            self.diff_search.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
            return;
        }
        if key == "escape"
            && self.workbench.ask_target.is_some()
            && self.ask_input.read(cx).focus_handle(cx).is_focused(window)
        {
            self.close_ask(cx);
            self.focus.focus(window, cx);
            return;
        }
        if key == "escape" && self.review_bar_open {
            self.review_bar_open = false;
            self.focus.focus(window, cx);
            cx.notify();
            return;
        }
        if key == "escape" && self.checks_bar_open {
            if self.checks.composer.is_some() {
                self.checks.composer = None;
                self.focus.focus(window, cx);
                cx.notify();
                return;
            }
            self.close_checks_panel(cx);
            self.focus.focus(window, cx);
            return;
        }
        if key == "escape" && self.diff_search_open {
            self.diff_search_open = false;
            self.diff_search_matches.clear();
            self.focus.focus(window, cx);
            cx.notify();
            return;
        }
        if self.any_input_focused(window, cx) || mods.platform || mods.control || mods.alt {
            return;
        }
        match key {
            "down" => {
                self.scroll_active_page(60., cx);
                return;
            }
            "up" => {
                self.scroll_active_page(-60., cx);
                return;
            }
            "pagedown" => {
                self.scroll_active_page_by_viewport(0.85, cx);
                return;
            }
            "pageup" => {
                self.scroll_active_page_by_viewport(-0.85, cx);
                return;
            }
            "space" => {
                let factor = if mods.shift { -0.85 } else { 0.85 };
                self.scroll_active_page_by_viewport(factor, cx);
                return;
            }
            "home" => {
                self.scroll_active_page_to_edge(false, cx);
                return;
            }
            "end" => {
                self.scroll_active_page_to_edge(true, cx);
                return;
            }
            "left" | "right" if self.page == Page::Changes => {
                if let Some(Ok(shown)) = &self.diff
                    && shown.scroll.max_offset() > 0.
                {
                    let step = if key == "right" { 60. } else { -60. };
                    let next = shown.scroll.offset() + step;
                    if shown.scroll.set_offset(next) {
                        cx.notify();
                    }
                }
                return;
            }
            _ => {}
        }
        if self.page != Page::Changes {
            if key == "\\" {
                self.list_collapsed = !self.list_collapsed;
                cx.notify();
            }
            return;
        }
        match key {
            "j" => self.step_visible_file(1, cx),
            "k" => self.step_visible_file(-1, cx),
            "]" => self.jump_hunk(true, cx),
            "[" => self.jump_hunk(false, cx),
            "v" => {
                if let Some(Ok(shown)) = &self.diff {
                    let selected = shown.selected;
                    self.toggle_viewed(selected, cx);
                }
            }
            "s" => self.toggle_diff_layout(cx),
            "r" => self.toggle_rendered_preview(cx),
            "m" => self.toggle_fold_moves(cx),
            "n" => self.toggle_notes(cx),
            "o" => self.open_current_file_in_editor(cx),
            "\\" => {
                self.list_collapsed = !self.list_collapsed;
                cx.notify();
            }
            "/" if !self.is_selected_rendered_now() => {
                self.diff_search_open = true;
                self.diff_search.update(cx, |input, cx| input.focus(window, cx));
                cx.notify();
            }
            _ => {}
        }
    }

    fn scroll_active_page(&mut self, delta_y: f32, cx: &mut Context<Self>) {
        match self.active_page() {
            Page::Overview => {
                scroll_handle_by(&self.overview_scroll, delta_y);
                cx.notify();
            }
            Page::Guide => {
                scroll_handle_by(&self.guide_scroll, delta_y);
                cx.notify();
            }
            Page::AutoReview => {
                scroll_handle_by(&self.auto_review.scroll, delta_y);
                cx.notify();
            }
            Page::Changes if self.showing_orphaned => {
                scroll_handle_by(&self.orphaned_scroll, delta_y);
                cx.notify();
            }
            Page::Changes => {
                if self.diff_list.item_count() > 0 {
                    self.diff_list.scroll_by(px(delta_y));
                    cx.notify();
                }
            }
        }
    }

    fn scroll_active_page_by_viewport(&mut self, factor: f32, cx: &mut Context<Self>) {
        let viewport = match self.active_page() {
            Page::Overview => f32::from(self.overview_scroll.bounds().size.height),
            Page::Guide => f32::from(self.guide_scroll.bounds().size.height),
            Page::AutoReview => f32::from(self.auto_review.scroll.bounds().size.height),
            Page::Changes if self.showing_orphaned => {
                f32::from(self.orphaned_scroll.bounds().size.height)
            }
            Page::Changes => f32::from(self.diff_list.viewport_bounds().size.height),
        };
        let step = if viewport > 0. { viewport } else { 400. };
        self.scroll_active_page(step * factor, cx);
    }

    fn scroll_active_page_to_edge(&mut self, bottom: bool, cx: &mut Context<Self>) {
        match self.active_page() {
            Page::Overview => {
                scroll_handle_to_edge(&self.overview_scroll, bottom);
                cx.notify();
            }
            Page::Guide => {
                scroll_handle_to_edge(&self.guide_scroll, bottom);
                cx.notify();
            }
            Page::AutoReview => {
                scroll_handle_to_edge(&self.auto_review.scroll, bottom);
                cx.notify();
            }
            Page::Changes if self.showing_orphaned => {
                scroll_handle_to_edge(&self.orphaned_scroll, bottom);
                cx.notify();
            }
            Page::Changes => {
                if self.diff_list.item_count() > 0 {
                    if bottom {
                        self.diff_list.scroll_to_end();
                    } else {
                        self.diff_list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
                    }
                    cx.notify();
                }
            }
        }
    }

    fn select_diff_file(&mut self, index: usize, cx: &mut Context<Self>) {
        self.flush_dwell(cx);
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
        } else {
            self.apply_pending_scroll_line();
        }
        self.ensure_file_context(index, false, false, cx);
        if self.diff_search_open {
            self.recompute_diff_search(cx);
        }
        self.load_selected_ai_context(cx);
        self.markdown_scroll = ScrollHandle::new();
        self.ensure_rendered_preview(cx);
        self.start_dwell();
        if let Some(Ok(shown)) = &self.diff
            && let Some(file) = shown.files.get(index)
        {
            let path = file.path.clone();
            self.sync_chapter_to_file(&path);
        }
        self.upgrade_blast_with_lsp(cx);
        cx.notify();
    }

    fn select_orphaned_threads(&mut self, cx: &mut Context<Self>) {
        if self.showing_orphaned {
            return;
        }
        self.flush_dwell(cx);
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
                    this.ensure_thread_cache();
                    // Preserve scroll position on theme-only recolouring when
                    // the item count did not change.
                    let expected = this.diff_item_count();
                    let reset = this.diff_list.item_count() != expected;
                    if reset {
                        this.diff_list.reset(expected);
                    }
                    // A comment box opened while the file was preparing
                    // finds its row now.
                    this.composer_item = this.resolve_composer_item();
                    if !reset && let Some(item) = this.composer_item {
                        this.remeasure_diff_item(item);
                    }
                    this.apply_pending_scroll_line();
                    if this.diff_search_open {
                        this.recompute_diff_search(cx);
                    }
                    cx.emit(PrReviewEvent::SyncCheckContext);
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
        if self.is_selected_rendered_now() {
            self.rendered_preview = false;
            self.clear_html_surfaces();
        }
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
        let now_expanded = if !expanded.remove(&thread_id) {
            expanded.insert(thread_id);
            true
        } else {
            false
        };
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::ThreadResolvedToggled {
                    pr,
                    resolved: !now_expanded,
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
        self.remeasure_diff_item(item);
        cx.notify();
    }

    /// Queues the active `NewLine` composer draft into a batched pending review
    /// instead of posting immediately to GitHub.
    fn queue_pending_comment(&mut self, cx: &mut Context<Self>) {
        let Some(InlineComposer::NewLine { path, side, line, .. }) = self.composer.clone() else {
            return;
        };
        let body = self.inline_comment.read(cx).value().to_string();
        if body.trim().is_empty() {
            return self.show_toast("A comment is required.", true, cx);
        }
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let comment = PendingReviewComment {
            id: uuid::Uuid::new_v4().to_string(),
            path,
            side,
            line,
            body: body.trim().to_owned(),
        };
        let state =
            self.review_state.get_or_insert_with(|| PrReviewState::new(&owner, &repo, number));
        state.add_pending_comment(comment, now_ms());
        let count = state.pending_comments.len();
        self.persist_review_state(cx);
        let inline_comment = self.inline_comment.clone();
        let _ = self.window.update(cx, |_, window, cx| {
            inline_comment.update(cx, |input, cx| input.set_value("", window, cx));
        });
        self.close_composer(cx);
        self.remeasure_diff_all();
        self.show_toast(
            format!(
                "Added to pending review ({count} {})",
                if count == 1 { "comment" } else { "comments" }
            ),
            false,
            cx,
        );
    }

    fn remove_pending_comment(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.review_state
            && state.remove_pending_comment(id, now_ms())
        {
            self.persist_review_state(cx);
            self.remeasure_diff_all();
            cx.notify();
        }
    }

    fn clear_pending_comments(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.review_state
            && !state.pending_comments.is_empty()
        {
            state.clear_pending_comments(now_ms());
            self.persist_review_state(cx);
            self.remeasure_diff_all();
            cx.notify();
        }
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
        let (label, done, comment_kind, post) = match target {
            InlineComposer::NewLine { path, side, line, commit_id } => {
                if !review::is_commit_oid(&commit_id) {
                    return self.show_toast("Missing the commit to comment on.", true, cx);
                }
                let comment = NewLineComment { commit_id, path, line, side, body };
                ("Posting comment…", "Comment posted", "inline", Post::Line(comment))
            }
            InlineComposer::Reply { comment_id, .. } => {
                ("Posting reply…", "Reply posted", "reply", Post::Reply { comment_id, body })
            }
        };
        let pr_slug = format!("{owner}/{repo}#{number}");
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
                this.record_telemetry(
                    ReviewTelemetryEvent::CommentPosted {
                        pr: pr_slug,
                        comment_kind: comment_kind.to_owned(),
                        succeeded: outcome.is_ok(),
                        ts_ms: now_ms(),
                    },
                    cx,
                );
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
        clear: Option<ClearWhenDone>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Tools, &str, &str, u64) -> Result<(), String> + Send + 'static,
    ) {
        let Some(wanted) = self.selected.clone().filter(|_| self.busy.is_none()) else {
            return;
        };
        let (owner, repo, number) = wanted.clone();
        self.busy = Some(label);
        let (tools, done) = (self.tools.clone(), done.into());
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { work(&tools, &owner, &repo, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                let still_selected = this.selected.as_ref() == Some(&wanted);
                match outcome {
                    Ok(()) => {
                        // What was typed or queued is kept until it has really been sent,
                        // and only the exact items that were sent are cleared on success.
                        match clear {
                            Some(ClearWhenDone::Review { body, pending_ids }) => {
                                let matches_pr = this.review_state.as_ref().is_some_and(|s| {
                                    s.owner == wanted.0
                                        && s.repo == wanted.1
                                        && s.number == wanted.2
                                });
                                if matches_pr
                                    && let Some(state) = &mut this.review_state
                                    && state.remove_pending_comments(&pending_ids, now_ms()) > 0
                                    && this.review_state_loaded
                                {
                                    this.persist_review_state(cx);
                                }
                                if (!matches_pr || !this.review_state_loaded)
                                    && !pending_ids.is_empty()
                                    && let Some(paths) = this.paths.clone()
                                {
                                    // User switched PRs mid-submit (or switched back before
                                    // `load_diff` hydrated disk state): prune the sent comments
                                    // on the serialized I/O queue so they do not return.
                                    let (owner, repo, number) = wanted.clone();
                                    this.review_state_io.enqueue(
                                        cx.background_executor(),
                                        move || {
                                            let mut state = review_state::load_state(
                                                &paths, &owner, &repo, number,
                                            );
                                            if state.remove_pending_comments(&pending_ids, now_ms())
                                                > 0
                                            {
                                                let _ = review_state::save_state(&paths, &state);
                                            }
                                        },
                                    );
                                }

                                // Clear the summary only when the textarea still holds the exact
                                // body we just sent. If the user edited it or appended a critique
                                // finding while the submit was in flight, keep the whole draft
                                // untouched (and the bar open) rather than slicing text out from
                                // under an active edit. Because `self.comment` is shared across
                                // PRs, also clear a matching non-empty submitted body if the user
                                // switched PRs mid-submit, without touching the other PR's bar.
                                let summary_matches = this.comment.read(cx).value() == body;
                                if still_selected && summary_matches {
                                    this.review_bar_open = false;
                                }
                                if !body.is_empty() && summary_matches {
                                    let comment = this.comment.clone();
                                    let _ = this.window.update(cx, |_, window, cx| {
                                        comment
                                            .update(cx, |input, cx| input.set_value("", window, cx))
                                    });
                                }
                            }
                            Some(ClearWhenDone::Reviewer { login })
                                if this.reviewer.read(cx).value().trim() == login =>
                            {
                                let reviewer = this.reviewer.clone();
                                let _ = this.window.update(cx, |_, window, cx| {
                                    reviewer.update(cx, |input, cx| input.set_value("", window, cx))
                                });
                            }
                            Some(ClearWhenDone::Merge) => {
                                cx.emit(PrReviewEvent::PrMerged {
                                    owner: wanted.0.clone(),
                                    repo: wanted.1.clone(),
                                    number: wanted.2,
                                });
                            }
                            Some(ClearWhenDone::Reviewer { .. }) | None => {}
                        }
                        this.show_toast(done, false, cx)
                    }
                    Err(error) => {
                        if matches!(clear, Some(ClearWhenDone::Merge))
                            && review::is_merge_conflict_error(&error)
                        {
                            cx.emit(PrReviewEvent::MergeConflict {
                                owner: wanted.0.clone(),
                                repo: wanted.1.clone(),
                                number: wanted.2,
                            });
                        }
                        this.show_toast(error, true, cx)
                    }
                }
                this.lists_at = None;
                this.load_lists(cx);
                if still_selected {
                    this.load_detail(cx);
                    // A merge or a push changes what the diff is. Invalidate any
                    // in-flight `load_diff` even when we stay on Overview, so an older
                    // diff/state load cannot land after this action completed.
                    this.diff_request += 1;
                    this.diff = None;
                    this.threads = None;
                    this.thread_cache = None;
                    this.diff_list.reset(0);
                    if this.page == Page::Changes {
                        this.load_diff(cx);
                        this.load_threads(cx);
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn submit_review(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        let body = self.comment.read(cx).value().to_string();
        let pending =
            self.review_state.as_ref().map(|s| s.pending_comments.clone()).unwrap_or_default();
        if event != ReviewEvent::Approve && body.trim().is_empty() && pending.is_empty() {
            return self.show_toast("A comment is required.", true, cx);
        }
        let done = match event {
            ReviewEvent::Approve if !pending.is_empty() => {
                format!("Approved with {} comment(s)", pending.len())
            }
            ReviewEvent::Approve => "Approved".to_owned(),
            ReviewEvent::RequestChanges if !pending.is_empty() => {
                format!("Changes requested with {} comment(s)", pending.len())
            }
            ReviewEvent::RequestChanges => "Changes requested".to_owned(),
            ReviewEvent::Comment if !pending.is_empty() => {
                format!("Posted {} review comment(s)", pending.len())
            }
            ReviewEvent::Comment => "Comment posted".to_owned(),
        };
        if self.busy.is_some() || self.selected.is_none() {
            return;
        }
        let head_oid = self.current_head_oid();
        let pending_count = pending.len();
        let has_body = !body.trim().is_empty();
        let event_name = match event {
            ReviewEvent::Approve => "approve",
            ReviewEvent::RequestChanges => "request_changes",
            ReviewEvent::Comment => "comment",
        };
        let telemetry_enabled = self.review_telemetry_enabled();
        let telemetry_paths = self.paths.clone();
        let pending_ids: HashSet<String> = pending.iter().map(|c| c.id.clone()).collect();
        let clear = Some(ClearWhenDone::Review { body: body.clone(), pending_ids });
        self.act("Submitting the review…", done, clear, cx, move |tools, owner, repo, number| {
            let started = Instant::now();
            let result = review::submit_batched_review(
                tools, owner, repo, number, &head_oid, event, &body, &pending,
            );
            if telemetry_enabled && let Some(paths) = &telemetry_paths {
                let _ = review_state::append_telemetry(
                    paths,
                    &ReviewTelemetryEvent::ReviewSubmitted {
                        pr: format!("{owner}/{repo}#{number}"),
                        event: event_name.to_owned(),
                        pending_comments: pending_count,
                        has_body,
                        duration_ms: started.elapsed().as_millis() as u64,
                        succeeded: result.is_ok(),
                        ts_ms: now_ms(),
                    },
                );
            }
            result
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
        let clear = Some(ClearWhenDone::Reviewer { login: login.clone() });
        let done = format!("Review requested from {login}");
        self.act("Requesting a review…", done, clear, cx, move |tools, owner, repo, number| {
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
                this.act(
                    "Merging…",
                    "Merged",
                    Some(ClearWhenDone::Merge),
                    cx,
                    move |tools, owner, repo, number| {
                        review::merge(tools, owner, repo, number, method, &head)
                    },
                );
            });
        })
        .detach();
    }

    // --- Rendering ---

    fn render_lists(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.filter.read(cx).value().to_string();
        let now = now_ms();
        let mut list = div().id("review-lists").flex_1().min_h_0().overflow_y_scroll().pb_2();
        let mut total_all = 0usize;
        let mut total_shown = 0usize;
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
                    ("Needs my review", &lists.needs_my_review, true),
                    ("Needs my team's review", &lists.needs_team_review, true),
                    ("Mine", &lists.authored, false),
                ];
                for (title, prs, is_review_queue) in groups {
                    let filtered = review::filter_prs(prs, &query);
                    total_all += filtered.len();
                    let shown: Vec<&ListedPr> = filtered
                        .into_iter()
                        .filter(|pr| {
                            if self.queue_hide_drafts && pr.is_draft {
                                return false;
                            }
                            if self.queue_ready_only && is_review_queue {
                                if pr.is_draft {
                                    return false;
                                }
                                let key = (pr.owner.clone(), pr.repo.clone(), pr.number);
                                if let Some(triage) = self.triage.get(&key)
                                    && !triage.is_ready_for_review()
                                {
                                    return false;
                                }
                            }
                            true
                        })
                        .collect();
                    total_shown += shown.len();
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
        let queue_pill = chrome::seg_pill;
        let recent_only = self.config.pr_review_recent_only == Some(true);
        let ignored = self.config.pr_review_ignored_repos.clone().unwrap_or_default();
        let prebuild_on = self.config.pr_guide_prebuild == Some(true);
        let prebuild_label = match self.workbench.prebuild_progress {
            Some((done, total)) if self.workbench.prebuild_running => {
                format!("Pre-build {done}/{total}")
            }
            _ => "Pre-build Guides".to_owned(),
        };
        let queue_controls = div()
            .flex_none()
            .px_2()
            .pb_2()
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_0p5()
            .child(
                queue_pill("review-queue-ready-only", "Ready only", self.queue_ready_only)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.queue_ready_only = !this.queue_ready_only;
                        cx.notify();
                    })),
            )
            .child(
                queue_pill("review-queue-hide-drafts", "Hide drafts", self.queue_hide_drafts)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.queue_hide_drafts = !this.queue_hide_drafts;
                        cx.notify();
                    })),
            )
            .child(
                chrome::seg_pill(
                    "review-queue-recent",
                    format!("Last {} days", review::RECENT_DAYS),
                    recent_only,
                )
                .tooltip(|window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(
                        "List only pull requests updated in the last week",
                    )
                    .build(window, cx)
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    let ignored = this.config.pr_review_ignored_repos.clone().unwrap_or_default();
                    let recent_only = this.config.pr_review_recent_only != Some(true);
                    this.set_list_scope(ignored, recent_only, cx);
                })),
            )
            .when(!ignored.is_empty(), |row| {
                let view = self.weak_self.clone();
                let count = ignored.len();
                row.child(
                    Button::new("review-ignored-repos")
                        .ghost()
                        .xsmall()
                        .icon(IconName::EyeOff)
                        .label(format!("{count} ignored"))
                        .tooltip("Repositories left out of these lists")
                        .debug_selector(|| "review-ignored-repos".to_owned())
                        .dropdown_menu(move |mut menu, _, _| {
                            menu = menu.label("Click a repository to list it again");
                            for slug in &ignored {
                                let (view, slug) = (view.clone(), slug.clone());
                                menu = menu.item(PopupMenuItem::new(slug.clone()).on_click(
                                    move |_, _, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.unignore_repo(&slug, cx)
                                        });
                                    },
                                ));
                            }
                            menu
                        }),
                )
            })
            .child(
                chrome::seg_pill("review-prebuild-toggle", prebuild_label, prebuild_on)
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            "Build reading guides ahead of time for the pull requests waiting on you",
                        )
                        .build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = this.config.pr_guide_prebuild != Some(true);
                        this.config.pr_guide_prebuild = Some(next);
                        if !next {
                            this.workbench.prebuild_gen += 1;
                            this.workbench.prebuild_running = false;
                            this.workbench.prebuild_progress = None;
                        } else {
                            this.maybe_start_prebuild(cx);
                        }
                        cx.emit(PrReviewEvent::SetGuidePrebuild(next));
                        cx.notify();
                    })),
            )
            .when(
                (self.queue_ready_only || self.queue_hide_drafts) && total_all > total_shown,
                |row| {
                    row.child(div().flex_1()).child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child(format!("{total_shown}/{total_all}")),
                    )
                },
            );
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
                    .flex_none()
                    .p_2()
                    .pb_1()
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
                        chrome::tool_button(
                            "review-open-triage",
                            IconName::ListChecks,
                            None,
                            "Open PR Triage",
                        )
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(PrReviewEvent::OpenTriage);
                        })),
                    )
                    .child(
                        chrome::tool_button(
                            "review-refresh",
                            IconName::RefreshCw,
                            None,
                            "Look for pull requests again",
                        )
                        .loading(self.loading_lists)
                        .on_click(cx.listener(|this, _, _, cx| this.load_lists(cx))),
                    ),
            )
            .child(queue_controls)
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
        let triage = self.triage.get(&named);
        let wait_ms = review::waiting_age_ms(
            triage.and_then(|t| t.waiting_since.as_deref()),
            &pr.created_at,
            pr.is_draft,
            now,
        );
        let triage_row = {
            let mut pills: Vec<AnyElement> = Vec::new();
            let badge = |text: String, color: Hsla| {
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(color.opacity(0.14))
                    .text_size(px(10.))
                    .text_color(color)
                    .child(text)
                    .into_any_element()
            };
            if let Some(wait_ms) = wait_ms {
                let dur = review::format_waiting_duration(wait_ms);
                let color = match review::aging_tier(wait_ms) {
                    AgingTier::Stale => theme::red(),
                    AgingTier::Aging => theme::yellow(),
                    AgingTier::Fresh => theme::overlay(),
                };
                pills.push(badge(format!("⏱ {dur}"), color));
            }
            if let Some(triage) = triage {
                match triage.checks {
                    Some(ChecksRollup::Failing) => pills.push(badge("✗ CI".into(), theme::red())),
                    Some(ChecksRollup::Pending) => {
                        pills.push(badge("• CI".into(), theme::yellow()))
                    }
                    Some(ChecksRollup::Passing) => pills.push(badge("✓ CI".into(), theme::green())),
                    Some(ChecksRollup::None) | None => {}
                }
                if triage.mergeable == Mergeable::Conflicting {
                    pills.push(badge("✗ Conflicts".into(), theme::red()));
                }
                if !triage.approved_by.is_empty() {
                    let text = if triage.approved_by.len() == 1 {
                        format!("✓ {}", triage.approved_by[0])
                    } else {
                        format!("✓ {} +{}", triage.approved_by[0], triage.approved_by.len() - 1)
                    };
                    pills.push(badge(text, theme::green()));
                }
                if !triage.changes_requested_by.is_empty() {
                    let text = if triage.changes_requested_by.len() == 1 {
                        format!("✗ {}", triage.changes_requested_by[0])
                    } else {
                        format!(
                            "✗ {} +{}",
                            triage.changes_requested_by[0],
                            triage.changes_requested_by.len() - 1
                        )
                    };
                    pills.push(badge(text, theme::red()));
                }
            }
            if self.workbench.is_building_guide(&named) {
                pills.push(
                    div()
                        .id(SharedString::from(format!(
                            "review-building-{group}-{}/{}#{}",
                            pr.owner, pr.repo, pr.number
                        )))
                        .debug_selector({
                            let selector = format!(
                                "review-pr-building-{}/{}#{}",
                                pr.owner, pr.repo, pr.number
                            );
                            move || selector.clone()
                        })
                        .px_1()
                        .rounded_sm()
                        .bg(theme::yellow().opacity(0.14))
                        .text_size(px(10.))
                        .text_color(theme::yellow())
                        .child("✦ Building…")
                        .into_any_element(),
                );
            } else if self.workbench.is_guide_ready(&named) {
                pills.push(badge("✦ Guide".into(), theme::blue()));
            }
            if let Some(auto_pill) =
                self.render_auto_review_sidebar_pill(&pr.owner, &pr.repo, pr.number)
            {
                pills.push(auto_pill);
            }
            (!pills.is_empty())
                .then(|| div().pt_0p5().flex().flex_wrap().items_center().gap_1().children(pills))
        };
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
            .context_menu({
                let view = self.weak_self.clone();
                let (owner, repo) = (pr.owner.clone(), pr.repo.clone());
                move |menu, _, _| {
                    let (view, owner, repo) = (view.clone(), owner.clone(), repo.clone());
                    menu.item(PopupMenuItem::new(format!("Ignore {owner}/{repo}")).on_click(
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.ignore_repo(&owner, &repo, cx));
                        },
                    ))
                }
            })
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
            .children(triage_row)
            .into_any_element()
    }

    fn active_page(&self) -> Page {
        if self.page == Page::Guide && !self.has_guide_page() { Page::Overview } else { self.page }
    }

    fn render_guide(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div().w_full().flex().flex_col().gap_3().p_4();
        if let Some(guide) = self.render_guide_page_content(cx) {
            body = body.child(guide);
        }
        div()
            .id("review-guide")
            .debug_selector(|| "review-guide".to_owned())
            .track_scroll(&self.guide_scroll)
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    fn render_overview(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let open = matches!(detail.state, DetailState::Open | DetailState::Draft);
        let mut body = div().w_full().flex().flex_col().gap_3().p_4();

        // While a first guide build is in flight or failed, show its status here
        // until the Guide tab is available.
        if let Some(status) = self.render_guide_status_for_overview(cx) {
            body = body.child(status);
        }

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
                    move |_, _, _, cx| cx.emit(PrReviewEvent::ShowWorktree(shown.clone())),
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
                    ("review-ask-antigravity", "Ask Antigravity", PaneTabKind::Antigravity),
                    ("review-ask-vibe", "Ask Mistral Vibe", PaneTabKind::Vibe),
                ];
                let pr = review_sessions::pr_key(&detail.owner, &detail.repo, detail.number);
                let linked = self.review_sessions.kinds_for(&pr, &path);
                for (id, label, kind) in agents {
                    let (worktree, detail, pr) = (path.clone(), detail.clone(), pr.clone());
                    let name = label.trim_start_matches("Ask ");
                    let tip = if linked.contains(&kind) && !self.ask_fresh {
                        format!("Asks the {name} session already started for this pull request")
                    } else {
                        format!("Starts {name} in the worktree with the question")
                    };
                    ask = ask.child(
                        button(id, label)
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let question = this.question.read(cx).value().to_string();
                                this.question
                                    .update(cx, |input, cx| input.set_value("", window, cx));
                                let prompt = review::agent_prompt(&detail, &question);
                                let follow_up = review::agent_follow_up(&question);
                                cx.emit(PrReviewEvent::AskAgent {
                                    worktree: worktree.clone(),
                                    kind,
                                    label: format!("PR #{}", detail.number),
                                    pr: pr.clone(),
                                    prompt,
                                    follow_up,
                                    fresh: this.ask_fresh,
                                    link_session: true,
                                });
                            })),
                    );
                }
                // Offered once there is a session that asking would continue.
                if !linked.is_empty() {
                    ask = ask.child(
                        Checkbox::new("review-ask-fresh")
                            .small()
                            .checked(self.ask_fresh)
                            .label("New session")
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.ask_fresh = *checked;
                                cx.notify();
                            })),
                    );
                }
                asking = Some(ask);
            } else {
                let (repo_id, number) = (local.repo_id.clone(), detail.number);
                let slug = format!("{}/{}", detail.owner, detail.repo);
                row = row.child(button("review-check-out", "Check Out").on_click(cx.listener(
                    move |_, _, _, cx| {
                        cx.emit(PrReviewEvent::CheckOut {
                            repo_id: repo_id.clone(),
                            slug: slug.clone(),
                            number,
                            stay_in_review: false,
                        })
                    },
                )));
            }
            body = body.child(row).children(asking);
        }

        // Review-reply monitor (for the user's own checked-out pull requests).
        if let Some(monitor_el) = self.render_overview_monitor(detail, cx) {
            body = body.child(monitor_el);
        }

        // Deterministic comprehension signals (zero LLM): logic line delta,
        // local familiarity / "Who to ask", and capped sensitive-surface cues.
        if let Some(signals_card) = self.render_overview_signals(cx) {
            body = body.child(signals_card);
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
            let now = now_ms();
            let mut checks_el = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(section(format!("CHECKS  {}", detail.checks.len())).px_0());
            for (index, check) in detail.checks.iter().enumerate() {
                let (icon, color, _) = checks::check_state_icon(check.state);
                let duration = tempest_core::pr::checks::format_check_duration(check, now);
                let key = tempest_core::pr::checks::check_run_key(&detail.head_ref_oid, check);
                let check_for_click = check.clone();
                let mut row = div()
                    .id(SharedString::from(format!("review-overview-check-{index}")))
                    .debug_selector(move || format!("review-overview-check-{index}"))
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_0p5()
                    .px_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::surface0().opacity(0.6)))
                    .text_size(px(12.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_check_row(key.clone(), check_for_click.clone(), window, cx);
                    }))
                    .child(Icon::new(icon).with_size(px(13.)).text_color(color))
                    .child(div().truncate().child(check.name.clone()))
                    .children(
                        check
                            .workflow
                            .clone()
                            .map(|workflow| div().text_color(theme::overlay()).child(workflow)),
                    )
                    .children(duration.map(|dur| {
                        div()
                            .font_family(tempest_ui::theme::mono_font())
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(dur)
                    }));
                if let Some(url) = check.url.as_deref().and_then(safe_http_url).map(str::to_owned) {
                    row = row.child(
                        Button::new(SharedString::from(format!("overview-check-github-{index}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ExternalLink)
                            .tooltip("Open on GitHub")
                            .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                if let Some(ev) = Self::open_url_event(&url, event) {
                                    cx.emit(ev);
                                }
                            })),
                    );
                }
                checks_el = checks_el.child(row);
            }
            body = body.child(checks_el);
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

        // Review, and for the author, what to do with it. Hidden here while the
        // top Submit Review bar is open so `self.comment` is only mounted once.
        if open && !self.review_bar_open {
            let actions = self.render_review_actions(detail, "review", false, cx);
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
        div()
            .id("review-overview")
            .debug_selector(|| "review-overview".to_owned())
            .track_scroll(&self.overview_scroll)
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    fn render_overview_signals(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let has_diff = matches!(self.diff, Some(Ok(_)));
        let stats = self.signals.stats;
        let has_cues = !self.signals.attention_cues.is_empty();
        let has_fam = self.familiarity.is_some();
        if !has_diff && !has_fam {
            return None;
        }
        let mut card = div()
            .id("review-signals-card")
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .p_3()
            .flex()
            .flex_col()
            .gap_2();

        let mut meta = div().flex().flex_wrap().items_center().gap_3().text_size(px(12.));
        let breakdown_strip = has_diff.then(|| {
            let breakdown = self.signals.breakdown;
            let buckets: [(&'static str, &'static str, Option<FileCategory>); 5] = [
                ("review-breakdown-impl", "Implementation", Some(FileCategory::Implementation)),
                ("review-breakdown-tests", "Tests", Some(FileCategory::Tests)),
                ("review-breakdown-docs", "Documentation", Some(FileCategory::Documentation)),
                ("review-breakdown-generated", "Generated", Some(FileCategory::Generated)),
                ("review-breakdown-total", "Total", None),
            ];
            let mut row = div().flex().flex_wrap().items_center().gap_1p5();
            for (id, label, scope) in buckets {
                let count = breakdown.for_category(scope);
                let active = self.diff_scope == scope;
                let empty = count.files == 0 && scope.is_some();
                let mut pill = div()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .when(active, |el| el.bg(theme::surface1()).border_color(theme::blue()))
                    .when(!active, |el| {
                        el.bg(theme::base())
                            .border_color(theme::surface0())
                            .hover(|s| s.bg(theme::surface0()))
                    })
                    .when(empty && !active, |el| el.opacity(0.55))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_diff_scope(scope, cx);
                        this.category_filter = scope;
                    }))
                    .child(
                        div()
                            .text_color(if active { theme::text() } else { theme::subtext() })
                            .child(label),
                    )
                    .child(div().text_color(theme::green()).child(format!("+{}", count.additions)))
                    .child(div().text_color(theme::red()).child(format!("−{}", count.deletions)));
                if count.files > 0 {
                    let unit = if count.files == 1 { "file" } else { "files" };
                    pill = pill.child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child(format!("· {} {unit}", count.files)),
                    );
                }
                row = row.child(pill);
            }
            row
        });
        if has_diff {
            let mut folded_parts = Vec::new();
            if stats.mechanical_lines > 0 {
                folded_parts.push(format!("{} mechanical", stats.mechanical_lines));
            }
            if stats.pure_moved_lines > 0 {
                folded_parts.push(format!("{} moved verbatim", stats.pure_moved_lines));
            }
            if !folded_parts.is_empty() {
                meta = meta.child(
                    div()
                        .text_color(theme::subtext())
                        .child(format!("Foldable: {}", folded_parts.join(" · "))),
                );
            }
            if self.interdiff.head_moved && self.interdiff.changed_files > 0 {
                meta = meta.child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(11.))
                        .text_color(theme::blue())
                        .child(format!(
                            "{} changed since you last looked",
                            self.interdiff.changed_files
                        )),
                );
            }
        }
        if let Some(fam) = &self.familiarity {
            let total = fam.by_path.len();
            if total > 0 {
                meta = meta.child(
                    div()
                        .text_color(theme::subtext())
                        .child(format!("{} of {total} files new to you", fam.unfamiliar_count)),
                );
            }
            if !fam.who_to_ask.is_empty() {
                meta = meta.child(
                    div()
                        .text_color(theme::subtext())
                        .child(format!("Who to ask: {}", fam.who_to_ask.join(", "))),
                );
            }
        }
        card =
            card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section("ORIENTATION SIGNALS".into()).px_0())
                    .when(has_diff, |row| {
                        row.child(button("review-jump-changes", "Review Changes →").on_click(
                            cx.listener(|this, _, _, cx| this.show_page(Page::Changes, cx)),
                        ))
                    }),
            );
        card = card.children(breakdown_strip).child(meta);

        if has_cues {
            for cue in &self.signals.attention_cues {
                let sample: Vec<&str> = cue.files.iter().take(3).map(String::as_str).collect();
                let suffix = if cue.files.len() > 3 {
                    format!(" (+{} more)", cue.files.len() - 3)
                } else {
                    String::new()
                };
                card = card.child(
                    div()
                        .rounded_sm()
                        .border_l_2()
                        .border_color(theme::yellow())
                        .bg(theme::surface0())
                        .px_2p5()
                        .py_1p5()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .text_size(px(12.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_color(theme::yellow())
                                        .child(format!("Focus: {}", cue.title)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::overlay())
                                        .truncate()
                                        .child(format!("{}{suffix}", sample.join(", "))),
                                ),
                        )
                        .child(div().text_color(theme::subtext1()).child(cue.prompt)),
                );
            }
        }
        Some(card.into_any_element())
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

        let total_files = shown.files.len();
        let viewed_files = self.interdiff.viewed_files;

        let filter_pill = |id: &'static str, label: String, kind: FileFilter| {
            chrome::seg_pill(id, label, self.file_filter == kind).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.file_filter = kind;
                    cx.notify();
                },
            ))
        };

        let progress = if total_files == 0 { 0. } else { viewed_files as f32 / total_files as f32 };
        let mut files_header = div()
            .flex_none()
            .px_2()
            .pt_2()
            .pb_1p5()
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .px_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(format!("{viewed_files} of {total_files} viewed"))
                    .child(
                        div().flex_1().h(px(3.)).rounded_full().bg(theme::surface0()).child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(theme::green())
                                .w(gpui_kit::relative(progress)),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_0p5()
                    .child(filter_pill("review-filter-all", "All".into(), FileFilter::All))
                    .child(filter_pill(
                        "review-filter-unviewed",
                        format!("Unviewed {}", total_files.saturating_sub(viewed_files)),
                        FileFilter::Unviewed,
                    ))
                    .when(self.interdiff.changed_files > 0, |row| {
                        row.child(filter_pill(
                            "review-filter-changed",
                            format!("Changed {}", self.interdiff.changed_files),
                            FileFilter::Changed,
                        ))
                    }),
            );

        let breakdown = self.signals.breakdown;
        let non_empty_categories = FileCategory::ALL
            .iter()
            .filter(|&&c| breakdown.for_category(Some(c)).files > 0)
            .count();
        if non_empty_categories > 1 || self.category_filter.is_some() {
            let cat_pill = |id: &'static str, label: String, cat: Option<FileCategory>| {
                chrome::seg_pill(id, label, self.category_filter == cat).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.category_filter = cat;
                        if let Some(c) = cat {
                            this.diff_scope = Some(c);
                        }
                        cx.notify();
                    },
                ))
            };
            let mut row = div().flex().flex_wrap().items_center().gap_0p5().child(cat_pill(
                "review-cat-all",
                "All Kinds".into(),
                None,
            ));
            for (id, label, cat) in [
                ("review-cat-impl", "Impl", FileCategory::Implementation),
                ("review-cat-tests", "Tests", FileCategory::Tests),
                ("review-cat-docs", "Docs", FileCategory::Documentation),
                ("review-cat-generated", "Gen", FileCategory::Generated),
            ] {
                let count = breakdown.for_category(Some(cat)).files;
                if count > 0 || self.category_filter == Some(cat) {
                    row = row.child(cat_pill(id, format!("{label} {count}"), Some(cat)));
                }
            }
            files_header = files_header.child(row);
        }

        if let Some(modes) = self.render_sidebar_mode(cx) {
            files_header = files_header.child(modes);
        }

        if let Some(Ok(detail)) = &self.detail
            && detail.changed_files as usize > shown.files.len()
        {
            let expected = detail.changed_files;
            let loaded = shown.files.len();
            let pr_files_url = (!detail.url.is_empty()).then(|| format!("{}/files", detail.url));
            files_header = files_header.child(
                div()
                    .id("review-diff-truncated-banner")
                    .debug_selector(|| "review-diff-truncated-banner".to_owned())
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.12))
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .text_size(px(11.))
                    .child(
                        div()
                            .text_color(theme::yellow())
                            .truncate()
                            .child(format!("Showing {loaded} of {expected} files")),
                    )
                    .when_some(pr_files_url, |row, url| {
                        row.child(
                            Button::new("review-diff-truncated-open")
                                .xsmall()
                                .label("GitHub")
                                .tooltip(
                                    "GitHub truncated this large diff. Open the full diff on GitHub.",
                                )
                                .on_click(move |_, _, cx| {
                                    if let Some(safe) = safe_http_url(&url) {
                                        cx.open_url(safe);
                                    }
                                }),
                        )
                    }),
            );
        }

        if self.interdiff.head_moved && self.interdiff.changed_files > 0 {
            files_header = files_header.child(
                div()
                    .rounded_md()
                    .bg(theme::blue().opacity(0.1))
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .text_size(px(11.))
                    .child(div().text_color(theme::blue()).truncate().child(format!(
                        "Since last look: {} changed",
                        self.interdiff.changed_files
                    )))
                    .child(
                        Button::new("review-ack-interdiff")
                            .xsmall()
                            .label("Catch Up")
                            .tooltip("Mark the changes since your last look as seen")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.acknowledge_interdiff(cx);
                            })),
                    ),
            );
        }

        let worktree_root = self.local_worktree_path().map(PathBuf::from);
        let mut normal_indices = Vec::new();
        let mut mechanical_indices = Vec::new();
        for index in 0..shown.files.len() {
            if !self.file_matches_filters(index) {
                continue;
            }
            if self.signals.is_mechanical(index) {
                mechanical_indices.push(index);
            } else {
                normal_indices.push(index);
            }
        }

        // The guided sidebar's chapters, drawn before the file rows borrow `cx`.
        let guided =
            self.workbench.loaded_guide().filter(|_| self.workbench.guided()).map(|guide| {
                let (groups, others) = self.guided_groups(&normal_indices);
                let rows: Vec<(usize, String, AnyElement, Vec<usize>)> = groups
                    .into_iter()
                    .map(|(ci, files)| {
                        let chapter = &guide.chapters[ci];
                        (ci, chapter.id.clone(), self.render_chapter_row(ci, chapter, cx), files)
                    })
                    .collect();
                (rows, others)
            });
        let render_file_entry = |index: usize,
                                 mechanical_tag: Option<&'static str>,
                                 chapter: Option<String>| {
            let file = &shown.files[index];
            let counts = cache.and_then(|c| c.file_counts.get(index).copied()).unwrap_or_default();
            let status = self
                .interdiff
                .file_statuses
                .get(index)
                .copied()
                .unwrap_or(FileReviewStatus::Unviewed);
            let viewed = status == FileReviewStatus::Viewed;
            let changed = status == FileReviewStatus::ChangedSinceLastLook;
            let unfamiliar = self
                .familiarity
                .as_ref()
                .and_then(|f| f.by_path.get(&file.path))
                .is_some_and(|f| !f.familiar);
            let moved_lines = self.signals.moved_line_count(index);
            let has_ai = worktree_root
                .as_ref()
                .is_some_and(|root| self.ai.is_marked(&root.join(&file.path).to_string_lossy()));

            div()
                .flex()
                .items_center()
                .pr_1()
                .child(
                    div()
                        .id(SharedString::from(format!("review-viewed-{index}")))
                        .pl_2()
                        .pr_0p5()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(if viewed { theme::green() } else { theme::overlay() })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_viewed(index, cx);
                        }))
                        .child(if viewed { "✓" } else { "○" }),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        file_row(
                            format!("review-file-{index}"),
                            &file.path,
                            file.status,
                            !showing_orphaned && index == shown.selected,
                        )
                        .when(viewed, |row| row.opacity(0.65))
                        .when(changed, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(theme::surface0())
                                    .text_size(px(9.))
                                    .text_color(theme::blue())
                                    .child("new"),
                            )
                        })
                        .when(unfamiliar && !changed && mechanical_tag.is_none(), |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_size(px(9.))
                                    .text_color(theme::yellow())
                                    .child("•"),
                            )
                        })
                        .when(moved_lines > 0, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_size(px(9.))
                                    .text_color(theme::teal())
                                    .child("↳"),
                            )
                        })
                        .when_some(mechanical_tag, |row, tag| {
                            row.child(
                                div()
                                    .flex_none()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(theme::surface0())
                                    .text_size(px(9.))
                                    .text_color(theme::overlay())
                                    .child(tag),
                            )
                        })
                        .when(has_ai, |row| row.child(ai_context_view::marker()))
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
                            if let Some(chapter) = &chapter {
                                this.workbench.selected_chapter = Some(chapter.clone());
                            }
                            this.select_diff_file(index, cx);
                        })),
                    ),
                )
        };

        let mut files_scroll =
            div().id("review-files").flex_1().min_h_0().overflow_y_scroll().py_1();
        if let Some((rows, others)) = guided {
            // By concern, in the guide's reading order.
            files_scroll = files_scroll.child(
                div()
                    .px_2()
                    .pb_1()
                    .text_size(px(10.))
                    .text_color(theme::overlay())
                    .child("Grouped by concern · callees first · tests paired"),
            );
            for (ci, chapter_id, row, files) in rows {
                let mut group = div()
                    .id(SharedString::from(format!("review-chapter-group-{ci}")))
                    .flex()
                    .flex_col()
                    .child(row);
                for index in files {
                    group = group.child(div().pl_2().child(render_file_entry(
                        index,
                        None,
                        Some(chapter_id.clone()),
                    )));
                }
                files_scroll = files_scroll.child(group);
            }
            if !others.is_empty() {
                let mut group = div().id("review-chapter-group-other").flex().flex_col().child(
                    div()
                        .mx_1()
                        .mt_2()
                        .px_2()
                        .text_size(px(10.))
                        .text_color(theme::overlay())
                        .child("OTHER FILES"),
                );
                for index in others {
                    group = group.child(render_file_entry(index, None, None));
                }
                files_scroll = files_scroll.child(group);
            }
        } else {
            for index in &normal_indices {
                files_scroll = files_scroll.child(render_file_entry(*index, None, None));
            }
        }
        if !mechanical_indices.is_empty() {
            let expanded = self.show_mechanical || normal_indices.is_empty();
            files_scroll = files_scroll.child(
                div()
                    .id("review-mechanical-toggle")
                    .mx_1()
                    .mt_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::surface0()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(10.))
                    .text_color(theme::overlay())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_mechanical = !this.show_mechanical;
                        cx.notify();
                    }))
                    .child(format!(
                        "{} MECHANICAL ({})",
                        if expanded { "▾" } else { "▸" },
                        mechanical_indices.len()
                    ))
                    .child("verified"),
            );
            if expanded {
                for index in &mechanical_indices {
                    let tag = self.signals.mechanical[*index].map(|k| k.label());
                    files_scroll = files_scroll.child(render_file_entry(*index, tag, None));
                }
            }
        }
        if normal_indices.is_empty() && mechanical_indices.is_empty() {
            files_scroll = files_scroll.child(
                div()
                    .p_3()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child("No files match this filter"),
            );
        }
        if !orphaned.is_empty() {
            let (shown_count, color) = if orphaned_counts.unresolved > 0 {
                (orphaned_counts.unresolved, theme::blue())
            } else {
                (orphaned_counts.total, theme::overlay())
            };
            files_scroll = files_scroll.child(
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

        let files = div()
            .w(px(270.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0())
            .child(files_header)
            .child(files_scroll);

        let placed: Rc<FileThreads> =
            cache.map(|c| c.placed.clone()).unwrap_or_else(|| Rc::new(FileThreads::default()));
        let slots: Rc<Vec<DisplaySlot>> =
            cache.map(|c| c.slots.clone()).unwrap_or_else(|| Rc::new(Vec::new()));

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
                notes: Rc::default(),
                unplaced_notes: Rc::default(),
                note_callbacks: self.note_callbacks(),
                pending_comments: Rc::default(),
                can_ask: false,
                file_index: 0,
                commentable_lines: Rc::default(),
                gaps_by_row: Rc::default(),
                loading_context: false,
                can_expand_context: false,
            };
            let mut list_box = div()
                .id("review-orphaned-threads")
                .track_scroll(&self.orphaned_scroll)
                .size_full()
                .min_h_0()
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
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .child(list_box),
                        ),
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
        let file_notes = cache.map(|c| c.notes.clone()).unwrap_or_default();
        let unplaced_notes = cache.map(|c| c.unplaced_notes.clone()).unwrap_or_default();
        let has_notes = !self.notes_for_file(&file.path).is_empty();
        let pending_by_line: Rc<HashMap<(DiffSide, u64), Vec<PendingReviewComment>>> = {
            let mut map: HashMap<(DiffSide, u64), Vec<PendingReviewComment>> = HashMap::new();
            if let Some(state) = &self.review_state {
                for comment in state.pending_comments_for_file(&file.path) {
                    map.entry((comment.side, comment.line)).or_default().push(comment.clone());
                }
            }
            Rc::new(map)
        };
        let commentable_lines = cache.map(|c| c.commentable_lines.clone()).unwrap_or_default();
        let gaps_by_row = cache.map(|c| c.gaps_by_row.clone()).unwrap_or_default();
        let can_expand_context = context::is_expandable_file(file);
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
            notes: file_notes,
            unplaced_notes,
            note_callbacks: self.note_callbacks(),
            pending_comments: pending_by_line,
            can_ask: matches!(self.detail, Some(Ok(_))),
            file_index: selected,
            commentable_lines,
            gaps_by_row,
            loading_context: self.loading_context == Some(selected),
            can_expand_context,
        };
        let markdown_offered =
            markdown_diff_view::offers_rendered(&file.path, file.binary) && !file.rows.is_empty();
        let html_offered = Self::html_file_offered(file);
        let rendered_markdown_now = self.rendered_preview && markdown_offered;
        let rendered_html_now = self.rendered_preview && html_offered;
        let rendered_now = rendered_markdown_now || rendered_html_now;
        let body: AnyElement = if rendered_markdown_now {
            match self.markdown_diffs.get(&selected) {
                Some(Ok(blocks)) => markdown_diff_view::render(
                    &format!("review-markdown-{selected}"),
                    blocks,
                    &self.markdown_scroll,
                    open_safe_markdown_link,
                ),
                Some(Err(error)) => {
                    note(format!("Could not render this file: {error}"), theme::red())
                }
                None => note("Rendering…".into(), theme::overlay()),
            }
        } else if rendered_html_now {
            match self.html_diffs.get(&selected) {
                Some(Ok(sides)) => self.render_html_preview(sides, cx),
                Some(Err(error)) => {
                    note(format!("Could not render this file: {error}"), theme::red())
                }
                None => note("Rendering…".into(), theme::overlay()),
            }
        } else if file.binary || file.rows.is_empty() {
            let empty_note = if file.binary { "Binary file" } else { "No lines changed" };
            if placed.unplaced.is_empty() && ctx.unplaced_notes.is_empty() {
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
        } else if let Some(prepared) = self.active_prepared(selected) {
            let mut diff_list = if self.side_by_side {
                let pairs = prepared.pairs.clone();
                let slots = slots.clone();
                list(self.diff_list.clone(), move |item_index, _, _| {
                    if item_index == 0 {
                        return render_unplaced_threads(&ctx);
                    }
                    let slot_index = item_index - 1;
                    match slots.get(slot_index) {
                        Some(DisplaySlot::FoldedMove(span)) => {
                            render_folded_move_row(selected, span, &ctx.view)
                        }
                        Some(DisplaySlot::Row(row_index)) => {
                            let Some(pair) = pairs.get(*row_index) else {
                                return div().into_any_element();
                            };
                            render_split_item(item_index, *row_index, pair, &ctx)
                        }
                        None => div().into_any_element(),
                    }
                })
            } else {
                let rows = prepared.rows.clone();
                let slots = slots.clone();
                list(self.diff_list.clone(), move |item_index, _, _| {
                    if item_index == 0 {
                        return render_unplaced_threads(&ctx);
                    }
                    let slot_index = item_index - 1;
                    match slots.get(slot_index) {
                        Some(DisplaySlot::FoldedMove(span)) => {
                            render_folded_move_row(selected, span, &ctx.view)
                        }
                        Some(DisplaySlot::Row(row_index)) => {
                            let Some(row) = rows.get(*row_index) else {
                                return div().into_any_element();
                            };
                            render_unified_item(item_index, *row_index, row, &ctx)
                        }
                        None => div().into_any_element(),
                    }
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
                if self.side_by_side { 2. * (22. + ASK_GUTTER) } else { 22. + ASK_GUTTER },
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
        let is_viewed = self
            .interdiff
            .file_statuses
            .get(selected)
            .is_some_and(|s| *s == FileReviewStatus::Viewed);
        let moved_lines = self.signals.moved_line_count(selected);
        let is_full_file = self.is_full_file_active(selected);
        let can_full_file = context::is_expandable_file(file);
        let has_worktree = self.local_worktree_path().is_some();
        let selected_has_ai = worktree_root
            .as_ref()
            .is_some_and(|root| self.ai.is_marked(&root.join(&file.path).to_string_lossy()));
        let file_fam = self.familiarity.as_ref().and_then(|f| f.by_path.get(&file.path));

        let above_diff = self.render_above_diff(&file.path);
        let ask_drawer = self.render_ask_below_diff(can_comment);
        let body: AnyElement = div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .children(above_diff)
            .child(
                div().flex_1().min_h_0().w_full().flex().flex_col().overflow_hidden().child(body),
            )
            .children(ask_drawer)
            .into_any_element();
        let diff_area: AnyElement = if self.show_ai_context {
            ai_context_view::column(
                body,
                &self.ai,
                cx,
                |view| &mut view.ai,
                |_, _, _| {},
                |view, link, modifiers, cx| match link {
                    tempest_core::file_links::ChatLink::Web(url) => {
                        if let Some(safe) = safe_http_url(&url) {
                            cx.open_url(safe);
                        }
                    }
                    tempest_core::file_links::ChatLink::File(file) => {
                        let raw_rel = view
                            .local_worktree_path()
                            .and_then(|wt| {
                                tempest_core::change_review::scope::relative_path(
                                    std::path::Path::new(&wt),
                                    &file.path,
                                )
                            })
                            .unwrap_or_else(|| file.path.clone());
                        if let Some(rel) =
                            crate::pr_review_panels::sanitize_repo_relative_path(&raw_rel)
                        {
                            view.open_chat_file(
                                &rel,
                                file.line.unwrap_or(0) as usize,
                                modifiers.alt,
                                cx,
                            );
                        }
                    }
                },
            )
            .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(body)
                .into_any_element()
        };

        let search_bar = (self.diff_search_open && !rendered_now).then(|| {
            let count = if self.diff_search.read(cx).value().is_empty() {
                String::new()
            } else if self.diff_search_matches.is_empty() {
                "0 matches".to_owned()
            } else {
                format!("{}/{}", self.diff_search_current + 1, self.diff_search_matches.len())
            };
            div()
                .flex_none()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(theme::surface0())
                .bg(theme::mantle())
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(260.))
                        .rounded_sm()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&self.diff_search).appearance(false)),
                )
                .child(div().text_size(px(11.)).text_color(theme::overlay()).child(count))
                .child(
                    chrome::tool_button(
                        "review-search-prev",
                        IconName::ChevronUp,
                        None,
                        "Previous match",
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.step_diff_search(-1, cx))),
                )
                .child(
                    chrome::tool_button(
                        "review-search-next",
                        IconName::ChevronDown,
                        None,
                        "Next match",
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.step_diff_search(1, cx))),
                )
                .child(div().flex_1())
                .child(
                    chrome::tool_button("review-search-close", IconName::X, None, "Close (Esc)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.diff_search_open = false;
                            this.diff_search_matches.clear();
                            this.focus.focus(window, cx);
                            cx.notify();
                        })),
                )
        });

        div()
            .size_full()
            .flex()
            .child(files)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .h(px(chrome::BAR_HEIGHT))
                            .flex_none()
                            .pl_3()
                            .pr_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .border_b_1()
                            .border_color(theme::surface0())
                            .text_size(px(12.))
                            .child(div().min_w_0().truncate().font_family(tempest_ui::theme::mono_font()).child(title))
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .gap_1()
                                    .text_size(px(11.5))
                                    .child(
                                        div()
                                            .text_color(theme::green())
                                            .child(format!("+{}", file.additions)),
                                    )
                                    .child(
                                        div()
                                            .text_color(theme::red())
                                            .child(format!("−{}", file.deletions)),
                                    ),
                            )
                            .when_some(
                                file_fam.filter(|f| !f.familiar && !f.owners.is_empty()),
                                |row, fam| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(11.))
                                            .text_color(theme::overlay())
                                            .truncate()
                                            .child(format!(
                                                "New to you · ask {}",
                                                fam.owners.join(", ")
                                            )),
                                    )
                                },
                            )
                            .children(thread_summary.map(|(text, color, retry)| {
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(11.))
                                    .text_color(color)
                                    .child(Icon::new(IconName::MessageSquare).with_size(px(12.)))
                                    .child(text)
                                    .when(retry, |row| {
                                        row.child(
                                            Button::new("review-threads-retry")
                                                .xsmall()
                                                .label("Retry")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.load_threads(cx);
                                                })),
                                        )
                                    })
                            }))
                            .child(div().flex_1())
                            // How the diff is shown.
                            .when(has_notes, |row| {
                                row.child(
                                    chrome::tool_button(
                                        "review-toggle-notes",
                                        IconName::StickyNote,
                                        Some("Notes"),
                                        "Show the guide's notes in the diff",
                                    )
                                    .selected(self.workbench.show_notes)
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_notes(cx))),
                                )
                            })
                            .when(moved_lines > 0 && !is_full_file && !rendered_now, |row| {
                                row.child(
                                    chrome::tool_button(
                                        "review-toggle-moves",
                                        IconName::FoldVertical,
                                        Some(&if self.fold_moves {
                                            format!("Moves Folded ({moved_lines})")
                                        } else {
                                            "Fold Moves".to_owned()
                                        }),
                                        "Fold lines that were moved without being changed",
                                    )
                                    .selected(self.fold_moves)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.toggle_fold_moves(cx);
                                        },
                                    )),
                                )
                            })
                            .when(can_full_file && !rendered_now, |row| {
                                let label = if self.loading_context == Some(selected) {
                                    "Loading…"
                                } else {
                                    "Full File"
                                };
                                row.child(
                                    chrome::tool_button(
                                        "review-toggle-context",
                                        IconName::UnfoldVertical,
                                        Some(label),
                                        "Show the whole file around the changes",
                                    )
                                    .selected(is_full_file)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.toggle_full_context(cx);
                                        },
                                    )),
                                )
                            })
                            .when(selected_has_ai, |row| {
                                row.child(
                                    chrome::tool_button(
                                        "review-toggle-ai-context",
                                        IconName::Bot,
                                        Some("Agent History"),
                                        "What the agent that wrote this file said about it",
                                    )
                                    .selected(self.show_ai_context)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.toggle_ai_context(cx);
                                        },
                                    )),
                                )
                            })
                            .when(markdown_offered, |row| {
                                let label = if self.loading_markdown == Some(selected) {
                                    "Rendering…"
                                } else {
                                    "Rendered"
                                };
                                row.child(
                                    chrome::tool_button(
                                        "review-toggle-markdown",
                                        IconName::BookOpenText,
                                        Some(label),
                                        if self.rendered_preview {
                                            "Show this file as text (R)"
                                        } else {
                                            "Show this Markdown file rendered, its changes marked (R)"
                                        },
                                    )
                                    .selected(self.rendered_preview)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.toggle_rendered_preview(cx);
                                        },
                                    )),
                                )
                            })
                            .when(html_offered, |row| {
                                let waiting_on_context = self.rendered_preview
                                    && self.loading_context == Some(selected)
                                    && !self.html_diffs.contains_key(&selected);
                                let label = if self.loading_html.contains(&selected)
                                    || waiting_on_context
                                {
                                    "Rendering…"
                                } else {
                                    "Rendered"
                                };
                                row.child(
                                    chrome::tool_button(
                                        "review-toggle-html",
                                        IconName::Globe,
                                        Some(label),
                                        if self.rendered_preview {
                                            "Show this file as text (R)"
                                        } else {
                                            "Show this HTML file rendered (R)"
                                        },
                                    )
                                    .selected(self.rendered_preview)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.toggle_rendered_preview(cx);
                                        },
                                    )),
                                )
                            })
                            .when(!rendered_now, |row| row.child(
                                chrome::tool_button(
                                    "review-diff-layout",
                                    if self.side_by_side {
                                        IconName::Rows2
                                    } else {
                                        IconName::Columns2
                                    },
                                    None,
                                    if self.side_by_side {
                                        "Show the diff in one column"
                                    } else {
                                        "Show the diff in two columns"
                                    },
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.toggle_diff_layout(cx);
                                    },
                                )),
                            ))
                            .when(!rendered_now, |row| {
                                row.child(
                                    chrome::tool_button(
                                        "review-find-in-diff",
                                        IconName::Search,
                                        None,
                                        tempest_core::keystroke::shortcut_label(
                                            "Find in this file (⌘F)",
                                        ),
                                    )
                                    .selected(self.diff_search_open)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.diff_search_open = !this.diff_search_open;
                                        if this.diff_search_open {
                                            this.diff_search
                                                .update(cx, |input, cx| input.focus(window, cx));
                                        }
                                        cx.notify();
                                    })),
                                )
                            })
                            .when(has_worktree, |row| {
                                row.child(
                                    chrome::tool_button(
                                        "review-open-editor",
                                        IconName::FileCode,
                                        None,
                                        "Open in the editor",
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.open_current_file_in_editor(cx);
                                        },
                                    )),
                                )
                            })
                            // What you have done with it.
                            .child(chrome::divider())
                            .child(
                                Button::new("review-toggle-viewed")
                                    .small()
                                    .when(is_viewed, |b| b.success())
                                    .when(!is_viewed, |b| b.outline())
                                    .icon(IconName::Check)
                                    .label("Viewed")
                                    .tooltip(if is_viewed {
                                        "Viewed. Click to mark it unviewed"
                                    } else {
                                        "Mark this file viewed"
                                    })
                                    .debug_selector(|| "review-toggle-viewed".to_owned())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_viewed(selected, cx);
                                    })),
                            ),
                    )
                    .children(search_bar)
                    .child(diff_area),
            )
            .into_any_element()
    }

    /// What can be done with a review: comment, approve or ask for changes,
    /// and for the author of a draft, mark it ready. The Submit Review bar and
    /// the Overview page lay them out the same; `prefix` keeps their ids apart.
    /// Merging is not part of a review: it sits beside Submit Review in the
    /// header (`render_merge_button`).
    fn render_review_actions(
        &self,
        detail: &Detail,
        prefix: &'static str,
        cancel: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mine = detail.viewer_login.as_deref() == Some(detail.author.as_str());
        let id = |name: &str| SharedString::from(format!("{prefix}-{name}"));
        let review = |name: &str, label: &'static str, event: ReviewEvent| {
            let selector = format!("{prefix}-{name}");
            Button::new(id(name))
                .small()
                .label(label)
                .debug_selector(move || selector)
                .on_click(cx.listener(move |this, _, _, cx| this.submit_review(event, cx)))
        };
        let mut actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(review("comment", "Comment", ReviewEvent::Comment).outline());
        if !mine {
            actions =
                actions.child(review("approve", "Approve", ReviewEvent::Approve).success()).child(
                    review("request-changes", "Request Changes", ReviewEvent::RequestChanges)
                        .danger()
                        .outline(),
                );
        }
        if detail.state == DetailState::Draft && mine {
            actions = actions.child(
                Button::new(id("ready")).small().outline().label("Ready for Review").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.act(
                            "Marking ready…",
                            "Ready for review",
                            None,
                            cx,
                            |tools, owner, repo, number| {
                                review::mark_ready(tools, owner, repo, number)
                            },
                        )
                    }),
                ),
            );
        }
        actions = actions.child(div().flex_1());
        if cancel {
            actions =
                actions.child(Button::new(id("close")).small().ghost().label("Cancel").on_click(
                    cx.listener(|this, _, window, cx| {
                        this.review_bar_open = false;
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                ));
        }
        actions.into_any_element()
    }

    /// Merge, beside Submit Review in the header: squash by default, the other
    /// ways in its menu. Shown for an open pull request; while it conflicts
    /// with its base it is there but disabled, saying why.
    fn render_merge_button(&self, detail: &Detail, cx: &mut Context<Self>) -> Option<AnyElement> {
        if detail.state != DetailState::Open {
            return None;
        }
        let conflicting = detail.mergeable == Mergeable::Conflicting;
        let view = cx.weak_entity();
        let tooltip = if conflicting {
            format!("Conflicts with {}: rebase it first", detail.base_ref_name)
        } else {
            format!("Squash into one commit on {}", detail.base_ref_name)
        };
        Some(
            DropdownButton::new("review-merge-methods")
                .small()
                .outline()
                .disabled(conflicting)
                .menu_accessibility_label("Other ways to merge")
                .button(
                    Button::new("review-merge")
                        .icon(IconName::GitMerge)
                        .label("Squash and Merge")
                        .tooltip(tooltip)
                        .debug_selector(|| "review-merge".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_merge(MergeMethod::Squash, window, cx)
                        })),
                )
                .dropdown_menu(move |mut menu, _, _| {
                    for (label, method) in [
                        ("Squash and Merge", MergeMethod::Squash),
                        ("Create a Merge Commit", MergeMethod::Merge),
                        ("Rebase and Merge", MergeMethod::Rebase),
                    ] {
                        let view = view.clone();
                        menu =
                            menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                let _ = view
                                    .update(cx, |this, cx| this.confirm_merge(method, window, cx));
                            }));
                    }
                    menu
                })
                .into_any_element(),
        )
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
        let open = matches!(detail.state, DetailState::Open | DetailState::Draft);
        let pending_comments =
            self.review_state.as_ref().map(|s| s.pending_comments.clone()).unwrap_or_default();
        let pending_count = pending_comments.len();
        let review_bar = (self.review_bar_open && open).then(|| {
            let pending_strip = (!pending_comments.is_empty()).then(|| {
                let mut chips = div().flex().flex_wrap().items_center().gap_1();
                for (i, draft) in pending_comments.iter().enumerate() {
                    let path = draft.path.clone();
                    let line = draft.line as usize;
                    let label = format!("{}:{line}", path.rsplit('/').next().unwrap_or(&path));
                    chips = chips.child(
                        div()
                            .id(SharedString::from(format!("review-bar-pending-{i}")))
                            .px_1p5()
                            .py_0p5()
                            .rounded_md()
                            .bg(theme::yellow().opacity(0.14))
                            .cursor_pointer()
                            .text_size(px(10.5))
                            .text_color(theme::yellow())
                            .hover(|s| s.bg(theme::yellow().opacity(0.24)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_path_line(&path, Some(line), cx);
                            }))
                            .child(label),
                    );
                }
                div()
                    .id("review-bar-pending-summary")
                    .debug_selector(|| "review-bar-pending-summary".to_owned())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(format!(
                        "{} pending inline {} will be sent with this review",
                        pending_comments.len(),
                        if pending_comments.len() == 1 { "comment" } else { "comments" }
                    )))
                    .child(chips)
                    .child(div().flex_1())
                    .child(
                        chrome::tool_button(
                            "review-bar-clear-pending",
                            IconName::Trash,
                            Some("Clear Drafts"),
                            "Discard the pending inline comments",
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.clear_pending_comments(cx))),
                    )
            });
            div()
                .id("review-submit-bar")
                .debug_selector(|| "review-submit-bar".to_owned())
                .flex_none()
                .px_4()
                .py_3()
                .border_b_1()
                .border_color(theme::surface0())
                .bg(theme::mantle())
                .flex()
                .flex_col()
                .gap_2()
                .children(pending_strip)
                .child(
                    div()
                        .h(px(76.))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .bg(theme::base())
                        .overflow_hidden()
                        .child(Textarea::new(&self.comment).appearance(false).h(px(76.))),
                )
                .child(self.render_review_actions(detail, "review-bar", true, cx))
        });
        let stats_enabled = self.review_telemetry_enabled();
        let feedback_bar = self.feedback_open.then(|| {
            div()
                .flex_none()
                .px_4()
                .py_1p5()
                .border_b_1()
                .border_color(theme::surface0())
                .bg(theme::mantle())
                .flex()
                .items_center()
                .gap_2()
                .when(!stats_enabled, |bar| {
                    bar.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child("Automatic stats off (opt-in)")
                            .child(
                                Button::new("review-beta-opt-in")
                                    .xsmall()
                                    .primary()
                                    .label("Enable")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.config.set_review_telemetry_enabled(true);
                                        cx.emit(PrReviewEvent::SetReviewTelemetryEnabled(true));
                                        this.show_toast(
                                            "Review statistics enabled locally (opt-in)",
                                            false,
                                            cx,
                                        );
                                        cx.notify();
                                    })),
                            ),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&self.feedback_note).appearance(false)),
                )
                .child(
                    Button::new("review-beta-save")
                        .small()
                        .primary()
                        .label("Save Note")
                        .on_click(cx.listener(|this, _, _, cx| this.save_beta_feedback(cx))),
                )
                .child(
                    chrome::tool_button(
                        "review-beta-copy",
                        IconName::Copy,
                        Some("Copy Redacted Debrief"),
                        "Copy a debrief of PR Review and Change Review stats with names and paths removed",
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.copy_beta_debrief(true, cx))),
                )
                .child(
                    chrome::tool_button(
                        "review-beta-export",
                        IconName::FolderOpen,
                        Some("Export Stats"),
                        "Save a redacted JSON + Markdown statistics bundle to share or use in a Tempest session",
                    )
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(PrReviewEvent::ExportReviewStats);
                    })),
                )
        });
        let checks_summary = review::summarize_checks(&detail.checks);
        let checks_bar = self.render_checks_panel(detail, cx);
        // One line of status under the title: how long it has waited, its
        // checks, whether it merges, and where its reviewers stand.
        let triage_strip = {
            let (checks_text, checks_icon, checks_color) = match checks_summary.rollup {
                Some(ChecksRollup::Failing) => (
                    format!("{}/{} checks failing", checks_summary.failing, checks_summary.total),
                    IconName::CircleX,
                    theme::red(),
                ),
                Some(ChecksRollup::Pending) => (
                    format!(
                        "{} pending · {}/{} checks",
                        checks_summary.pending, checks_summary.passing, checks_summary.total
                    ),
                    IconName::CircleDot,
                    theme::yellow(),
                ),
                Some(ChecksRollup::Passing) => (
                    format!("{}/{} checks passing", checks_summary.passing, checks_summary.total),
                    IconName::CircleCheck,
                    theme::green(),
                ),
                Some(ChecksRollup::None) | None => {
                    ("No checks".to_owned(), IconName::CircleDot, theme::overlay())
                }
            };
            let checks_pill =
                chrome::status_item("review-triage-checks", checks_icon, checks_text, checks_color)
                    .when(!detail.checks.is_empty(), |el| {
                        el.cursor_pointer()
                            .hover(|s| s.text_color(theme::text()))
                            .child(
                                Icon::new(if self.checks_bar_open {
                                    IconName::ChevronUp
                                } else {
                                    IconName::ChevronDown
                                })
                                .with_size(px(11.))
                                .text_color(theme::overlay()),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.checks_bar_open {
                                    this.close_checks_panel(cx);
                                } else {
                                    this.open_checks_panel(window, cx);
                                }
                            }))
                    });

            let merge_pill = open.then(|| match detail.mergeable {
                Mergeable::Mergeable => chrome::status_item(
                    "review-triage-mergeable",
                    IconName::GitMerge,
                    format!("Mergeable with {}", detail.base_ref_name),
                    theme::green(),
                ),
                Mergeable::Conflicting => chrome::status_item(
                    "review-triage-mergeable",
                    IconName::GitMerge,
                    format!("Conflicts with {} · needs rebase", detail.base_ref_name),
                    theme::red(),
                ),
                Mergeable::Unknown => chrome::status_item(
                    "review-triage-mergeable",
                    IconName::GitMerge,
                    "Checking mergeability…".to_owned(),
                    theme::overlay(),
                ),
            });

            let mut approved = Vec::new();
            let mut changes_req = Vec::new();
            let mut commented = Vec::new();
            let mut awaiting = Vec::new();
            for reviewer in &detail.reviewers {
                let name = if reviewer.is_team {
                    format!("{} (team)", reviewer.login)
                } else {
                    reviewer.login.clone()
                };
                match reviewer.state {
                    ReviewerState::Approved => approved.push(name),
                    ReviewerState::ChangesRequested => changes_req.push(name),
                    ReviewerState::Commented => commented.push(name),
                    ReviewerState::Requested => awaiting.push(name),
                    ReviewerState::Dismissed => {}
                }
            }
            let format_names = |names: &[String]| -> String {
                if names.len() <= 3 {
                    names.join(", ")
                } else {
                    format!("{} +{}", names[..2].join(", "), names.len() - 2)
                }
            };
            let mut reviewer_pills: Vec<AnyElement> = Vec::new();
            for (id, icon, prefix, names, color) in [
                (
                    "review-triage-approved",
                    IconName::CircleCheck,
                    "Approved by",
                    &approved,
                    theme::green(),
                ),
                (
                    "review-triage-changes-req",
                    IconName::CircleX,
                    "Changes requested by",
                    &changes_req,
                    theme::red(),
                ),
                (
                    "review-triage-commented",
                    IconName::MessageSquare,
                    "Commented:",
                    &commented,
                    theme::subtext(),
                ),
                (
                    "review-triage-awaiting",
                    IconName::Users,
                    "Awaiting",
                    &awaiting,
                    theme::overlay(),
                ),
            ] {
                if !names.is_empty() {
                    reviewer_pills.push(
                        chrome::status_item(
                            id,
                            icon,
                            format!("{prefix} {}", format_names(names)),
                            color,
                        )
                        .into_any_element(),
                    );
                }
            }
            if reviewer_pills.is_empty() {
                reviewer_pills.push(
                    chrome::status_item(
                        "review-triage-no-reviewers",
                        IconName::Users,
                        "No reviewers".to_owned(),
                        theme::overlay(),
                    )
                    .into_any_element(),
                );
            }

            let age_pill = open
                .then(|| {
                    let key = (detail.owner.clone(), detail.repo.clone(), detail.number);
                    let wait_ms = review::waiting_age_ms(
                        self.triage.get(&key).and_then(|t| t.waiting_since.as_deref()),
                        &detail.created_at,
                        detail.state == DetailState::Draft,
                        now_ms(),
                    )?;
                    let dur = review::format_waiting_duration(wait_ms);
                    let color = match review::aging_tier(wait_ms) {
                        AgingTier::Stale => theme::red(),
                        AgingTier::Aging => theme::yellow(),
                        AgingTier::Fresh => theme::overlay(),
                    };
                    Some(chrome::status_item(
                        "review-triage-age",
                        IconName::Timer,
                        format!("Waiting {dur}"),
                        color,
                    ))
                })
                .flatten();

            let auto_review_pill = self.render_auto_review_header_status(detail, cx);

            div()
                .id("review-triage-strip")
                .debug_selector(|| "review-triage-strip".to_owned())
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_4()
                .gap_y_1()
                .children(age_pill)
                .child(checks_pill)
                .children(merge_pill)
                .children(reviewer_pills)
                .children(auto_review_pill)
        };
        let branch = |name: String| {
            div()
                .px_1()
                .rounded_sm()
                .bg(theme::surface0())
                .font_family(tempest_ui::theme::mono_font())
                .text_size(px(11.))
                .text_color(theme::subtext1())
                .child(name)
        };
        let title_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                chrome::tool_button(
                    "review-toggle-list",
                    if self.list_collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeftClose
                    },
                    None,
                    if self.list_collapsed { "Show pull requests" } else { "Hide pull requests" },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.list_collapsed = !this.list_collapsed;
                    cx.notify();
                })),
            )
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(color.opacity(0.16))
                    .text_size(px(11.))
                    .text_color(color)
                    .child(state),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().truncate().text_size(px(16.)).child(detail.title.clone()))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(14.))
                            .text_color(theme::overlay())
                            .child(format!("#{}", detail.number)),
                    ),
            )
            .child(div().flex_1())
            .children(
                self.busy
                    .map(|busy| div().text_size(px(12.)).text_color(theme::overlay()).child(busy)),
            )
            .child(
                chrome::tool_button(
                    "review-beta-feedback",
                    IconName::MessageSquare,
                    None,
                    "Beta feedback about PR Review",
                )
                .selected(self.feedback_open)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.feedback_open = !this.feedback_open;
                    if this.feedback_open {
                        this.review_bar_open = false;
                        this.feedback_note.update(cx, |input, cx| input.focus(window, cx));
                    }
                    cx.notify();
                })),
            )
            .child(
                chrome::tool_button("review-open", IconName::ExternalLink, None, "Open in browser")
                    .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                        if let Some(ev) = Self::open_url_event(&url, event) {
                            cx.emit(ev);
                        }
                    })),
            )
            .children(self.render_merge_button(detail, cx))
            .when(open, |row| {
                let label = if pending_count > 0 {
                    format!("Submit Review ({pending_count})")
                } else {
                    "Submit Review".to_owned()
                };
                row.child(
                    Button::new("review-submit-toggle")
                        .small()
                        .when(pending_count > 0, |b| b.warning())
                        .when(pending_count == 0, |b| b.primary())
                        .label(label)
                        .selected(self.review_bar_open)
                        .debug_selector(|| "review-submit-toggle".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.review_bar_open = !this.review_bar_open;
                            if this.review_bar_open {
                                this.feedback_open = false;
                                this.comment.update(cx, |input, cx| input.focus(window, cx));
                            } else {
                                this.focus.focus(window, cx);
                            }
                            cx.notify();
                        })),
                )
            });
        let meta_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .text_size(px(12.))
            .text_color(theme::subtext())
            .child(format!("{}/{}", detail.owner, detail.repo))
            .child(div().text_color(theme::overlay()).child("·"))
            .child(div().text_color(theme::subtext1()).child(detail.author.clone()))
            .child("wants to merge")
            .child(branch(detail.head_ref_name.clone()))
            .child(Icon::new(IconName::ArrowRight).with_size(px(11.)).text_color(theme::overlay()))
            .child(branch(detail.base_ref_name.clone()))
            .children(detail.labels.iter().map(|(name, _)| {
                div()
                    .ml_1()
                    .px_1p5()
                    .rounded_full()
                    .border_1()
                    .border_color(theme::surface1())
                    .text_size(px(10.5))
                    .text_color(theme::subtext())
                    .child(name.clone())
            }));
        let scope_toggle = {
            let has_diff = matches!(self.diff, Some(Ok(_)));
            let (additions, deletions, scope_label) = if has_diff {
                let count = self.signals.breakdown.for_category(self.diff_scope);
                (
                    count.additions as u64,
                    count.deletions as u64,
                    self.diff_scope.map_or("total", FileCategory::short_label),
                )
            } else {
                (detail.additions, detail.deletions, "total")
            };
            div()
                .id("review-diff-scope-toggle")
                .debug_selector(|| "review-diff-scope-toggle".to_owned())
                .h(px(22.))
                .px_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|s| s.bg(theme::surface0()))
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(px(11.5))
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(if has_diff {
                        "Lines changed. Click to switch between implementation and all files"
                    } else {
                        "Lines changed"
                    })
                    .build(window, cx)
                })
                .when(has_diff, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| this.toggle_diff_scope(cx)))
                })
                .child(div().text_color(theme::green()).child(format!("+{additions}")))
                .child(div().text_color(theme::red()).child(format!("−{deletions}")))
                .child(div().text_color(theme::overlay()).child(scope_label))
        };
        let has_guide = self.has_guide_page();
        let active_page = self.active_page();
        let tab_row = div()
            .h(px(chrome::BAR_HEIGHT))
            .px_3()
            .flex()
            .items_center()
            .gap_1()
            .child(
                chrome::page_tab(
                    "review-page-overview",
                    "Overview",
                    None,
                    active_page == Page::Overview,
                )
                .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::Overview, cx))),
            )
            .when(has_guide, |row| {
                row.child(
                    chrome::page_tab(
                        "review-page-guide",
                        "Guide",
                        None,
                        active_page == Page::Guide,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::Guide, cx))),
                )
            })
            .child(
                chrome::page_tab(
                    "review-page-changes",
                    "Changes",
                    Some(detail.changed_files.to_string()),
                    active_page == Page::Changes,
                )
                .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::Changes, cx))),
            )
            .child(
                chrome::page_tab(
                    "review-page-auto-review",
                    "Auto-Review",
                    self.auto_review_tab_badge(detail),
                    active_page == Page::AutoReview,
                )
                .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::AutoReview, cx))),
            )
            .child(div().w(px(6.)))
            .child(scope_toggle)
            .child(div().flex_1())
            .child(self.render_guide_controls(cx));
        let header = div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::surface0())
            .child(div().px_4().pt_2p5().flex().flex_col().gap_1p5().child(title_row).child(
                div().pl(px(30.)).flex().flex_col().gap_1p5().child(meta_row).child(triage_strip),
            ))
            .child(tab_row);
        let body = match active_page {
            Page::Overview => self.render_overview(detail, cx),
            Page::Guide => self.render_guide(cx),
            Page::Changes => self.render_changes(cx),
            Page::AutoReview => self.render_auto_review(detail, cx),
        };
        let post_pass = self.render_post_pass_panel();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .children(checks_bar)
            .children(review_bar)
            .children(feedback_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .flex()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(body),
                    )
                    .children(post_pass),
            )
            .into_any_element()
    }

    // --- PR Auto-Review tab & status indicators ---

    /// Update the PR Auto-Review snapshot pushed from `AppCore`.
    pub fn set_auto_review_snapshot(
        &mut self,
        snapshot: PrAutoReviewSnapshot,
        cx: &mut Context<Self>,
    ) {
        // F14: If the user has an open inline editor on a PR's current run and a
        // newer run arrives, keep the edited run pinned until they save or cancel.
        let mut stale_keys = Vec::new();
        for (key, (edit_run_id, _, _)) in &self.auto_review.editing_comment {
            if snapshot
                .records
                .get(key)
                .is_some_and(|rec| rec.runs.iter().any(|r| &r.id == edit_run_id))
            {
                self.auto_review
                    .selected_run
                    .entry(key.clone())
                    .or_insert_with(|| edit_run_id.clone());
            } else {
                stale_keys.push(key.clone());
            }
        }
        for key in stale_keys {
            self.auto_review.editing_comment.remove(&key);
        }
        self.auto_review.snapshot = snapshot;
        self.sync_auto_review_summary_if_needed(cx);
        cx.notify();
    }

    /// Surface a toast message in PR Review only when `(owner, repo, number)` is
    /// currently selected in this view.
    pub fn show_auto_review_toast_for_pr(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        message: impl Into<String>,
        error: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some((o, r, n)) = &self.selected
            && o.eq_ignore_ascii_case(owner)
            && r.eq_ignore_ascii_case(repo)
            && *n == number
        {
            self.show_toast(message, error, cx);
        }
    }

    /// Reload PR detail and review threads if the posted PR is currently selected,
    /// and clear the posted run's summary draft ONLY if it still matches what was
    /// submitted (preserving any newer edits typed while GitHub was responding or
    /// in another window).
    pub fn refresh_after_auto_review_post(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        run_id: &str,
        submitted_summary: &str,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review_pr_key(owner, repo, number);
        let target = (key, run_id.to_owned());
        if self.auto_review.summary_synced_for.as_ref() == Some(&target) {
            let current = self.auto_review.summary_input.read(cx).value().to_string();
            if current == submitted_summary {
                self.auto_review.summary_drafts.insert(target.clone(), String::new());
                self.auto_review.summary_auto_text.insert(target, String::new());
                let window = self.window;
                let summary_input = self.auto_review.summary_input.clone();
                let expected = submitted_summary.to_owned();
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| {
                        summary_input.update(cx, |input, cx| {
                            if input.value() == expected {
                                input.set_value("", window, cx);
                            }
                        });
                    });
                });
            }
        } else if self.auto_review.summary_drafts.get(&target).map(String::as_str)
            == Some(submitted_summary)
        {
            self.auto_review.summary_drafts.insert(target.clone(), String::new());
            self.auto_review.summary_auto_text.insert(target, String::new());
        }
        if let Some((o, r, n)) = &self.selected
            && o.eq_ignore_ascii_case(owner)
            && r.eq_ignore_ascii_case(repo)
            && *n == number
        {
            self.load_detail(cx);
            self.load_threads(cx);
        }
    }

    fn sync_auto_review_summary_if_needed(&mut self, cx: &mut Context<Self>) {
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let key = auto_review_pr_key(&owner, &repo, number);
        let Some(run) = self.active_auto_review_run(&key).cloned() else {
            if let Some(prev_target) = self.auto_review.summary_synced_for.take() {
                let current = self.auto_review.summary_input.read(cx).value().to_string();
                self.auto_review.summary_drafts.insert(prev_target, current);
            }
            return;
        };
        let target = (key, run.id.clone());
        let selection_sig: Vec<(String, bool, bool)> = run
            .draft_comments
            .iter()
            .map(|c| (c.finding_id.clone(), c.selected, c.posted))
            .collect();
        if self.auto_review.summary_synced_for.as_ref() == Some(&target) {
            // F34: If selection changed on this run and the user hasn't customized
            // the summary text, update it so deselected findings are never disclosed.
            if self.auto_review.summary_selection_sig.get(&target) != Some(&selection_sig) {
                self.auto_review.summary_selection_sig.insert(target.clone(), selection_sig);
                let current = self.auto_review.summary_input.read(cx).value().to_string();
                let last_auto = self
                    .auto_review
                    .summary_auto_text
                    .get(&target)
                    .cloned()
                    .unwrap_or_else(|| run.summary.clone());
                if current == last_auto {
                    let next = default_summary_for_selected(&run.draft_comments);
                    self.auto_review.summary_auto_text.insert(target.clone(), next.clone());
                    self.auto_review.summary_drafts.insert(target, next.clone());
                    let window = self.window;
                    let summary_input = self.auto_review.summary_input.clone();
                    cx.defer(move |cx| {
                        let _ = window.update(cx, |_, window, cx| {
                            summary_input.update(cx, |input, cx| input.set_value(next, window, cx));
                        });
                    });
                }
            }
            return;
        }
        // Preserve any unsaved user edits for the previous PR/run before switching.
        if let Some(prev_target) = self.auto_review.summary_synced_for.clone() {
            let current = self.auto_review.summary_input.read(cx).value().to_string();
            self.auto_review.summary_drafts.insert(prev_target, current);
        }
        self.auto_review.summary_synced_for = Some(target.clone());
        self.auto_review.summary_selection_sig.insert(target.clone(), selection_sig);
        let text = self.auto_review.summary_drafts.get(&target).cloned().unwrap_or_else(|| {
            self.auto_review.summary_auto_text.insert(target.clone(), run.summary.clone());
            run.summary.clone()
        });
        let window = self.window;
        let summary_input = self.auto_review.summary_input.clone();
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                summary_input.update(cx, |input, cx| input.set_value(text, window, cx));
            });
        });
    }

    fn active_auto_review_run(&self, key: &AutoReviewPrKey) -> Option<&AutoReviewRun> {
        let record = self.auto_review.snapshot.records.get(key)?;
        if let Some(selected_id) = self.auto_review.selected_run.get(key)
            && let Some(found) = record.runs.iter().find(|r| &r.id == selected_id)
        {
            return Some(found);
        }
        record.latest_run()
    }

    /// Compact badge shown on each PR row in the PR Review sidebar indicating
    /// the number of times auto-review has run and the number of findings the
    /// last review found.
    fn render_auto_review_sidebar_pill(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Option<AnyElement> {
        let key = auto_review_pr_key(owner, repo, number);
        let badge = |selector: String, text: String, color: Hsla| {
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector.clone())
                .px_1()
                .rounded_sm()
                .bg(color.opacity(0.14))
                .text_size(px(10.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };

        if let Some(running) = self.auto_review.snapshot.in_progress.get(&key) {
            let label = if running.stage.is_empty() {
                "Auto: reviewing…".to_owned()
            } else {
                format!("Auto: {}", running.stage)
            };
            return Some(badge(
                format!("review-pr-auto-{owner}/{repo}#{number}"),
                label,
                theme::yellow(),
            ));
        }
        if let Some(record) = self.auto_review.snapshot.records.get(&key)
            && let Some(latest) = record.latest_run()
        {
            let runs = record.run_count();
            let findings = latest.total_findings();
            let color = if findings == 0 { theme::green() } else { theme::mauve() };
            let findings_word = if findings == 1 { "finding" } else { "findings" };
            let text = format!("Auto ×{runs} · {findings} {findings_word}");
            return Some(badge(format!("review-pr-auto-{owner}/{repo}#{number}"), text, color));
        }
        if self.auto_review.snapshot.last_errors.contains_key(&key) {
            return Some(badge(
                format!("review-pr-auto-{owner}/{repo}#{number}"),
                "Auto: failed".to_owned(),
                theme::red(),
            ));
        }
        None
    }

    /// Status item shown in the PR detail header triage strip indicating runs
    /// and findings from the last auto-review. Clicking opens the Auto-Review tab.
    fn render_auto_review_header_status(
        &self,
        detail: &Detail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = auto_review_pr_key(&detail.owner, &detail.repo, detail.number);
        if let Some(running) = self.auto_review.snapshot.in_progress.get(&key) {
            let label = format!("Auto-reviewing ({})", running.stage);
            return Some(
                chrome::status_item("review-triage-auto", IconName::Bot, label, theme::yellow())
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::text()))
                    .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::AutoReview, cx)))
                    .into_any_element(),
            );
        }
        let record = self.auto_review.snapshot.records.get(&key)?;
        let latest = record.latest_run()?;
        let runs = record.run_count();
        let findings = latest.total_findings();
        let findings_word = if findings == 1 { "finding" } else { "findings" };
        let label = format!("Auto ×{runs} · {findings} {findings_word}");
        let color = if findings == 0 { theme::green() } else { theme::mauve() };
        Some(
            chrome::status_item("review-triage-auto", IconName::Bot, label, color)
                .cursor_pointer()
                .hover(|s| s.text_color(theme::text()))
                .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::AutoReview, cx)))
                .into_any_element(),
        )
    }

    /// Count badge shown on the `Auto-Review` tab in the PR Review tab bar.
    fn auto_review_tab_badge(&self, detail: &Detail) -> Option<String> {
        let key = auto_review_pr_key(&detail.owner, &detail.repo, detail.number);
        if self.auto_review.snapshot.in_progress.contains_key(&key) {
            return Some("…".to_owned());
        }
        let record = self.auto_review.snapshot.records.get(&key)?;
        let latest = record.latest_run()?;
        Some(latest.total_findings().to_string())
    }

    /// Jump to a finding's file in the Changes tab.
    fn jump_to_auto_review_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if let Some(Ok(shown)) = &self.diff
            && let Some(idx) = shown.files.iter().position(|f| f.path == path)
        {
            self.select_diff_file(idx, cx);
        }
        self.show_page(Page::Changes, cx);
    }

    fn is_pr_directly_assigned_to_me(&self, detail: &Detail, key: &AutoReviewPrKey) -> bool {
        if self.auto_review.snapshot.eligibility.contains_key(key) {
            return true;
        }
        if let Some(lists) = &self.lists
            && lists.needs_my_review.iter().any(|pr| {
                pr.number == detail.number
                    && pr.owner.eq_ignore_ascii_case(&detail.owner)
                    && pr.repo.eq_ignore_ascii_case(&detail.repo)
            })
        {
            return true;
        }
        detail.viewer_login.as_deref().is_some_and(|me| {
            !me.is_empty()
                && detail.reviewers.iter().any(|r| {
                    !r.is_team
                        && r.state == ReviewerState::Requested
                        && r.login.eq_ignore_ascii_case(me)
                })
        })
    }

    /// Render the `Auto-Review` tab body for `detail`.
    fn render_auto_review(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let key = auto_review_pr_key(&detail.owner, &detail.repo, detail.number);
        let record = self.auto_review.snapshot.records.get(&key);
        let running = self.auto_review.snapshot.in_progress.get(&key);
        let last_error = self.auto_review.snapshot.last_errors.get(&key);
        let last_post_error = self.auto_review.snapshot.last_post_errors.get(&key);
        let is_posting = self.auto_review.snapshot.posting.contains(&key);
        let active_run = self.active_auto_review_run(&key);
        let has_prior_runs = record.is_some_and(|r| !r.runs.is_empty());

        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);

        // Evaluate live config, policy, draft, max-runs, and PR state on every render
        // so changes take effect immediately, reusing the scheduler's observed head
        // timestamp so unrelated PR comments do not show a false cooldown reset.
        let meta = AutoReviewPrMeta::from_detail(detail, detail.viewer_login.as_deref());
        let observed_head_at_ms = self
            .auto_review
            .snapshot
            .head_seen_at
            .get(&key)
            .filter(|(oid, ts)| *ts > 0 && oid.eq_ignore_ascii_case(&detail.head_ref_oid))
            .map(|(_, ts)| *ts);
        let live_eligibility = evaluate_eligibility(
            &self.auto_review.snapshot.config,
            &meta,
            record,
            running.is_some(),
            observed_head_at_ms,
            detail.viewer_login.as_deref(),
            now_ms(),
        );
        let eligibility = match live_eligibility {
            Eligibility::Ineligible(reason) => Eligibility::Ineligible(reason),
            Eligibility::Eligible => {
                if !self.is_pr_directly_assigned_to_me(detail, &key) {
                    Eligibility::Ineligible(SkipReason::NotAssignedDirectly)
                } else if let Some(Eligibility::Ineligible(cached)) =
                    self.auto_review.snapshot.eligibility.get(&key)
                {
                    Eligibility::Ineligible(cached.clone())
                } else {
                    Eligibility::Eligible
                }
            }
        };

        let summary_indicator = match record
            .and_then(|r| r.latest_run().map(|l| (r.run_count(), l)))
        {
            Some((runs, latest)) => {
                let run_word = if runs == 1 { "time" } else { "times" };
                let total = latest.total_findings();
                let finding_word = if total == 1 { "finding" } else { "findings" };
                format!(
                    "Auto-reviewed {runs} {run_word} · Last review found {total} {finding_word} ({} fix, {} ask human)",
                    latest.fix_count, latest.ask_count
                )
            }
            None => "Not auto-reviewed yet".to_owned(),
        };

        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .p_3()
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(theme::surface1())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(
                                Icon::new(IconName::Bot)
                                    .with_size(px(14.))
                                    .text_color(theme::blue()),
                            )
                            .child(summary_indicator),
                    )
                    .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(
                        match &eligibility {
                            Eligibility::Eligible => {
                                "Eligible for automatic review on the next poll.".to_owned()
                            }
                            Eligibility::Ineligible(reason) => reason.summary(),
                        },
                    )),
            );

        let mut buttons = div().flex().items_center().gap_1p5();
        if let Some(info) = running {
            let (o, r, n) = (owner.clone(), repo.clone(), number);
            buttons = buttons
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(theme::yellow().opacity(0.14))
                        .text_size(px(11.5))
                        .text_color(theme::yellow())
                        .child(format!("{}…", info.stage)),
                )
                .child(
                    Button::new("auto-review-cancel")
                        .debug_selector(|| "auto-review-cancel".to_owned())
                        .small()
                        .danger()
                        .label("Cancel")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::CancelAutoReview {
                                owner: o.clone(),
                                repo: r.clone(),
                                number: n,
                            });
                        })),
                );
        } else if has_prior_runs {
            let (o1, r1) = (owner.clone(), repo.clone());
            let (o2, r2) = (owner.clone(), repo.clone());
            let head1 = (!detail.head_ref_oid.is_empty()).then(|| detail.head_ref_oid.clone());
            let head2 = head1.clone();
            buttons = buttons
                .child(
                    Button::new("auto-review-rereview")
                        .debug_selector(|| "auto-review-rereview".to_owned())
                        .small()
                        .primary()
                        .icon(IconName::RefreshCw)
                        .label("Re-review")
                        .tooltip("Incremental re-review: check prior findings and review only new commits")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::StartAutoReview {
                                owner: o1.clone(),
                                repo: r1.clone(),
                                number,
                                mode: AutoReviewRequestMode::Rereview,
                                head_oid: head1.clone(),
                            });
                        })),
                )
                .child(
                    Button::new("auto-review-fresh")
                        .debug_selector(|| "auto-review-fresh".to_owned())
                        .small()
                        .outline()
                        .icon(IconName::FileSearch)
                        .label("Fresh Review")
                        .tooltip("Run a brand-new full review over the entire pull request")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::StartAutoReview {
                                owner: o2.clone(),
                                repo: r2.clone(),
                                number,
                                mode: AutoReviewRequestMode::Fresh,
                                head_oid: head2.clone(),
                            });
                        })),
                );
        } else {
            let (o, r) = (owner.clone(), repo.clone());
            let head = (!detail.head_ref_oid.is_empty()).then(|| detail.head_ref_oid.clone());
            buttons = buttons.child(
                Button::new("auto-review-run-fresh")
                    .debug_selector(|| "auto-review-run-fresh".to_owned())
                    .small()
                    .primary()
                    .icon(IconName::Bot)
                    .label("Run Auto-Review")
                    .tooltip("Run Tempest review on this pull request now")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PrReviewEvent::StartAutoReview {
                            owner: o.clone(),
                            repo: r.clone(),
                            number,
                            mode: AutoReviewRequestMode::Fresh,
                            head_oid: head.clone(),
                        });
                    })),
            );
        }
        buttons = buttons.child(
            chrome::tool_button(
                "auto-review-open-settings",
                IconName::Settings,
                None,
                "Configure PR Auto-Review settings",
            )
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(PrReviewEvent::OpenAutoReviewSettings);
            })),
        );
        action_row = action_row.child(buttons);

        let mut body = div().w_full().flex().flex_col().gap_3().p_4().child(action_row);

        if let Some(poll_err) = &self.auto_review.snapshot.last_poll_error {
            body = body.child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme::red().opacity(0.12))
                    .border_1()
                    .border_color(theme::red().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(format!("Auto-review polling failed: {poll_err}")),
            );
        }

        if let Some(error) = last_error {
            body = body.child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme::red().opacity(0.12))
                    .border_1()
                    .border_color(theme::red().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(format!("Last auto-review failed: {error}")),
            );
        }

        if let Some(post_error) = last_post_error {
            body = body.child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme::red().opacity(0.12))
                    .border_1()
                    .border_color(theme::red().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(format!("Last review submission failed: {post_error}")),
            );
        }

        // Run switcher when multiple runs exist for this PR.
        if let Some(rec) = record
            && rec.runs.len() > 1
        {
            let selected_id = active_run.map(|r| r.id.as_str());
            let mut switcher = div().flex().flex_wrap().items_center().gap_1().child(
                div().text_size(px(11.5)).text_color(theme::overlay()).mr_1().child("Runs:"),
            );
            for run in rec.runs.iter().rev() {
                let is_selected = selected_id == Some(run.id.as_str());
                let kind = match run.mode {
                    AutoReviewMode::Full => "Full",
                    AutoReviewMode::Rereview => "Re-review",
                };
                let label = format!(
                    "Run #{} · {kind} ({} {})",
                    run.run_number,
                    run.total_findings(),
                    if run.total_findings() == 1 { "finding" } else { "findings" }
                );
                let run_id = run.id.clone();
                let pr_k = key.clone();
                switcher = switcher.child(
                    chrome::seg_pill(
                        SharedString::from(format!("auto-review-run-{}", run.run_number)),
                        label,
                        is_selected,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // F13: Do not silently discard an open inline comment edit on run switch.
                        if this.auto_review.editing_comment.contains_key(&pr_k) {
                            this.show_toast(
                                "Save or cancel your open comment edit before switching runs.",
                                true,
                                cx,
                            );
                            return;
                        }
                        this.auto_review.selected_run.insert(pr_k.clone(), run_id.clone());
                        this.sync_auto_review_summary_if_needed(cx);
                        cx.notify();
                    })),
                );
            }
            body = body.child(switcher);
        }

        if let Some(run) = active_run {
            body = body.child(self.render_auto_review_run(detail, run, is_posting, cx));
        } else if running.is_none() {
            body = body.child(
                div()
                    .p_4()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface0())
                    .text_size(px(12.5))
                    .text_color(theme::subtext())
                    .child(
                        "No auto-review has been run on this pull request yet. \
                         Eligible pull requests assigned directly to you are reviewed automatically \
                         after the cooldown period once checks finish and there are no conflicts or \
                         prior human change requests, or you can click Run Auto-Review above.",
                    ),
            );
        }

        div()
            .id("review-auto-review")
            .debug_selector(|| "review-auto-review".to_owned())
            .track_scroll(&self.auto_review.scroll)
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    fn render_auto_review_run(
        &self,
        detail: &Detail,
        run: &AutoReviewRun,
        is_posting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut container = div().flex().flex_col().gap_3();

        // Commit & round summary banner.
        let trigger_label = match run.trigger {
            AutoReviewTrigger::Automatic => "Automatic",
            AutoReviewTrigger::ManualFresh => "Manual (Fresh)",
            AutoReviewTrigger::ManualRereview => "Manual (Re-review)",
        };
        let mode_label = match run.mode {
            AutoReviewMode::Full => "Full review",
            AutoReviewMode::Rereview => "Incremental re-review",
        };
        let short_head = &run.head_oid[..run.head_oid.len().min(8)];
        let secs = run.duration_ms / 1000;
        let dur_label =
            if secs >= 60 { format!("{}m {}s", secs / 60, secs % 60) } else { format!("{secs}s") };

        let mut meta = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_size(px(11.5))
            .text_color(theme::subtext())
            .child(format!("Run #{} · {trigger_label} · {mode_label}", run.run_number))
            .child("·")
            .child(format!("Commit {short_head}"))
            .child("·")
            .child(format!("Took {dur_label}"));
        if let Some(round) = &run.round
            && !round.is_rereview()
            && let Some(because) = &round.full_because
        {
            meta = meta.child("·").child(format!("Whole PR reviewed ({because})"));
        } else if let Some(report) = &run.report
            && let Some(rt) = round_text(report)
        {
            meta = meta.child("·").child(rt);
        }
        container = container.child(meta);

        // Stale head warning if new commits arrived after this review.
        let is_stale_head = !detail.head_ref_oid.is_empty()
            && !run.head_oid.is_empty()
            && !detail.head_ref_oid.eq_ignore_ascii_case(&run.head_oid);
        if is_stale_head {
            container = container.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.12))
                    .border_1()
                    .border_color(theme::yellow().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::yellow())
                    .child(
                        "New commits have been pushed since this review ran. \
                         Use Re-review to check only the new edits or Fresh Review for a full pass.",
                    ),
            );
        }

        // Surface every review note (partial reviewer failure, checker failure,
        // or incomplete feedback lookup) prominently so the user never mistakes
        // an incomplete review for a clean approval.
        for note in run.notes.iter().filter(|n| !n.trim().is_empty()) {
            container = container.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.12))
                    .border_1()
                    .border_color(theme::yellow().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::yellow())
                    .child(note.clone()),
            );
        }

        // Empty blocking findings state (still renders editable summary so the
        // user can inspect or clear outgoing approval text before posting).
        if run.draft_comments.is_empty() {
            let (o, r, n, run_id) =
                (detail.owner.clone(), detail.repo.clone(), detail.number, run.id.clone());
            let has_follow_ups = run.follow_up_count > 0;
            let has_notes = run.notes.iter().any(|n| !n.trim().is_empty());
            let caution = has_follow_ups || has_notes;
            let accent = if caution { theme::yellow() } else { theme::green() };
            let headline = if has_notes {
                "Review completed with warnings — no defects reported (see notes above).".to_owned()
            } else if has_follow_ups {
                format!(
                    "No blocking PR comments to post ({} {} listed below).",
                    run.follow_up_count,
                    if run.follow_up_count == 1 { "follow-up" } else { "follow-ups" }
                )
            } else {
                "No defects found in this review.".to_owned()
            };
            container = container.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(accent.opacity(0.10))
                    .border_1()
                    .border_color(accent.opacity(0.30))
                    .flex()
                    .flex_col()
                    .gap_2()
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
                                    .gap_2()
                                    .text_size(px(12.5))
                                    .text_color(accent)
                                    .child(
                                        Icon::new(if caution {
                                            IconName::CircleAlert
                                        } else {
                                            IconName::CircleCheck
                                        })
                                        .with_size(px(15.)),
                                    )
                                    .child(headline),
                            )
                            .child(
                                Button::new("auto-review-approve-clean")
                                    .small()
                                    .primary()
                                    .label("Approve PR")
                                    .disabled(is_posting || is_stale_head)
                                    .tooltip(if is_stale_head {
                                        "New commits were pushed since this review ran — run Re-review or Fresh Review before approving"
                                    } else {
                                        "Approve this pull request at the reviewed commit"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let summary = this
                                            .auto_review
                                            .summary_input
                                            .read(cx)
                                            .value()
                                            .to_string();
                                        cx.emit(PrReviewEvent::PostAutoReview {
                                            owner: o.clone(),
                                            repo: r.clone(),
                                            number: n,
                                            run_id: run_id.clone(),
                                            event: ReviewEvent::Approve,
                                            summary_body: summary,
                                        });
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .bg(theme::base())
                            .child(
                                Textarea::new(&self.auto_review.summary_input).appearance(false),
                            ),
                    ),
            );
        } else {
            // Selection toolbar.
            let fix_items: Vec<&DraftReviewComment> =
                run.draft_comments.iter().filter(|c| c.tier == Tier::Fix).collect();
            let ask_items: Vec<&DraftReviewComment> =
                run.draft_comments.iter().filter(|c| c.tier == Tier::Ask).collect();

            let (o1, r1, id1) = (detail.owner.clone(), detail.repo.clone(), run.id.clone());
            let (o2, r2, id2) = (detail.owner.clone(), detail.repo.clone(), run.id.clone());
            let (o3, r3, id3) = (detail.owner.clone(), detail.repo.clone(), run.id.clone());
            let num = detail.number;

            let selection_bar = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::subtext())
                        .child("Review and approve comments before posting:"),
                )
                .child(div().flex_1())
                .child(
                    Button::new("auto-review-select-fix")
                        .ghost()
                        .xsmall()
                        .label("Select Fix only")
                        .disabled(is_posting)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::SelectAutoReviewFindings {
                                owner: o1.clone(),
                                repo: r1.clone(),
                                number: num,
                                run_id: id1.clone(),
                                include_ask: false,
                                select: true,
                            });
                        })),
                )
                .child(
                    Button::new("auto-review-select-all")
                        .ghost()
                        .xsmall()
                        .label("Select all (incl. Ask)")
                        .disabled(is_posting)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::SelectAutoReviewFindings {
                                owner: o2.clone(),
                                repo: r2.clone(),
                                number: num,
                                run_id: id2.clone(),
                                include_ask: true,
                                select: true,
                            });
                        })),
                )
                .child(
                    Button::new("auto-review-deselect-all")
                        .ghost()
                        .xsmall()
                        .label("Deselect all")
                        .disabled(is_posting)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::SelectAutoReviewFindings {
                                owner: o3.clone(),
                                repo: r3.clone(),
                                number: num,
                                run_id: id3.clone(),
                                include_ask: true,
                                select: false,
                            });
                        })),
                );
            container = container.child(selection_bar);

            if !fix_items.is_empty() {
                container = container.child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::subtext())
                        .child(format!("RECOMMENDED COMMENTS ({})", fix_items.len())),
                );
                for item in fix_items {
                    container = container
                        .child(self.render_draft_comment_card(detail, run, item, is_posting, cx));
                }
            }

            if !ask_items.is_empty() {
                container = container.child(
                    div()
                        .pt_1()
                        .text_size(px(11.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::yellow())
                        .child(format!("ASK HUMAN — SELECT TO INCLUDE ({})", ask_items.len())),
                );
                for item in ask_items {
                    container = container
                        .child(self.render_draft_comment_card(detail, run, item, is_posting, cx));
                }
            }

            // Approval & posting bar.
            container =
                container.child(self.render_auto_review_post_bar(detail, run, is_posting, cx));
        }

        // Already-posted history for this run.
        if !run.posted_reviews.is_empty() {
            let mut history = div().flex().flex_col().gap_1().pt_1();
            for posted in &run.posted_reviews {
                history = history.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.5))
                        .text_color(theme::green())
                        .child(Icon::new(IconName::CircleCheck).with_size(px(12.)))
                        .child(format!(
                            "Posted {} ({} {})",
                            posted.event,
                            posted.comment_count,
                            if posted.comment_count == 1 { "comment" } else { "comments" }
                        )),
                );
            }
            container = container.child(history);
        }

        // Secondary follow-ups & withheld summary.
        if run.follow_up_count > 0 || run.withheld_count > 0 || !run.notes.is_empty() {
            let summary_line =
                format!("{} follow-ups · {} withheld", run.follow_up_count, run.withheld_count);
            let mut footer = div()
                .pt_2()
                .border_t_1()
                .border_color(theme::surface0())
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .id("auto-review-toggle-notes")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.5))
                        .text_color(theme::overlay())
                        .hover(|s| s.text_color(theme::subtext()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.auto_review.show_notes = !this.auto_review.show_notes;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(if self.auto_review.show_notes {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .with_size(px(12.)),
                        )
                        .child(summary_line),
                );
            if self.auto_review.show_notes {
                if let Some(report) = &run.report {
                    for f in report.in_tier(Tier::FollowUp) {
                        let place = if f.line > 0 {
                            format!("{}:{}", f.file, f.line)
                        } else {
                            f.file.clone()
                        };
                        footer = footer.child(
                            div().pl_4().text_size(px(11.5)).text_color(theme::subtext()).child(
                                format!(
                                    "• [{}] {} ({}) — {}",
                                    f.severity.as_str(),
                                    f.title.trim(),
                                    place,
                                    f.failure_scenario.trim(),
                                ),
                            ),
                        );
                    }
                }
                for note in &run.notes {
                    footer = footer.child(
                        div()
                            .pl_4()
                            .text_size(px(11.5))
                            .text_color(theme::overlay())
                            .child(format!("• {note}")),
                    );
                }
            }
            container = container.child(footer);
        }

        container.into_any_element()
    }

    fn render_draft_comment_card(
        &self,
        detail: &Detail,
        run: &AutoReviewRun,
        item: &DraftReviewComment,
        is_posting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pr_key = auto_review_pr_key(&detail.owner, &detail.repo, detail.number);
        let is_editing = self
            .auto_review
            .editing_comment
            .get(&pr_key)
            .is_some_and(|(r, f, _)| r == &run.id && f == &item.finding_id);
        let sev_color = match item.severity {
            Severity::Blocker => theme::red(),
            Severity::Major => theme::yellow(),
            Severity::Minor | Severity::Nit => theme::overlay(),
        };
        let tier_label = if item.tier == Tier::Ask { "Ask human" } else { "Fix" };
        let tier_color = if item.tier == Tier::Ask { theme::yellow() } else { theme::blue() };
        let place =
            if item.line > 0 { format!("{}:{}", item.file, item.line) } else { item.file.clone() };
        let placement =
            if item.commentable_line.is_some() { "Inline comment" } else { "In review summary" };

        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let run_id = run.id.clone();
        let finding_id = item.finding_id.clone();
        let finding_id_for_edit = item.finding_id.clone();
        let run_id_for_edit = run.id.clone();
        let body_for_edit = item.body.clone();
        let jump_path = item.file.clone();
        let checkbox_selector = format!("auto-review-select-{}", item.finding_id);

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .id(SharedString::from(checkbox_selector.clone()))
                    .debug_selector(move || checkbox_selector.clone())
                    .child(
                        Checkbox::new(SharedString::from(format!(
                            "auto-review-cb-{}-{}",
                            run.id, item.finding_id
                        )))
                        .checked(item.selected && !item.posted)
                        .disabled(item.posted || is_posting)
                        .on_click(cx.listener(
                            move |_, checked: &bool, _, cx| {
                                cx.emit(PrReviewEvent::ToggleAutoReviewFinding {
                                    owner: owner.clone(),
                                    repo: repo.clone(),
                                    number,
                                    run_id: run_id.clone(),
                                    finding_id: finding_id.clone(),
                                    selected: *checked,
                                });
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(tier_color.opacity(0.15))
                    .text_size(px(10.5))
                    .text_color(tier_color)
                    .child(tier_label),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(sev_color.opacity(0.15))
                    .text_size(px(10.5))
                    .text_color(sev_color)
                    .child(item.severity.as_str()),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(item.title.clone()),
            )
            .when(item.posted, |row| {
                row.child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme::green().opacity(0.16))
                        .text_size(px(10.5))
                        .text_color(theme::green())
                        .child("Posted"),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .id(SharedString::from(format!("auto-review-jump-{}", item.finding_id)))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(theme::blue())
                    .hover(|s| s.underline())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.jump_to_auto_review_file(&jump_path, cx);
                    }))
                    .child(place),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::overlay())
                    .child(format!("· {placement}")),
            )
            .when(!item.posted && !is_editing && !is_posting, |row| {
                let another_edit_open = self.auto_review.editing_comment.contains_key(&pr_key);
                let pr_key_for_edit = pr_key.clone();
                row.child(
                    Button::new(SharedString::from(format!(
                        "auto-review-edit-{}",
                        item.finding_id
                    )))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Pencil)
                    .label("Edit")
                    .disabled(another_edit_open)
                    .tooltip(if another_edit_open {
                        "Save or cancel your open comment edit first"
                    } else {
                        "Edit this comment before posting"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.auto_review.editing_comment.contains_key(&pr_key_for_edit) {
                            return;
                        }
                        let initial = body_for_edit.clone();
                        let textarea = cx.new(|cx| {
                            let mut state = TextareaState::new(window, cx).rows(4);
                            state.set_value(initial, window, cx);
                            state
                        });
                        textarea.update(cx, |t, cx| t.focus(window, cx));
                        this.auto_review.editing_comment.insert(
                            pr_key_for_edit.clone(),
                            (run_id_for_edit.clone(), finding_id_for_edit.clone(), textarea),
                        );
                        cx.notify();
                    })),
                )
            });

        let mut card = div()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(if item.selected && !item.posted {
                theme::blue().opacity(0.45)
            } else {
                theme::surface1()
            })
            .bg(theme::mantle())
            .flex()
            .flex_col()
            .gap_2()
            .child(header);

        // Existing reviewer comment cross-reference callout.
        if let Some(existing) = &item.existing_reference {
            let resolved_suffix = if existing.is_resolved { " (resolved)" } else { "" };
            card = card.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_sm()
                    .bg(theme::mauve().opacity(0.12))
                    .border_l_2()
                    .border_color(theme::mauve())
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::mauve())
                            .child(format!(
                                "Referenced @{}'s existing comment{resolved_suffix}",
                                existing.author
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(format!("“{}”", existing.excerpt)),
                    ),
            );
        }

        // For Ask Human findings, display quoted intent / ambiguity context.
        if item.tier == Tier::Ask
            && let Some(quote) = item.check_quote.as_deref().filter(|q| !q.is_empty())
        {
            let source_label = item
                .check_source
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            card = card.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_sm()
                    .bg(theme::yellow().opacity(0.10))
                    .border_l_2()
                    .border_color(theme::yellow())
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(format!("Why Tempest asks first{source_label}: “{quote}”")),
            );
        }

        // Comment body (preview or inline editor).
        if is_editing
            && let Some((edit_run_id, edit_finding_id, textarea)) =
                self.auto_review.editing_comment.get(&pr_key)
        {
            let (o, r, n) = (detail.owner.clone(), detail.repo.clone(), detail.number);
            let cancel_key = pr_key.clone();
            let save_key = pr_key.clone();
            let save_run_id = edit_run_id.clone();
            let save_finding_id = edit_finding_id.clone();
            let save_textarea = textarea.clone();
            let draft_blank = textarea.read(cx).value().trim().is_empty();
            card = card
                .child(
                    div()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::blue())
                        .child(Textarea::new(textarea).appearance(false)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            Button::new(SharedString::from(format!(
                                "auto-review-cancel-edit-{}",
                                item.finding_id
                            )))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.auto_review.editing_comment.remove(&cancel_key);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "auto-review-save-edit-{}",
                                item.finding_id
                            )))
                            .primary()
                            .xsmall()
                            .label("Save Comment")
                            .disabled(is_posting || draft_blank)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let updated = save_textarea.read(cx).value().to_string();
                                    if updated.trim().is_empty() {
                                        return;
                                    }
                                    this.auto_review.editing_comment.remove(&save_key);
                                    cx.emit(PrReviewEvent::UpdateAutoReviewCommentBody {
                                        owner: o.clone(),
                                        repo: r.clone(),
                                        number: n,
                                        run_id: save_run_id.clone(),
                                        finding_id: save_finding_id.clone(),
                                        body: updated,
                                    });
                                    cx.notify();
                                },
                            )),
                        ),
                );
        } else {
            card = card.child(
                div().text_size(px(12.5)).text_color(theme::text()).child(item.body.clone()),
            );
        }

        card.into_any_element()
    }

    fn render_auto_review_post_bar(
        &self,
        detail: &Detail,
        run: &AutoReviewRun,
        is_posting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected_inline = run
            .draft_comments
            .iter()
            .filter(|c| {
                c.selected && !c.posted && !c.body.trim().is_empty() && c.commentable_line.is_some()
            })
            .count();
        let selected_summary = run
            .draft_comments
            .iter()
            .filter(|c| {
                c.selected && !c.posted && !c.body.trim().is_empty() && c.commentable_line.is_none()
            })
            .count();
        let pr_key = auto_review_pr_key(&detail.owner, &detail.repo, detail.number);
        let selected_total = selected_inline + selected_summary;
        let has_open_edit = self
            .auto_review
            .editing_comment
            .get(&pr_key)
            .is_some_and(|(edit_run_id, _, _)| edit_run_id == &run.id);

        let count_text = if selected_total == 0 {
            "No comments selected".to_owned()
        } else if selected_summary == 0 {
            format!(
                "{selected_inline} inline {} selected to post",
                if selected_inline == 1 { "comment" } else { "comments" }
            )
        } else if selected_inline == 0 {
            format!(
                "{selected_summary} summary {} selected to post",
                if selected_summary == 1 { "comment" } else { "comments" }
            )
        } else {
            format!(
                "{selected_total} comments selected ({selected_inline} inline, {selected_summary} in summary)"
            )
        };

        let has_summary = !self.auto_review.summary_input.read(cx).value().trim().is_empty();
        let is_stale_head = !detail.head_ref_oid.is_empty()
            && !run.head_oid.is_empty()
            && !detail.head_ref_oid.eq_ignore_ascii_case(&run.head_oid);
        let make_post_btn = |id: &'static str,
                             label: &'static str,
                             event: ReviewEvent,
                             primary: bool,
                             danger: bool| {
            let (o, r, n, run_id) =
                (detail.owner.clone(), detail.repo.clone(), detail.number, run.id.clone());
            let stale_approval = event == ReviewEvent::Approve && is_stale_head;
            let mut btn = Button::new(id)
                .debug_selector(move || id.to_owned())
                .small()
                .label(label)
                .disabled(
                    is_posting
                        || has_open_edit
                        || stale_approval
                        || (event != ReviewEvent::Approve && selected_total == 0 && !has_summary),
                )
                .when(stale_approval, |b| {
                    b.tooltip("New commits were pushed since this review ran — run Re-review or Fresh Review before approving")
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let summary = this.auto_review.summary_input.read(cx).value().to_string();
                    cx.emit(PrReviewEvent::PostAutoReview {
                        owner: o.clone(),
                        repo: r.clone(),
                        number: n,
                        run_id: run_id.clone(),
                        event,
                        summary_body: summary,
                    });
                }));
            if primary {
                btn = btn.primary();
            } else if danger {
                btn = btn.danger();
            } else {
                btn = btn.outline();
            }
            btn
        };

        div()
            .mt_1()
            .p_3()
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(theme::surface1())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("Approve & Post Review to GitHub"),
            )
            .child(
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .bg(theme::base())
                    .child(Textarea::new(&self.auto_review.summary_input).appearance(false)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(if has_open_edit {
                                theme::yellow()
                            } else {
                                theme::subtext()
                            })
                            .child(if is_posting {
                                "Posting review to GitHub…".to_owned()
                            } else if has_open_edit {
                                "Save or cancel your open comment edit before posting.".to_owned()
                            } else {
                                count_text
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(make_post_btn(
                                "auto-review-post-comment",
                                "Post as Comment",
                                ReviewEvent::Comment,
                                true,
                                false,
                            ))
                            .child(make_post_btn(
                                "auto-review-post-request-changes",
                                "Request Changes",
                                ReviewEvent::RequestChanges,
                                false,
                                true,
                            ))
                            .child(make_post_btn(
                                "auto-review-post-approve",
                                "Approve",
                                ReviewEvent::Approve,
                                false,
                                false,
                            )),
                    ),
            )
            .into_any_element()
    }
}

impl Render for PrReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_light = theme::is_light();
        if self.theme_light != is_light {
            self.theme_light = is_light;
            self.markdown_diffs.clear();
            self.loading_markdown = None;
            if let Some(Ok(shown)) = &mut self.diff {
                shown.prepared.fill(None);
                let selected = shown.selected;
                self.prepare_diff_file(selected, cx);
                if self.file_contexts.contains_key(&selected) {
                    let full_file = self.file_contexts.get(&selected).is_some_and(|c| c.full_file);
                    self.rebuild_file_context(selected, full_file, None, cx);
                }
            }
            if self.rendered_preview {
                self.ensure_markdown_diff(cx);
            }
            self.sync_diagram_render(cx);
        }
        if self.page == Page::Changes {
            self.ensure_thread_cache();
        }
        self.sync_html_surfaces(window, cx);
        let expected = self.diff_item_count();
        if self.diff_list.item_count() != expected {
            self.diff_list.reset(expected);
        }
        div()
            .relative()
            .size_full()
            .flex()
            .bg(theme::base())
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !window.default_prevented() {
                        this.focus.focus(window, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .when(!self.list_collapsed, |row| row.child(self.render_lists(cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .overflow_hidden()
                    .child(self.render_detail(cx)),
            )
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

/// Shift a `ScrollHandle` vertically by `delta_y` pixels (positive scrolls down),
/// clamped to `[ -max_offset.y, 0 ]`.
fn scroll_handle_by(handle: &ScrollHandle, delta_y: f32) {
    let max_y = f32::from(handle.max_offset().y).max(0.);
    let current = handle.offset();
    let next_y = (f32::from(current.y) - delta_y).clamp(-max_y, 0.);
    handle.set_offset(point(current.x, px(next_y)));
}

/// Jump a `ScrollHandle` to the top (`bottom == false`) or bottom (`bottom == true`).
fn scroll_handle_to_edge(handle: &ScrollHandle, bottom: bool) {
    let current = handle.offset();
    let next_y = if bottom { -f32::from(handle.max_offset().y).max(0.) } else { 0. };
    handle.set_offset(point(current.x, px(next_y)));
}

/// A compact banner row replacing a contiguous block of pure, unedited moved lines.
fn render_folded_move_row(
    file_index: usize,
    span: &MovedSpan,
    view: &WeakEntity<PrReviewView>,
) -> AnyElement {
    let verb = match span.direction {
        MoveDirection::MovedTo => "Moved verbatim →",
        MoveDirection::MovedFrom => "Moved verbatim from",
    };
    let dest = match span.peer_line {
        Some(line) => format!("{}:{line}", span.peer_path),
        None => span.peer_path.clone(),
    };
    let peer_file = span.peer_file_index;
    let peer_line = span.peer_line;
    let start_row = span.start_row;
    let jump_view = view.clone();
    let expand_view = view.clone();
    div()
        .w_full()
        .px_3()
        .py_1()
        .bg(theme::mantle())
        .border_y_1()
        .border_color(theme::surface0())
        .flex()
        .items_center()
        .gap_2()
        .text_size(px(11.))
        .child(div().text_color(theme::teal()).child("↳"))
        .child(
            div().text_color(theme::subtext()).child(format!("{verb} ({} lines)", span.line_count)),
        )
        .child(
            div()
                .id(SharedString::from(format!("review-move-jump-{file_index}-{start_row}")))
                .cursor_pointer()
                .text_color(theme::link())
                .truncate()
                .on_click(move |_, _, cx| {
                    let _ = jump_view
                        .update(cx, |this, cx| this.jump_to_file_line(peer_file, peer_line, cx));
                })
                .child(dest),
        )
        .child(div().flex_1())
        .child(
            button(format!("review-move-expand-{file_index}-{start_row}"), "Show lines").on_click(
                move |_, _, cx| {
                    let _ = expand_view
                        .update(cx, |this, cx| this.expand_move_span(file_index, start_row, cx));
                },
            ),
        )
        .into_any_element()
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
    view: WeakEntity<PrReviewView>,
    /// The guide's notes for this file, by the row they sit on.
    notes: Rc<HashMap<usize, Vec<PlacedNote>>>,
    unplaced_notes: Rc<Vec<PlacedNote>>,
    note_callbacks: NoteCallbacks,
    pending_comments: Rc<HashMap<(DiffSide, u64), Vec<PendingReviewComment>>>,
    /// Lines can be asked about (the pull request has loaded).
    can_ask: bool,
    file_index: usize,
    /// Original diff lines GitHub allows inline comments on.
    commentable_lines: Rc<HashSet<(DiffSide, u64)>>,
    /// Structured gap metadata keyed by display row index.
    gaps_by_row: Rc<HashMap<usize, DiffGap>>,
    loading_context: bool,
    can_expand_context: bool,
}

/// Locate where an original [`MovedSpan`] starts inside `active_rows` when
/// extra context lines have been inserted around the diff hunks.
fn remap_moved_span_start(
    orig_rows: &[Row],
    active_rows: &[Row],
    span: &MovedSpan,
) -> Option<usize> {
    let first = orig_rows.get(span.start_row)?;
    let matches_row =
        |a: &Row, b: &Row| a.kind == b.kind && a.old_line == b.old_line && a.new_line == b.new_line;
    active_rows.iter().enumerate().find_map(|(idx, row)| {
        if !matches_row(row, first) || idx + span.line_count > active_rows.len() {
            return None;
        }
        let all_match = (0..span.line_count).all(|offset| {
            orig_rows
                .get(span.start_row + offset)
                .is_some_and(|orig| matches_row(&active_rows[idx + offset], orig))
        });
        all_match.then_some(idx)
    })
}

fn gap_action_pill(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    accent: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let base = div()
        .id(id.into())
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .cursor_pointer()
        .text_size(px(10.5))
        .font_family(".SystemUIFont")
        .whitespace_nowrap();
    if accent {
        base.bg(theme::blue().opacity(0.14))
            .text_color(theme::blue())
            .hover(|s| s.bg(theme::blue().opacity(0.24)))
            .child(label.into())
    } else {
        base.bg(theme::mantle().opacity(0.65))
            .text_color(theme::subtext())
            .hover(|s| s.bg(theme::surface1()).text_color(theme::text()))
            .child(label.into())
    }
}

fn render_gap_bar(
    row_index: usize,
    row: &PreparedRow,
    gap: Option<&DiffGap>,
    ctx: &DiffRenderContext,
) -> AnyElement {
    let file_index = ctx.file_index;
    let mut actions = div().flex().items_center().gap_1().flex_none();

    if let Some(gap) = gap {
        if let Some(method) = &gap.enclosing_method
            && let Some(to_method) = gap.expand_to_method_range()
        {
            let lines_k = gap.lines_to_method().unwrap_or(0);
            let label = match method.name.as_deref() {
                Some(name) if name.chars().count() <= 28 => {
                    format!("↑ Top of {name} (+{lines_k})")
                }
                Some(name) => {
                    let short: String = name.chars().take(26).collect();
                    format!("↑ Top of {short}… (+{lines_k})")
                }
                None => format!("↑ Top of method (+{lines_k})"),
            };
            let start_line = method.start_line;
            let view = ctx.view.clone();
            actions = actions.child(
                gap_action_pill(format!("review-gap-method-{file_index}-{row_index}"), label, true)
                    .debug_selector(move || format!("review-gap-method-{file_index}-{row_index}"))
                    .on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.expand_context_range(file_index, to_method, Some(start_line), cx);
                        });
                    }),
            );
        }

        let hidden = gap.hidden_lines();
        if hidden <= EXPAND_CHUNK_LINES {
            let arrow = if !gap.has_above {
                "↑"
            } else if !gap.has_below {
                "↓"
            } else {
                "↕"
            };
            let word = if hidden == 1 { "line" } else { "lines" };
            let range = gap.expand_all_range();
            let view = ctx.view.clone();
            actions = actions.child(
                gap_action_pill(
                    format!("review-gap-all-{file_index}-{row_index}"),
                    format!("{arrow} Expand {hidden} {word}"),
                    false,
                )
                .debug_selector(move || format!("review-gap-all-{file_index}-{row_index}"))
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.expand_context_range(file_index, range, None, cx);
                    });
                }),
            );
        } else {
            if gap.has_above {
                let range = gap.expand_down_range(EXPAND_CHUNK_LINES);
                let view = ctx.view.clone();
                actions = actions.child(
                    gap_action_pill(
                        format!("review-gap-down-{file_index}-{row_index}"),
                        format!("↓ {EXPAND_CHUNK_LINES}"),
                        false,
                    )
                    .debug_selector(move || format!("review-gap-down-{file_index}-{row_index}"))
                    .on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.expand_context_range(file_index, range, None, cx);
                        });
                    }),
                );
            }
            if gap.has_below {
                let range = gap.expand_up_range(EXPAND_CHUNK_LINES);
                let view = ctx.view.clone();
                actions = actions.child(
                    gap_action_pill(
                        format!("review-gap-up-{file_index}-{row_index}"),
                        format!("↑ {EXPAND_CHUNK_LINES}"),
                        false,
                    )
                    .debug_selector(move || format!("review-gap-up-{file_index}-{row_index}"))
                    .on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.expand_context_range(file_index, range, None, cx);
                        });
                    }),
                );
            }
            let range = gap.expand_all_range();
            let view = ctx.view.clone();
            actions = actions.child(
                gap_action_pill(
                    format!("review-gap-all-{file_index}-{row_index}"),
                    format!("All ({hidden})"),
                    false,
                )
                .debug_selector(move || format!("review-gap-all-{file_index}-{row_index}"))
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.expand_context_range(file_index, range, None, cx);
                    });
                }),
            );
        }
    } else if ctx.loading_context {
        actions = actions.child(
            div().text_size(px(10.5)).text_color(theme::overlay()).child("Loading context…"),
        );
    } else if ctx.can_expand_context {
        let view = ctx.view.clone();
        actions = actions.child(
            gap_action_pill(
                format!("review-gap-load-{file_index}-{row_index}"),
                "↕ Expand context",
                false,
            )
            .debug_selector(move || format!("review-gap-load-{file_index}-{row_index}"))
            .on_click(move |_, _, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.ensure_file_context(file_index, false, true, cx);
                });
            }),
        );
    }

    div()
        .w_full()
        .h(px(24.))
        .px_2()
        .bg(theme::surface0())
        .border_y_1()
        .border_color(theme::surface1().opacity(0.6))
        .flex()
        .items_center()
        .gap_2()
        .overflow_hidden()
        .child(actions)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(tempest_ui::theme::mono_font())
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(row.text.clone()),
        )
        .into_any_element()
}

fn comment_gutter_button(
    id: String,
    target: InlineComposer,
    item_index: usize,
    active: bool,
    view: WeakEntity<PrReviewView>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    gutter_add_button(id, active, false).on_click(move |_, window, cx| {
        let target = target.clone();
        let _ = view.update(cx, |this, cx| this.open_composer(target, item_index, window, cx));
    })
}

fn ask_spacer() -> gpui_kit::Div {
    div().w(px(ASK_GUTTER)).h(px(18.)).flex_none()
}

/// The `?` beside a line's `+`: ask an agent about this line, in place.
fn ask_gutter_button(
    row_index: usize,
    side: DiffSide,
    line: usize,
    view: WeakEntity<PrReviewView>,
) -> AnyElement {
    let id = format!("review-ask-{row_index}-{}", side.as_str());
    let selector = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .w(px(ASK_GUTTER))
        .h(px(18.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(11.))
        .text_color(theme::surface2())
        .hover(|style| style.bg(theme::surface0()).text_color(theme::mauve()))
        .on_click(move |_, window, cx| {
            let _ = view.update(cx, |this, cx| this.open_ask_for_line(side, line, window, cx));
        })
        .child("?")
        .into_any_element()
}

fn ask_gutter(
    target: Option<(DiffSide, usize)>,
    row_index: usize,
    ctx: &DiffRenderContext,
) -> AnyElement {
    match target {
        Some((side, line)) if ctx.can_ask => {
            ask_gutter_button(row_index, side, line, ctx.view.clone())
        }
        _ => ask_spacer().into_any_element(),
    }
}

/// The guide's note cards attached to one row.
fn note_cards(row_index: usize, ctx: &DiffRenderContext) -> Vec<AnyElement> {
    ctx.notes
        .get(&row_index)
        .map(|notes| {
            notes
                .iter()
                .map(|(id, note)| {
                    crate::pr_review_guide::render_anchored_note_card(
                        id.clone(),
                        note,
                        &ctx.note_callbacks,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn render_unplaced_threads(ctx: &DiffRenderContext) -> AnyElement {
    if ctx.placed.unplaced.is_empty() && ctx.unplaced_notes.is_empty() {
        return div().into_any_element();
    }
    let heading = if ctx.placed.unplaced.is_empty() {
        "Guide notes on lines outside the diff"
    } else {
        "Comments outside current diff hunks"
    };
    let mut box_div = unplaced_banner(heading);
    for (id, note) in ctx.unplaced_notes.iter() {
        box_div = box_div.child(crate::pr_review_guide::render_anchored_note_card(
            id.clone(),
            note,
            &ctx.note_callbacks,
        ));
    }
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
    if row.kind == RowKind::Gap && !row.text.starts_with('\\') {
        return render_gap_bar(row_index, row, ctx.gaps_by_row.get(&row_index), ctx);
    }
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
        Some((side, line)) if ctx.can_comment && ctx.commentable_lines.contains(&(side, line)) => {
            comment_gutter_button(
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
            .into_any_element()
        }
        _ => gutter_spacer(row.kind == RowKind::Gap).into_any_element(),
    };
    let ask = ask_gutter(target.map(|(side, line)| (side, line as usize)), row_index, ctx);
    let line_bar = div().w_full().flex().items_center().child(gutter).child(ask).child(
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .font_family(tempest_ui::theme::mono_font())
            .child(unified_row(row, ctx.h_scroll)),
    );
    let attached = ctx.placed.by_row.get(&row_index);
    let notes = note_cards(row_index, ctx);
    let pending = pending_cards(target, ctx);
    if attached.is_none() && active_composer.is_none() && notes.is_empty() && pending.is_empty() {
        return line_bar.into_any_element();
    }
    let mut column =
        div().w_full().flex().flex_col().child(line_bar).children(notes).children(pending);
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
    if is_gap
        && let Some(gap_row) = pair.0.as_ref()
        && !gap_row.text.starts_with('\\')
    {
        return render_gap_bar(row_index, gap_row, ctx.gaps_by_row.get(&row_index), ctx);
    }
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
        Some(line)
            if ctx.can_comment && ctx.commentable_lines.contains(&(DiffSide::Left, line)) =>
        {
            comment_gutter_button(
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
            .into_any_element()
        }
        _ => gutter_spacer(is_gap).into_any_element(),
    };
    let right_gutter: AnyElement = match right_line {
        Some(line)
            if ctx.can_comment && ctx.commentable_lines.contains(&(DiffSide::Right, line)) =>
        {
            comment_gutter_button(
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
            .into_any_element()
        }
        _ => gutter_spacer(is_gap).into_any_element(),
    };
    let left_ask =
        ask_gutter(left_line.map(|line| (DiffSide::Left, line as usize)), row_index, ctx);
    let right_ask =
        ask_gutter(right_line.map(|line| (DiffSide::Right, line as usize)), row_index, ctx);
    let line_bar = div()
        .w_full()
        .flex()
        .items_center()
        .child(left_gutter)
        .child(left_ask)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .font_family(tempest_ui::theme::mono_font())
                .child(split_row(pair, ctx.h_scroll)),
        )
        .child(right_ask)
        .child(right_gutter);
    let attached = ctx.placed.by_row.get(&row_index);
    let active_composer = left_active.or(right_active);
    let notes = note_cards(row_index, ctx);
    let mut pending = pending_cards(left_line.map(|l| (DiffSide::Left, l)), ctx);
    pending.extend(pending_cards(right_line.map(|l| (DiffSide::Right, l)), ctx));
    if attached.is_none() && active_composer.is_none() && notes.is_empty() && pending.is_empty() {
        return line_bar.into_any_element();
    }
    let mut column =
        div().w_full().flex().flex_col().child(line_bar).children(notes).children(pending);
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

    let mut card = comment_card_frame(format!("review-thread-{thread_index}"), theme::surface1());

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
    inline_composer_outer(render_inline_composer_inner(id, heading, submit_label, ctx))
}

fn render_inline_composer_inner(
    id: String,
    heading: String,
    submit_label: &'static str,
    ctx: &DiffRenderContext,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let view_cancel = ctx.view.clone();
    let view_queue = ctx.view.clone();
    let view_submit = ctx.view.clone();
    let is_new_line = matches!(ctx.composer, Some(InlineComposer::NewLine { .. }));
    let queue_button = is_new_line.then(|| {
        let queue_id = format!("{id}-queue");
        let queue_selector = queue_id.clone();
        button(queue_id, "Add to review")
            .debug_selector(move || queue_selector.clone())
            .bg(theme::blue().opacity(0.18))
            .text_color(theme::blue())
            .on_click(move |_, _, cx| {
                let _ = view_queue.update(cx, |this, cx| this.queue_pending_comment(cx));
            })
            .into_any_element()
    });
    inline_composer_inner_with_action(
        id,
        heading,
        None,
        &ctx.inline_comment,
        if ctx.busy { "Posting…".to_owned() } else { submit_label.to_owned() },
        ctx.busy,
        queue_button,
        move |_, cx| {
            let _ = view_cancel.update(cx, |this, cx| this.close_composer(cx));
        },
        move |_, cx| {
            let _ = view_submit.update(cx, |this, cx| this.submit_inline_comment(cx));
        },
    )
}

fn pending_cards(target: Option<(DiffSide, u64)>, ctx: &DiffRenderContext) -> Vec<AnyElement> {
    let Some(key) = target else {
        return Vec::new();
    };
    let Some(items) = ctx.pending_comments.get(&key) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|draft| {
            let id = draft.id.clone();
            let view = ctx.view.clone();
            div()
                .id(SharedString::from(format!("review-pending-{}", draft.id)))
                .debug_selector(|| "review-pending-card".to_owned())
                .ml(px(26.))
                .mr_4()
                .my_1()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(theme::yellow().opacity(0.55))
                .bg(theme::yellow().opacity(0.08))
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
                                .text_size(px(11.))
                                .text_color(theme::yellow())
                                .child("Pending review comment · submits with review"),
                        )
                        .child(
                            button(format!("review-pending-remove-{}", draft.id), "Remove")
                                .on_click(move |_, _, cx| {
                                    let id = id.clone();
                                    let _ = view.update(cx, |this, cx| {
                                        this.remove_pending_comment(&id, cx)
                                    });
                                }),
                        ),
                )
                .child(div().text_size(px(12.)).text_color(theme::text()).child(draft.body.clone()))
                .into_any_element()
        })
        .collect()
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
    fn markdown_files_read_rendered_with_their_changes_marked(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;
        use tempest_core::config::PathResolver;
        use tempest_core::markdown_diff::BlockChange;
        use tempest_core::vcs::Tool;

        cx.update(gpui_kit::init);
        let resolver = PathResolver::default();
        let tools = Tools {
            git: Tool::new("git", Some("/nonexistent/git".into()), resolver.clone()),
            jj: Tool::new("jj", Some("/nonexistent/jj".into()), resolver.clone()),
            gh: Tool::new("gh", Some("/nonexistent/gh".into()), resolver),
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
        cx.run_until_parked();

        // A new file's patch holds all of it; an edited one needs the rest
        // of the file, which this test's missing gh cannot fetch.
        let patch = "diff --git a/docs/NEW.md b/docs/NEW.md\n\
                     new file mode 100644\n\
                     --- /dev/null\n\
                     +++ b/docs/NEW.md\n\
                     @@ -0,0 +1,3 @@\n\
                     +# Guide\n\
                     +\n\
                     +Read me first.\n\
                     diff --git a/docs/EDIT.md b/docs/EDIT.md\n\
                     --- a/docs/EDIT.md\n\
                     +++ b/docs/EDIT.md\n\
                     @@ -5,1 +5,1 @@\n\
                     -Old words.\n\
                     +New words.\n";
        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(patch).into_iter().map(Arc::new).collect();
        let prepared = files
            .iter()
            .map(|file| {
                Some(
                    prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &file.rows,
                        theme::is_light(),
                    )
                    .into(),
                )
            })
            .collect();
        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 1));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 1,
                title: "Docs".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/1".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "docs".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "a".repeat(40),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
                additions: 4,
                deletions: 1,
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
                head_oid: "a".repeat(40),
                files,
                selected: 0,
                prepared,
                scroll: DiffScroll::default(),
            }));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("diff-body").is_some(), "starts as text");

        let switch = cx.debug_bounds("review-toggle-markdown").expect("switch for Markdown");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let blocks = view.markdown_diffs.get(&0).unwrap().as_ref().unwrap();
            assert_eq!(blocks.len(), 2);
            assert!(blocks.iter().all(|block| block.change == BlockChange::Added));
        });
        assert!(cx.debug_bounds("markdown-diff-added").is_some(), "rendered blocks drawn");
        assert!(cx.debug_bounds("diff-body").is_none(), "the rows give way");

        // The mode holds as files change; this one cannot be read, and says so.
        view.update(cx, |view, cx| view.select_diff_file(1, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.rendered_preview);
            assert!(view.markdown_diffs.get(&1).unwrap().is_err());
        });
        assert!(cx.debug_bounds("markdown-diff-added").is_none());

        // Back to text.
        view.update(cx, |view, cx| view.select_diff_file(0, cx));
        cx.run_until_parked();
        let switch = cx.debug_bounds("review-toggle-markdown").expect("switch stays");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("diff-body").is_some(), "text again");
        assert!(cx.debug_bounds("markdown-diff-added").is_none());
    }

    #[gpui_kit::test]
    fn html_files_render_sandboxed_across_added_deleted_and_other_files(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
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
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
        cx.run_until_parked();

        let patch = "diff --git a/site/new.html b/site/new.html\n\
                     new file mode 100644\n\
                     --- /dev/null\n\
                     +++ b/site/new.html\n\
                     @@ -0,0 +1,4 @@\n\
                     +<!DOCTYPE html>\n\
                     +<html><body>\n\
                     +<h1>Welcome</h1>\n\
                     +</body></html>\n\
                     diff --git a/site/old.htm b/site/old.htm\n\
                     deleted file mode 100644\n\
                     --- a/site/old.htm\n\
                     +++ /dev/null\n\
                     @@ -1,2 +0,0 @@\n\
                     -<!DOCTYPE html>\n\
                     -<p>Retired page</p>\n\
                     diff --git a/site/edit.html b/site/edit.html\n\
                     --- a/site/edit.html\n\
                     +++ b/site/edit.html\n\
                     @@ -5,1 +5,1 @@\n\
                     -<p>Old</p>\n\
                     +<p>New</p>\n\
                     diff --git a/src/lib.rs b/src/lib.rs\n\
                     new file mode 100644\n\
                     --- /dev/null\n\
                     +++ b/src/lib.rs\n\
                     @@ -0,0 +1,1 @@\n\
                     +pub fn f() {}\n\
                     diff --git a/README.md b/README.md\n\
                     new file mode 100644\n\
                     --- /dev/null\n\
                     +++ b/README.md\n\
                     @@ -0,0 +1,1 @@\n\
                     +# Docs\n";
        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(patch).into_iter().map(Arc::new).collect();
        let prepared = files
            .iter()
            .map(|file| {
                Some(
                    prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &file.rows,
                        theme::is_light(),
                    )
                    .into(),
                )
            })
            .collect();
        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 1));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 1,
                title: "Website".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/1".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "site".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "b".repeat(40),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
                additions: 7,
                deletions: 3,
                changed_files: 5,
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
                head_oid: "b".repeat(40),
                files,
                selected: 0,
                prepared,
                scroll: DiffScroll::default(),
            }));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("diff-body").is_some(), "HTML file starts as text");

        // Toggle Rendered on the added HTML file.
        let switch = cx.debug_bounds("review-toggle-html").expect("switch for HTML");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-after").is_some(), "after preview rendered");
        assert!(cx.debug_bounds("html-preview-pane-before").is_none(), "no before pane for added");
        assert!(cx.debug_bounds("review-html-mode-before").is_none(), "no mode switch for added");
        assert!(cx.debug_bounds("diff-body").is_none(), "text diff hidden");
        view.read_with(cx, |view, _| {
            let loaded = view
                .html_surface_after
                .as_ref()
                .and_then(|s| s.loaded_html())
                .expect("after html loaded");
            assert!(loaded.starts_with(
                "<!DOCTYPE html>\n<html>\n<meta http-equiv=\"Content-Security-Policy\""
            ));
            assert!(loaded.contains("<h1>Welcome</h1>"));
            assert!(view.html_surface_before.is_none());
        });

        // Deleted HTML file shows the Before pane and releases the After surface.
        view.update(cx, |view, cx| view.select_diff_file(1, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-before").is_some(), "deleted file shows before");
        assert!(cx.debug_bounds("html-preview-pane-after").is_none());
        view.read_with(cx, |view, _| {
            let loaded = view
                .html_surface_before
                .as_ref()
                .and_then(|s| s.loaded_html())
                .expect("before html loaded");
            assert!(loaded.contains("<p>Retired page</p>"));
            assert!(view.html_surface_after.is_none());
        });

        // Edited HTML file that cannot fetch head reports an error and drops surfaces.
        view.update(cx, |view, cx| view.select_diff_file(2, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.rendered_preview);
            assert!(view.html_diffs.get(&2).unwrap().is_err());
            assert!(view.html_surface_after.is_none());
            assert!(view.html_surface_before.is_none());
        });
        assert!(cx.debug_bounds("html-preview-container").is_none());

        // Plain code file hides the HTML toggle, shows text diff, and keeps surfaces released.
        view.update(cx, |view, cx| view.select_diff_file(3, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-toggle-html").is_none());
        assert!(cx.debug_bounds("review-toggle-markdown").is_none());
        assert!(cx.debug_bounds("diff-body").is_some());

        // Markdown file shares the same rendered mode seamlessly.
        view.update(cx, |view, cx| view.select_diff_file(4, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("markdown-diff-added").is_some());
        assert!(cx.debug_bounds("review-toggle-markdown").is_some());

        // Returning to HTML and toggling off restores text diff and drops surfaces.
        view.update(cx, |view, cx| view.select_diff_file(0, cx));
        cx.run_until_parked();
        let switch = cx.debug_bounds("review-toggle-html").expect("switch stays");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("diff-body").is_some(), "back to text");
        assert!(cx.debug_bounds("html-preview-container").is_none());
        view.read_with(cx, |view, _| {
            assert!(view.html_surface_after.is_none());
            assert!(view.html_surface_before.is_none());
        });
    }

    #[gpui_kit::test]
    fn modified_html_files_switch_between_after_before_and_side_by_side(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_core::config::PathResolver;
        use tempest_core::vcs::Tool;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let git_bin = which_git();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new(&git_bin)
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-b", "main"]);
        std::fs::write(
            dir.path().join("page.html"),
            "<!DOCTYPE html>\n<html>\n<body>\n<h1>Before Title</h1>\n<p>Shared line</p>\n</body>\n</html>\n",
        )
        .unwrap();
        run_git(&["add", "page.html"]);
        run_git(&["commit", "-m", "base"]);
        std::fs::write(
            dir.path().join("page.html"),
            "<!DOCTYPE html>\n<html>\n<body>\n<h1>After Title</h1>\n<p>Shared line</p>\n</body>\n</html>\n",
        )
        .unwrap();
        run_git(&["add", "page.html"]);
        run_git(&["commit", "-m", "head"]);
        let head_oid = run_git(&["rev-parse", "HEAD"]);
        let patch = run_git(&["diff", "HEAD~1", "HEAD"]);

        let resolver = PathResolver::default();
        let tools = Tools {
            git: Tool::new("git", Some(git_bin), resolver.clone()),
            jj: Tool::new("jj", Some("/nonexistent/jj".into()), resolver.clone()),
            gh: Tool::new("gh", Some("/nonexistent/gh".into()), resolver),
        };
        let repo_path = dir.path().to_string_lossy().into_owned();
        let local_repo = LocalRepo {
            id: "r1".into(),
            name: "r".into(),
            path: repo_path.clone(),
            vcs: tempest_core::types::VcsType::Git,
            worktrees: Vec::new(),
            pr_checkouts: Default::default(),
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| PrReviewView::new(tools, vec![local_repo], window, cx));
        cx.run_until_parked();

        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(&patch).into_iter().map(Arc::new).collect();
        let prepared = files
            .iter()
            .map(|file| {
                Some(
                    prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &file.rows,
                        theme::is_light(),
                    )
                    .into(),
                )
            })
            .collect();
        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 2));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 2,
                title: "Update page".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/2".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "update-page".into(),
                base_ref_name: "main".into(),
                head_ref_oid: head_oid.clone(),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
                additions: 1,
                deletions: 1,
                changed_files: 1,
                mergeable: Mergeable::Mergeable,
                review_decision: None,
                reviewers: Vec::new(),
                checks: Vec::new(),
                labels: Vec::new(),
                viewer_login: None,
                local: Some(review::Local {
                    repo_id: "r1".into(),
                    repo_name: "r".into(),
                    worktree_path: None,
                    up_to_date: None,
                }),
            }));
            view.page = Page::Changes;
            view.diff = Some(Ok(ShownDiff {
                head_oid,
                files,
                selected: 0,
                prepared,
                scroll: DiffScroll::default(),
            }));
            cx.notify();
        });
        cx.run_until_parked();

        // Turn on rendered mode: defaults to After.
        let switch = cx.debug_bounds("review-toggle-html").expect("HTML toggle");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-after").is_some());
        assert!(cx.debug_bounds("html-preview-pane-before").is_none());
        assert!(cx.debug_bounds("review-html-mode-after").is_some());
        assert!(cx.debug_bounds("review-html-mode-before").is_some());
        assert!(cx.debug_bounds("review-html-mode-split").is_some());
        view.read_with(cx, |view, _| {
            let after = view.html_surface_after.as_ref().and_then(|s| s.loaded_html()).unwrap();
            assert!(after.contains("<h1>After Title</h1>"));
            assert!(after.contains("<p>Shared line</p>"));
            assert!(!after.contains("<h1>Before Title</h1>"));
        });

        // Switch to Before.
        let before_btn = cx.debug_bounds("review-html-mode-before").expect("Before button");
        cx.simulate_click(before_btn.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-before").is_some());
        assert!(cx.debug_bounds("html-preview-pane-after").is_none());
        view.read_with(cx, |view, _| {
            let before = view.html_surface_before.as_ref().and_then(|s| s.loaded_html()).unwrap();
            assert!(before.contains("<h1>Before Title</h1>"));
            assert!(before.contains("<p>Shared line</p>"));
            assert!(!before.contains("<h1>After Title</h1>"));
        });

        // Switch to Side by Side: both panes appear at once.
        let split_btn = cx.debug_bounds("review-html-mode-split").expect("Side by Side button");
        cx.simulate_click(split_btn.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-before").is_some());
        assert!(cx.debug_bounds("html-preview-pane-after").is_some());

        // Leaving Changes page releases both preview surfaces.
        view.update(cx, |view, cx| {
            view.page = Page::Overview;
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.html_surface_before.is_none());
            assert!(view.html_surface_after.is_none());
        });
    }

    fn which_git() -> String {
        for candidate in ["/usr/bin/git", "/opt/homebrew/bin/git", "/usr/local/bin/git"] {
            if std::path::Path::new(candidate).exists() {
                return candidate.to_owned();
            }
        }
        "git".to_owned()
    }

    #[gpui_kit::test]
    fn modified_html_deduplicates_head_fetch_and_retries_after_failure(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        use gpui_kit::Modifiers;
        use tempest_core::config::PathResolver;
        use tempest_core::vcs::Tool;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("gh-count");
        let fail_flag = dir.path().join("fail-once");
        let gh_script = dir.path().join("fake-gh");
        // Fake `gh` script that records only `contents/` fetches for our test
        // files, fails while `fail-once` exists, and otherwise returns the full head HTML.
        let body = format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *contents/site/b.html*)\n\
                 echo x >> \"{}\"\n\
                 ;;\n\
             esac\n\
             if [ -f \"{}\" ]; then\n\
               echo \"offline\" >&2\n\
               exit 1\n\
             fi\n\
             case \"$*\" in\n\
               *contents/site/*)\n\
                 printf '<!DOCTYPE html>\\n<html>\\n<body>\\n<p>Line 1</p>\\n<p>Line 2</p>\\n<p>Line 3</p>\\n<p>Line 4</p>\\n<h1>Updated</h1>\\n</body>\\n</html>\\n'\n\
                 ;;\n\
               *)\n\
                 exit 1\n\
                 ;;\n\
             esac\n",
            count_file.display(),
            fail_flag.display(),
        );
        std::fs::write(&gh_script, body).unwrap();
        std::fs::set_permissions(&gh_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let resolver = PathResolver::default();
        let tools = Tools {
            git: Tool::new("git", Some("/nonexistent/git".into()), resolver.clone()),
            jj: Tool::new("jj", Some("/nonexistent/jj".into()), resolver.clone()),
            gh: Tool::new("gh", Some(gh_script.to_string_lossy().into_owned()), resolver),
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
        cx.run_until_parked();

        // A modified HTML file with a hunk starting at line 8 (so `is_expandable_file` is true).
        let patch = "diff --git a/site/a.html b/site/a.html\n\
                     --- a/site/a.html\n\
                     +++ b/site/a.html\n\
                     @@ -8,1 +8,1 @@\n\
                     -<h1>Original</h1>\n\
                     +<h1>Updated</h1>\n\
                     diff --git a/site/b.html b/site/b.html\n\
                     --- a/site/b.html\n\
                     +++ b/site/b.html\n\
                     @@ -8,1 +8,1 @@\n\
                     -<h1>Original</h1>\n\
                     +<h1>Updated</h1>\n";
        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(patch).into_iter().map(Arc::new).collect();
        let prepared = files
            .iter()
            .map(|file| {
                Some(
                    prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &file.rows,
                        theme::is_light(),
                    )
                    .into(),
                )
            })
            .collect();
        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 3));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 3,
                title: "HTML fetch".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/3".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "html".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "c".repeat(40),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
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
            view.rendered_preview = true;
            view.diff = Some(Ok(ShownDiff {
                head_oid: "c".repeat(40),
                files,
                selected: 0,
                prepared,
                scroll: DiffScroll::default(),
            }));
            cx.notify();
        });
        cx.run_until_parked();

        // 1. Selecting file 1 in rendered mode fetches from `gh` only once
        //    (`ensure_html_diff` reuses `ensure_file_context`'s fetch).
        view.update(cx, |view, cx| view.select_diff_file(1, cx));
        cx.run_until_parked();
        let calls = std::fs::read_to_string(&count_file).unwrap_or_default().lines().count();
        assert_eq!(calls, 1, "modified HTML selection should fetch head text once, not twice");
        assert!(cx.debug_bounds("html-preview-pane-after").is_some());

        // 2. Simulate offline failure on file 0, then recover and toggle Rendered
        //    off/on: the failed fetch must not stay permanently cached.
        std::fs::write(&fail_flag, "1").unwrap();
        view.update(cx, |view, cx| view.select_diff_file(0, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.html_diffs.get(&0).unwrap().is_err());
        });

        std::fs::remove_file(&fail_flag).unwrap();
        let switch = cx.debug_bounds("review-toggle-html").expect("HTML toggle");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        let switch = cx.debug_bounds("review-toggle-html").expect("HTML toggle");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.html_diffs.get(&0).unwrap().is_ok(), "retry after failure must succeed");
        });
        assert!(cx.debug_bounds("html-preview-pane-after").is_some());
    }

    #[gpui_kit::test]
    fn pure_renamed_html_renders_and_line_jumps_search_and_composers_leave_rendered(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_core::config::PathResolver;
        use tempest_core::vcs::Tool;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let git_bin = which_git();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new(&git_bin)
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-b", "main"]);
        std::fs::write(
            dir.path().join("old.html"),
            "<!DOCTYPE html><html><head data-theme=\"dark\"><style>p{color:green}</style></head><body><p>Moved</p></body></html>\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("edit.html"), "<!DOCTYPE html>\n<p>Before</p>\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "base"]);
        run_git(&["mv", "old.html", "new.html"]);
        std::fs::write(dir.path().join("edit.html"), "<!DOCTYPE html>\n<p>After</p>\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "rename and edit"]);
        let head_oid = run_git(&["rev-parse", "HEAD"]);
        let patch = run_git(&["diff", "-M", "HEAD~1", "HEAD"]);

        let resolver = PathResolver::default();
        let tools = Tools {
            git: Tool::new("git", Some(git_bin), resolver.clone()),
            jj: Tool::new("jj", Some("/nonexistent/jj".into()), resolver.clone()),
            gh: Tool::new("gh", Some("/nonexistent/gh".into()), resolver),
        };
        let repo_path = dir.path().to_string_lossy().into_owned();
        let local_repo = LocalRepo {
            id: "r1".into(),
            name: "r".into(),
            path: repo_path,
            vcs: tempest_core::types::VcsType::Git,
            worktrees: Vec::new(),
            pr_checkouts: Default::default(),
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| PrReviewView::new(tools, vec![local_repo], window, cx));
        cx.run_until_parked();

        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(&patch).into_iter().map(Arc::new).collect();
        let rename_ix =
            files.iter().position(|f| f.path == "new.html").expect("renamed html file present");
        let edit_ix =
            files.iter().position(|f| f.path == "edit.html").expect("edited html file present");
        assert!(files[rename_ix].rows.is_empty(), "pure rename has no hunk rows");

        let prepared = files
            .iter()
            .map(|file| {
                Some(
                    prepare_patch_diff(
                        &file.path,
                        file.old_path.as_deref(),
                        &file.rows,
                        theme::is_light(),
                    )
                    .into(),
                )
            })
            .collect();
        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 4));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 4,
                title: "Rename HTML".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/4".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "rename-html".into(),
                base_ref_name: "main".into(),
                head_ref_oid: head_oid.clone(),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
                additions: 1,
                deletions: 1,
                changed_files: 2,
                mergeable: Mergeable::Mergeable,
                review_decision: None,
                reviewers: Vec::new(),
                checks: Vec::new(),
                labels: Vec::new(),
                viewer_login: None,
                local: Some(review::Local {
                    repo_id: "r1".into(),
                    repo_name: "r".into(),
                    worktree_path: None,
                    up_to_date: None,
                }),
            }));
            view.page = Page::Changes;
            view.diff = Some(Ok(ShownDiff {
                head_oid: head_oid.clone(),
                files,
                selected: rename_ix,
                prepared,
                scroll: DiffScroll::default(),
            }));
            cx.notify();
        });
        cx.run_until_parked();

        // 1. Pure rename offers Rendered and loads the unchanged head HTML.
        let switch = cx.debug_bounds("review-toggle-html").expect("HTML toggle on pure rename");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-after").is_some());
        assert!(cx.debug_bounds("review-find-in-diff").is_none(), "Find hidden in rendered mode");
        view.read_with(cx, |view, _| {
            let sides = view.html_diffs.get(&rename_ix).unwrap().as_ref().unwrap();
            assert!(sides.unchanged);
            let html = sides.after.as_deref().unwrap();
            assert!(html.contains(
                "<head data-theme=\"dark\">\n<meta http-equiv=\"Content-Security-Policy\""
            ));
            assert!(html.contains("<p>Moved</p>"));
        });

        // 2. Jumping to a specific line in an HTML file exits Rendered mode so the line is visible.
        view.update(cx, |view, cx| view.jump_to_file_line(edit_ix, Some(2), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("diff-body").is_some(), "line jump reveals text diff");
        assert!(cx.debug_bounds("review-find-in-diff").is_some(), "Find returns in text mode");
        view.read_with(cx, |view, _| {
            assert!(!view.rendered_preview);
            assert!(view.html_surface_after.is_none());
        });

        // 3. Re-enabling Rendered, then opening an inline composer exits Rendered mode.
        let switch = cx.debug_bounds("review-toggle-html").expect("HTML toggle");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("html-preview-pane-after").is_some());
        view.update_in(cx, |view, window, cx| {
            view.open_composer(
                InlineComposer::NewLine {
                    commit_id: head_oid.clone(),
                    path: "edit.html".into(),
                    line: 2,
                    side: DiffSide::Right,
                },
                1,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("diff-body").is_some(), "composer reveals text diff");
        view.read_with(cx, |view, _| {
            assert!(!view.rendered_preview);
            assert!(view.composer.is_some());
            assert!(view.html_surface_after.is_none());
        });
    }

    #[gpui_kit::test]
    fn pr_review_diff_colours_patches_and_scrolls_horizontally(cx: &mut gpui_kit::TestAppContext) {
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
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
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
                head_owner: String::new(),
                head_repo: None,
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
        let body = cx.debug_bounds("diff-body").expect("PR review diff body drawn");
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

    pub(super) fn eventually(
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
    pub(super) struct FakeGh {
        pub(super) dir: tempfile::TempDir,
        pub(super) tools: Tools,
    }

    impl FakeGh {
        pub(super) fn new(fail_posts: bool) -> Self {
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
            let pr_review_behavior = if fail_posts {
                format!("{delay}echo 'GitHub refused the review' >&2; exit 1")
            } else {
                format!("{delay}printf '%s\\n' \"$*\" > '{}'", post_log.display())
            };
            let api_method_behavior = if fail_posts {
                format!("{delay}echo 'GitHub refused the review' >&2; exit 1")
            } else {
                format!(
                    "{delay}printf '%s\\n' \"$*\" > '{}'; cat >> '{}'; echo '{{}}'",
                    post_log.display(),
                    post_log.display()
                )
            };

            let script = format!(
                "#!/bin/sh\n\
                 case \"$1 $2\" in\n\
                   'search prs') echo '[]' ;;\n\
                   'pr view') sed -e \"s/\\\"number\\\":7/\\\"number\\\":$3/\" -e \"s|/pull/7\\\"|/pull/$3\\\"|\" '{}' ;;\n\
                   'pr diff') cat '{}' ;;\n\
                   'pr review') {pr_review_behavior} ;;\n\
                   'pr edit') {pr_review_behavior} ;;\n\
                   'api user') echo 'me' ;;\n\
                   'api graphql') cat '{}' ;;\n\
                   api\\ --method*) {api_method_behavior} ;;\n\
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

        pub(super) fn post_log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("post.log")).unwrap_or_default()
        }
    }

    #[gpui_kit::test]
    fn ignored_repositories_and_old_pull_requests_are_left_out(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("search.log");
        let found = serde_json::json!([
            {"number": 1, "title": "Fresh", "repository": {"nameWithOwner": "acme/web"},
             "createdAt": tempest_core::time::iso8601(now_ms()),
             "updatedAt": tempest_core::time::iso8601(now_ms())},
            {"number": 2, "title": "Stale", "repository": {"nameWithOwner": "acme/old"},
             "createdAt": "2020-01-01T00:00:00Z", "updatedAt": "2020-01-01T00:00:00Z"},
            {"number": 3, "title": "Noisy", "repository": {"nameWithOwner": "bots/noise"},
             "createdAt": tempest_core::time::iso8601(now_ms()),
             "updatedAt": tempest_core::time::iso8601(now_ms())},
        ]);
        let results = dir.path().join("results.json");
        std::fs::write(&results, found.to_string()).unwrap();
        let gh = dir.path().join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\n\
                 case \"$1 $2\" in\n\
                   'search prs') printf '%s\\n' \"$*\" >> '{}'; cat '{}' ;;\n\
                   'api graphql') echo '{{}}' ;;\n\
                   *) exit 1 ;;\n\
                 esac\n",
                log.display(),
                results.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = AppConfig {
            gh_path: Some(gh.to_string_lossy().into_owned()),
            pr_review_ignored_repos: Some(vec!["Bots/Noise".into()]),
            ..Default::default()
        };
        let tools = Tools::new(&config, &tempest_core::config::PathResolver::default());
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(tools, Vec::new(), window, cx).with_config(config)
        });
        let numbers = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.lists
                    .as_ref()
                    .map(|lists| lists.authored.iter().map(|pr| pr.number).collect::<Vec<_>>())
            })
        };
        let searches = || std::fs::read_to_string(&log).unwrap_or_default();

        // The ignored repository is asked to be left out from the first search on.
        eventually(cx, "the lists load", |cx| numbers(cx).is_some());
        assert_eq!(numbers(cx), Some(vec![1, 2]));
        assert!(searches().lines().all(|line| line.contains("-repo:bots/noise")), "{}", searches());
        assert!(cx.debug_bounds("review-ignored-repos").is_some());

        // Ignoring another drops it at once, saves it, and searches again without it.
        view.update(cx, |view, cx| view.ignore_repo("acme", "old", cx));
        assert_eq!(numbers(cx), Some(vec![1]));
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.config.pr_review_ignored_repos,
                Some(vec!["acme/old".to_owned(), "Bots/Noise".to_owned()])
            );
        });
        eventually(cx, "searched without acme/old", |cx| {
            view.read_with(cx, |view, _| !view.loading_lists)
                && searches().lines().last().is_some_and(|line| line.contains("-repo:acme/old"))
        });
        assert_eq!(numbers(cx), Some(vec![1]));

        // Listing it again, then keeping to the last week, leaves the old one out by date.
        view.update(cx, |view, cx| view.unignore_repo("acme/old", cx));
        eventually(cx, "acme/old is listed again", |cx| {
            view.read_with(cx, |view, _| !view.loading_lists) && numbers(cx) == Some(vec![1, 2])
        });
        let recent = cx.debug_bounds("review-queue-recent").expect("Last 7 days pill drawn");
        cx.simulate_click(recent.center(), Modifiers::default());
        assert_eq!(numbers(cx), Some(vec![1]));
        eventually(cx, "searched for recent ones", |cx| {
            view.read_with(cx, |view, _| !view.loading_lists)
                && searches().lines().last().is_some_and(|line| line.contains("updated:>="))
        });
        assert_eq!(numbers(cx), Some(vec![1]));
        view.read_with(cx, |view, _| assert_eq!(view.config.pr_review_recent_only, Some(true)));

        // A pull request opened on purpose from an ignored repository stays
        // open when the scope changes for another reason...
        let noise: PrRef = ("bots".into(), "noise".into(), 3);
        view.update(cx, |view, cx| view.select(noise.clone(), cx));
        cx.simulate_click(recent.center(), Modifiers::default());
        view.read_with(cx, |view, _| assert_eq!(view.selected, Some(noise.clone())));
        // ...but the one shown is closed when its own repository is ignored.
        let web: PrRef = ("acme".into(), "web".into(), 1);
        view.update(cx, |view, cx| view.select(web.clone(), cx));
        view.update(cx, |view, cx| view.ignore_repo("acme", "web", cx));
        view.read_with(cx, |view, _| assert_eq!(view.selected, None));
    }

    #[gpui_kit::test]
    fn changes_view_shows_threads_and_posts_line_comments_and_replies(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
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

    #[gpui_kit::test]
    fn pure_moves_fold_expand_and_jump_to_destination(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        std::fs::write(
            gh.dir.path().join("pr.diff"),
            "diff --git a/src/a.rs b/src/a.rs\n\
             --- a/src/a.rs\n\
             +++ b/src/a.rs\n\
             @@ -1,6 +1,2 @@\n\
              fn keep() {}\n\
             -fn moved_fn(x: i32) -> i32 {\n\
             -    let y = x + 1;\n\
             -    y * 2\n\
             -}\n\
              // end\n\
             diff --git a/src/b.rs b/src/b.rs\n\
             --- a/src/b.rs\n\
             +++ b/src/b.rs\n\
             @@ -10,2 +10,6 @@\n\
              // top\n\
             +fn moved_fn(x: i32) -> i32 {\n\
             +    let y = x + 1;\n\
             +    y * 2\n\
             +}\n\
              // bottom\n",
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "diff with pure move loads", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.prepared.first().is_some_and(Option::is_some))
            })
        });

        // Pure move of 4 lines folds into a single DisplaySlot::FoldedMove!
        view.read_with(cx, |view, _| {
            assert_eq!(view.signals.stats.pure_moved_lines, 8);
            assert_eq!(view.signals.stats.logic_lines_to_read, 0);
            let slots = &view.thread_cache.as_ref().unwrap().slots;
            assert!(slots.iter().any(|s| matches!(s, DisplaySlot::FoldedMove(_))));
            // 1 gap + 1 keep + 1 folded move + 1 end = 4 slots (down from 7 rows).
            assert_eq!(slots.len(), 4);
        });

        // Expanding the folded move restores all 7 rows.
        view.update(cx, |view, cx| view.expand_move_span(0, 2, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let slots = &view.thread_cache.as_ref().unwrap().slots;
            assert_eq!(slots.len(), 7);
            assert!(slots.iter().all(|s| matches!(s, DisplaySlot::Row(_))));
        });

        // Jumping to the move destination selects src/b.rs (index 1).
        view.update(cx, |view, cx| view.jump_to_file_line(1, Some(11), cx));
        eventually(cx, "destination file prepared", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.selected == 1 && s.prepared[1].is_some())
            })
        });
    }

    #[gpui_kit::test]
    fn viewed_marks_persist_and_beta_feedback_redacts_repo_names(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let data_dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(data_dir.path());

        std::fs::write(
            gh.dir.path().join("pr.diff"),
            "diff --git a/src/logic.rs b/src/logic.rs\n\
             --- a/src/logic.rs\n\
             +++ b/src/logic.rs\n\
             @@ -1,2 +1,3 @@\n\
              fn a() {}\n\
             +fn b() {}\n\
             diff --git a/Cargo.lock b/Cargo.lock\n\
             --- a/Cargo.lock\n\
             +++ b/Cargo.lock\n\
             @@ -1 +1,2 @@\n\
              v = 1\n\
             +v = 2\n",
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx).with_paths(paths.clone())
        });
        view.update(cx, |view, cx| {
            view.open_changes(("SecretCorp".into(), "private-app".into(), 7), cx);
        });
        eventually(cx, "diff and signals load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(_))) && !view.digests.is_empty()
            })
        });

        // Mechanical file classified deterministically; mark file 0 viewed.
        view.read_with(cx, |view, _| {
            assert!(!view.signals.is_mechanical(0));
            assert!(view.signals.is_mechanical(1));
            assert_eq!(view.signals.stats.logic_lines_to_read, 1);
        });
        view.update(cx, |view, cx| view.toggle_viewed(0, cx));
        eventually(cx, "review state written to disk", |_| {
            review_state::state_path(&paths, "SecretCorp", "private-app", 7).exists()
        });
        let saved = review_state::load_state(&paths, "SecretCorp", "private-app", 7);
        assert!(saved.is_file_viewed(&view.read_with(cx, |v, _| v.digests[0].clone())));

        // Save a beta feedback note and export redacted debrief to clipboard.
        view.update_in(cx, |view, window, cx| {
            view.feedback_note.update(cx, |input, cx| {
                input.set_value("Mechanical collapse feels much cleaner", window, cx);
            });
            view.save_beta_feedback(cx);
        });
        eventually(cx, "telemetry note flushed", |_| {
            std::fs::read_to_string(paths.review_telemetry_file())
                .is_ok_and(|s| s.contains("Mechanical collapse feels much cleaner"))
        });

        let redacted =
            review_state::summarize_telemetry_markdown(&paths.review_telemetry_file(), true);
        assert!(redacted.contains("Mechanical collapse feels much cleaner"));
        assert!(!redacted.contains("SecretCorp"));
        assert!(!redacted.contains("private-app"));

        // Collapsing PR list hides sidebar cleanly.
        view.update(cx, |view, cx| {
            view.list_collapsed = true;
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.list_collapsed));
    }

    #[gpui_kit::test]
    fn pr_review_summary_and_changes_scroll_with_wheel_and_arrow_keys(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};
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
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
        cx.run_until_parked();

        // Build a long PR summary and a tall diff so both pages overflow the viewport.
        let long_body = (0..80)
            .map(|i| format!("Paragraph {i}: detailed pull request description line."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut patch = String::from(
            "diff --git a/src/tall.rs b/src/tall.rs\n\
             --- a/src/tall.rs\n\
             +++ b/src/tall.rs\n\
             @@ -1,2 +1,122 @@\n\
             \x20fn top() {}\n",
        );
        for i in 0..120 {
            patch.push_str(&format!("+let line_{i} = {i};\n"));
        }
        patch.push_str(" fn bottom() {}\n");

        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(&patch).into_iter().map(Arc::new).collect();
        let prepared: PreparedDiff = prepare_patch_diff(
            &files[0].path,
            files[0].old_path.as_deref(),
            &files[0].rows,
            theme::is_light(),
        )
        .into();

        view.update_in(cx, |view, window, cx| {
            view.selected = Some(("o".into(), "r".into(), 42));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 42,
                title: "Tall PR".into(),
                body: long_body,
                url: "https://github.com/o/r/pull/42".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "feat".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "abc".into(),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
                additions: 120,
                deletions: 0,
                changed_files: 1,
                mergeable: Mergeable::Mergeable,
                review_decision: None,
                reviewers: Vec::new(),
                checks: Vec::new(),
                labels: Vec::new(),
                viewer_login: None,
                local: None,
            }));
            view.page = Page::Overview;
            view.diff = Some(Ok(ShownDiff {
                head_oid: "abc".into(),
                files,
                selected: 0,
                prepared: vec![Some(prepared)],
                scroll: DiffScroll::default(),
            }));
            view.focus.focus(window, cx);
            cx.notify();
        });
        cx.run_until_parked();

        // 1. Overview overflows vertically and scrolls with mouse wheel.
        let overview_bounds = cx.debug_bounds("review-overview").expect("review-overview drawn");
        let max_overview =
            view.read_with(cx, |view, _| f32::from(view.overview_scroll.max_offset().y));
        assert!(max_overview > 100., "overview must have scrollable overflow, got {max_overview}");

        cx.simulate_event(ScrollEvent {
            position: overview_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-120.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        cx.run_until_parked();
        let after_wheel = view.read_with(cx, |view, _| f32::from(view.overview_scroll.offset().y));
        assert!(after_wheel < -50., "mouse wheel should scroll overview down, got {after_wheel}");

        // 2. Arrow keys and PageDown/Home scroll Overview.
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let after_down = view.read_with(cx, |view, _| f32::from(view.overview_scroll.offset().y));
        assert!(
            after_down < after_wheel,
            "down arrow should scroll overview further: {after_down} vs {after_wheel}"
        );

        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        let after_up = view.read_with(cx, |view, _| f32::from(view.overview_scroll.offset().y));
        assert!(
            after_up > after_down,
            "up arrow should scroll overview back up: {after_up} vs {after_down}"
        );

        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        let at_top = view.read_with(cx, |view, _| f32::from(view.overview_scroll.offset().y));
        assert_eq!(at_top, 0., "home should return overview to top");

        // 3. Switch to Changes: diff list scrolls vertically with mouse wheel and arrow keys.
        view.update(cx, |view, cx| view.show_page(Page::Changes, cx));
        cx.run_until_parked();

        let diff_bounds = cx.debug_bounds("diff-body").expect("diff-body drawn");
        let start_top = view.read_with(cx, |view, _| view.diff_list.logical_scroll_top());
        assert_eq!(start_top.item_ix, 0);

        cx.simulate_event(ScrollEvent {
            position: diff_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-200.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        cx.run_until_parked();
        let after_diff_wheel = view.read_with(cx, |view, _| view.diff_list.logical_scroll_top());
        assert!(
            after_diff_wheel.item_ix > 0 || after_diff_wheel.offset_in_item > px(0.),
            "mouse wheel should scroll changes diff vertically, got {after_diff_wheel:?}"
        );

        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let after_diff_down = view.read_with(cx, |view, _| view.diff_list.logical_scroll_top());
        assert!(
            (after_diff_down.item_ix, after_diff_down.offset_in_item)
                > (after_diff_wheel.item_ix, after_diff_wheel.offset_in_item),
            "down arrow should scroll diff further: {after_diff_down:?} vs {after_diff_wheel:?}"
        );

        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        let after_diff_up = view.read_with(cx, |view, _| view.diff_list.logical_scroll_top());
        assert!(
            (after_diff_up.item_ix, after_diff_up.offset_in_item)
                < (after_diff_down.item_ix, after_diff_down.offset_in_item),
            "up arrow should scroll diff back up: {after_diff_up:?} vs {after_diff_down:?}"
        );
    }

    #[gpui_kit::test]
    fn submit_review_bar_opens_and_approves_from_changes_tab(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });

        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "changes page and PR detail load", |cx| {
            view.read_with(cx, |view, _| {
                view.page == Page::Changes && matches!(view.detail, Some(Ok(_)))
            })
        });

        // Submit Review button is visible right in the header on the Changes tab.
        let toggle = cx.debug_bounds("review-submit-toggle").expect("Submit Review button drawn");
        assert!(cx.debug_bounds("review-submit-bar").is_none());

        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-submit-bar").is_some());
        let approve = cx.debug_bounds("review-bar-approve").expect("Approve button drawn");

        // Submitting Approve closes the bar and shows the Approved toast.
        cx.simulate_click(approve.center(), Modifiers::default());
        eventually(cx, "review approved and bar closed", |cx| {
            view.read_with(cx, |view, _| {
                !view.review_bar_open
                    && view.toast.as_ref().is_some_and(|(msg, err)| !err && msg == "Approved")
            })
        });
    }

    #[gpui_kit::test]
    fn diff_breakdown_defaults_to_implementation_and_alternates_with_total(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        std::fs::write(
            gh.dir.path().join("pr.diff"),
            "diff --git a/src/logic.rs b/src/logic.rs\n\
             --- a/src/logic.rs\n\
             +++ b/src/logic.rs\n\
             @@ -1 +1,3 @@\n\
              fn a() {}\n\
             +fn b() {}\n\
             +fn c() {}\n\
             diff --git a/tests/logic_test.rs b/tests/logic_test.rs\n\
             --- a/tests/logic_test.rs\n\
             +++ b/tests/logic_test.rs\n\
             @@ -1 +1,2 @@\n\
              fn t0() {}\n\
             +fn t1() {}\n\
             diff --git a/README.md b/README.md\n\
             --- a/README.md\n\
             +++ b/README.md\n\
             @@ -1 +1,2 @@\n\
              # Title\n\
             +More docs\n\
             diff --git a/Cargo.lock b/Cargo.lock\n\
             --- a/Cargo.lock\n\
             +++ b/Cargo.lock\n\
             @@ -1 +1,2 @@\n\
              v = 1\n\
             +v = 2\n",
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });
        view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 7), cx));
        eventually(cx, "summary loads diff breakdown automatically", |cx| {
            cx.debug_bounds("review-breakdown-impl").is_some()
        });

        // Defaults to Implementation; all 5 breakdown buckets are rendered.
        view.read_with(cx, |view, _| {
            assert_eq!(view.diff_scope, Some(FileCategory::Implementation));
            assert_eq!(view.signals.breakdown.implementation.additions, 2);
            assert_eq!(view.signals.breakdown.tests.additions, 1);
            assert_eq!(view.signals.breakdown.documentation.additions, 1);
            assert_eq!(view.signals.breakdown.generated.additions, 1);
            assert_eq!(view.signals.breakdown.total.additions, 5);
        });
        for id in [
            "review-breakdown-impl",
            "review-breakdown-tests",
            "review-breakdown-docs",
            "review-breakdown-generated",
            "review-breakdown-total",
        ] {
            assert!(cx.debug_bounds(id).is_some(), "{id} should be drawn");
        }

        // Clicking header diff-scope badge alternates Implementation -> Total -> Implementation.
        let toggle = cx.debug_bounds("review-diff-scope-toggle").unwrap();
        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.diff_scope, None));

        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.diff_scope, Some(FileCategory::Implementation));
        });

        // Clicking a specific bucket pill selects it, and clicking the toggle returns to Impl.
        let tests_pill = cx.debug_bounds("review-breakdown-tests").unwrap();
        cx.simulate_click(tests_pill.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.diff_scope, Some(FileCategory::Tests)));

        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.diff_scope, Some(FileCategory::Implementation));
        });
    }

    #[gpui_kit::test]
    fn header_triage_strip_surfaces_checks_mergeability_and_reviewers(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_core::pr::review::{Check, CheckState, Reviewer};

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });

        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 9));
            let detail = Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 9,
                title: "Needs triage".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/9".into(),
                state: DetailState::Open,
                author: "dan".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "feat".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "abc".into(),
                is_cross_repository: false,
                head_owner: String::new(),
                head_repo: None,
                additions: 10,
                deletions: 2,
                changed_files: 1,
                mergeable: Mergeable::Conflicting,
                review_decision: Some("APPROVED".into()),
                reviewers: vec![
                    Reviewer {
                        login: "alice".into(),
                        is_team: false,
                        state: ReviewerState::Approved,
                    },
                    Reviewer {
                        login: "bob".into(),
                        is_team: false,
                        state: ReviewerState::Requested,
                    },
                ],
                checks: vec![
                    Check {
                        name: "cargo test".into(),
                        workflow: Some("CI".into()),
                        state: CheckState::Failure,
                        url: Some("https://github.com/o/r/actions/runs/1".into()),
                        started_at: None,
                        completed_at: None,
                        kind: tempest_core::pr::review::CheckKind::CheckRun,
                        database_id: None,
                        app_slug: None,
                    },
                    Check {
                        name: "clippy".into(),
                        workflow: Some("CI".into()),
                        state: CheckState::Success,
                        url: None,
                        started_at: None,
                        completed_at: None,
                        kind: tempest_core::pr::review::CheckKind::CheckRun,
                        database_id: None,
                        app_slug: None,
                    },
                ],
                labels: Vec::new(),
                viewer_login: Some("me".into()),
                local: None,
            };
            view.triage.insert(("o".into(), "r".into(), 9), PrTriage::from_detail(&detail));
            view.detail = Some(Ok(detail));
            cx.notify();
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds("review-triage-strip").is_some());
        assert!(cx.debug_bounds("review-triage-mergeable").is_some());
        assert!(cx.debug_bounds("review-triage-approved").is_some());
        assert!(cx.debug_bounds("review-triage-awaiting").is_some());

        // Clicking the failing checks pill expands the inline checks details bar.
        assert!(cx.debug_bounds("review-checks-bar").is_none());
        let checks = cx.debug_bounds("review-triage-checks").expect("checks pill drawn");
        cx.simulate_click(checks.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-checks-bar").is_some());

        // Triage strip stays visible on Changes too.
        view.update(cx, |view, cx| view.show_page(Page::Changes, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-triage-strip").is_some());
        assert!(cx.debug_bounds("review-triage-mergeable").is_some());
    }

    #[gpui_kit::test]
    fn queue_filters_aging_badge_category_filter_and_batched_pending_review(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        std::fs::write(
            gh.dir.path().join("pr.diff"),
            "diff --git a/src/logic.rs b/src/logic.rs\n\
             --- a/src/logic.rs\n\
             +++ b/src/logic.rs\n\
             @@ -1,2 +1,3 @@\n\
              fn a() {}\n\
             +fn b() {}\n\
              fn c() {}\n\
             diff --git a/tests/logic_test.rs b/tests/logic_test.rs\n\
             --- a/tests/logic_test.rs\n\
             +++ b/tests/logic_test.rs\n\
             @@ -1 +1,2 @@\n\
              fn t0() {}\n\
             +fn t1() {}\n",
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx)
        });

        // Seed 2 PRs in `needs_my_review`: #1 is ready & stale (5d old); #2 has failing CI.
        view.update(cx, |view, cx| {
            view.lists = Some(Lists {
                needs_my_review: vec![
                    ListedPr {
                        owner: "o".into(),
                        repo: "r".into(),
                        number: 1,
                        title: "Ready aging PR".into(),
                        url: "https://github.com/o/r/pull/1".into(),
                        author: "alice".into(),
                        is_draft: false,
                        created_at: "2026-01-01T00:00:00Z".into(),
                        updated_at: "2026-01-01T00:00:00Z".into(),
                    },
                    ListedPr {
                        owner: "o".into(),
                        repo: "r".into(),
                        number: 2,
                        title: "Broken CI PR".into(),
                        url: "https://github.com/o/r/pull/2".into(),
                        author: "bob".into(),
                        is_draft: false,
                        created_at: "2026-01-01T00:00:00Z".into(),
                        updated_at: "2026-01-01T00:00:00Z".into(),
                    },
                ],
                ..Default::default()
            });
            view.triage.insert(
                ("o".into(), "r".into(), 1),
                PrTriage {
                    checks: Some(ChecksRollup::Passing),
                    mergeable: Mergeable::Mergeable,
                    waiting_since: Some("2026-01-01T00:00:00Z".into()),
                    ..Default::default()
                },
            );
            view.triage.insert(
                ("o".into(), "r".into(), 2),
                PrTriage {
                    checks: Some(ChecksRollup::Failing),
                    mergeable: Mergeable::Mergeable,
                    waiting_since: Some("2026-01-01T00:00:00Z".into()),
                    ..Default::default()
                },
            );
            cx.notify();
        });
        cx.run_until_parked();

        // Toggling "Ready only" flips queue_ready_only.
        let ready = cx.debug_bounds("review-queue-ready-only").expect("Ready only pill drawn");
        cx.simulate_click(ready.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.queue_ready_only));

        // Open Changes on PR #7 and verify category filter + batched pending review.
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "changes diff and detail load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
                    && matches!(view.detail, Some(Ok(_)))
            })
        });
        assert!(cx.debug_bounds("review-triage-age").is_some());

        // Filter Changes to Tests only -> visible files narrows to 1 file (index 1).
        let cat_tests = cx.debug_bounds("review-cat-tests").expect("Tests category pill drawn");
        cx.simulate_click(cat_tests.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.category_filter, Some(FileCategory::Tests));
            assert_eq!(view.visible_file_indices(), vec![1]);
        });
        let cat_all = cx.debug_bounds("review-cat-all").expect("All category pill drawn");
        cx.simulate_click(cat_all.center(), Modifiers::default());
        cx.run_until_parked();

        // Queue a pending inline comment via "Add to review" instead of posting immediately.
        let add_btn = cx.debug_bounds("review-add-2-RIGHT").expect("gutter + button drawn");
        cx.simulate_click(add_btn.center(), Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment.update(cx, |input, cx| {
                input.set_value("Batch this comment", window, cx);
            });
        });
        cx.run_until_parked();
        let queue_btn =
            cx.debug_bounds("review-composer-2-RIGHT-queue").expect("Add to review button drawn");
        cx.simulate_click(queue_btn.center(), Modifiers::default());
        cx.run_until_parked();

        assert!(cx.debug_bounds("review-pending-card").is_some());
        view.read_with(cx, |view, _| {
            assert_eq!(view.review_state.as_ref().unwrap().pending_comments.len(), 1);
        });

        // Open Submit Review bar and submit Request Changes with the queued comment atomically.
        let toggle = cx.debug_bounds("review-submit-toggle").unwrap();
        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("review-bar-pending-summary").is_some());
        let req_changes = cx.debug_bounds("review-bar-request-changes").unwrap();
        cx.simulate_click(req_changes.center(), Modifiers::default());
        eventually(cx, "batched review submitted and drafts cleared", |cx| {
            view.read_with(cx, |view, _| {
                !view.review_bar_open
                    && view.review_state.as_ref().is_some_and(|s| s.pending_comments.is_empty())
            })
        });
        let log = gh.post_log();
        assert!(log.contains("repos/o/r/pulls/7/reviews"), "{log}");
        assert!(log.contains("Batch this comment"), "{log}");
        assert!(log.contains("REQUEST_CHANGES"), "{log}");
    }

    /// Dispatch a click and repaint the window without calling `run_until_parked()`,
    /// so spawned background tasks stay in flight across multiple UI interactions.
    fn click_without_parking(
        cx: &mut gpui_kit::VisualTestContext,
        position: gpui_kit::Point<gpui_kit::Pixels>,
    ) {
        use gpui_kit::{InputEvent, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent};
        cx.update(|window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    position,
                    modifiers: Modifiers::default(),
                    button: MouseButton::Left,
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseUpEvent {
                    position,
                    modifiers: Modifiers::default(),
                    button: MouseButton::Left,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
        });
        cx.refresh().unwrap();
    }

    #[gpui_kit::test]
    fn review_submit_preserves_comments_and_summary_added_in_flight(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_core::pr::understanding::{CritiqueFinding, CritiqueSeverity};

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let paths = Paths::new(gh.dir.path().join("state"));
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx).with_paths(paths.clone())
        });
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "changes diff and detail load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
                    && matches!(view.detail, Some(Ok(_)))
            })
        });

        // Queue a first pending inline comment and fill in a review summary.
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        cx.simulate_click(add_left, Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("First queued comment", window, cx));
        });
        let queue_left = cx.debug_bounds("review-composer-2-LEFT-queue").unwrap().center();
        cx.simulate_click(queue_left, Modifiers::default());
        cx.run_until_parked();

        let toggle = cx.debug_bounds("review-submit-toggle").unwrap().center();
        cx.simulate_click(toggle, Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.comment.update(cx, |input, cx| input.set_value("Initial summary", window, cx));
        });
        cx.run_until_parked();

        // Start submitting without parking the test dispatcher so the submit stays in flight.
        let req_changes = cx.debug_bounds("review-bar-request-changes").unwrap().center();
        click_without_parking(cx, req_changes);
        view.read_with(cx, |view, _| assert!(view.busy.is_some()));

        // While the submit is in flight: queue a second line comment via "Add to review",
        // and append a critique finding whose line is not in the diff (falls back to summary).
        let add_right = cx.debug_bounds("review-add-3-RIGHT").unwrap().center();
        click_without_parking(cx, add_right);
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Queued during submit", window, cx));
        });
        cx.refresh().unwrap();
        let queue_right = cx.debug_bounds("review-composer-3-RIGHT-queue").unwrap().center();
        click_without_parking(cx, queue_right);

        view.update_in(cx, |view, window, cx| {
            view.add_critique_to_review(
                CritiqueFinding {
                    severity: CritiqueSeverity::High,
                    title: "Missing guard".into(),
                    path: "src/outside_diff.rs".into(),
                    line: 42,
                    explanation: "Check the empty case before indexing.".into(),
                    grounded: false,
                },
                window,
                cx,
            );
        });
        cx.refresh().unwrap();
        view.read_with(cx, |view, _| {
            assert!(view.busy.is_some(), "submit must still be in flight");
            assert_eq!(view.review_state.as_ref().unwrap().pending_comments.len(), 2);
        });

        // Now let the submit finish and wait for the follow-up diff reload as well.
        eventually(cx, "review submit and diff reload finish", |cx| {
            view.read_with(cx, |view, _| {
                view.busy.is_none()
                    && view.toast.as_ref().is_some_and(|(msg, err)| {
                        !err && msg == "Changes requested with 1 comment(s)"
                    })
                    && matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
            })
        });

        // Only the originally queued comment and initial summary were posted.
        let log = gh.post_log();
        assert!(log.contains("First queued comment"), "{log}");
        assert!(log.contains("Initial summary"), "{log}");
        assert!(!log.contains("Queued during submit"), "{log}");
        assert!(!log.contains("Missing guard"), "{log}");

        // The comment queued in flight and the updated summary survive in memory and on disk.
        view.read_with(cx, |view, cx| {
            let pending = &view.review_state.as_ref().unwrap().pending_comments;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].body, "Queued during submit");
            let summary = view.comment.read(cx).value();
            assert!(summary.contains("Initial summary"), "{summary}");
            assert!(summary.contains("Missing guard"), "{summary}");
            assert!(summary.contains("src/outside_diff.rs:42"), "{summary}");
            assert!(view.review_bar_open, "review bar stays open when summary changed in flight");
        });
        eventually(cx, "persisted review state keeps only the new comment", |_| {
            let saved = review_state::load_state(&paths, "o", "r", 7);
            saved.pending_comments.len() == 1
                && saved.pending_comments[0].body == "Queued during submit"
        });

        // Submitting again without changing the summary clears the summary and closes the bar,
        // while a third comment queued during that submit still survives.
        let comment_btn = cx.debug_bounds("review-bar-comment").unwrap().center();
        click_without_parking(cx, comment_btn);
        view.read_with(cx, |view, _| assert!(view.busy.is_some()));
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        click_without_parking(cx, add_left);
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Third comment in flight", window, cx));
        });
        cx.refresh().unwrap();
        let queue_left = cx.debug_bounds("review-composer-2-LEFT-queue").unwrap().center();
        click_without_parking(cx, queue_left);
        view.read_with(cx, |view, _| assert!(view.busy.is_some()));

        eventually(cx, "second review submit finishes", |cx| {
            view.read_with(cx, |view, _| {
                view.busy.is_none()
                    && !view.review_bar_open
                    && matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
            })
        });
        let log2 = gh.post_log();
        assert!(log2.contains("Queued during submit"), "{log2}");
        assert!(log2.contains("Missing guard"), "{log2}");
        assert!(!log2.contains("Third comment in flight"), "{log2}");
        view.read_with(cx, |view, cx| {
            assert_eq!(view.comment.read(cx).value(), "");
            let pending = &view.review_state.as_ref().unwrap().pending_comments;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].body, "Third comment in flight");
        });
        eventually(cx, "persisted review state keeps only the third comment", |_| {
            let saved = review_state::load_state(&paths, "o", "r", 7);
            saved.pending_comments.len() == 1
                && saved.pending_comments[0].body == "Third comment in flight"
        });
    }

    #[gpui_kit::test]
    fn failed_review_submit_preserves_all_comments_and_summary(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(true);
        let paths = Paths::new(gh.dir.path().join("state"));
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx).with_paths(paths.clone())
        });
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "changes diff and detail load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
                    && matches!(view.detail, Some(Ok(_)))
            })
        });

        // First verify a summary-only failing submit (`gh pr review`) preserves the summary.
        let toggle = cx.debug_bounds("review-submit-toggle").unwrap().center();
        cx.simulate_click(toggle, Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.comment.update(cx, |input, cx| input.set_value("Summary only", window, cx));
        });
        cx.run_until_parked();
        let comment_btn = cx.debug_bounds("review-bar-comment").unwrap().center();
        cx.simulate_click(comment_btn, Modifiers::default());
        eventually(cx, "summary-only review fails and keeps text", |cx| {
            view.read_with(cx, |view, _| {
                view.busy.is_none()
                    && view
                        .toast
                        .as_ref()
                        .is_some_and(|(msg, err)| *err && msg.contains("GitHub refused the review"))
                    && matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
            })
        });
        view.read_with(cx, |view, cx| {
            assert!(view.review_bar_open);
            assert_eq!(view.comment.read(cx).value(), "Summary only");
        });

        // Queue a first comment and update the summary.
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        cx.simulate_click(add_left, Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Original comment", window, cx));
        });
        let queue_left = cx.debug_bounds("review-composer-2-LEFT-queue").unwrap().center();
        cx.simulate_click(queue_left, Modifiers::default());
        cx.run_until_parked();

        view.update_in(cx, |view, window, cx| {
            view.comment.update(cx, |input, cx| input.set_value("Keep this summary", window, cx));
        });
        cx.run_until_parked();

        // Start the failing batched submit, queue a second comment and edit summary in flight.
        let req_changes = cx.debug_bounds("review-bar-request-changes").unwrap().center();
        click_without_parking(cx, req_changes);
        view.read_with(cx, |view, _| assert!(view.busy.is_some()));

        let add_right = cx.debug_bounds("review-add-3-RIGHT").unwrap().center();
        click_without_parking(cx, add_right);
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("Added while failing", window, cx));
        });
        cx.refresh().unwrap();
        let queue_right = cx.debug_bounds("review-composer-3-RIGHT-queue").unwrap().center();
        click_without_parking(cx, queue_right);

        view.update_in(cx, |view, window, cx| {
            view.comment.update(cx, |input, cx| {
                input.set_value("Keep this summary\n\nMore detail", window, cx);
            });
        });
        cx.refresh().unwrap();
        view.read_with(cx, |view, _| assert!(view.busy.is_some()));

        eventually(cx, "failed review submit shows error and finishes reload", |cx| {
            view.read_with(cx, |view, _| {
                view.busy.is_none()
                    && view
                        .toast
                        .as_ref()
                        .is_some_and(|(msg, err)| *err && msg.contains("GitHub refused the review"))
                    && matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
            })
        });

        view.read_with(cx, |view, cx| {
            assert!(view.review_bar_open);
            assert_eq!(view.comment.read(cx).value(), "Keep this summary\n\nMore detail");
            let bodies: Vec<&str> = view
                .review_state
                .as_ref()
                .unwrap()
                .pending_comments
                .iter()
                .map(|c| c.body.as_str())
                .collect();
            assert_eq!(bodies, vec!["Original comment", "Added while failing"]);
        });
        eventually(cx, "persisted review state keeps both comments on failure", |_| {
            let saved = review_state::load_state(&paths, "o", "r", 7);
            let bodies: Vec<&str> =
                saved.pending_comments.iter().map(|c| c.body.as_str()).collect();
            bodies == vec!["Original comment", "Added while failing"]
        });
    }

    #[gpui_kit::test]
    fn switching_pr_mid_submit_clears_sent_text_and_prunes_disk_state(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let paths = Paths::new(gh.dir.path().join("state"));
        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx).with_paths(paths.clone())
        });
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "PR #7 loads", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
                    && matches!(view.detail, Some(Ok(_)))
            })
        });

        // Queue c1 and type a summary on PR #7.
        let add_left = cx.debug_bounds("review-add-2-LEFT").unwrap().center();
        cx.simulate_click(add_left, Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inline_comment.update(cx, |input, cx| input.set_value("PR 7 c1", window, cx));
        });
        let queue_left = cx.debug_bounds("review-composer-2-LEFT-queue").unwrap().center();
        cx.simulate_click(queue_left, Modifiers::default());
        cx.run_until_parked();

        let toggle = cx.debug_bounds("review-submit-toggle").unwrap().center();
        cx.simulate_click(toggle, Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.comment.update(cx, |input, cx| input.set_value("LGTM on PR 7", window, cx));
        });
        cx.run_until_parked();

        // Start submit on PR #7, queue c2 in flight, then switch to PR #8 before completion.
        let req_changes = cx.debug_bounds("review-bar-request-changes").unwrap().center();
        click_without_parking(cx, req_changes);
        view.read_with(cx, |view, _| assert!(view.busy.is_some()));

        let add_right = cx.debug_bounds("review-add-3-RIGHT").unwrap().center();
        click_without_parking(cx, add_right);
        view.update_in(cx, |view, window, cx| {
            view.inline_comment
                .update(cx, |input, cx| input.set_value("PR 7 c2 in flight", window, cx));
        });
        cx.refresh().unwrap();
        let queue_right = cx.debug_bounds("review-composer-3-RIGHT-queue").unwrap().center();
        click_without_parking(cx, queue_right);

        view.update(cx, |view, cx| view.select(("o".into(), "r".into(), 8), cx));
        cx.refresh().unwrap();

        // Let PR #7's submit and serialized disk prune finish while viewing PR #8.
        eventually(cx, "PR #7 submit completes and PR #8 loads", |cx| {
            view.read_with(cx, |view, _| {
                view.busy.is_none()
                    && view.selected == Some(("o".into(), "r".into(), 8))
                    && matches!(view.diff, Some(Ok(_)))
            })
        });

        // PR #7's submitted summary must not leak into PR #8's shared summary box.
        view.read_with(cx, |view, cx| {
            assert_eq!(view.comment.read(cx).value(), "");
        });
        // PR #7's persisted state on disk must contain only c2 (c1 pruned in FIFO order).
        eventually(cx, "PR #7 disk state pruned to c2", |_| {
            let saved = review_state::load_state(&paths, "o", "r", 7);
            saved.pending_comments.len() == 1
                && saved.pending_comments[0].body == "PR 7 c2 in flight"
        });

        // Switching back to PR #7 restores only c2 (c1 is not resurrected).
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 7), cx));
        eventually(cx, "PR #7 reloads", |cx| {
            view.read_with(cx, |view, _| {
                view.selected == Some(("o".into(), "r".into(), 7))
                    && view.review_state_loaded
                    && matches!(view.diff, Some(Ok(_)))
            })
        });
        view.read_with(cx, |view, _| {
            let pending = &view.review_state.as_ref().unwrap().pending_comments;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].body, "PR 7 c2 in flight");
        });

        // Verify reviewer input: editing while `add_reviewer` is in flight keeps the new text;
        // leaving it unchanged clears it even after switching PRs.
        view.update_in(cx, |view, window, cx| {
            view.reviewer.update(cx, |input, cx| input.set_value("alice", window, cx));
            view.add_reviewer(cx);
            assert!(view.busy.is_some());
            view.reviewer.update(cx, |input, cx| input.set_value("bob", window, cx));
        });
        eventually(cx, "first add_reviewer completes", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none())
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.reviewer.read(cx).value(), "bob");
        });

        view.update(cx, |view, cx| {
            view.add_reviewer(cx);
            assert!(view.busy.is_some());
            view.select(("o".into(), "r".into(), 8), cx);
        });
        eventually(cx, "second add_reviewer completes after PR switch", |cx| {
            view.read_with(cx, |view, _| view.busy.is_none())
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.reviewer.read(cx).value(), "");
        });
    }

    #[gpui_kit::test]
    fn pre_load_pinned_note_merges_with_persisted_review_state(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let gh = FakeGh::new(false);
        let paths = Paths::new(gh.dir.path().join("state"));

        // Seed persisted state on disk with a pending comment and viewed hunk.
        let mut seeded = PrReviewState::new("o", "r", 7);
        seeded.viewed_hunks.insert("existing-hunk".into());
        seeded.add_pending_comment(
            PendingReviewComment {
                id: "persisted-c1".into(),
                path: "src/a.rs".into(),
                side: DiffSide::Right,
                line: 2,
                body: "Persisted comment".into(),
            },
            100,
        );
        review_state::save_state(&paths, &seeded).unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(gh.tools.clone(), Vec::new(), window, cx).with_paths(paths.clone())
        });

        // Select PR #7 without parking, then simulate a pre-load pin before `load_diff` hydrates.
        view.update(cx, |view, cx| {
            view.select(("o".into(), "r".into(), 7), cx);
            assert!(!view.review_state_loaded);
            let state = view.review_state.get_or_insert_with(|| PrReviewState::new("o", "r", 7));
            state.add_pinned_note("src/a.rs", Some(2), None, "Why?", "Because.", 200);
            view.persist_review_state(cx);
        });

        eventually(cx, "load_diff hydrates and merges review state", |cx| {
            view.read_with(cx, |view, _| {
                view.review_state_loaded && matches!(view.diff, Some(Ok(_)))
            })
        });

        view.read_with(cx, |view, _| {
            let state = view.review_state.as_ref().unwrap();
            assert!(state.viewed_hunks.contains("existing-hunk"));
            assert_eq!(state.pending_comments.len(), 1);
            assert_eq!(state.pending_comments[0].body, "Persisted comment");
            assert_eq!(state.pinned_notes.len(), 1);
            assert_eq!(state.pinned_notes[0].question, "Why?");
        });
        eventually(cx, "merged state persisted to disk", |_| {
            let saved = review_state::load_state(&paths, "o", "r", 7);
            saved.viewed_hunks.contains("existing-hunk")
                && saved.pending_comments.len() == 1
                && saved.pinned_notes.len() == 1
        });
    }

    #[gpui_kit::test]
    fn short_method_auto_expands_and_long_method_expands_to_top_via_github_fallback(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let mut full_lines: Vec<String> =
            vec!["// header comment".into(), "fn short_fn(x: i32) -> i32 {".into()];
        for i in 1..=7 {
            full_lines.push(format!("    let s{i} = x + {i};"));
        }
        full_lines.push("    let answer = s7 * 2;".into());
        full_lines.push("    answer".into());
        full_lines.push("}".into());
        full_lines.push(String::new());
        full_lines.push("fn long_fn(y: i32) -> i32 {".into());
        for i in 1..=30 {
            full_lines.push(format!("    let l{i} = y + {i};"));
        }
        full_lines.push("    let done = l30 * 3;".into());
        full_lines.push("    done".into());
        full_lines.push("}".into());
        full_lines.push("// trailing footer".into());
        let full_text = full_lines.join("\n") + "\n";
        let full_file = root.join("calc.rs");
        std::fs::write(&full_file, &full_text).unwrap();

        let diff_text = "\
diff --git a/src/calc.rs b/src/calc.rs
--- a/src/calc.rs
+++ b/src/calc.rs
@@ -7,6 +7,6 @@ fn short_fn(x: i32) -> i32 {
     let s5 = x + 5;
     let s6 = x + 6;
     let s7 = x + 7;
-    let answer = s7;
+    let answer = s7 * 2;
     answer
 }
@@ -42,6 +42,6 @@ fn long_fn(y: i32) -> i32 {
     let l28 = y + 28;
     let l29 = y + 29;
     let l30 = y + 30;
-    let done = l30;
+    let done = l30 * 3;
     done
 }
";
        let diff_file = root.join("pr.diff");
        std::fs::write(&diff_file, diff_text).unwrap();

        let detail = serde_json::json!({
            "number": 9,
            "title": "Context expansion test",
            "body": "",
            "url": "https://github.com/o/r/pull/9",
            "state": "OPEN",
            "isDraft": false,
            "author": {"login": "ann"},
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "headRefName": "ctx",
            "baseRefName": "main",
            "headRefOid": "0123456789abcdef0123",
            "isCrossRepository": false,
            "additions": 2,
            "deletions": 2,
            "changedFiles": 1,
            "mergeable": "MERGEABLE",
            "reviewDecision": null,
            "reviewRequests": [],
            "latestReviews": [],
            "statusCheckRollup": [],
            "comments": []
        });
        let detail_file = root.join("detail.json");
        std::fs::write(&detail_file, detail.to_string()).unwrap();

        let gh_path = root.join("gh");
        let script = format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
               \"pr view\")\n\
                 cat \"{}\"\n\
                 exit 0 ;;\n\
               \"pr diff\")\n\
                 cat \"{}\"\n\
                 exit 0 ;;\n\
             esac\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 *contents/src/calc.rs*)\n\
                   cat \"{}\"\n\
                   exit 0 ;;\n\
               esac\n\
             done\n\
             echo '{{\"data\":{{\"repository\":{{\"pullRequest\":{{\"reviewThreads\":{{\"nodes\":[]}}}}}}}}}}'\n",
            detail_file.display(),
            diff_file.display(),
            full_file.display(),
        );
        std::fs::write(&gh_path, script).unwrap();
        let mut perms = std::fs::metadata(&gh_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gh_path, perms).unwrap();

        let config = AppConfig {
            gh_path: Some(gh_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let tools = Tools::new(&config, &tempest_core::config::PathResolver::default());

        // Pass `Vec::new()` for local repos so full-file context MUST come from GitHub.
        let (view, cx) =
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 9), cx));

        eventually(cx, "file context loads via GitHub and auto-expands short_fn", |cx| {
            view.read_with(cx, |view, _| view.file_contexts.contains_key(&0))
        });

        let (mid_gap_row, to_method_range, method_start) = view.read_with(cx, |view, _| {
            let rows = view.active_rows(0).unwrap();
            assert!(
                rows.iter().any(|r| r.new_line == Some(2) && r.text.contains("fn short_fn")),
                "short method header should auto-expand on open"
            );
            assert!(
                !rows.iter().any(|r| r.new_line == Some(14)),
                "long method header should stay collapsed until requested"
            );
            let ctx_state = view.file_contexts.get(&0).unwrap();
            let mid = ctx_state
                .expanded
                .gaps
                .iter()
                .find(|g| {
                    g.enclosing_method.as_ref().and_then(|m| m.name.as_deref()) == Some("long_fn")
                })
                .expect("middle gap should identify enclosing long_fn");
            // Expanded line 2 is outside original diff hunks and must not be commentable.
            let cache = view.thread_cache.as_ref().unwrap();
            assert!(!cache.commentable_lines.contains(&(DiffSide::Right, 2)));
            assert!(cache.commentable_lines.contains(&(DiffSide::Right, 10)));
            (
                mid.row_index,
                mid.expand_to_method_range().unwrap(),
                mid.enclosing_method.as_ref().unwrap().start_line,
            )
        });

        cx.refresh().unwrap();
        let method_selector: &'static str =
            Box::leak(format!("review-gap-method-0-{mid_gap_row}").into_boxed_str());
        assert!(
            cx.debug_bounds(method_selector).is_some(),
            "Top of long_fn button should be rendered on the gap bar"
        );

        // Expand back up to the top of `long_fn`.
        view.update(cx, |view, cx| {
            view.expand_context_range(0, to_method_range, Some(method_start), cx);
        });
        eventually(cx, "long_fn signature is revealed", |cx| {
            view.read_with(cx, |view, _| {
                view.active_rows(0).is_some_and(|rows| {
                    rows.iter().any(|r| r.new_line == Some(14) && r.text.contains("fn long_fn"))
                })
            })
        });

        // Full File toggle works with no local repository and reveals line 48 with zero gaps.
        view.update(cx, |view, cx| view.toggle_full_context(cx));
        eventually(cx, "full file mode reveals all lines with no gaps", |cx| {
            view.read_with(cx, |view, _| {
                view.is_full_file_active(0)
                    && view.active_rows(0).is_some_and(|rows| {
                        rows.iter().all(|r| r.kind != RowKind::Gap)
                            && rows.iter().any(|r| r.new_line == Some(48))
                    })
            })
        });

        // Toggling Full File back off restores gaps while preserving `long_fn` expansion.
        view.update(cx, |view, cx| view.toggle_full_context(cx));
        eventually(cx, "exiting full file mode preserves expanded method", |cx| {
            view.read_with(cx, |view, _| {
                !view.is_full_file_active(0)
                    && view.active_rows(0).is_some_and(|rows| {
                        rows.iter().any(|r| r.new_line == Some(14) && r.text.contains("fn long_fn"))
                            && rows.iter().any(|r| r.kind == RowKind::Gap)
                    })
            })
        });
    }

    #[gpui_kit::test]
    fn truncated_pr_diff_shows_warning_banner_in_changes(cx: &mut gpui_kit::TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let detail = serde_json::json!({
            "number": 10,
            "title": "Huge PR",
            "body": "",
            "url": "https://github.com/o/r/pull/10",
            "state": "OPEN",
            "isDraft": false,
            "author": {"login": "ann"},
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "headRefName": "huge",
            "baseRefName": "main",
            "headRefOid": "0123456789abcdef0123",
            "isCrossRepository": false,
            "additions": 1000,
            "deletions": 100,
            "changedFiles": 350,
            "mergeable": "MERGEABLE",
            "reviewDecision": null,
            "reviewRequests": [],
            "latestReviews": [],
            "statusCheckRollup": [],
            "comments": []
        });
        let detail_file = root.join("detail.json");
        std::fs::write(&detail_file, detail.to_string()).unwrap();

        let diff_file = root.join("pr.diff");
        std::fs::write(
            &diff_file,
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n ok\n",
        )
        .unwrap();

        let gh_path = root.join("gh");
        let script = format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
               \"pr view\") cat \"{}\"; exit 0 ;;\n\
               \"pr diff\") cat \"{}\"; exit 0 ;;\n\
             esac\n\
             echo '{{\"data\":{{\"repository\":{{\"pullRequest\":{{\"reviewThreads\":{{\"nodes\":[]}}}}}}}}}}'\n",
            detail_file.display(),
            diff_file.display(),
        );
        std::fs::write(&gh_path, script).unwrap();
        let mut perms = std::fs::metadata(&gh_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gh_path, perms).unwrap();

        let config = AppConfig {
            gh_path: Some(gh_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let tools = Tools::new(&config, &tempest_core::config::PathResolver::default());

        let (view, cx) =
            cx.add_window_view(|window, cx| PrReviewView::new(tools, Vec::new(), window, cx));
        view.update(cx, |view, cx| view.open_changes(("o".into(), "r".into(), 10), cx));
        eventually(cx, "truncated diff and detail load", |cx| {
            view.read_with(cx, |view, _| {
                matches!(view.diff, Some(Ok(ref s)) if s.prepared[0].is_some())
                    && matches!(view.detail, Some(Ok(_)))
            })
        });
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("review-diff-truncated-banner").is_some(),
            "truncation warning banner should appear when changedFiles > loaded diff files"
        );
    }

    #[gpui_kit::test]
    fn set_repos_reloads_detail_when_in_flight_first_fetch_has_stale_repos(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let repo_dir = root.join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let run_git = |cwd: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                tempest_core::redact::without_secrets_in_output(&String::from_utf8_lossy(
                    &out.stderr
                ))
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run_git(&repo_dir, &["init", "-q", "-b", "main"]);
        std::fs::write(repo_dir.join("a.txt"), "hi\n").unwrap();
        run_git(&repo_dir, &["add", "."]);
        run_git(&repo_dir, &["commit", "-q", "-m", "init"]);
        let head_oid = run_git(&repo_dir, &["rev-parse", "HEAD"]);
        run_git(&repo_dir, &["remote", "add", "origin", "https://github.com/o/r.git"]);
        let review_wt = root.join("pr-7-fix");
        run_git(
            &repo_dir,
            &["worktree", "add", "-q", "-b", "tempest/pr-7", &review_wt.to_string_lossy()],
        );

        let detail = serde_json::json!({
            "number": 7,
            "title": "Fix race",
            "body": "",
            "url": "https://github.com/o/r/pull/7",
            "state": "OPEN",
            "isDraft": false,
            "author": {"login": "ann"},
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "headRefName": "fix",
            "baseRefName": "main",
            "headRefOid": head_oid,
            "isCrossRepository": true,
            "additions": 1,
            "deletions": 0,
            "changedFiles": 1,
            "mergeable": "MERGEABLE",
            "reviewDecision": null,
            "reviewRequests": [],
            "latestReviews": [],
            "statusCheckRollup": [],
            "comments": []
        });
        let detail_file = root.join("detail.json");
        std::fs::write(&detail_file, detail.to_string()).unwrap();
        let pr_view_log = root.join("pr-view-calls.log");
        let sh_quote =
            |p: &std::path::Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));

        let gh_path = root.join("gh");
        let script = format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
               \"pr view\")\n\
                 case \"$*\" in\n\
                   *statusCheckRollup*) printf 'detail\\n' >> {log} ;;\n\
                 esac\n\
                 cat {detail}\n\
                 exit 0\n\
                 ;;\n\
               \"pr diff\") printf ''; exit 0 ;;\n\
             esac\n\
             echo '{{\"data\":{{\"repository\":{{\"pullRequest\":{{\"reviewThreads\":{{\"nodes\":[]}}}}}}}}}}'\n",
            log = sh_quote(&pr_view_log),
            detail = sh_quote(&detail_file),
        );
        std::fs::write(&gh_path, script).unwrap();
        let mut perms = std::fs::metadata(&gh_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gh_path, perms).unwrap();

        let config = AppConfig {
            gh_path: Some(gh_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let tools = Tools::new(&config, &tempest_core::config::PathResolver::default());

        let repo_str = repo_dir.to_string_lossy().into_owned();
        let review_wt_str = review_wt.to_string_lossy().into_owned();
        let initial_repos = vec![LocalRepo {
            id: "r1".into(),
            name: "r".into(),
            path: repo_str.clone(),
            vcs: tempest_core::types::VcsType::Git,
            worktrees: vec![("default".into(), repo_str.clone(), Some("main".into()))],
            pr_checkouts: Default::default(),
        }];
        let unrelated_sidebar_repos = vec![LocalRepo {
            id: "r1".into(),
            name: "r".into(),
            path: repo_str.clone(),
            vcs: tempest_core::types::VcsType::Git,
            worktrees: vec![("default".into(), repo_str.clone(), Some("other".into()))],
            pr_checkouts: Default::default(),
        }];
        let updated_repos = vec![LocalRepo {
            id: "r1".into(),
            name: "r".into(),
            path: repo_str.clone(),
            vcs: tempest_core::types::VcsType::Git,
            worktrees: vec![
                ("default".into(), repo_str, Some("main".into())),
                ("pr-7-fix".into(), review_wt_str.clone(), Some("tempest/pr-7".into())),
            ],
            pr_checkouts: Default::default(),
        }];

        let (view, cx) = cx.add_window_view(|window, cx| {
            PrReviewView::new(tools, initial_repos.clone(), window, cx)
        });
        let observed_detail_events =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::<Option<String>>::new()));
        let events_sink = observed_detail_events.clone();
        cx.update(|_window, cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let PrReviewEvent::DetailLoaded(detail) = event {
                    events_sink
                        .borrow_mut()
                        .push(detail.local.as_ref().and_then(|l| l.worktree_path.clone()));
                }
            })
            .detach();
        });
        view.update(cx, |view, cx| view.open_pr(("o".into(), "r".into(), 7), cx));
        assert!(
            view.read_with(cx, |view, _| view.detail.is_none()),
            "detail should still be loading immediately after open_pr"
        );

        // Multiple repo updates arrive while the first fetch is still in flight; none should
        // discard or restart the GitHub `pr view` fetch, and the first published `DetailLoaded`
        // event already carries the up-to-date local checkout.
        view.update(cx, |view, cx| view.set_repos(unrelated_sidebar_repos, cx));
        view.update(cx, |view, cx| view.set_repos(updated_repos, cx));

        eventually(cx, "initial fetch publishes already-refreshed local checkout", |cx| {
            view.read_with(cx, |view, _| {
                matches!(
                    &view.detail,
                    Some(Ok(d)) if d.local.as_ref().and_then(|l| l.worktree_path.as_deref()) == Some(review_wt_str.as_str())
                )
            })
        });
        assert_eq!(
            *observed_detail_events.borrow(),
            vec![Some(review_wt_str.clone())],
            "initial publish must resolve latest repos before emitting DetailLoaded"
        );

        // Removing the checkout after detail loaded updates `detail.local` locally without
        // emitting a second `DetailLoaded` event or triggering another GitHub `pr view`.
        view.update(cx, |view, cx| view.set_repos(initial_repos, cx));
        eventually(cx, "local checkout cleared in place after removal", |cx| {
            view.read_with(cx, |view, _| {
                matches!(
                    &view.detail,
                    Some(Ok(d)) if d.local.as_ref().and_then(|l| l.worktree_path.as_deref()).is_none()
                )
            })
        });
        assert_eq!(
            observed_detail_events.borrow().len(),
            1,
            "refresh_local must not re-emit DetailLoaded and trigger extra watch polls"
        );
        let calls = std::fs::read_to_string(&pr_view_log).unwrap_or_default().lines().count();
        assert_eq!(
            calls, 1,
            "set_repos must resolve checkouts locally without restarting GitHub `pr view`"
        );
    }
}
