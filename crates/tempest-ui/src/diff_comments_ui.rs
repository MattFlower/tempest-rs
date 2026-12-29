//! Shared diff-comment UI primitives (used by PR Review, Git view and jj view)
//! plus the local diff comment controller, inline comment cards, range selection,
//! pending-comments tray and "This Session" diff scope loader.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Component, Path};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, Selectable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, Hsla, KeyDownEvent, ListAlignment, ListOffset,
    ListState, MouseButton, MouseMoveEvent, SharedString, Window, div, list, px,
};
use parking_lot::Mutex;
use tempest_core::config::{AppConfig, PathResolver};
use tempest_core::diff::{Row, RowKind};
use tempest_core::diff_comments::{
    CapturedRange, CommentStatus, ContainedFileRead, DiffComment, NewDiffComment, PlacedComments,
    ReconciledComment, capture_range_from_rows, format_line_range, pending_counts_by_file,
    place_comments_split_lines, place_comments_unified, read_contained_regular_file,
    reconcile_file_comments, same_hunk, scope_display_label, sorted_comments,
};
use tempest_core::pr::review::{self, DiffSide};
use tempest_core::types::PaneTabKind;
use tempest_core::vcs::git_changes::{ChangeType, FileDiff, ScopedFile};
use tempest_core::vcs::git_patch::{HunkAction, PatchHunk, PatchRowMeta, SplitRowMeta};
use tempest_history::insights::service::{AgentKind, BoundedBaseline, Request, Service};

use crate::ai_context_view::History;
use crate::diff_render::{ShownDiff, split_row, split_row_side, unified_row, wrap_diff_h_scroll};
use crate::theme;
use crate::widgets::PickAgent;

/// Width of one line-comment `+` gutter column.
pub const GUTTER_WIDTH: f32 = 22.;
const TRAY_WIDTH: f32 = 340.;

// --- Shared comment UI primitives (used by PR Review + Git/jj views) ---

pub fn gutter_spacer(gap: bool) -> gpui_kit::Div {
    div()
        .w(px(GUTTER_WIDTH))
        .h(px(18.))
        .flex_none()
        .when(gap, |spacer| spacer.bg(theme::surface0()))
}

/// Compact `+` button in a diff row gutter. Used by PR Review and local diff views.
pub fn gutter_add_button(
    id: String,
    active: bool,
    in_range: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let selector = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector.clone())
        .w(px(GUTTER_WIDTH))
        .h(px(18.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(if active || in_range { theme::blue() } else { theme::overlay() })
        .when(active, |btn| btn.bg(theme::surface0()))
        .when(!active && in_range, |btn| btn.bg(theme::blue().opacity(0.14)))
        .hover(|style| style.bg(theme::surface0()).text_color(theme::blue()))
        .child(Icon::new(IconName::Plus).with_size(px(11.)))
}

/// Container for comments that sit above the diff hunks (outdated or off-diff).
pub fn unplaced_banner(title: &str) -> gpui_kit::Div {
    div()
        .w_full()
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .border_b_1()
        .border_color(theme::surface0())
        .child(div().text_size(px(11.)).text_color(theme::overlay()).child(title.to_owned()))
}

/// Shared rounded card frame for inline diff comments and review threads.
pub fn comment_card_frame(id: String, border: Hsla) -> gpui_kit::Stateful<gpui_kit::Div> {
    let selector = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector.clone())
        .ml(px(26.))
        .mr_4()
        .my_1()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(theme::mantle())
        .flex()
        .flex_col()
        .overflow_hidden()
}

/// Shared outer card wrapper for an inline comment composer.
pub fn inline_composer_outer(inner: impl IntoElement) -> AnyElement {
    div()
        .ml(px(26.))
        .mr_4()
        .my_1()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(theme::blue())
        .bg(theme::mantle())
        .child(inner)
        .into_any_element()
}

/// Shared inner inline composer (heading, textarea, Escape/Cmd+Enter handling,
/// Cancel and Submit GPUI Kit buttons). Used by PR Review and local diff views.
#[allow(clippy::too_many_arguments)]
pub fn inline_composer_inner(
    id: String,
    heading: String,
    hint: Option<String>,
    textarea: &Entity<TextareaState>,
    submit_label: String,
    busy: bool,
    on_cancel: impl Fn(&mut Window, &mut gpui_kit::App) + Clone + 'static,
    on_submit: impl Fn(&mut Window, &mut gpui_kit::App) + Clone + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    inline_composer_inner_with_action(
        id,
        heading,
        hint,
        textarea,
        submit_label,
        busy,
        None,
        on_cancel,
        on_submit,
    )
}

/// Shared inner inline composer with an optional extra action button placed
/// between Cancel and Submit (used by PR Review's "Add to review").
#[allow(clippy::too_many_arguments)]
pub fn inline_composer_inner_with_action(
    id: String,
    heading: String,
    hint: Option<String>,
    textarea: &Entity<TextareaState>,
    submit_label: String,
    busy: bool,
    extra_action: Option<AnyElement>,
    on_cancel: impl Fn(&mut Window, &mut gpui_kit::App) + Clone + 'static,
    on_submit: impl Fn(&mut Window, &mut gpui_kit::App) + Clone + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let submit_id = format!("{id}-submit");
    let submit_selector = submit_id.clone();
    let cancel_id = format!("{id}-cancel");
    let cancel_selector = cancel_id.clone();
    let composer_selector = id.clone();
    let keys_cancel = on_cancel.clone();
    let keys_submit = on_submit.clone();

    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(div().text_size(px(11.)).text_color(theme::subtext()).child(heading))
        .children(hint.map(|h| div().text_size(px(10.)).text_color(theme::overlay()).child(h)));

    div()
        .id(SharedString::from(id))
        .debug_selector(move || composer_selector.clone())
        .flex()
        .flex_col()
        .gap_2()
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                keys_cancel(window, cx);
                cx.stop_propagation();
            } else if event.keystroke.key == "enter"
                && (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
            {
                keys_submit(window, cx);
                cx.stop_propagation();
            }
        })
        .child(header)
        .child(
            div()
                .h(px(72.))
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .bg(theme::base())
                .overflow_hidden()
                .child(Textarea::new(textarea).appearance(false).h(px(72.))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .child(
                    Button::new(SharedString::from(cancel_id))
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .debug_selector(move || cancel_selector.clone())
                        .on_click(move |_, window, cx| on_cancel(window, cx)),
                )
                .children(extra_action)
                .child(
                    Button::new(SharedString::from(submit_id))
                        .primary()
                        .xsmall()
                        .label(submit_label)
                        .disabled(busy)
                        .debug_selector(move || submit_selector.clone())
                        .on_click(move |_, window, cx| on_submit(window, cx)),
                ),
        )
}

// --- Local diff comment events & recipient model ---

/// Who a batch of local diff comments will be sent to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum CommentRecipient {
    /// A running agent tab in this worktree.
    Running(PickAgent),
    /// Start a new agent tab of this kind in the worktree with the prompt.
    StartNew(PaneTabKind),
}

impl CommentRecipient {
    pub fn label(&self) -> String {
        match self {
            CommentRecipient::Running(agent) => agent.label.clone(),
            CommentRecipient::StartNew(kind) => format!("Start {}", agent_kind_label(*kind)),
        }
    }

    pub fn running_id(&self) -> Option<&str> {
        match self {
            CommentRecipient::Running(agent) => Some(agent.id.as_str()),
            CommentRecipient::StartNew(_) => None,
        }
    }
}

pub fn agent_kind_label(kind: PaneTabKind) -> &'static str {
    match kind {
        PaneTabKind::Claude => "Claude",
        PaneTabKind::Codex => "Codex",
        PaneTabKind::Pi => "Pi",
        PaneTabKind::Antigravity => "Antigravity",
        PaneTabKind::Vibe => "Mistral Vibe",
        _ => "Claude",
    }
}

/// Every coding agent Tempest can start to receive diff comments.
pub const STARTABLE_AGENTS: [PaneTabKind; 5] = [
    PaneTabKind::Claude,
    PaneTabKind::Codex,
    PaneTabKind::Pi,
    PaneTabKind::Antigravity,
    PaneTabKind::Vibe,
];

pub type HunkActionHandler<V> = fn(&mut V, usize, bool, HunkAction, &mut Window, &mut Context<V>);
pub type UnifiedLineClickHandler<V> = fn(&mut V, usize, usize, bool, bool, bool, &mut Context<V>);
pub type SplitLineClickHandler<V> =
    fn(&mut V, usize, usize, DiffSide, Option<(usize, bool)>, bool, bool, &mut Context<V>);

/// Optional per-hunk and per-line staging/unstaging/discarding state passed
/// from `GitView` (in `CurrentChange` scope) into [`LocalDiffComments`].
/// `JjView` and historical scopes pass `None`.
pub struct HunkUiBridge<V: 'static> {
    pub staged: bool,
    pub is_binary: bool,
    pub is_non_utf8: bool,
    pub is_conflict: bool,
    pub whole_file_only_reason: Option<String>,
    pub busy: bool,
    pub hunks: Arc<Vec<PatchHunk>>,
    pub row_meta: Arc<Vec<PatchRowMeta>>,
    pub split_meta: Arc<Vec<SplitRowMeta>>,
    pub active_hunk: usize,
    pub selected_lines: Rc<BTreeSet<usize>>,
    pub on_action: HunkActionHandler<V>,
    pub on_select_hunk: fn(&mut V, usize, &mut Context<V>),
    pub on_click_unified_line: UnifiedLineClickHandler<V>,
    pub on_click_split_line: SplitLineClickHandler<V>,
}

impl<V: 'static> Clone for HunkUiBridge<V> {
    fn clone(&self) -> Self {
        Self {
            staged: self.staged,
            is_binary: self.is_binary,
            is_non_utf8: self.is_non_utf8,
            is_conflict: self.is_conflict,
            whole_file_only_reason: self.whole_file_only_reason.clone(),
            busy: self.busy,
            hunks: self.hunks.clone(),
            row_meta: self.row_meta.clone(),
            split_meta: self.split_meta.clone(),
            active_hunk: self.active_hunk,
            selected_lines: self.selected_lines.clone(),
            on_action: self.on_action,
            on_select_hunk: self.on_select_hunk,
            on_click_unified_line: self.on_click_unified_line,
            on_click_split_line: self.on_click_split_line,
        }
    }
}

/// Actions emitted by `GitView` and `JjView` to `AppView` for comment persistence
/// and delivery.
#[derive(Clone, Debug)]
pub enum DiffCommentAction {
    Add(NewDiffComment),
    Edit { id: String, body: String },
    Delete { id: String },
    RebindScope { id: String, scope: String },
    Reconciled(Vec<ReconciledComment>),
    RequestAgents,
    SendPending { recipient: CommentRecipient },
    ConfirmLaunchSent { terminal_id: String },
    DismissLaunchPending { terminal_id: String },
    ClearSent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TrayTab {
    #[default]
    Pending,
    Sent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LocalComposer {
    New {
        /// Monotonic generation uniquely identifying this draft selection so a
        /// delayed worker validation for an earlier draft can never clobber it.
        draft_gen: u64,
        file_path: String,
        side: DiffSide,
        /// Immutable gesture origin line for Shift-click range extension.
        anchor_line: usize,
        start_line: usize,
        end_line: usize,
        scope: String,
        /// Exact diff lines and context snapshotted at selection time.
        captured: CapturedRange,
    },
    Edit {
        comment_id: String,
        file_path: String,
        in_tray: bool,
    },
}

#[derive(Clone, Debug)]
struct DragAnchor {
    file_path: String,
    side: DiffSide,
    anchor_line: usize,
    scope: String,
    /// True once the pointer has moved onto a second line during this drag.
    moved: bool,
    /// True once this drag has reset the shared textarea to empty.
    cleared_textarea: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct PlacementKey {
    fingerprint: u64,
    diff_gen: u64,
    file_path: String,
    scope: String,
    side_by_side: bool,
    row_count: usize,
}

/// Content fingerprint of all pending comments relevant to `(file_path, scope)`,
/// so unrelated edits (or applying a worker's own re-anchoring updates) do not
/// invalidate already-computed row placements.
pub fn file_scope_fingerprint(comments: &[DiffComment], file_path: &str, scope: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    file_path.hash(&mut hasher);
    scope.hash(&mut hasher);
    for (index, comment) in comments.iter().enumerate() {
        if comment.status != CommentStatus::Pending || comment.file_path != file_path {
            continue;
        }
        let legacy_match =
            comment.scope.as_deref() == Some("session") && scope.starts_with("session:");
        let exact_match = comment.scope.as_deref().is_none_or(|s| s == scope);
        if !exact_match && !legacy_match {
            continue;
        }
        index.hash(&mut hasher);
        comment.id.hash(&mut hasher);
        comment.side.as_str().hash(&mut hasher);
        comment.start_line.hash(&mut hasher);
        comment.end_line.hash(&mut hasher);
        comment.outdated.hash(&mut hasher);
        comment.scope.hash(&mut hasher);
        comment.anchor_lines.hash(&mut hasher);
    }
    hasher.finish()
}

/// Off-thread revalidation result for an open new-comment draft composer.
pub enum DraftValidation {
    Unchanged,
    Reanchored { start_line: usize, end_line: usize, captured: CapturedRange },
    Invalidated,
}

/// Reconciliation and row placements computed off the main thread alongside
/// diff layout so the UI thread never scans large diffs during load or paint.
pub struct PrecomputedComments {
    pub scope: String,
    pub comments_gen: u64,
    pub post_fingerprint: u64,
    pub updates: Vec<ReconciledComment>,
    pub unified: PlacedComments,
    pub split: PlacedComments,
    pub draft_validation: Option<(u64, DraftValidation)>,
}

/// Result of installing a loaded diff into [`LocalDiffComments`].
pub struct DiffLoadedOutcome {
    pub updates: Vec<ReconciledComment>,
    pub draft_notice: Option<String>,
    /// True when comments changed while the diff was loading so an off-thread
    /// placement recompute should be scheduled rather than matching on UI thread.
    pub needs_async_recompute: bool,
}

/// Compute reconciliation updates, open-draft revalidation, and both unified
/// and split placements off the main thread for one loaded diff.
pub fn precompute_diff_comments(
    comments: &[DiffComment],
    comments_gen: u64,
    file_path: &str,
    raw_rows: &[Row],
    pair_lines: &[(Option<usize>, Option<usize>)],
    scope: &str,
    draft_probe: Option<(u64, &DiffComment)>,
) -> PrecomputedComments {
    let updates = reconcile_file_comments(comments, file_path, raw_rows, scope);
    let effective: Vec<DiffComment> = if updates.is_empty() {
        comments.to_vec()
    } else {
        let mut cloned = comments.to_vec();
        for update in &updates {
            if let Some(comment) = cloned.iter_mut().find(|c| c.id == update.id) {
                comment.start_line = update.start_line;
                comment.end_line = update.end_line;
                comment.quoted_lines = update.quoted_lines.clone();
                comment.outdated = update.outdated;
            }
        }
        cloned
    };
    let post_fingerprint = file_scope_fingerprint(&effective, file_path, scope);
    let unified = place_comments_unified(&effective, file_path, raw_rows, Some(scope));
    let split =
        place_comments_split_lines(&effective, file_path, raw_rows, pair_lines, Some(scope));
    let draft_validation = draft_probe.map(|(draft_gen, probe)| {
        let reanchored =
            reconcile_file_comments(std::slice::from_ref(probe), file_path, raw_rows, scope);
        let outcome = if let Some(update) = reanchored.into_iter().next() {
            if !update.outdated
                && let Some(fresh) = capture_range_from_rows(
                    raw_rows,
                    probe.side,
                    update.start_line,
                    update.end_line,
                )
            {
                DraftValidation::Reanchored {
                    start_line: update.start_line,
                    end_line: update.end_line,
                    captured: fresh,
                }
            } else {
                DraftValidation::Invalidated
            }
        } else {
            DraftValidation::Unchanged
        };
        (draft_gen, outcome)
    });
    PrecomputedComments {
        scope: scope.to_owned(),
        comments_gen,
        post_fingerprint,
        updates,
        unified,
        split,
        draft_validation,
    }
}

/// Reusable state for inline diff comments, range selection, and the
/// pending-comments tray. Embedded inside both `GitView` and `JjView`.
pub struct LocalDiffComments {
    comments: Arc<Vec<DiffComment>>,
    comments_gen: u64,
    file_counts: BTreeMap<String, usize>,
    /// Comment IDs currently being delivered; editing/deleting them is disabled
    /// until delivery completes or fails.
    in_flight: Rc<HashSet<String>>,
    agents: Vec<PickAgent>,
    recipient: Option<CommentRecipient>,
    /// True once the user explicitly selected a recipient in the picker.
    recipient_explicit: bool,
    default_new_agent: PaneTabKind,
    sending: bool,
    send_error: Option<String>,
    /// Started agent launch awaiting explicit confirmation or hook readiness
    /// (`(terminal_id, agent_label)`).
    unconfirmed_launch: Option<(String, String)>,
    tray_open: bool,
    tray_tab: TrayTab,
    diff_list: ListState,
    diff_gen: u64,
    draft_gen: u64,
    inline_textarea: Entity<TextareaState>,
    composer: Option<LocalComposer>,
    composer_item: Option<usize>,
    /// Last interacted line on the current diff, used by `vcs.add-comment`.
    selected_row: Option<(DiffSide, usize)>,
    /// Active drag range selection on the gutter `+` column.
    drag_anchor: Option<DragAnchor>,
    /// Pending jump when a user clicked a comment in another file/scope from the tray.
    pending_jump: Option<(String, DiffSide, usize, Option<String>)>,
    placed_unified: Option<(PlacementKey, Rc<PlacedComments>)>,
    placed_split: Option<(PlacementKey, Rc<PlacedComments>)>,
    #[cfg(any(test, feature = "test-support"))]
    fingerprint_scans: std::cell::Cell<usize>,
    #[cfg(any(test, feature = "test-support"))]
    cached_placed_calls: std::cell::Cell<usize>,
}

impl LocalDiffComments {
    pub fn new(window: &mut Window, cx: &mut gpui_kit::App) -> Self {
        let inline_textarea =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Add a comment for the agent…"));
        Self {
            comments: Arc::new(Vec::new()),
            comments_gen: 0,
            file_counts: BTreeMap::new(),
            in_flight: Rc::new(HashSet::new()),
            agents: Vec::new(),
            recipient: None,
            recipient_explicit: false,
            default_new_agent: PaneTabKind::Claude,
            sending: false,
            send_error: None,
            unconfirmed_launch: None,
            tray_open: false,
            tray_tab: TrayTab::Pending,
            diff_list: ListState::new(0, ListAlignment::Top, px(600.)),
            diff_gen: 0,
            draft_gen: 0,
            inline_textarea,
            composer: None,
            composer_item: None,
            selected_row: None,
            drag_anchor: None,
            pending_jump: None,
            placed_unified: None,
            placed_split: None,
            #[cfg(any(test, feature = "test-support"))]
            fingerprint_scans: std::cell::Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            cached_placed_calls: std::cell::Cell::new(0),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fingerprint_scans_for_test(&self) -> usize {
        self.fingerprint_scans.get()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn cached_placed_calls_for_test(&self) -> usize {
        self.cached_placed_calls.get()
    }

    pub fn snapshot_for_bg(&self) -> (Arc<Vec<DiffComment>>, u64) {
        (Arc::clone(&self.comments), self.comments_gen)
    }

    fn next_draft_gen(&mut self) -> u64 {
        self.draft_gen = self.draft_gen.wrapping_add(1);
        self.draft_gen
    }

    /// Build a lightweight synthetic probe for an open new-comment draft on
    /// `(file_path, scope)` paired with its exact `draft_gen` so background
    /// workers can revalidate it off-thread without clobbering replacement drafts.
    pub fn active_draft_probe(&self, file_path: &str, scope: &str) -> Option<(u64, DiffComment)> {
        let LocalComposer::New {
            draft_gen,
            file_path: draft_file,
            side,
            start_line,
            end_line,
            scope: draft_scope,
            captured,
            ..
        } = self.composer.as_ref()?
        else {
            return None;
        };
        if draft_file != file_path || draft_scope != scope {
            return None;
        }
        Some((
            *draft_gen,
            DiffComment {
                id: String::new(),
                file_path: draft_file.clone(),
                side: *side,
                start_line: *start_line,
                end_line: *end_line,
                original_start_line: *start_line,
                original_end_line: *end_line,
                quoted_lines: captured.quoted_lines.clone(),
                anchor_lines: captured.anchor_lines.clone(),
                context_before: captured.context_before.clone(),
                context_after: captured.context_after.clone(),
                body: String::new(),
                scope: Some(draft_scope.clone()),
                status: CommentStatus::Pending,
                outdated: false,
                created_at: 0,
                updated_at: 0,
                sent_at: None,
                sent_to: None,
            },
        ))
    }

    pub fn set_comments(&mut self, comments: Vec<DiffComment>) {
        self.file_counts = pending_counts_by_file(&comments);
        self.comments = Arc::new(comments);
        self.comments_gen = self.comments_gen.wrapping_add(1);
        // Keep precomputed placements if the comments relevant to the cached
        // (file, scope) still have the exact same fingerprint (e.g. right after
        // applying a worker's own re-anchoring updates or editing another file).
        let cached_fp = self
            .placed_unified
            .as_ref()
            .or(self.placed_split.as_ref())
            .map(|(k, _)| (k.file_path.clone(), k.scope.clone()))
            .map(|(path, scope)| {
                #[cfg(any(test, feature = "test-support"))]
                self.fingerprint_scans.set(self.fingerprint_scans.get() + 1);
                file_scope_fingerprint(&self.comments, &path, &scope)
            });
        if let Some((key, _)) = &self.placed_unified
            && cached_fp.is_none_or(|fp| fp != key.fingerprint)
        {
            self.placed_unified = None;
        }
        if let Some((key, _)) = &self.placed_split
            && cached_fp.is_none_or(|fp| fp != key.fingerprint)
        {
            self.placed_split = None;
        }
        if let Some(LocalComposer::Edit { comment_id, .. }) = &self.composer
            && !self.comments.iter().any(|c| &c.id == comment_id)
        {
            self.composer = None;
            self.composer_item = None;
        }
        let count = self.diff_list.item_count();
        if count > 0 {
            self.diff_list.remeasure_items(0..count);
        }
    }

    pub fn has_fresh_placement(&self, shown: &ShownDiff, scope: &str) -> bool {
        let unified_ok = self.placed_unified.as_ref().is_some_and(|(k, _)| {
            k.diff_gen == self.diff_gen
                && k.file_path == shown.path
                && k.scope == scope
                && k.row_count == shown.prepared.rows.len()
        });
        let split_ok = self.placed_split.as_ref().is_some_and(|(k, _)| {
            k.diff_gen == self.diff_gen
                && k.file_path == shown.path
                && k.scope == scope
                && k.row_count == shown.prepared.pairs.len()
        });
        unified_ok && split_ok
    }

    fn apply_draft_validation(
        &mut self,
        validation: Option<(u64, DraftValidation)>,
    ) -> Option<String> {
        let (validated_gen, validation) = validation?;
        let Some(LocalComposer::New { draft_gen, file_path, side, scope, .. }) =
            self.composer.clone()
        else {
            return None;
        };
        if draft_gen != validated_gen {
            return None;
        }
        match validation {
            DraftValidation::Unchanged => None,
            DraftValidation::Reanchored { start_line, end_line, captured } => {
                let next_gen = self.next_draft_gen();
                self.composer = Some(LocalComposer::New {
                    draft_gen: next_gen,
                    file_path,
                    side,
                    anchor_line: start_line,
                    start_line,
                    end_line,
                    scope,
                    captured,
                });
                None
            }
            DraftValidation::Invalidated => {
                self.composer = None;
                self.composer_item = None;
                Some("Draft comment closed because the selected diff lines changed.".to_owned())
            }
        }
    }

    /// Install placements computed off the main thread after `set_comments` or
    /// a generation mismatch, without resetting diff scroll state.
    pub fn install_precomputed(
        &mut self,
        shown: &ShownDiff,
        pre: PrecomputedComments,
    ) -> (Vec<ReconciledComment>, Option<String>) {
        if pre.comments_gen != self.comments_gen || pre.scope != shown.scope {
            return (Vec::new(), None);
        }
        let draft_notice = self.apply_draft_validation(pre.draft_validation);
        let unified_key = PlacementKey {
            fingerprint: pre.post_fingerprint,
            diff_gen: self.diff_gen,
            file_path: shown.path.clone(),
            scope: pre.scope.clone(),
            side_by_side: false,
            row_count: shown.prepared.rows.len(),
        };
        let split_key = PlacementKey {
            fingerprint: pre.post_fingerprint,
            diff_gen: self.diff_gen,
            file_path: shown.path.clone(),
            scope: pre.scope,
            side_by_side: true,
            row_count: shown.prepared.pairs.len(),
        };
        self.placed_unified = Some((unified_key, Rc::new(pre.unified)));
        self.placed_split = Some((split_key, Rc::new(pre.split)));
        let count = self.diff_list.item_count();
        if count > 0 {
            self.diff_list.remeasure_items(0..count);
        }
        (pre.updates, draft_notice)
    }

    pub fn set_in_flight(&mut self, ids: HashSet<String>) {
        if let Some(LocalComposer::Edit { comment_id, .. }) = &self.composer
            && ids.contains(comment_id)
        {
            self.composer = None;
            self.composer_item = None;
        }
        self.in_flight = Rc::new(ids);
    }

    pub fn set_agents(
        &mut self,
        agents: Vec<PickAgent>,
        default_id: Option<String>,
        default_new_agent: PaneTabKind,
    ) {
        self.default_new_agent =
            if default_new_agent.is_agent() { default_new_agent } else { PaneTabKind::Claude };
        self.agents = agents;
        if self.recipient_explicit {
            match self.recipient.clone() {
                Some(CommentRecipient::StartNew(kind)) => {
                    // Preserve an explicit "Start <Agent>" choice even when other
                    // agents are running in the worktree.
                    self.recipient = Some(CommentRecipient::StartNew(kind));
                }
                Some(CommentRecipient::Running(chosen)) => {
                    if let Some(still) = self
                        .agents
                        .iter()
                        .find(|a| {
                            a.id == chosen.id
                                && a.worktree == chosen.worktree
                                && a.kind == chosen.kind
                                && a.address == chosen.address
                                && a.machine_target == chosen.machine_target
                                && a.machine_id == chosen.machine_id
                                && a.instance == chosen.instance
                                && a.created_ms == chosen.created_ms
                        })
                        .cloned()
                    {
                        self.recipient = Some(CommentRecipient::Running(still));
                    } else {
                        // The explicitly chosen running agent disappeared; never
                        // silently reroute the batch to a different agent.
                        self.recipient = None;
                        self.send_error = Some(format!(
                            "{} is no longer running. Choose another agent.",
                            chosen.label
                        ));
                    }
                }
                None => {}
            }
            return;
        }
        self.recipient = default_id
            .as_deref()
            .and_then(|id| self.agents.iter().find(|a| a.id == id))
            .or_else(|| self.agents.first())
            .cloned()
            .map(CommentRecipient::Running)
            .or(Some(CommentRecipient::StartNew(self.default_new_agent)));
    }

    pub fn set_sending(&mut self, sending: bool, error: Option<String>) {
        self.sending = sending;
        self.send_error = error;
    }

    pub fn set_unconfirmed_launch(&mut self, launch: Option<(String, String)>) {
        self.unconfirmed_launch = launch;
    }

    pub fn effective_recipient(&self) -> Option<CommentRecipient> {
        if self.recipient_explicit {
            self.recipient.clone()
        } else {
            self.recipient.clone().or(Some(CommentRecipient::StartNew(self.default_new_agent)))
        }
    }

    pub fn pending_count(&self) -> usize {
        self.comments.iter().filter(|c| c.status == CommentStatus::Pending).count()
    }

    pub fn sent_count(&self) -> usize {
        self.comments.iter().filter(|c| c.status == CommentStatus::Sent).count()
    }

    pub fn file_pending_count(&self, path: &str) -> usize {
        self.file_counts.get(path).copied().unwrap_or(0)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_tray_open(&self) -> bool {
        self.tray_open
    }

    pub fn toggle_tray(&mut self) -> bool {
        self.tray_open = !self.tray_open;
        if self.tray_open {
            self.send_error = None;
            if self.pending_count() == 0 && self.sent_count() > 0 {
                self.tray_tab = TrayTab::Sent;
            } else {
                self.tray_tab = TrayTab::Pending;
            }
        }
        self.tray_open
    }

    pub fn close_tray(&mut self) {
        self.tray_open = false;
        if matches!(self.composer, Some(LocalComposer::Edit { in_tray: true, .. })) {
            self.composer = None;
            self.composer_item = None;
        }
    }

    /// Notify that the displayed diff changed (new file, refresh, or scope change).
    /// Installs any off-thread precomputed reconciliation/placements matching the
    /// current comments generation and revalidates any open draft composer.
    pub fn on_diff_loaded(
        &mut self,
        shown: Option<&ShownDiff>,
        scope: &str,
        side_by_side: bool,
        precomputed: Option<PrecomputedComments>,
    ) -> DiffLoadedOutcome {
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.placed_unified = None;
        self.placed_split = None;
        self.drag_anchor = None;
        let Some(shown) = shown else {
            self.composer = None;
            self.composer_item = None;
            self.selected_row = None;
            self.diff_list.reset(0);
            return DiffLoadedOutcome {
                updates: Vec::new(),
                draft_notice: None,
                needs_async_recompute: false,
            };
        };

        let mut draft_notice = None;
        let mut current_draft_gen: Option<u64> = None;
        if let Some(composer) = self.composer.clone() {
            match composer {
                LocalComposer::New { draft_gen, file_path, scope: draft_scope, .. } => {
                    if file_path != shown.path {
                        self.composer = None;
                        self.composer_item = None;
                    } else if draft_scope != scope {
                        self.composer = None;
                        self.composer_item = None;
                        draft_notice =
                            Some("Draft comment closed because the diff scope changed.".to_owned());
                    } else {
                        current_draft_gen = Some(draft_gen);
                    }
                }
                LocalComposer::Edit { file_path, in_tray: false, .. } => {
                    if file_path != shown.path {
                        self.composer = None;
                        self.composer_item = None;
                    }
                }
                LocalComposer::Edit { in_tray: true, .. } => {}
            }
        }

        let (updates, needs_async_recompute) = if let Some(pre) = precomputed
            && pre.comments_gen == self.comments_gen
            && pre.scope == scope
        {
            let draft_missing = current_draft_gen.is_some_and(|draft_gen| {
                pre.draft_validation
                    .as_ref()
                    .is_none_or(|(validated_gen, _)| *validated_gen != draft_gen)
            });
            if current_draft_gen.is_some() && !draft_missing {
                draft_notice =
                    draft_notice.or_else(|| self.apply_draft_validation(pre.draft_validation));
            }
            let unified_key = PlacementKey {
                fingerprint: pre.post_fingerprint,
                diff_gen: self.diff_gen,
                file_path: shown.path.clone(),
                scope: scope.to_owned(),
                side_by_side: false,
                row_count: shown.prepared.rows.len(),
            };
            let split_key = PlacementKey {
                fingerprint: pre.post_fingerprint,
                diff_gen: self.diff_gen,
                file_path: shown.path.clone(),
                scope: scope.to_owned(),
                side_by_side: true,
                row_count: shown.prepared.pairs.len(),
            };
            self.placed_unified = Some((unified_key, Rc::new(pre.unified)));
            self.placed_split = Some((split_key, Rc::new(pre.split)));
            (pre.updates, draft_missing)
        } else {
            (Vec::new(), true)
        };

        self.reset_list_for(shown, side_by_side);
        self.composer_item = self.resolve_composer_item(shown, scope, side_by_side);
        if let Some((jump_file, side, line, jump_scope)) = self.pending_jump.clone()
            && jump_file == shown.path
            && jump_scope
                .as_deref()
                .is_none_or(|s| s == scope || (s == "session" && scope.starts_with("session:")))
        {
            self.pending_jump = None;
            self.scroll_to_line(shown, side_by_side, side, line);
        }
        DiffLoadedOutcome { updates, draft_notice, needs_async_recompute }
    }

    /// Preserve scroll position when toggling between Unified and Split layouts.
    pub fn on_layout_toggled(
        &mut self,
        shown: Option<&ShownDiff>,
        scope: &str,
        side_by_side: bool,
    ) {
        let Some(shown) = shown else {
            self.diff_list.reset(0);
            return;
        };
        let top = self.diff_list.logical_scroll_top();
        let anchor = self.item_line_anchor(shown, !side_by_side, top.item_ix);
        self.reset_list_for(shown, side_by_side);
        self.composer_item = self.resolve_composer_item(shown, scope, side_by_side);
        if let Some((side, line)) = anchor
            && let Some(item) = self.item_for_line(shown, side_by_side, side, line)
        {
            self.diff_list
                .scroll_to(ListOffset { item_ix: item, offset_in_item: top.offset_in_item });
        }
    }

    fn item_count(shown: &ShownDiff, side_by_side: bool) -> usize {
        if shown.prepared.rows.is_empty() {
            return 0;
        }
        1 + if side_by_side { shown.prepared.pairs.len() } else { shown.prepared.rows.len() }
    }

    fn reset_list_for(&mut self, shown: &ShownDiff, side_by_side: bool) {
        self.diff_list.reset(Self::item_count(shown, side_by_side));
    }

    fn remeasure_item(&mut self, shown: &ShownDiff, side_by_side: bool, item: usize) {
        let count = Self::item_count(shown, side_by_side);
        if item < count {
            self.diff_list.remeasure_items(item..item + 1);
        }
    }

    fn item_line_anchor(
        &self,
        shown: &ShownDiff,
        side_by_side: bool,
        item_ix: usize,
    ) -> Option<(DiffSide, usize)> {
        let row_index = item_ix.checked_sub(1)?;
        if side_by_side {
            let (left, right) = shown.prepared.pairs.get(row_index)?;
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
            let row = shown.prepared.rows.get(row_index)?;
            review::comment_target_for_line(row.kind, row.old_line, row.new_line)
                .map(|(side, line)| (side, line as usize))
        }
    }

    fn item_for_line(
        &self,
        shown: &ShownDiff,
        side_by_side: bool,
        side: DiffSide,
        line: usize,
    ) -> Option<usize> {
        let row_index = if side_by_side {
            shown.prepared.pairs.iter().position(|(left, right)| match side {
                DiffSide::Left => left
                    .as_ref()
                    .is_some_and(|r| r.kind != RowKind::Gap && r.old_line == Some(line)),
                DiffSide::Right => right
                    .as_ref()
                    .is_some_and(|r| r.kind != RowKind::Gap && r.new_line == Some(line)),
            })?
        } else {
            shown.prepared.rows.iter().position(|row| match side {
                DiffSide::Left => row.kind != RowKind::Added && row.old_line == Some(line),
                DiffSide::Right => row.kind != RowKind::Removed && row.new_line == Some(line),
            })?
        };
        Some(row_index + 1)
    }

    pub fn scroll_to_line(
        &mut self,
        shown: &ShownDiff,
        side_by_side: bool,
        side: DiffSide,
        line: usize,
    ) {
        self.selected_row = Some((side, line));
        if let Some(item) = self.item_for_line(shown, side_by_side, side, line) {
            self.diff_list.scroll_to_reveal_item(item);
        } else {
            self.diff_list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
        }
    }

    /// Scroll the diff list to reveal a specific 0-based diff row index.
    pub fn scroll_to_diff_row(&mut self, row_index: usize) {
        let item = row_index + 1;
        if item < self.diff_list.item_count() {
            self.diff_list.scroll_to_reveal_item(item);
        }
    }

    pub fn request_jump(
        &mut self,
        file_path: String,
        side: DiffSide,
        line: usize,
        scope: Option<String>,
    ) {
        self.pending_jump = Some((file_path, side, line, scope));
    }

    fn cached_placed(
        &self,
        shown: &ShownDiff,
        scope: &str,
        side_by_side: bool,
    ) -> Rc<PlacedComments> {
        #[cfg(any(test, feature = "test-support"))]
        self.cached_placed_calls.set(self.cached_placed_calls.get() + 1);
        let row_count =
            if side_by_side { shown.prepared.pairs.len() } else { shown.prepared.rows.len() };
        let cache = if side_by_side { &self.placed_split } else { &self.placed_unified };
        if let Some((cached_key, placed)) = cache
            && cached_key.diff_gen == self.diff_gen
            && cached_key.file_path == shown.path
            && cached_key.scope == scope
            && cached_key.side_by_side == side_by_side
            && cached_key.row_count == row_count
        {
            return placed.clone();
        }
        // Placements are computed off the main thread; return an empty placeholder
        // while the background recompute is in flight so paint never stalls.
        Rc::new(PlacedComments::default())
    }

    fn resolve_composer_item(
        &self,
        shown: &ShownDiff,
        scope: &str,
        side_by_side: bool,
    ) -> Option<usize> {
        match self.composer.as_ref()? {
            LocalComposer::New { file_path, side, end_line, scope: draft_scope, .. } => {
                if file_path != &shown.path || draft_scope != scope {
                    return None;
                }
                self.item_for_line(shown, side_by_side, *side, *end_line)
            }
            LocalComposer::Edit { comment_id, file_path, in_tray: false } => {
                if file_path != &shown.path {
                    return None;
                }
                let comment_ix = self.comments.iter().position(|c| &c.id == comment_id)?;
                let cache = if side_by_side { &self.placed_split } else { &self.placed_unified };
                let (_, placed) = cache.as_ref()?;
                if placed.unplaced.contains(&comment_ix) {
                    return Some(0);
                }
                placed.by_row.iter().find_map(|(&row_index, indices)| {
                    indices.contains(&comment_ix).then_some(row_index + 1)
                })
            }
            LocalComposer::Edit { in_tray: true, .. } => None,
        }
    }

    /// Open a new comment composer on a line (or extend an existing range on Shift+click).
    #[allow(clippy::too_many_arguments)]
    pub fn click_gutter(
        &mut self,
        shown: &ShownDiff,
        scope: &str,
        side_by_side: bool,
        side: DiffSide,
        line: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        let previous = self.composer_item;
        let (anchor_line, start_line, end_line) = if shift {
            if let Some(LocalComposer::New {
                file_path,
                side: active_side,
                anchor_line: origin,
                scope: active_scope,
                ..
            }) = &self.composer
                && file_path == &shown.path
                && active_scope == scope
                && *active_side == side
                && same_hunk(&shown.raw_rows, side, *origin, line)
            {
                (*origin, (*origin).min(line), (*origin).max(line))
            } else if let Some((prev_side, prev_line)) = self.selected_row
                && prev_side == side
                && same_hunk(&shown.raw_rows, side, prev_line, line)
            {
                (prev_line, prev_line.min(line), prev_line.max(line))
            } else {
                (line, line, line)
            }
        } else {
            (line, line, line)
        };
        let Some(captured) = capture_range_from_rows(&shown.raw_rows, side, start_line, end_line)
        else {
            return;
        };
        let keep_text = shift
            && matches!(
                &self.composer,
                Some(LocalComposer::New { file_path, side: active_side, scope: active_scope, .. })
                    if file_path == &shown.path && *active_side == side && active_scope == scope
            );
        self.selected_row = Some((side, end_line));
        let draft_gen = self.next_draft_gen();
        self.composer = Some(LocalComposer::New {
            draft_gen,
            file_path: shown.path.clone(),
            side,
            anchor_line,
            start_line,
            end_line,
            scope: scope.to_owned(),
            captured,
        });
        let new_item = self.item_for_line(shown, side_by_side, side, end_line);
        self.composer_item = new_item;
        if !keep_text {
            self.inline_textarea.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.focus(window, cx);
            });
        } else {
            self.inline_textarea.update(cx, |input, cx| input.focus(window, cx));
        }
        if let Some(prev) = previous {
            self.remeasure_item(shown, side_by_side, prev);
        }
        if let Some(item) = new_item {
            self.remeasure_item(shown, side_by_side, item);
            self.diff_list.scroll_to_reveal_item(item);
        }
    }

    /// Begin a drag-select range from a gutter `+` button.
    pub fn start_gutter_drag(
        &mut self,
        shown: &ShownDiff,
        scope: &str,
        side: DiffSide,
        line: usize,
    ) {
        self.drag_anchor = Some(DragAnchor {
            file_path: shown.path.clone(),
            side,
            anchor_line: line,
            scope: scope.to_owned(),
            moved: false,
            cleared_textarea: false,
        });
        self.selected_row = Some((side, line));
    }

    /// Extend (or collapse back to origin) an active drag-select range as the
    /// pointer moves over another gutter row.
    #[allow(clippy::too_many_arguments)]
    pub fn move_gutter_drag(
        &mut self,
        shown: &ShownDiff,
        side_by_side: bool,
        side: DiffSide,
        line: usize,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> bool {
        let Some(anchor) = self.drag_anchor.as_mut() else {
            return false;
        };
        if anchor.file_path != shown.path
            || anchor.side != side
            || !same_hunk(&shown.raw_rows, side, anchor.anchor_line, line)
        {
            return false;
        }
        if !anchor.moved && anchor.anchor_line == line {
            return false;
        }
        anchor.moved = true;
        let anchor_line = anchor.anchor_line;
        let scope = anchor.scope.clone();
        let should_clear = !anchor.cleared_textarea;
        anchor.cleared_textarea = true;

        let (start_line, end_line) = (anchor_line.min(line), anchor_line.max(line));
        if !should_clear
            && matches!(
                &self.composer,
                Some(LocalComposer::New {
                    file_path,
                    side: active_side,
                    start_line: s,
                    end_line: e,
                    scope: active_scope,
                    ..
                }) if file_path == &shown.path
                    && active_scope == &scope
                    && *active_side == side
                    && *s == start_line
                    && *e == end_line
            )
        {
            return false;
        }
        let Some(captured) = capture_range_from_rows(&shown.raw_rows, side, start_line, end_line)
        else {
            return false;
        };
        let previous = self.composer_item;
        let draft_gen = self.next_draft_gen();
        self.composer = Some(LocalComposer::New {
            draft_gen,
            file_path: shown.path.clone(),
            side,
            anchor_line,
            start_line,
            end_line,
            scope,
            captured,
        });
        if should_clear {
            self.inline_textarea.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.selected_row = Some((side, end_line));
        let new_item = self.item_for_line(shown, side_by_side, side, end_line);
        self.composer_item = new_item;
        if let Some(prev) = previous {
            self.remeasure_item(shown, side_by_side, prev);
        }
        if let Some(item) = new_item {
            self.remeasure_item(shown, side_by_side, item);
        }
        true
    }

    /// Finish any active gutter drag, focusing the inline composer if a multi-line drag occurred.
    pub fn finish_gutter_drag(&mut self, window: &mut Window, cx: &mut gpui_kit::App) {
        if self.drag_anchor.take().is_some()
            && matches!(self.composer, Some(LocalComposer::New { .. }))
        {
            self.inline_textarea.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Open a comment composer on the selected line (or the first commentable changed line)
    /// when invoked via the `vcs.add-comment` command.
    pub fn open_composer_for_command(
        &mut self,
        shown: &ShownDiff,
        scope: &str,
        side_by_side: bool,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> bool {
        let target = self
            .selected_row
            .filter(|(side, line)| self.item_for_line(shown, side_by_side, *side, *line).is_some())
            .or_else(|| {
                shown
                    .raw_rows
                    .iter()
                    .filter(|r| matches!(r.kind, RowKind::Added | RowKind::Removed))
                    .find_map(|r| {
                        review::comment_target_for_line(r.kind, r.old_line, r.new_line)
                            .map(|(s, l)| (s, l as usize))
                    })
            })
            .or_else(|| {
                shown.raw_rows.iter().find_map(|r| {
                    review::comment_target_for_line(r.kind, r.old_line, r.new_line)
                        .map(|(s, l)| (s, l as usize))
                })
            });
        let Some((side, line)) = target else {
            return false;
        };
        self.click_gutter(shown, scope, side_by_side, side, line, false, window, cx);
        true
    }

    /// Begin editing an existing comment inline (`inline_item = Some(ix)`) or
    /// inside the tray (`inline_item = None`).
    pub fn start_edit(
        &mut self,
        shown: Option<&ShownDiff>,
        side_by_side: bool,
        comment_id: String,
        inline_item: Option<usize>,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        if self.in_flight.contains(&comment_id) {
            return;
        }
        let Some(comment) = self.comments.iter().find(|c| c.id == comment_id).cloned() else {
            return;
        };
        let previous = self.composer_item;
        self.composer = Some(LocalComposer::Edit {
            comment_id,
            file_path: comment.file_path,
            in_tray: inline_item.is_none(),
        });
        self.composer_item = inline_item;
        self.inline_textarea.update(cx, |input, cx| {
            input.set_value(comment.body, window, cx);
            input.focus(window, cx);
        });
        if let Some(shown) = shown {
            if let Some(prev) = previous {
                self.remeasure_item(shown, side_by_side, prev);
            }
            if let Some(item) = self.composer_item {
                self.remeasure_item(shown, side_by_side, item);
            }
        }
    }

    pub fn close_composer(&mut self, shown: Option<&ShownDiff>, side_by_side: bool) {
        let previous = self.composer_item.take();
        self.composer = None;
        if let (Some(shown), Some(prev)) = (shown, previous) {
            self.remeasure_item(shown, side_by_side, prev);
        }
    }

    /// Submit the active inline or tray composer, returning a [`DiffCommentAction`]
    /// to emit when valid.
    pub fn submit_composer(
        &mut self,
        shown: Option<&ShownDiff>,
        current_scope: Option<&str>,
        side_by_side: bool,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> Option<DiffCommentAction> {
        let body = self.inline_textarea.read(cx).value().trim().to_owned();
        if body.is_empty() {
            return None;
        }
        let composer = self.composer.clone()?;
        let action = match composer {
            LocalComposer::New { file_path, side, scope, captured, .. } => {
                let shown = shown?;
                if shown.path != file_path {
                    return None;
                }
                if let Some(active_scope) = current_scope
                    && active_scope != scope
                {
                    return None;
                }
                DiffCommentAction::Add(NewDiffComment {
                    file_path,
                    side,
                    start_line: captured.start_line,
                    end_line: captured.end_line,
                    quoted_lines: captured.quoted_lines,
                    anchor_lines: captured.anchor_lines,
                    context_before: captured.context_before,
                    context_after: captured.context_after,
                    body,
                    scope: Some(scope),
                })
            }
            LocalComposer::Edit { comment_id, .. } => {
                if self.in_flight.contains(&comment_id) {
                    self.close_composer(shown, side_by_side);
                    return None;
                }
                DiffCommentAction::Edit { id: comment_id, body }
            }
        };
        let previous = self.composer_item.take();
        self.composer = None;
        self.inline_textarea.update(cx, |input, cx| input.set_value("", window, cx));
        if let (Some(shown), Some(prev)) = (shown, previous) {
            self.remeasure_item(shown, side_by_side, prev);
        }
        Some(action)
    }

    pub fn select_recipient(&mut self, recipient: CommentRecipient) {
        self.recipient = Some(recipient);
        self.recipient_explicit = true;
        self.send_error = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn active_composer_range(&self) -> Option<(DiffSide, usize, usize)> {
        match &self.composer {
            Some(LocalComposer::New { side, start_line, end_line, .. }) => {
                Some((*side, *start_line, *end_line))
            }
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_composer_text_for_test(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        self.inline_textarea.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn composer_text_for_test(&self, cx: &gpui_kit::App) -> String {
        self.inline_textarea.read(cx).value().to_string()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn agents_for_test(&self) -> &[PickAgent] {
        &self.agents
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn recipient_for_test(&self) -> Option<CommentRecipient> {
        self.effective_recipient()
    }

    // --- Rendering ---

    /// Toolbar button showing the pending comment count and toggling the tray.
    pub fn render_tray_button<V: 'static>(
        &self,
        id: &'static str,
        cx: &mut Context<V>,
        on_toggle: impl Fn(&mut V, &mut Context<V>) + 'static,
    ) -> AnyElement {
        let pending = self.pending_count();
        let label = if pending > 0 { format!("Comments ({pending})") } else { "Comments".into() };
        let btn = Button::new(id)
            .ghost()
            .xsmall()
            .icon(IconName::MessagesSquare)
            .label(label)
            .selected(self.tray_open)
            .tooltip(tempest_core::keystroke::shortcut_label("Toggle Diff Comments Tray (⌘⌥L)"))
            .debug_selector(|| id.to_owned())
            .on_click(cx.listener(move |this, _, _, cx| on_toggle(this, cx)));
        btn.into_any_element()
    }

    /// Render the diff header and variable-height diff list with inline comments,
    /// outdated banner, range selection, and inline composer.
    #[allow(clippy::too_many_arguments)]
    pub fn render_commented_diff<V: 'static>(
        &mut self,
        shown: Option<&ShownDiff>,
        diff_error: Option<&str>,
        baseline_note: Option<&str>,
        scope: String,
        side_by_side: bool,
        cx: &mut Context<V>,
        access: fn(&mut V) -> &mut LocalDiffComments,
        diff_of: fn(&V) -> Option<&ShownDiff>,
        layout_of: fn(&V) -> bool,
        emit: fn(&mut V, DiffCommentAction, &mut Context<V>),
    ) -> AnyElement {
        self.render_commented_diff_with_hunks(
            shown,
            diff_error,
            baseline_note,
            scope,
            side_by_side,
            None,
            cx,
            access,
            diff_of,
            layout_of,
            emit,
        )
    }

    /// Same as [`render_commented_diff`], with optional per-hunk and per-line
    /// staging/unstaging/discarding controls (used by `GitView` in
    /// `CurrentChange` scope).
    #[allow(clippy::too_many_arguments)]
    pub fn render_commented_diff_with_hunks<V: 'static>(
        &mut self,
        shown: Option<&ShownDiff>,
        diff_error: Option<&str>,
        baseline_note: Option<&str>,
        scope: String,
        side_by_side: bool,
        hunks: Option<HunkUiBridge<V>>,
        cx: &mut Context<V>,
        access: fn(&mut V) -> &mut LocalDiffComments,
        diff_of: fn(&V) -> Option<&ShownDiff>,
        layout_of: fn(&V) -> bool,
        emit: fn(&mut V, DiffCommentAction, &mut Context<V>),
    ) -> AnyElement {
        let message = |text: String, is_error: bool| {
            div()
                .size_full()
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(if is_error { theme::red() } else { theme::overlay() })
                .child(text)
                .into_any_element()
        };
        if let Some(err) = diff_error {
            return message(err.to_owned(), true);
        }
        let Some(shown) = shown else {
            return message("Select a file to see its changes".to_owned(), false);
        };
        let placed = self.cached_placed(shown, &scope, side_by_side);
        let expected = Self::item_count(shown, side_by_side);
        if self.diff_list.item_count() != expected {
            self.diff_list.reset(expected);
        }
        let file_pending = self.file_pending_count(&shown.path);

        let header = div()
            .h(px(28.))
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(theme::surface0())
            .text_size(px(12.))
            .child(div().truncate().child(shown.path.clone()))
            .child(div().text_color(theme::green()).child(format!("+{}", shown.added)))
            .child(div().text_color(theme::red()).child(format!("−{}", shown.removed)))
            .when_some(baseline_note, |bar, note| {
                bar.child(
                    div()
                        .px_1p5()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(10.))
                        .text_color(theme::yellow())
                        .child(note.to_owned()),
                )
            })
            .when(file_pending > 0, |bar| {
                bar.child(
                    div()
                        .px_1p5()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(11.))
                        .text_color(theme::blue())
                        .child(format!(
                            "{file_pending} pending {}",
                            if file_pending == 1 { "comment" } else { "comments" }
                        )),
                )
            });

        let is_binary = hunks.as_ref().is_some_and(|h| h.is_binary);
        let is_non_utf8 = hunks.as_ref().is_some_and(|h| h.is_non_utf8);
        let is_conflict = hunks.as_ref().is_some_and(|h| h.is_conflict);
        let whole_file_reason = hunks.as_ref().and_then(|h| h.whole_file_only_reason.clone());
        let empty_text: String = if is_binary {
            "Binary file — stage, unstage, or discard the whole file instead.".to_owned()
        } else if is_non_utf8 {
            "Non-UTF-8 file — stage, unstage, or discard the whole file instead.".to_owned()
        } else if is_conflict {
            "Merge conflicts — resolve conflicts before staging or discarding hunks.".to_owned()
        } else if let Some(reason) = whole_file_reason {
            reason
        } else if shown.empty {
            "Nothing to show for this file".to_owned()
        } else {
            "No differences".to_owned()
        };
        let body: AnyElement = if shown.prepared.rows.is_empty() {
            if placed.unplaced.is_empty() {
                message(empty_text, false)
            } else {
                let render_ctx = LocalRenderCtx {
                    file_path: Rc::<str>::from(shown.path.as_str()),
                    scope: Rc::<str>::from(scope.as_str()),
                    comments: self.comments.clone(),
                    in_flight: self.in_flight.clone(),
                    placed: placed.clone(),
                    composer: self.composer.clone(),
                    textarea: self.inline_textarea.clone(),
                    h_scroll: 0.,
                    hunks: None,
                    view: cx.weak_entity(),
                    access,
                    diff_of,
                    layout_of,
                    emit,
                };
                div()
                    .id("local-diff-zero-hunk-comments")
                    .size_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(render_unplaced_local_comments(&render_ctx))
                    .child(
                        div()
                            .p_4()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child(empty_text),
                    )
                    .into_any_element()
            }
        } else {
            let render_ctx = LocalRenderCtx {
                file_path: Rc::<str>::from(shown.path.as_str()),
                scope: Rc::<str>::from(scope.as_str()),
                comments: self.comments.clone(),
                in_flight: self.in_flight.clone(),
                placed: placed.clone(),
                composer: self.composer.clone(),
                textarea: self.inline_textarea.clone(),
                h_scroll: shown.scroll.offset(),
                hunks,
                view: cx.weak_entity(),
                access,
                diff_of,
                layout_of,
                emit,
            };
            let mut diff_list = if side_by_side {
                let pairs = shown.prepared.pairs.clone();
                list(self.diff_list.clone(), move |item_index, _, _| {
                    if item_index == 0 {
                        return render_unplaced_local_comments(&render_ctx);
                    }
                    let row_index = item_index - 1;
                    let Some(pair) = pairs.get(row_index) else {
                        return div().into_any_element();
                    };
                    render_local_split_item(item_index, row_index, pair, &render_ctx)
                })
            } else {
                let rows = shown.prepared.rows.clone();
                list(self.diff_list.clone(), move |item_index, _, _| {
                    if item_index == 0 {
                        return render_unplaced_local_comments(&render_ctx);
                    }
                    let row_index = item_index - 1;
                    let Some(row) = rows.get(row_index) else {
                        return div().into_any_element();
                    };
                    render_local_unified_item(item_index, row_index, row, &render_ctx)
                })
            }
            .size_full();
            diff_list.style().restrict_scroll_to_axis = Some(true);
            wrap_diff_h_scroll(
                diff_list.into_any_element(),
                shown.scroll.clone(),
                shown.prepared.max_cols,
                side_by_side,
                if side_by_side { GUTTER_WIDTH * 2. } else { GUTTER_WIDTH },
            )
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    access(this).finish_gutter_drag(window, cx);
                }),
            )
            .child(header)
            .child(div().flex_1().overflow_hidden().child(body))
            .into_any_element()
    }

    /// Render the docked pending-comments tray on the right side of the VCS view.
    #[allow(clippy::too_many_arguments)]
    pub fn render_tray<V: 'static>(
        &self,
        cx: &mut Context<V>,
        access: fn(&mut V) -> &mut LocalDiffComments,
        layout_of: fn(&V) -> bool,
        emit: fn(&mut V, DiffCommentAction, &mut Context<V>),
        jump_to: fn(&mut V, String, DiffSide, usize, Option<String>, &mut Context<V>),
    ) -> Option<AnyElement> {
        if !self.tray_open {
            return None;
        }
        let pending_count = self.pending_count();
        let sent_count = self.sent_count();

        let tab_btn = |id: &'static str, label: String, tab: TrayTab| {
            let active = self.tray_tab == tab;
            Button::new(id)
                .ghost()
                .xsmall()
                .label(label)
                .selected(active)
                .debug_selector(|| id.to_owned())
                .on_click(cx.listener(move |this, _, _, cx| {
                    access(this).tray_tab = tab;
                    cx.notify();
                }))
        };

        let header = div()
            .flex_none()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .items_center()
            .gap_1()
            .child(tab_btn(
                "tray-tab-pending",
                format!("Pending ({pending_count})"),
                TrayTab::Pending,
            ))
            .child(tab_btn("tray-tab-sent", format!("Sent ({sent_count})"), TrayTab::Sent))
            .child(div().flex_1())
            .child(
                Button::new("tray-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .tooltip("Close comments tray")
                    .debug_selector(|| "tray-close".to_owned())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        access(this).close_tray();
                        cx.notify();
                    })),
            );

        let mut list_box = div()
            .id("diff-comments-tray-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_2();

        match self.tray_tab {
            TrayTab::Pending => {
                let pending_refs: Vec<&DiffComment> =
                    self.comments.iter().filter(|c| c.status == CommentStatus::Pending).collect();
                let ordered = sorted_comments(&pending_refs);
                if ordered.is_empty() {
                    list_box = list_box.child(
                        div()
                            .p_3()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("No pending comments. Click + on any diff line (Shift+click or drag for a range) to add one."),
                    );
                } else {
                    for (idx, comment) in ordered.into_iter().enumerate() {
                        list_box =
                            list_box.child(self.render_tray_item(
                                idx, comment, cx, access, layout_of, emit, jump_to,
                            ));
                    }
                }
            }
            TrayTab::Sent => {
                let mut sent: Vec<&DiffComment> =
                    self.comments.iter().filter(|c| c.status == CommentStatus::Sent).collect();
                sent.sort_by(|a, b| {
                    b.sent_at.cmp(&a.sent_at).then_with(|| a.file_path.cmp(&b.file_path))
                });
                if sent.is_empty() {
                    list_box = list_box.child(
                        div()
                            .p_3()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("No sent comments yet."),
                    );
                } else {
                    for (idx, comment) in sent.into_iter().enumerate() {
                        list_box =
                            list_box.child(self.render_tray_item(
                                idx, comment, cx, access, layout_of, emit, jump_to,
                            ));
                    }
                }
            }
        }

        let footer: AnyElement = match self.tray_tab {
            TrayTab::Pending => {
                let recipient = self.effective_recipient();
                let recipient_label = recipient
                    .as_ref()
                    .map_or_else(|| "Choose agent".to_owned(), CommentRecipient::label);
                let agents = self.agents.clone();
                let current_recipient = recipient.clone();
                let view_menu = cx.weak_entity();
                let send_recipient = recipient.clone();
                let can_send = pending_count > 0 && !self.sending && recipient.is_some();

                let picker = Button::new("diff-comments-agent")
                    .ghost()
                    .small()
                    .icon(IconName::Bot)
                    .label(recipient_label)
                    .tooltip("Choose agent recipient")
                    .debug_selector(|| "diff-comments-agent".to_owned())
                    .dropdown_menu(move |mut menu, _, _| {
                        for agent in &agents {
                            let chosen =
                                current_recipient.as_ref().and_then(CommentRecipient::running_id)
                                    == Some(agent.id.as_str());
                            let view = view_menu.clone();
                            let agent_clone = agent.clone();
                            menu = menu.item(
                                PopupMenuItem::new(agent.label.clone()).checked(chosen).on_click(
                                    move |_, _, cx| {
                                        let target = CommentRecipient::Running(agent_clone.clone());
                                        let _ = view.update(cx, |this, cx| {
                                            access(this).select_recipient(target);
                                            cx.notify();
                                        });
                                    },
                                ),
                            );
                        }
                        if !agents.is_empty() {
                            menu = menu.separator();
                        }
                        for kind in STARTABLE_AGENTS {
                            let chosen =
                                current_recipient == Some(CommentRecipient::StartNew(kind));
                            let view = view_menu.clone();
                            let label = format!("Start {}", agent_kind_label(kind));
                            menu = menu.item(PopupMenuItem::new(label).checked(chosen).on_click(
                                move |_, _, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        access(this)
                                            .select_recipient(CommentRecipient::StartNew(kind));
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                        menu
                    });

                let send_btn = Button::new("diff-comments-send")
                    .primary()
                    .small()
                    .icon(IconName::Send)
                    .label(if self.sending { "Sending…" } else { "Send to agent" })
                    .disabled(!can_send)
                    .tooltip(tempest_core::keystroke::shortcut_label(
                        "Send all pending comments as one prompt (⌘⌥⏎)",
                    ))
                    .debug_selector(|| "diff-comments-send".to_owned())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(recipient) = send_recipient.clone() {
                            emit(this, DiffCommentAction::SendPending { recipient }, cx);
                        }
                    }));

                let unconfirmed_banner = self.unconfirmed_launch.clone().map(|(term_id, label)| {
                    let confirm_id = term_id.clone();
                    let dismiss_id = term_id;
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(theme::surface0())
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::yellow())
                                .child(format!(
                                    "Started {label} — delivery unconfirmed. Resolve once the agent is ready:"
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("diff-comments-confirm-launch")
                                        .primary()
                                        .xsmall()
                                        .label("Mark sent")
                                        .debug_selector(|| {
                                            "diff-comments-confirm-launch".to_owned()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            emit(
                                                this,
                                                DiffCommentAction::ConfirmLaunchSent {
                                                    terminal_id: confirm_id.clone(),
                                                },
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("diff-comments-dismiss-launch")
                                        .ghost()
                                        .xsmall()
                                        .label("Keep pending")
                                        .debug_selector(|| {
                                            "diff-comments-dismiss-launch".to_owned()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            emit(
                                                this,
                                                DiffCommentAction::DismissLaunchPending {
                                                    terminal_id: dismiss_id.clone(),
                                                },
                                                cx,
                                            );
                                        })),
                                ),
                        )
                });

                div()
                    .flex_none()
                    .p_2()
                    .border_t_1()
                    .border_color(theme::surface0())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(unconfirmed_banner)
                    .children(
                        self.send_error.clone().map(|err| {
                            div().text_size(px(11.)).text_color(theme::red()).child(err)
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(picker)
                            .child(send_btn),
                    )
                    .into_any_element()
            }
            TrayTab::Sent => div()
                .flex_none()
                .p_2()
                .border_t_1()
                .border_color(theme::surface0())
                .flex()
                .items_center()
                .justify_end()
                .child(
                    Button::new("diff-comments-clear-sent")
                        .ghost()
                        .small()
                        .icon(IconName::Trash)
                        .label("Clear sent")
                        .disabled(sent_count == 0)
                        .debug_selector(|| "diff-comments-clear-sent".to_owned())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            emit(this, DiffCommentAction::ClearSent, cx);
                        })),
                )
                .into_any_element(),
        };

        Some(
            div()
                .id("diff-comments-tray")
                .debug_selector(|| "diff-comments-tray".to_owned())
                .w(px(TRAY_WIDTH))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .border_l_1()
                .border_color(theme::surface0())
                .bg(theme::mantle())
                .child(header)
                .child(list_box)
                .child(footer)
                .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tray_item<V: 'static>(
        &self,
        index: usize,
        comment: &DiffComment,
        cx: &mut Context<V>,
        access: fn(&mut V) -> &mut LocalDiffComments,
        layout_of: fn(&V) -> bool,
        emit: fn(&mut V, DiffCommentAction, &mut Context<V>),
        jump_to: fn(&mut V, String, DiffSide, usize, Option<String>, &mut Context<V>),
    ) -> AnyElement {
        let locked = self.in_flight.contains(&comment.id);
        let editing = !locked
            && matches!(
                &self.composer,
                Some(LocalComposer::Edit { comment_id, in_tray: true, .. }) if comment_id == &comment.id
            );
        let is_pending = comment.status == CommentStatus::Pending;
        let id = comment.id.clone();
        let jump_path = comment.file_path.clone();
        let jump_side = comment.side;
        let jump_line = comment.start_line;
        let jump_scope = comment.scope.clone();
        let scope_badge = comment.scope.as_deref().and_then(scope_display_label);
        let line_label = comment.line_label();

        let mut card = div()
            .id(SharedString::from(format!("tray-comment-{index}")))
            .debug_selector(move || format!("tray-comment-{index}"))
            .rounded_md()
            .border_1()
            .border_color(if editing { theme::blue() } else { theme::surface1() })
            .bg(theme::base())
            .flex()
            .flex_col()
            .overflow_hidden();

        let header = div()
            .id(SharedString::from(format!("tray-comment-jump-{index}")))
            .debug_selector(move || format!("tray-comment-jump-{index}"))
            .px_2p5()
            .py_1p5()
            .bg(theme::crust())
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .items_center()
            .gap_1p5()
            .cursor_pointer()
            .hover(|s| s.bg(theme::surface0()))
            .on_click(cx.listener(move |this, _, _, cx| {
                jump_to(this, jump_path.clone(), jump_side, jump_line, jump_scope.clone(), cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme::text())
                    .child(comment.file_path.clone()),
            )
            .child(
                div().flex_none().text_size(px(10.)).text_color(theme::subtext()).child(line_label),
            )
            .when_some(scope_badge, |bar, badge| {
                bar.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(10.))
                        .text_color(theme::subtext())
                        .child(badge),
                )
            })
            .when(comment.outdated && is_pending, |bar| {
                bar.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(10.))
                        .text_color(theme::yellow())
                        .child("Outdated"),
                )
            })
            .when_some(comment.sent_to.as_ref().filter(|_| !is_pending), |bar, to| {
                bar.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(10.))
                        .text_color(theme::green())
                        .child(format!("Sent · {to}")),
                )
            });

        card = card.child(header);

        if !comment.quoted_lines.is_empty() {
            let preview: String = comment
                .quoted_lines
                .iter()
                .take(2)
                .map(|l| format!("{}{}", l.kind.prefix(), l.text))
                .collect::<Vec<_>>()
                .join("\n");
            card = card.child(
                div()
                    .px_2p5()
                    .py_1()
                    .bg(theme::mantle())
                    .border_b_1()
                    .border_color(theme::surface0())
                    .font_family(crate::theme::mono_font())
                    .text_size(px(10.))
                    .text_color(theme::overlay())
                    .overflow_hidden()
                    .child(preview),
            );
        }

        if editing {
            let view_cancel = cx.weak_entity();
            let view_submit = cx.weak_entity();
            let composer = inline_composer_inner(
                format!("tray-edit-composer-{index}"),
                "Edit comment".to_owned(),
                None,
                &self.inline_textarea,
                "Save".to_owned(),
                false,
                move |_, cx| {
                    let _ = view_cancel.update(cx, |this, cx| {
                        let layout = layout_of(this);
                        access(this).close_composer(None, layout);
                        cx.notify();
                    });
                },
                move |window, cx| {
                    let _ = view_submit.update(cx, |this, cx| {
                        let layout = layout_of(this);
                        if let Some(action) =
                            access(this).submit_composer(None, None, layout, window, cx)
                        {
                            emit(this, action, cx);
                        }
                        cx.notify();
                    });
                },
            );
            card = card.child(div().p_2().child(composer));
        } else {
            let edit_id = id.clone();
            let delete_id = id;
            card = card
                .child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .text_size(px(12.))
                        .text_color(theme::text())
                        .child(comment.body.clone()),
                )
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .border_t_1()
                        .border_color(theme::surface0())
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1()
                        .when(is_pending, |row| {
                            row.child(
                                Button::new(SharedString::from(format!("tray-edit-{index}")))
                                    .ghost()
                                    .xsmall()
                                    .label("Edit")
                                    .disabled(locked)
                                    .debug_selector(move || format!("tray-edit-{index}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let layout = layout_of(this);
                                        access(this).start_edit(
                                            None,
                                            layout,
                                            edit_id.clone(),
                                            None,
                                            window,
                                            cx,
                                        );
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!("tray-delete-{index}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Trash)
                                .tooltip("Delete comment")
                                .disabled(locked)
                                .debug_selector(move || format!("tray-delete-{index}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    emit(
                                        this,
                                        DiffCommentAction::Delete { id: delete_id.clone() },
                                        cx,
                                    );
                                })),
                        ),
                );
        }

        card.into_any_element()
    }
}

// --- Virtualized diff row rendering for local comments ---

struct LocalRenderCtx<V: 'static> {
    file_path: Rc<str>,
    scope: Rc<str>,
    comments: Arc<Vec<DiffComment>>,
    in_flight: Rc<HashSet<String>>,
    placed: Rc<PlacedComments>,
    composer: Option<LocalComposer>,
    textarea: Entity<TextareaState>,
    h_scroll: f32,
    hunks: Option<HunkUiBridge<V>>,
    view: gpui_kit::WeakEntity<V>,
    access: fn(&mut V) -> &mut LocalDiffComments,
    diff_of: fn(&V) -> Option<&ShownDiff>,
    layout_of: fn(&V) -> bool,
    emit: fn(&mut V, DiffCommentAction, &mut Context<V>),
}

/// Render a full-width hunk header bar with GPUI Kit buttons for staging,
/// unstaging, or discarding the hunk (and selected lines when any are selected
/// inside this hunk).
fn render_hunk_header_bar<V: 'static>(
    hunk_index: usize,
    bridge: &HunkUiBridge<V>,
    ctx: &LocalRenderCtx<V>,
) -> AnyElement {
    let label = bridge
        .hunks
        .get(hunk_index)
        .map(PatchHunk::header_label)
        .unwrap_or_else(|| format!("Hunk {}", hunk_index + 1));
    let is_content = bridge.hunks.get(hunk_index).is_some_and(PatchHunk::is_content);
    let is_active = bridge.active_hunk == hunk_index;
    let selected_count = if is_active && is_content { bridge.selected_lines.len() } else { 0 };
    let busy = bridge.busy;
    let on_action = bridge.on_action;
    let on_select_hunk = bridge.on_select_hunk;

    let make_btn = |id: String,
                    text: String,
                    tooltip: &'static str,
                    selected_only: bool,
                    action: HunkAction,
                    primary: bool,
                    danger: bool| {
        let selector = id.clone();
        let view = ctx.view.clone();
        let btn = Button::new(SharedString::from(id))
            .xsmall()
            .label(text)
            .tooltip(tooltip)
            .disabled(busy)
            .debug_selector(move || selector.clone())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let _ = view.update(cx, |this, cx| {
                    on_action(this, hunk_index, selected_only, action, window, cx);
                });
            });
        let btn = if primary { btn.primary() } else { btn.ghost() };
        if danger { btn.text_color(theme::red()) } else { btn }
    };

    let mut actions = div().flex_none().flex().items_center().gap_1();
    if bridge.staged {
        if selected_count > 0 {
            let line_label = if selected_count == 1 {
                "Unstage Selected Line".to_owned()
            } else {
                format!("Unstage Selected Lines ({selected_count})")
            };
            actions = actions.child(make_btn(
                format!("hunk-unstage-lines-{hunk_index}"),
                line_label,
                tempest_core::keystroke::shortcut_label("Unstage Selected Lines (⌘⌥⇧U)"),
                true,
                HunkAction::Unstage,
                true,
                false,
            ));
        }
        actions = actions.child(make_btn(
            format!("hunk-unstage-{hunk_index}"),
            "Unstage Hunk".to_owned(),
            tempest_core::keystroke::shortcut_label("Unstage Hunk (⌘⌥U)"),
            false,
            HunkAction::Unstage,
            false,
            false,
        ));
    } else {
        if selected_count > 0 {
            let stage_label = if selected_count == 1 {
                "Stage Selected Line".to_owned()
            } else {
                format!("Stage Selected Lines ({selected_count})")
            };
            let discard_label = if selected_count == 1 {
                "Discard Selected Line".to_owned()
            } else {
                format!("Discard Selected Lines ({selected_count})")
            };
            actions = actions
                .child(make_btn(
                    format!("hunk-stage-lines-{hunk_index}"),
                    stage_label,
                    tempest_core::keystroke::shortcut_label("Stage Selected Lines (⌘⌥⇧S)"),
                    true,
                    HunkAction::Stage,
                    true,
                    false,
                ))
                .child(make_btn(
                    format!("hunk-discard-lines-{hunk_index}"),
                    discard_label,
                    tempest_core::keystroke::shortcut_label("Discard Selected Lines (⌘⌥⇧⌫)"),
                    true,
                    HunkAction::Discard,
                    false,
                    true,
                ));
        }
        actions = actions
            .child(make_btn(
                format!("hunk-stage-{hunk_index}"),
                "Stage Hunk".to_owned(),
                tempest_core::keystroke::shortcut_label("Stage Hunk (⌘⌥S)"),
                false,
                HunkAction::Stage,
                false,
                false,
            ))
            .child(make_btn(
                format!("hunk-discard-{hunk_index}"),
                "Discard Hunk".to_owned(),
                tempest_core::keystroke::shortcut_label("Discard Hunk (⌘⌥⌫)"),
                false,
                HunkAction::Discard,
                false,
                true,
            ));
    }

    let view_select = ctx.view.clone();
    let header_id = format!("hunk-header-{hunk_index}");
    let header_selector = header_id.clone();
    div()
        .id(SharedString::from(header_id))
        .debug_selector(move || header_selector.clone())
        .w_full()
        .h(px(26.))
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .bg(theme::surface0())
        .border_y_1()
        .border_color(theme::surface1())
        .when(is_active, |bar| bar.border_l_2().border_color(theme::blue()))
        .cursor_pointer()
        .on_click(move |_, _, cx| {
            let _ = view_select.update(cx, |this, cx| {
                on_select_hunk(this, hunk_index, cx);
            });
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(crate::theme::mono_font())
                .text_size(px(11.))
                .text_color(if is_active { theme::text() } else { theme::subtext() })
                .child(label),
        )
        .child(actions)
        .into_any_element()
}

fn composer_range_for_file(
    composer: &Option<LocalComposer>,
    file_path: &str,
    scope: &str,
) -> Option<(DiffSide, usize, usize)> {
    match composer {
        Some(LocalComposer::New {
            file_path: path,
            side,
            start_line,
            end_line,
            scope: draft_scope,
            ..
        }) if path == file_path && draft_scope == scope => Some((*side, *start_line, *end_line)),
        _ => None,
    }
}

fn render_unplaced_local_comments<V: 'static>(ctx: &LocalRenderCtx<V>) -> AnyElement {
    if ctx.placed.unplaced.is_empty() {
        return div().into_any_element();
    }
    let mut banner = unplaced_banner("Outdated or off-diff comments");
    for &comment_index in &ctx.placed.unplaced {
        banner = banner.child(render_local_comment_card(comment_index, 0, true, ctx));
    }
    banner.into_any_element()
}

fn make_local_gutter_button<V: 'static>(
    id: String,
    side: DiffSide,
    line: usize,
    active: bool,
    in_range: bool,
    ctx: &LocalRenderCtx<V>,
) -> AnyElement {
    let view_click = ctx.view.clone();
    let view_down = ctx.view.clone();
    let view_move = ctx.view.clone();
    let scope_click = ctx.scope.clone();
    let scope_down = ctx.scope.clone();
    let access = ctx.access;
    let diff_of = ctx.diff_of;
    let layout_of = ctx.layout_of;

    gutter_add_button(id, active, in_range)
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            let scope = scope_down.clone();
            let _ = view_down.update(cx, |this, cx| {
                if let Some(shown) = diff_of(this).cloned() {
                    access(this).start_gutter_drag(&shown, &scope, side, line);
                    cx.notify();
                }
            });
        })
        .on_mouse_move(move |event: &MouseMoveEvent, window, cx| {
            if event.pressed_button != Some(MouseButton::Left) {
                return;
            }
            let _ = view_move.update(cx, |this, cx| {
                let layout = layout_of(this);
                if let Some(shown) = diff_of(this).cloned()
                    && access(this).move_gutter_drag(&shown, layout, side, line, window, cx)
                {
                    cx.notify();
                }
            });
        })
        .on_click(move |event: &ClickEvent, window, cx| {
            let scope = scope_click.clone();
            let shift = event.modifiers().shift;
            let _ = view_click.update(cx, |this, cx| {
                let layout = layout_of(this);
                if let Some(shown) = diff_of(this).cloned() {
                    access(this).drag_anchor = None;
                    access(this)
                        .click_gutter(&shown, &scope, layout, side, line, shift, window, cx);
                    cx.notify();
                }
            });
        })
        .into_any_element()
}

fn render_local_unified_item<V: 'static>(
    item_index: usize,
    row_index: usize,
    row: &crate::diff_render::PreparedRow,
    ctx: &LocalRenderCtx<V>,
) -> AnyElement {
    let row_meta = ctx.hunks.as_ref().and_then(|h| h.row_meta.get(row_index).copied());
    if let (Some(bridge), Some(PatchRowMeta::HunkHeader { hunk_index })) = (&ctx.hunks, row_meta) {
        return render_hunk_header_bar(hunk_index, bridge, ctx);
    }
    let leading_header = match (&ctx.hunks, row_meta) {
        (Some(bridge), Some(PatchRowMeta::Line { header_before: Some(hunk_index), .. })) => {
            Some(render_hunk_header_bar(hunk_index, bridge, ctx))
        }
        _ => None,
    };
    let line_selected = match (&ctx.hunks, row_meta) {
        (
            Some(bridge),
            Some(PatchRowMeta::Line { hunk_index, line_index, selectable: true, .. }),
        ) => bridge.active_hunk == hunk_index && bridge.selected_lines.contains(&line_index),
        _ => false,
    };

    let target = review::comment_target_for_line(row.kind, row.old_line, row.new_line)
        .map(|(side, line)| (side, line as usize));
    let active_range = composer_range_for_file(&ctx.composer, &ctx.file_path, &ctx.scope);
    // Resolve open composers and range highlights against both old/new line
    // numbers independently of the unified gutter's default side so switching
    // from Split (LEFT on a context row) to Unified never hides an active draft.
    let line_for_side = |side: DiffSide| -> Option<usize> {
        match side {
            DiffSide::Left if row.kind != RowKind::Added => row.old_line,
            DiffSide::Right if row.kind != RowKind::Removed => row.new_line,
            _ => None,
        }
    };
    let in_composer_range = active_range.is_some_and(|(c_side, start, end)| {
        line_for_side(c_side).is_some_and(|line| line >= start && line <= end)
    });
    let composer_here = active_range.and_then(|(c_side, start, end)| {
        (line_for_side(c_side) == Some(end)).then_some((c_side, start, end))
    });
    let is_highlighted = in_composer_range
        || ctx.placed.highlighted.contains(&(row_index, DiffSide::Left))
        || ctx.placed.highlighted.contains(&(row_index, DiffSide::Right));

    let gutter = match target {
        Some((side, line)) => make_local_gutter_button(
            format!("local-add-{row_index}-{}", side.as_str()),
            side,
            line,
            composer_here.is_some(),
            in_composer_range,
            ctx,
        ),
        None => gutter_spacer(row.kind == RowKind::Gap).into_any_element(),
    };

    let content: AnyElement = match (&ctx.hunks, row_meta) {
        (Some(bridge), Some(PatchRowMeta::Line { hunk_index, line_index, selectable, .. })) => {
            let view = ctx.view.clone();
            let on_click = bridge.on_click_unified_line;
            let row_id = format!("hunk-line-{hunk_index}-{line_index}");
            let selector = row_id.clone();
            div()
                .id(SharedString::from(row_id))
                .debug_selector(move || selector.clone())
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .font_family(crate::theme::mono_font())
                .when(selectable, |el| el.cursor_pointer())
                .when(line_selected, |el| {
                    el.bg(theme::blue().opacity(0.18)).border_l_2().border_color(theme::blue())
                })
                .on_click(move |event: &ClickEvent, _, cx| {
                    let shift = event.modifiers().shift;
                    let platform = event.modifiers().platform || event.modifiers().control;
                    let _ = view.update(cx, |this, cx| {
                        on_click(this, hunk_index, line_index, selectable, shift, platform, cx);
                    });
                })
                .child(unified_row(row, ctx.h_scroll))
                .into_any_element()
        }
        _ => div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .font_family(crate::theme::mono_font())
            .child(unified_row(row, ctx.h_scroll))
            .into_any_element(),
    };

    let line_bar = div()
        .w_full()
        .flex()
        .items_center()
        .when(is_highlighted, |bar| {
            bar.bg(theme::blue().opacity(0.08)).border_l_2().border_color(theme::blue())
        })
        .child(gutter)
        .child(content);

    let attached = ctx.placed.by_row.get(&row_index);
    if leading_header.is_none() && attached.is_none() && composer_here.is_none() {
        return line_bar.into_any_element();
    }
    let mut column = div().w_full().flex().flex_col();
    if let Some(header) = leading_header {
        column = column.child(header);
    }
    column = column.child(line_bar);
    if let Some(indices) = attached {
        for &comment_index in indices {
            column = column.child(render_local_comment_card(comment_index, item_index, false, ctx));
        }
    }
    if let Some((side, start, end)) = composer_here {
        column = column.child(render_local_new_composer(row_index, side, start, end, ctx));
    }
    column.into_any_element()
}

fn render_local_split_item<V: 'static>(
    item_index: usize,
    row_index: usize,
    pair: &(Option<crate::diff_render::PreparedRow>, Option<crate::diff_render::PreparedRow>),
    ctx: &LocalRenderCtx<V>,
) -> AnyElement {
    let split_meta = ctx.hunks.as_ref().and_then(|h| h.split_meta.get(row_index).copied());
    if let (Some(bridge), Some(SplitRowMeta::HunkHeader { hunk_index })) = (&ctx.hunks, split_meta)
    {
        return render_hunk_header_bar(hunk_index, bridge, ctx);
    }
    let leading_header = match (&ctx.hunks, split_meta) {
        (Some(bridge), Some(SplitRowMeta::Pair { header_before: Some(hunk_index), .. })) => {
            Some(render_hunk_header_bar(hunk_index, bridge, ctx))
        }
        _ => None,
    };

    let left_line =
        pair.0.as_ref().filter(|row| row.kind != RowKind::Gap).and_then(|row| row.old_line);
    let right_line =
        pair.1.as_ref().filter(|row| row.kind != RowKind::Gap).and_then(|row| row.new_line);
    let is_gap = pair.0.as_ref().is_some_and(|row| row.kind == RowKind::Gap);
    let active_range = composer_range_for_file(&ctx.composer, &ctx.file_path, &ctx.scope);

    let left_in_range = matches!(
        (left_line, active_range),
        (Some(line), Some((DiffSide::Left, start, end))) if line >= start && line <= end
    );
    let right_in_range = matches!(
        (right_line, active_range),
        (Some(line), Some((DiffSide::Right, start, end))) if line >= start && line <= end
    );
    let left_composer = match (left_line, active_range) {
        (Some(line), Some((DiffSide::Left, start, end))) if line == end => {
            Some((DiffSide::Left, start, end))
        }
        _ => None,
    };
    let right_composer = match (right_line, active_range) {
        (Some(line), Some((DiffSide::Right, start, end))) if line == end => {
            Some((DiffSide::Right, start, end))
        }
        _ => None,
    };
    let is_highlighted = left_in_range
        || right_in_range
        || ctx.placed.highlighted.contains(&(row_index, DiffSide::Left))
        || ctx.placed.highlighted.contains(&(row_index, DiffSide::Right));

    let left_gutter = match left_line {
        Some(line) => make_local_gutter_button(
            format!("local-add-{row_index}-LEFT"),
            DiffSide::Left,
            line,
            left_composer.is_some(),
            left_in_range,
            ctx,
        ),
        None => gutter_spacer(is_gap).into_any_element(),
    };
    let right_gutter = match right_line {
        Some(line) => make_local_gutter_button(
            format!("local-add-{row_index}-RIGHT"),
            DiffSide::Right,
            line,
            right_composer.is_some(),
            right_in_range,
            ctx,
        ),
        None => gutter_spacer(is_gap).into_any_element(),
    };

    let middle: AnyElement = match (&ctx.hunks, split_meta) {
        (
            Some(bridge),
            Some(SplitRowMeta::Pair { hunk_index, left_line: l_meta, right_line: r_meta, .. }),
        ) => {
            let left_selected = bridge.active_hunk == hunk_index
                && l_meta.is_some_and(|(idx, sel)| sel && bridge.selected_lines.contains(&idx));
            let right_selected = bridge.active_hunk == hunk_index
                && r_meta.is_some_and(|(idx, sel)| sel && bridge.selected_lines.contains(&idx));
            let on_click = bridge.on_click_split_line;
            let view_left = ctx.view.clone();
            let view_right = ctx.view.clone();
            let left_id = format!("hunk-split-left-{hunk_index}-{row_index}");
            let left_sel = left_id.clone();
            let right_id = format!("hunk-split-right-{hunk_index}-{row_index}");
            let right_sel = right_id.clone();
            div()
                .flex_1()
                .min_w_0()
                .h(px(18.))
                .flex()
                .overflow_hidden()
                .font_family(crate::theme::mono_font())
                .text_size(px(12.))
                .child(
                    div()
                        .id(SharedString::from(left_id))
                        .debug_selector(move || left_sel.clone())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .overflow_hidden()
                        .when(l_meta.is_some_and(|(_, sel)| sel), |el| el.cursor_pointer())
                        .when(left_selected, |el| {
                            el.bg(theme::blue().opacity(0.18))
                                .border_l_2()
                                .border_color(theme::blue())
                        })
                        .on_click(move |event: &ClickEvent, _, cx| {
                            let shift = event.modifiers().shift;
                            let platform = event.modifiers().platform || event.modifiers().control;
                            let _ = view_left.update(cx, |this, cx| {
                                on_click(
                                    this,
                                    hunk_index,
                                    row_index,
                                    DiffSide::Left,
                                    l_meta,
                                    shift,
                                    platform,
                                    cx,
                                );
                            });
                        })
                        .child(split_row_side(&pair.0, true, ctx.h_scroll)),
                )
                .child(div().w(px(1.)).h_full().flex_none().bg(theme::surface0()))
                .child(
                    div()
                        .id(SharedString::from(right_id))
                        .debug_selector(move || right_sel.clone())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .overflow_hidden()
                        .when(r_meta.is_some_and(|(_, sel)| sel), |el| el.cursor_pointer())
                        .when(right_selected, |el| {
                            el.bg(theme::blue().opacity(0.18))
                                .border_l_2()
                                .border_color(theme::blue())
                        })
                        .on_click(move |event: &ClickEvent, _, cx| {
                            let shift = event.modifiers().shift;
                            let platform = event.modifiers().platform || event.modifiers().control;
                            let _ = view_right.update(cx, |this, cx| {
                                on_click(
                                    this,
                                    hunk_index,
                                    row_index,
                                    DiffSide::Right,
                                    r_meta,
                                    shift,
                                    platform,
                                    cx,
                                );
                            });
                        })
                        .child(split_row_side(&pair.1, false, ctx.h_scroll)),
                )
                .into_any_element()
        }
        _ => div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .font_family(crate::theme::mono_font())
            .child(split_row(pair, ctx.h_scroll))
            .into_any_element(),
    };

    let line_bar = div()
        .w_full()
        .flex()
        .items_center()
        .when(is_highlighted, |bar| bar.bg(theme::blue().opacity(0.08)))
        .child(left_gutter)
        .child(middle)
        .child(right_gutter);

    let attached = ctx.placed.by_row.get(&row_index);
    let composer_here = left_composer.or(right_composer);
    if leading_header.is_none() && attached.is_none() && composer_here.is_none() {
        return line_bar.into_any_element();
    }
    let mut column = div().w_full().flex().flex_col();
    if let Some(header) = leading_header {
        column = column.child(header);
    }
    column = column.child(line_bar);
    if let Some(indices) = attached {
        for &comment_index in indices {
            column = column.child(render_local_comment_card(comment_index, item_index, false, ctx));
        }
    }
    if let Some((side, start, end)) = composer_here {
        column = column.child(render_local_new_composer(row_index, side, start, end, ctx));
    }
    column.into_any_element()
}

fn render_local_new_composer<V: 'static>(
    row_index: usize,
    side: DiffSide,
    start_line: usize,
    end_line: usize,
    ctx: &LocalRenderCtx<V>,
) -> AnyElement {
    let heading = format!("Comment on {}", format_line_range(side, start_line, end_line, false));
    let hint = (start_line == end_line)
        .then(|| {
            tempest_core::keystroke::shortcut_label(
                "Shift+click or drag + for a line range · ⌘⏎ to save",
            )
            .to_owned()
        })
        .or_else(|| {
            Some(tempest_core::keystroke::shortcut_label("⌘⏎ to save · Esc to cancel").to_owned())
        });
    let view_cancel = ctx.view.clone();
    let view_submit = ctx.view.clone();
    let access = ctx.access;
    let diff_of = ctx.diff_of;
    let layout_of = ctx.layout_of;
    let emit = ctx.emit;

    let scope_submit = ctx.scope.clone();
    inline_composer_outer(inline_composer_inner(
        format!("local-composer-{row_index}-{}", side.as_str()),
        heading,
        hint,
        &ctx.textarea,
        "Add Comment".to_owned(),
        false,
        move |_, cx| {
            let _ = view_cancel.update(cx, |this, cx| {
                let layout = layout_of(this);
                let shown = diff_of(this).cloned();
                access(this).close_composer(shown.as_ref(), layout);
                cx.notify();
            });
        },
        move |window, cx| {
            let scope = scope_submit.clone();
            let _ = view_submit.update(cx, |this, cx| {
                let layout = layout_of(this);
                let shown = diff_of(this).cloned();
                if let Some(action) =
                    access(this).submit_composer(shown.as_ref(), Some(&scope), layout, window, cx)
                {
                    emit(this, action, cx);
                }
                cx.notify();
            });
        },
    ))
}

fn render_local_comment_card<V: 'static>(
    comment_index: usize,
    item_index: usize,
    show_quoted: bool,
    ctx: &LocalRenderCtx<V>,
) -> AnyElement {
    let Some(comment) = ctx.comments.get(comment_index) else {
        return div().into_any_element();
    };
    let locked = ctx.in_flight.contains(&comment.id);
    let editing = !locked
        && matches!(
            &ctx.composer,
            Some(LocalComposer::Edit { comment_id, in_tray: false, .. }) if comment_id == &comment.id
        );
    let border = if editing {
        theme::blue()
    } else if comment.outdated {
        theme::yellow().opacity(0.6)
    } else {
        theme::surface1()
    };
    let mut card = comment_card_frame(format!("local-comment-{comment_index}"), border);

    let view_edit = ctx.view.clone();
    let view_delete = ctx.view.clone();
    let edit_id = comment.id.clone();
    let delete_id = comment.id.clone();
    let access = ctx.access;
    let diff_of = ctx.diff_of;
    let layout_of = ctx.layout_of;
    let emit = ctx.emit;

    let is_legacy_session = show_quoted
        && comment.scope.as_deref() == Some("session")
        && ctx.scope.starts_with("session:");
    let view_rebind = ctx.view.clone();
    let rebind_id = comment.id.clone();
    let rebind_scope = ctx.scope.clone();

    let header = div()
        .px_3()
        .py_1()
        .flex()
        .items_center()
        .gap_2()
        .border_b_1()
        .border_color(theme::surface0())
        .bg(theme::crust())
        .text_size(px(11.))
        .child(div().text_color(theme::subtext()).child(comment.line_label()))
        .when(is_legacy_session, |bar| {
            bar.child(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(theme::surface0())
                    .text_color(theme::subtext())
                    .child("Legacy session"),
            )
        })
        .when(comment.outdated, |bar| {
            bar.child(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(theme::surface0())
                    .text_color(theme::yellow())
                    .child("Outdated"),
            )
        })
        .child(
            div()
                .px_1()
                .rounded_sm()
                .bg(theme::surface0())
                .text_color(theme::blue())
                .child("Pending"),
        )
        .child(div().flex_1())
        .when(is_legacy_session && !editing, |bar| {
            bar.child(
                Button::new(SharedString::from(format!("local-comment-rebind-{comment_index}")))
                    .ghost()
                    .xsmall()
                    .label("Bind to this session")
                    .disabled(locked)
                    .debug_selector(move || format!("local-comment-rebind-{comment_index}"))
                    .on_click(move |_, _, cx| {
                        let id = rebind_id.clone();
                        let scope = rebind_scope.to_string();
                        let _ = view_rebind.update(cx, |this, cx| {
                            emit(this, DiffCommentAction::RebindScope { id, scope }, cx);
                        });
                    }),
            )
        })
        .when(!editing, |bar| {
            bar.child(
                Button::new(SharedString::from(format!("local-comment-edit-{comment_index}")))
                    .ghost()
                    .xsmall()
                    .label("Edit")
                    .disabled(locked)
                    .debug_selector(move || format!("local-comment-edit-{comment_index}"))
                    .on_click(move |_, window, cx| {
                        let id = edit_id.clone();
                        let _ = view_edit.update(cx, |this, cx| {
                            let layout = layout_of(this);
                            let shown = diff_of(this).cloned();
                            access(this).start_edit(
                                shown.as_ref(),
                                layout,
                                id,
                                Some(item_index),
                                window,
                                cx,
                            );
                            cx.notify();
                        });
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("local-comment-delete-{comment_index}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Trash)
                    .tooltip("Delete comment")
                    .disabled(locked)
                    .debug_selector(move || format!("local-comment-delete-{comment_index}"))
                    .on_click(move |_, _, cx| {
                        let id = delete_id.clone();
                        let _ = view_delete.update(cx, |this, cx| {
                            emit(this, DiffCommentAction::Delete { id }, cx);
                        });
                    }),
            )
        });
    card = card.child(header);

    if show_quoted && !comment.quoted_lines.is_empty() {
        let snippet: String = comment
            .quoted_lines
            .iter()
            .take(4)
            .map(|l| format!("{}{}", l.kind.prefix(), l.text))
            .collect::<Vec<_>>()
            .join("\n");
        card = card.child(
            div()
                .px_3()
                .py_1()
                .bg(theme::base())
                .border_b_1()
                .border_color(theme::surface0())
                .font_family(crate::theme::mono_font())
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(snippet),
        );
    }

    if editing {
        let view_cancel = ctx.view.clone();
        let view_submit = ctx.view.clone();
        card = card.child(div().p_2().child(inline_composer_inner(
            format!("local-edit-composer-{comment_index}"),
            format!(
                "Edit comment on {}",
                format_line_range(comment.side, comment.start_line, comment.end_line, false)
            ),
            Some(tempest_core::keystroke::shortcut_label("⌘⏎ to save · Esc to cancel").to_owned()),
            &ctx.textarea,
            "Save".to_owned(),
            false,
            move |_, cx| {
                let _ = view_cancel.update(cx, |this, cx| {
                    let layout = layout_of(this);
                    let shown = diff_of(this).cloned();
                    access(this).close_composer(shown.as_ref(), layout);
                    cx.notify();
                });
            },
            move |window, cx| {
                let _ = view_submit.update(cx, |this, cx| {
                    let layout = layout_of(this);
                    let shown = diff_of(this).cloned();
                    if let Some(action) =
                        access(this).submit_composer(shown.as_ref(), None, layout, window, cx)
                    {
                        emit(this, action, cx);
                    }
                    cx.notify();
                });
            },
        )));
    } else {
        card = card.child(
            div()
                .px_3()
                .py_2()
                .text_size(px(12.))
                .text_color(theme::text())
                .child(comment.body.clone()),
        );
    }

    card.into_any_element()
}

// --- Shared "This Session" scope loader (for GitView and JjView) ---

/// Maximum bytes read from disk or baseline for a session diff (2 MiB).
pub use tempest_host_fs::checked_diff::MAX_SESSION_DIFF_BYTES;

/// Shared handles for computing the "This Session" diff scope from
/// `tempest-history::insights` off the main thread.
#[derive(Clone)]
pub struct SessionScopeSource {
    pub history: History,
    pub service: Arc<Mutex<Service>>,
    pub config: AppConfig,
}

/// Diff loaded for a file in the "This Session" scope, carrying baseline
/// provenance when the baseline fell back to the last commit.
pub struct SessionFileDiff {
    pub diff: FileDiff,
    pub baseline_note: Option<String>,
}

fn agent_kind_slug(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Pi => "pi",
        AgentKind::Antigravity => "antigravity",
        AgentKind::Vibe => "vibe",
    }
}

fn parse_agent_kind_slug(slug: &str) -> Option<AgentKind> {
    match slug {
        "claude" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "pi" => Some(AgentKind::Pi),
        "antigravity" => Some(AgentKind::Antigravity),
        "vibe" => Some(AgentKind::Vibe),
        _ => None,
    }
}

/// Canonical persisted scope key for a session diff, identifying the agent
/// provider and session ID when known so two sessions never collide.
pub fn session_scope_key(request: Option<&Request>) -> String {
    match request.and_then(|req| Some((req.agent_kind?, req.session_id.as_deref()?))) {
        Some((kind, id)) if !id.is_empty() => format!("session:{}:{id}", agent_kind_slug(kind)),
        _ => "session".to_owned(),
    }
}

/// Parse a `session:<agent>:<id>` scope key back into an insights [`Request`].
pub fn parse_session_scope_key(worktree: &str, scope: &str) -> Option<Request> {
    let rest = scope.strip_prefix("session:")?;
    let (kind_slug, session_id) = rest.split_once(':')?;
    let agent_kind = parse_agent_kind_slug(kind_slug)?;
    if session_id.is_empty() {
        return None;
    }
    Some(Request {
        workspace_path: worktree.to_owned(),
        agent_kind: Some(agent_kind),
        session_id: Some(session_id.to_owned()),
    })
}

/// Validate that `rel_path` contains only normal relative path components and
/// resolves strictly inside `canonical_worktree`.
///
/// Returns `Ok((joined_path, Some(canonical_file)))` when the target exists as
/// a regular file inside the worktree, `Ok((joined_path, None))` when the
/// target is confirmed absent (`NotFound`) under a contained ancestor, or
/// `Err(reason)` if the path escapes the worktree, crosses an external symlink,
/// is a non-regular file, or cannot be inspected.
fn check_contained_list_path(
    worktree: &Path,
    canonical_worktree: &Path,
    rel_path: &str,
) -> Result<bool, String> {
    if rel_path.is_empty() {
        return Err("Invalid empty path.".to_owned());
    }
    let rel = Path::new(rel_path);
    let mut has_component = false;
    for component in rel.components() {
        match component {
            Component::Normal(_) => has_component = true,
            _ => return Err("Path escapes the worktree.".to_owned()),
        }
    }
    if !has_component {
        return Err("Invalid empty path.".to_owned());
    }
    let candidate = worktree.join(rel);
    match std::fs::symlink_metadata(&candidate) {
        Ok(_) => {
            let resolved = std::fs::canonicalize(&candidate)
                .map_err(|e| format!("Could not resolve file path: {e}"))?;
            if !resolved.starts_with(canonical_worktree) || resolved == canonical_worktree {
                return Err("File resolves outside the worktree.".to_owned());
            }
            let meta =
                std::fs::metadata(&resolved).map_err(|e| format!("Could not inspect file: {e}"))?;
            if !meta.is_file() {
                return Err("Cannot diff a non-regular file.".to_owned());
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut ancestor = candidate.parent();
            while let Some(dir) = ancestor {
                if dir.exists() {
                    let resolved_dir = std::fs::canonicalize(dir)
                        .map_err(|e| format!("Could not resolve parent directory: {e}"))?;
                    if !resolved_dir.starts_with(canonical_worktree) {
                        return Err("Path resolves outside the worktree.".to_owned());
                    }
                    break;
                }
                ancestor = dir.parent();
            }
            Ok(false)
        }
        Err(err) => Err(format!("Could not inspect file: {err}")),
    }
}

/// List the files changed by the agent session described by `request`,
/// relative to `worktree`. Runs off the main thread.
pub fn load_session_files(
    source: &SessionScopeSource,
    request: &Request,
    worktree: &str,
) -> (Vec<ScopedFile>, String) {
    if request.agent_kind.is_none() || request.session_id.is_none() {
        return (Vec::new(), "No active agent session".to_owned());
    }
    let worktree_path = Path::new(worktree);
    let Ok(canonical_worktree) = std::fs::canonicalize(worktree_path) else {
        return (Vec::new(), "Worktree path is unavailable".to_owned());
    };
    let insights = source.service.lock().insights(source.history.aggregator(), request);
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for changed in &insights.files {
        let changed_path = Path::new(&changed.path);
        // Reject lexical parent traversals before prefix stripping so paths like
        // `<worktree>/sub/../../etc/passwd` can never pass.
        if changed_path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            continue;
        }
        let rel = changed_path
            .strip_prefix(worktree_path)
            .or_else(|_| changed_path.strip_prefix(&canonical_worktree))
            .ok();
        let Some(rel) = rel else {
            continue;
        };
        let rel_str = rel.to_string_lossy().into_owned();
        if rel_str.is_empty() || !seen.insert(rel_str.clone()) {
            continue;
        }
        let Ok(exists) = check_contained_list_path(worktree_path, &canonical_worktree, &rel_str)
        else {
            continue;
        };
        let change_type = if exists { ChangeType::Modified } else { ChangeType::Deleted };
        files.push(ScopedFile { path: rel_str, old_path: None, change_type });
    }
    let count = files.len();
    let summary = if count == 0 {
        "No files edited in this session".to_owned()
    } else {
        format!("{count} file{} changed in this session", if count == 1 { "" } else { "s" })
    };
    (files, summary)
}

/// Build a [`SessionFileDiff`] comparing a file's session-start baseline (from
/// `tempest-history::insights::service::Service::file_baseline_bounded`) to its
/// current contents on disk. Runs off the main thread.
pub fn load_session_file_diff(
    source: &SessionScopeSource,
    request: &Request,
    worktree: &str,
    rel_path: &str,
) -> Result<SessionFileDiff, String> {
    if request.agent_kind.is_none() || request.session_id.is_none() {
        return Err("No active agent session for this diff.".to_owned());
    }
    let worktree_path = Path::new(worktree);
    let canonical_worktree = std::fs::canonicalize(worktree_path)
        .map_err(|e| format!("Worktree path is unavailable: {e}"))?;
    let modified_content =
        match read_contained_regular_file(worktree_path, rel_path, MAX_SESSION_DIFF_BYTES)? {
            ContainedFileRead::Contents(text) => text,
            ContainedFileRead::NotFound => String::new(),
        };

    let raw_abs = worktree_path.join(rel_path).to_string_lossy().into_owned();
    let resolver = PathResolver::default();
    let mut baseline = source.service.lock().file_baseline_bounded(
        source.history.aggregator(),
        request,
        &raw_abs,
        Some(&modified_content),
        MAX_SESSION_DIFF_BYTES,
        &source.config,
        &resolver,
    );
    if matches!(baseline, BoundedBaseline::Unknown) {
        let canonical_abs = canonical_worktree.join(rel_path).to_string_lossy().into_owned();
        if canonical_abs != raw_abs {
            baseline = source.service.lock().file_baseline_bounded(
                source.history.aggregator(),
                request,
                &canonical_abs,
                Some(&modified_content),
                MAX_SESSION_DIFF_BYTES,
                &source.config,
                &resolver,
            );
        }
    }
    let (original_content, baseline_note) = match baseline {
        BoundedBaseline::SessionStart(text) => (text, None),
        BoundedBaseline::Commit(text) => (
            text,
            Some("Compared against last commit (session-start baseline unavailable)".to_owned()),
        ),
        BoundedBaseline::Unknown => {
            return Err(
                "Session baseline is unavailable for this file (cannot compute session diff)."
                    .to_owned(),
            );
        }
        BoundedBaseline::Unavailable(reason) => return Err(reason),
    };

    Ok(SessionFileDiff {
        diff: FileDiff {
            file_path: rel_path.to_owned(),
            original_content,
            modified_content,
            language: tempest_core::files::infer_language(rel_path),
        },
        baseline_note,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use serde_json::json;
    use tempest_core::agents::claude_project_dir_name;
    use tempest_history::Aggregator;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git failed");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn make_session_source(
        claude_dir: &Path,
        worktree: &Path,
        session_id: &str,
        lines: &[serde_json::Value],
    ) -> (SessionScopeSource, Request) {
        let project =
            claude_dir.join("projects").join(claude_project_dir_name(&worktree.to_string_lossy()));
        std::fs::create_dir_all(&project).unwrap();
        let body: String =
            lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n");
        std::fs::write(project.join(format!("{session_id}.jsonl")), format!("{body}\n")).unwrap();
        let history = History::from(Aggregator::default());
        let source = SessionScopeSource {
            history,
            service: Arc::new(Mutex::new(Service::new(
                claude_dir.to_path_buf(),
                claude_dir.join("codex"),
                claude_dir.join("agy"),
            ))),
            config: AppConfig::default(),
        };
        let req = Request {
            workspace_path: worktree.to_string_lossy().into_owned(),
            agent_kind: Some(AgentKind::Claude),
            session_id: Some(session_id.to_owned()),
        };
        (source, req)
    }

    #[test]
    fn session_files_rejects_external_symlinks_parent_components_and_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("repo");
        let outside = dir.path().join("outside");
        let claude_dir = dir.path().join("claude");
        std::fs::create_dir_all(worktree.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "TOP SECRET\n").unwrap();
        std::os::unix::fs::symlink(&secret, worktree.join("escape.txt")).unwrap();
        std::fs::write(worktree.join("good.txt"), "after\n").unwrap();

        let wt_str = worktree.to_string_lossy().into_owned();
        let good_abs = worktree.join("good.txt").to_string_lossy().into_owned();
        let escape_abs = worktree.join("escape.txt").to_string_lossy().into_owned();
        let traversal_abs = format!("{wt_str}/sub/../../outside/secret.txt");

        let lines = vec![
            json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:01Z",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "e1",
                            "name": "Edit",
                            "input": { "file_path": good_abs, "old_string": "before", "new_string": "after" }
                        },
                        {
                            "type": "tool_use",
                            "id": "e2",
                            "name": "Edit",
                            "input": { "file_path": escape_abs, "old_string": "a", "new_string": "b" }
                        },
                        {
                            "type": "tool_use",
                            "id": "e3",
                            "name": "Edit",
                            "input": { "file_path": traversal_abs, "old_string": "a", "new_string": "b" }
                        }
                    ]
                }
            }),
            json!({
                "type": "user",
                "timestamp": "2026-01-01T00:00:02Z",
                "message": { "content": [{ "type": "tool_result", "tool_use_id": "e1", "content": "ok" }] },
                "toolUseResult": { "originalFile": "before\n" }
            }),
        ];
        let (source, req) = make_session_source(&claude_dir, &worktree, "sec-sess", &lines);

        let (files, _) = load_session_files(&source, &req, &wt_str);
        assert_eq!(files.len(), 1, "only contained regular file should be listed: {files:?}");
        assert_eq!(files[0].path, "good.txt");

        assert!(load_session_file_diff(&source, &req, &wt_str, "../outside/secret.txt").is_err());
        assert!(load_session_file_diff(&source, &req, &wt_str, "escape.txt").is_err());
        assert!(load_session_file_diff(&source, &req, &wt_str, "sub").is_err());

        let good = load_session_file_diff(&source, &req, &wt_str, "good.txt").unwrap();
        assert_eq!(good.diff.original_content, "before\n");
        assert_eq!(good.diff.modified_content, "after\n");
        assert!(good.baseline_note.is_none());
    }

    #[test]
    fn session_file_diff_enforces_size_limit_unknown_baseline_commit_provenance_and_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("repo");
        let claude_dir = dir.path().join("claude");
        std::fs::create_dir_all(&worktree).unwrap();
        git(&worktree, &["init", "-b", "main"]);
        std::fs::write(worktree.join("committed.txt"), "from head\n").unwrap();
        std::fs::write(worktree.join("deleted.txt"), "was here\n").unwrap();
        git(&worktree, &["add", "committed.txt", "deleted.txt"]);
        git(&worktree, &["commit", "-m", "initial"]);
        std::fs::remove_file(worktree.join("deleted.txt")).unwrap();

        // Modify committed.txt (no originalFile in transcript -> Baseline::Commit fallback).
        std::fs::write(worktree.join("committed.txt"), "from session\n").unwrap();
        // Untracked file with no originalFile in transcript -> Baseline::Unknown.
        std::fs::write(worktree.join("untracked.txt"), "brand new\n").unwrap();
        // Oversized file exceeding MAX_SESSION_DIFF_BYTES.
        let big = vec![b'x'; (MAX_SESSION_DIFF_BYTES as usize) + 1024];
        std::fs::write(worktree.join("huge.txt"), &big).unwrap();
        // Unreadable file (0o000) with a valid session baseline.
        let unreadable = worktree.join("unreadable.txt");
        std::fs::write(&unreadable, "after\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();

        let wt_str = worktree.to_string_lossy().into_owned();
        let lines = vec![
            json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:01Z",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "u1",
                            "name": "Edit",
                            "input": { "file_path": unreadable.to_string_lossy(), "old_string": "before", "new_string": "after" }
                        },
                        {
                            "type": "tool_use",
                            "id": "d1",
                            "name": "Edit",
                            "input": { "file_path": worktree.join("deleted.txt").to_string_lossy(), "old_string": "gone", "new_string": "" }
                        }
                    ]
                }
            }),
            json!({
                "type": "user",
                "timestamp": "2026-01-01T00:00:02Z",
                "message": { "content": [{ "type": "tool_result", "tool_use_id": "u1", "content": "ok" }] },
                "toolUseResult": { "originalFile": "before\n" }
            }),
            json!({
                "type": "user",
                "timestamp": "2026-01-01T00:00:03Z",
                "message": { "content": [{ "type": "tool_result", "tool_use_id": "d1", "content": "ok" }] },
                "toolUseResult": { "originalFile": "was here\n" }
            }),
        ];
        let (source, req) = make_session_source(&claude_dir, &worktree, "prov-sess", &lines);

        // Oversized file rejected before reading into diff.
        let err_big = load_session_file_diff(&source, &req, &wt_str, "huge.txt")
            .err()
            .expect("oversized file must fail");
        assert!(err_big.contains("too large"), "{err_big}");

        // Unknown baseline (e.g. non-VCS folder / unavailable git) returns an error
        // instead of fabricating a full-file addition.
        let mut unknown_source = source.clone();
        unknown_source.config.git_path = Some("/nonexistent/tempest-no-git".to_owned());
        let err_unknown = load_session_file_diff(&unknown_source, &req, &wt_str, "untracked.txt")
            .err()
            .expect("unknown baseline must fail");
        assert!(err_unknown.contains("baseline is unavailable"), "{err_unknown}");

        // Commit fallback succeeds with explicit provenance note.
        let commit_fb = load_session_file_diff(&source, &req, &wt_str, "committed.txt").unwrap();
        assert_eq!(commit_fb.diff.original_content, "from head\n");
        assert_eq!(commit_fb.diff.modified_content, "from session\n");
        assert!(
            commit_fb.baseline_note.as_deref().is_some_and(|n| n.contains("last commit")),
            "{:?}",
            commit_fb.baseline_note
        );

        // Confirmed missing file (NotFound) produces empty modified_content.
        let deleted = load_session_file_diff(&source, &req, &wt_str, "deleted.txt").unwrap();
        assert_eq!(deleted.diff.original_content, "was here\n");
        assert_eq!(deleted.diff.modified_content, "");

        // Non-NotFound read error returns Err instead of fabricating a deletion
        // (skip assertion if running as root where mode 000 is still readable).
        let unreadable_enforced = std::fs::read(&unreadable).is_err();
        let read_err = load_session_file_diff(&source, &req, &wt_str, "unreadable.txt");
        let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644));
        if unreadable_enforced {
            assert!(read_err.is_err(), "unreadable file must not fabricate a deletion");
        }
    }

    #[test]
    fn session_baseline_rejects_oversized_backup_and_backup_escape_paths() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("repo");
        let claude_dir = dir.path().join("claude");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        git(&worktree, &["init", "-b", "main"]);

        // Tiny current files on disk.
        let tiny_big_backup = worktree.join("tiny-big-backup.txt");
        let tiny_parent_escape = worktree.join("tiny-parent-escape.txt");
        let tiny_symlink_escape = worktree.join("tiny-symlink-escape.txt");
        std::fs::write(&tiny_big_backup, "tiny\n").unwrap();
        std::fs::write(&tiny_parent_escape, "tiny\n").unwrap();
        std::fs::write(&tiny_symlink_escape, "tiny\n").unwrap();

        let session_id = "bounded-backup-sess";
        let backup_dir = claude_dir.join("file-history").join(session_id);
        std::fs::create_dir_all(&backup_dir).unwrap();
        // 1) Legitimate backup inside the session dir, but exceeding MAX_SESSION_DIFF_BYTES.
        std::fs::write(
            backup_dir.join("oversized-v1"),
            vec![b'B'; (MAX_SESSION_DIFF_BYTES as usize) + 512],
        )
        .unwrap();
        // 2) Secret file outside the session backup directory.
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "top-secret-outside-backup\n").unwrap();
        // 3) Symlink inside session backup dir pointing to the secret outside.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, backup_dir.join("link-escape-v1")).unwrap();

        let lines = vec![
            json!({
                "type": "file-history-snapshot",
                "snapshot": {
                    "trackedFileBackups": {
                        tiny_big_backup.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "oversized-v1"
                        },
                        tiny_parent_escape.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "../../../outside/secret.txt"
                        },
                        tiny_symlink_escape.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "link-escape-v1"
                        }
                    }
                }
            }),
            json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:01Z",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "b1",
                            "name": "Edit",
                            "input": { "file_path": tiny_big_backup.to_string_lossy(), "old_string": "a", "new_string": "tiny" }
                        },
                        {
                            "type": "tool_use",
                            "id": "b2",
                            "name": "Edit",
                            "input": { "file_path": tiny_parent_escape.to_string_lossy(), "old_string": "a", "new_string": "tiny" }
                        },
                        {
                            "type": "tool_use",
                            "id": "b3",
                            "name": "Edit",
                            "input": { "file_path": tiny_symlink_escape.to_string_lossy(), "old_string": "a", "new_string": "tiny" }
                        }
                    ]
                }
            }),
        ];
        let (source, req) = make_session_source(&claude_dir, &worktree, session_id, &lines);
        let wt_str = worktree.to_string_lossy().into_owned();

        // Tiny current file + oversized backup must fail cleanly before diffing.
        let err_oversized = load_session_file_diff(&source, &req, &wt_str, "tiny-big-backup.txt")
            .err()
            .expect("oversized backup must fail");
        assert!(err_oversized.contains("too large"), "{err_oversized}");

        // Parent traversal in backupFileName must fail without reading outside file.
        let err_parent = load_session_file_diff(&source, &req, &wt_str, "tiny-parent-escape.txt")
            .err()
            .expect("parent-traversal backup must fail");
        assert!(!err_parent.contains("top-secret"), "{err_parent}");

        // Symlink inside session backup dir pointing outside must fail.
        #[cfg(unix)]
        {
            let err_link =
                load_session_file_diff(&source, &req, &wt_str, "tiny-symlink-escape.txt")
                    .err()
                    .expect("external symlink backup must fail");
            assert!(!err_link.contains("top-secret"), "{err_link}");
        }
    }

    #[test]
    fn session_baseline_rejects_expanding_edit_reversal_and_falls_back_when_backup_dir_missing() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("repo");
        let claude_dir = dir.path().join("claude");
        std::fs::create_dir_all(&worktree).unwrap();
        git(&worktree, &["init", "-b", "main"]);
        std::fs::write(worktree.join("tracked.txt"), "from-head\n").unwrap();
        git(&worktree, &["add", "tracked.txt"]);
        git(&worktree, &["commit", "-m", "initial"]);

        // 1) Tiny current file whose repeated reverse-edit replacements expand past 2 MiB.
        let bomb = worktree.join("bomb.txt");
        std::fs::write(&bomb, "x").unwrap();
        // 2) File with a missing session backup directory, reconstructable via Edit reversal.
        let edit_fb = worktree.join("edit-fallback.txt");
        std::fs::write(&edit_fb, "after-edit\n").unwrap();
        // 3) Tracked Git file with a missing session backup directory and no Edit ops.
        let tracked = worktree.join("tracked.txt");
        std::fs::write(&tracked, "modified-in-session\n").unwrap();

        let mut bomb_uses = Vec::new();
        for i in 0..25 {
            bomb_uses.push(json!({
                "type": "tool_use",
                "id": format!("bomb-{i}"),
                "name": "Edit",
                "input": {
                    "file_path": bomb.to_string_lossy(),
                    "old_string": "xx",
                    "new_string": "x",
                    "replace_all": true
                }
            }));
        }
        bomb_uses.push(json!({
            "type": "tool_use",
            "id": "fb-edit",
            "name": "Edit",
            "input": {
                "file_path": edit_fb.to_string_lossy(),
                "old_string": "before-edit",
                "new_string": "after-edit"
            }
        }));
        let lines = vec![
            // Deliberately do NOT create `<claude_dir>/file-history/missing-dir-sess`!
            json!({
                "type": "file-history-snapshot",
                "snapshot": {
                    "trackedFileBackups": {
                        edit_fb.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "pruned-backup-v1"
                        },
                        tracked.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "pruned-tracked-v1"
                        }
                    }
                }
            }),
            json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:01Z",
                "message": { "content": bomb_uses }
            }),
        ];
        let (source, req) = make_session_source(&claude_dir, &worktree, "missing-dir-sess", &lines);
        let wt_str = worktree.to_string_lossy().into_owned();

        // Expanding edit reversal must be rejected immediately before allocating > 2 MiB.
        let err_bomb = load_session_file_diff(&source, &req, &wt_str, "bomb.txt")
            .err()
            .expect("expanding edit reversal must fail");
        assert!(err_bomb.contains("too large"), "{err_bomb}");

        // Missing backup directory must fall back to Edit reversal.
        let reversed = load_session_file_diff(&source, &req, &wt_str, "edit-fallback.txt").unwrap();
        assert_eq!(reversed.diff.original_content, "before-edit\n");
        assert_eq!(reversed.diff.modified_content, "after-edit\n");

        // Missing backup directory with no Edit ops must fall back to Git HEAD.
        let git_fb = load_session_file_diff(&source, &req, &wt_str, "tracked.txt").unwrap();
        assert_eq!(git_fb.diff.original_content, "from-head\n");
        assert_eq!(git_fb.diff.modified_content, "modified-in-session\n");
        assert!(git_fb.baseline_note.as_deref().is_some_and(|n| n.contains("last commit")));
    }

    #[test]
    fn session_jj_commit_fallback_handles_nested_file_with_fileset_metacharacters() {
        let resolver = PathResolver::default();
        if resolver.resolve("jj", None).is_err() {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("jj-repo");
        let claude_dir = dir.path().join("claude");
        std::fs::create_dir_all(worktree.join("sub")).unwrap();
        let jj = |args: &[&str]| {
            let done = std::process::Command::new("jj")
                .args(args)
                .current_dir(&worktree)
                .env("JJ_USER", "Tester")
                .env("JJ_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        jj(&["git", "init"]);
        let rel = "sub/glob:a(1).txt";
        let full = worktree.join(rel);
        std::fs::write(&full, "jj-parent-content\n").unwrap();
        jj(&["describe", "-m", "parent"]);
        jj(&["new", "-m", "child"]);
        std::fs::write(&full, "jj-session-content\n").unwrap();

        let lines = vec![json!({
            "type": "assistant",
            "timestamp": "2026-01-01T00:00:01Z",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "w1",
                    "name": "Write",
                    "input": { "file_path": full.to_string_lossy(), "content": "jj-session-content\n" }
                }]
            }
        })];
        let (source, req) = make_session_source(&claude_dir, &worktree, "jj-fileset-sess", &lines);
        let wt_str = worktree.to_string_lossy().into_owned();
        let loaded = load_session_file_diff(&source, &req, &wt_str, rel).unwrap();
        assert_eq!(loaded.diff.original_content, "jj-parent-content\n");
        assert_eq!(loaded.diff.modified_content, "jj-session-content\n");
        assert!(loaded.baseline_note.as_deref().is_some_and(|n| n.contains("last commit")));
    }

    #[cfg(unix)]
    #[test]
    fn session_baseline_rejects_linked_file_history_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("repo");
        let claude_dir = dir.path().join("claude");
        let outside = dir.path().join("outside-history");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::create_dir_all(outside.join("linked-sess")).unwrap();
        std::fs::write(outside.join("linked-sess/backup-v1"), "secret-via-linked-fh\n").unwrap();
        git(&worktree, &["init", "-b", "main"]);

        // Make `<claude_dir>/file-history` itself a symlink to an outside directory!
        std::os::unix::fs::symlink(&outside, claude_dir.join("file-history")).unwrap();

        let target = worktree.join("notes.txt");
        std::fs::write(&target, "current\n").unwrap();
        let lines = vec![json!({
            "type": "file-history-snapshot",
            "snapshot": {
                "trackedFileBackups": {
                    target.to_string_lossy().as_ref(): {
                        "version": 1,
                        "backupFileName": "backup-v1"
                    }
                }
            }
        })];
        let (source, req) = make_session_source(&claude_dir, &worktree, "linked-sess", &lines);
        let wt_str = worktree.to_string_lossy().into_owned();
        let err = load_session_file_diff(&source, &req, &wt_str, "notes.txt")
            .err()
            .expect("linked file-history ancestor must be rejected");
        assert!(err.contains("symbolic link"), "{err}");
    }
}
