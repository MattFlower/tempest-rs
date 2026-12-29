//! Change markers against either a coding-agent session's starting point or
//! the last commit: gutter bars, scrollbar marks, subtle line tints in session
//! mode, a hover card showing what the lines used to be, previous/next change
//! navigation, and a read-only diff against the baseline.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{
    GutterDecoration, InputHit, InputHitArea, LineDecoration, LineDecorationProvider,
    OverviewRulerDecoration, OverviewRulerLane, Position, RopeExt,
};
use gpui_kit::{
    Anchor, AnyElement, App, Context, HighlightStyle, Hsla, MouseMoveEvent, Pixels, Point,
    SharedString, StyledText, Window, anchored, deferred, div, point, prelude::*, px,
};
use parking_lot::Mutex;
use tempest_core::config::PathResolver;
use tempest_core::line_changes::{
    BaselineSource, ChangeHover, ChangeKind, adjacent_change, baseline_label, change_at_line,
    compute_line_changes, summarize,
};
use tempest_core::vcs::committed_content;
use tempest_core::vcs::git_changes::FileDiff;
use tempest_history::HostSession;
use tempest_history::insights::service::{Baseline, Request, Service};

use super::{Content, EditorView, FileStore};
use tempest_ui::ai_context_view::History;
use tempest_ui::diff_render::{self as vcs_view, ShownDiff};
use tempest_ui::theme;

/// What the editor needs to ask session-insights for a file's pre-session baseline.
#[derive(Clone)]
pub struct SessionBaselineContext {
    pub request: Request,
    pub history: History,
    pub service: Arc<Mutex<Service>>,
    /// The session when the file is on an SSH host; it is read through the
    /// connection the file is, which is replaced when herdr-core restarts.
    pub host: Option<HostSession>,
}

/// Where the file's change-marker baseline currently stands.
pub(super) enum BaselineState {
    /// Normal editor tab without a VCS baseline (or before it is read).
    None,
    /// Session-change mode: waiting for session insights to return a baseline.
    Loading,
    /// A baseline text was loaded, from either the session start or the last commit.
    Ready { content: String, source: BaselineSource },
    /// Session-change mode: neither the session nor VCS had an earlier version.
    Unavailable,
}

impl BaselineState {
    pub(super) fn content(&self) -> Option<&str> {
        match self {
            Self::Ready { content, .. } => Some(content),
            _ => None,
        }
    }

    pub(super) fn source(&self) -> Option<BaselineSource> {
        match self {
            Self::Ready { source, .. } => Some(*source),
            _ => None,
        }
    }
}

/// The gutter hover card currently displayed over a changed line.
pub(super) struct GutterHover {
    pub start_line: usize,
    pub end_line: usize,
    pub kind: ChangeKind,
    pub hover: ChangeHover,
    pub anchor: Point<Pixels>,
    /// Syntax highlights per line of `hover.old_lines` (with tabs widened to 4 spaces).
    pub coloured: Vec<Vec<(Range<usize>, Hsla)>>,
}

/// The read-only baseline-vs-buffer diff shown over the editor.
pub(super) struct DiffOverlay {
    /// Baseline source captured when this diff snapshot was requested.
    pub source: BaselineSource,
    pub shown: Option<ShownDiff>,
    pub side_by_side: bool,
    pub request: u64,
}

/// Background tint for lines added or modified in session-change mode
/// (matching tempest2's 9% green/blue tint).
struct LineTintProvider {
    ranges: Vec<(usize, usize, ChangeKind)>,
}

impl LineDecorationProvider for LineTintProvider {
    fn line_decorations(&self, rows: Range<usize>, _cx: &App) -> Vec<LineDecoration> {
        let mut decorations = Vec::new();
        for &(start, end, kind) in &self.ranges {
            if end < rows.start || start >= rows.end {
                continue;
            }
            let color = match kind {
                ChangeKind::Added => theme::green().opacity(0.09),
                ChangeKind::Modified => theme::blue().opacity(0.09),
                ChangeKind::Deleted => continue,
            };
            let from = start.max(rows.start);
            let to = end.min(rows.end - 1);
            for row in from..=to {
                decorations.push(LineDecoration::new(row).with_background(color));
            }
        }
        decorations
    }
}

fn display_path_for_header(file_path: &str, worktree_path: Option<&str>) -> String {
    let normalized = file_path.replace('\\', "/");
    if let Some(ws) = worktree_path {
        let ws = ws.replace('\\', "/");
        let ws = ws.trim_end_matches('/');
        if !ws.is_empty()
            && let Some(rest) = normalized.strip_prefix(ws).and_then(|r| r.strip_prefix('/'))
        {
            return rest.to_owned();
        }
    }
    normalized
}

fn header_button(
    id: &'static str,
    label: &'static str,
    disabled: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mut button = div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .text_size(px(11.))
        .child(label);
    if disabled {
        button = button.text_color(theme::overlay()).opacity(0.45);
    } else {
        button = button
            .cursor_pointer()
            .text_color(theme::subtext())
            .hover(|style| style.bg(theme::surface0()).text_color(theme::text()));
    }
    button
}

impl EditorView {
    /// Clear all active change marks and invalidate any in-flight diff job.
    fn clear_change_marks(&mut self, cx: &mut Context<Self>) {
        self.changes_request = self.changes_request.wrapping_add(1);
        self.line_changes.clear();
        self.changes = (0, 0);
        self.clear_gutter_hover(cx);
        self.gutter.clear(cx);
        self.ruler.clear(cx);
        if let Some(tint) = &self.line_tint {
            tint.clear(cx);
        }
    }

    /// Hide the gutter hover card and cancel any in-flight syntax-colour task for it.
    pub(super) fn clear_gutter_hover(&mut self, cx: &mut Context<Self>) {
        self.hover_request = self.hover_request.wrapping_add(1);
        if self.gutter_hover.take().is_some() {
            cx.notify();
        }
    }

    /// Close the read-only diff overlay and invalidate any in-flight layout job.
    pub(super) fn close_diff_view(&mut self, cx: &mut Context<Self>) {
        self.diff_request = self.diff_request.wrapping_add(1);
        if self.diff_view.take().is_some() {
            cx.notify();
        }
    }

    /// Attach or update the session-baseline reference (for example when reusing
    /// an open editor tab or when a session id arrives) and reload the baseline.
    pub fn set_session_baseline(
        &mut self,
        session: SessionBaselineContext,
        cx: &mut Context<Self>,
    ) {
        if self.session_baseline.as_ref().map(|current| &current.request) == Some(&session.request)
        {
            return;
        }
        self.session_baseline = Some(session);
        self.baseline = BaselineState::Loading;
        self.close_diff_view(cx);
        self.clear_change_marks(cx);
        self.refresh_baseline(cx);
        cx.notify();
    }

    /// Read the file's baseline off the main thread (from session insights when
    /// in session-change mode, else from git/jj), then mark what differs.
    pub(super) fn refresh_baseline(&mut self, cx: &mut Context<Self>) {
        if self.blame.is_some() {
            self.refresh_blame(cx);
        }
        self.baseline_request = self.baseline_request.wrapping_add(1);
        let request_id = self.baseline_request;
        let path = self.path.clone();
        let store = self.store.clone();
        let config = self.format.as_ref().map(|format| format.config.clone()).unwrap_or_default();
        let session = self.session_baseline.clone();
        cx.spawn(async move |this, cx| {
            let state = cx
                .background_executor()
                .spawn(async move {
                    match session {
                        Some(session) => {
                            let file_path = path.to_string_lossy().into_owned();
                            let found = match &store {
                                FileStore::Remote { host, remote_path } => {
                                    let of_session = session.host.as_ref().and_then(|reader| {
                                        let files = host.clone();
                                        let reader = HostSession {
                                            run: Arc::new(move |script, args| {
                                                files.run_script(script, args)
                                            }),
                                            ..reader.clone()
                                        };
                                        reader.session_start(&session.request, remote_path, || {
                                            Some(host.read_file(remote_path).ok()?.0)
                                        })
                                    });
                                    match of_session {
                                        Some(content) => Baseline::SessionStart(content),
                                        None => host
                                            .committed_content(remote_path)
                                            .map_or(Baseline::Unknown, Baseline::Commit),
                                    }
                                }
                                FileStore::Local(_) => session.service.lock().file_baseline(
                                    session.history.aggregator(),
                                    &session.request,
                                    &file_path,
                                    &config,
                                    &PathResolver::default(),
                                ),
                            };
                            match found {
                                Baseline::SessionStart(content) => BaselineState::Ready {
                                    content,
                                    source: BaselineSource::SessionStart,
                                },
                                Baseline::Commit(content) => {
                                    BaselineState::Ready { content, source: BaselineSource::Commit }
                                }
                                Baseline::Unknown => BaselineState::Unavailable,
                            }
                        }
                        None => {
                            let committed = match &store {
                                FileStore::Local(path) => {
                                    committed_content(path, &config, &PathResolver::default())
                                }
                                FileStore::Remote { host, remote_path } => {
                                    host.committed_content(remote_path)
                                }
                            };
                            match committed {
                                Some(content) => {
                                    BaselineState::Ready { content, source: BaselineSource::Commit }
                                }
                                None => BaselineState::None,
                            }
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.baseline_request != request_id {
                    return;
                }
                this.baseline = state;
                this.mark_changes(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Recompute changed lines off the main thread and update gutter bars,
    /// overview ruler, optional session line tint, and tab counts.
    pub(super) fn mark_changes(&mut self, cx: &mut Context<Self>) {
        let (Some(baseline), Content::Ready(state)) =
            (self.baseline.content().map(str::to_owned), &self.content)
        else {
            self.clear_change_marks(cx);
            return;
        };
        self.changes_request = self.changes_request.wrapping_add(1);
        let request_id = self.changes_request;
        let revision = self.text_revision;
        // O(1) rope snapshot (Arc-shared chunks); string materialisation runs off-thread.
        let rope = state.read(cx).text().clone();
        cx.spawn(async move |this, cx| {
            let changes = cx
                .background_executor()
                .spawn(async move {
                    let compared = rope.to_string();
                    compute_line_changes(&baseline, &compared)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.changes_request != request_id
                    || this.text_revision != revision
                    || this.baseline.content().is_none()
                {
                    return;
                }
                let Content::Ready(state) = &this.content else {
                    return;
                };
                let state = state.clone();
                let text = state.read(cx).text().clone();
                let line_start = |line: usize| {
                    text.position_to_offset(&Position::new(line.saturating_sub(1) as u32, 0))
                };
                let marks: Vec<(Range<usize>, Hsla)> = changes
                    .iter()
                    .map(|change| match change.kind {
                        // An empty range marks the boundary the lines were removed at.
                        ChangeKind::Deleted => {
                            let at = line_start(change.start_line);
                            (at..at, theme::red())
                        }
                        kind => {
                            let start = line_start(change.start_line);
                            // Up to and including the first character of the last line.
                            let end = (line_start(change.end_line) + 1).min(text.len()).max(start);
                            let color = if kind == ChangeKind::Added {
                                theme::green()
                            } else {
                                theme::blue()
                            };
                            (start..end, color)
                        }
                    })
                    .collect();
                this.gutter.set(
                    marks
                        .iter()
                        .map(|(range, color)| {
                            GutterDecoration::new(range.clone()).with_color(*color)
                        })
                        .collect(),
                    cx,
                );
                this.ruler.set(
                    marks
                        .iter()
                        .map(|(range, color)| {
                            OverviewRulerDecoration::new(range.clone())
                                .with_lane(OverviewRulerLane::Left)
                                .with_color(*color)
                        })
                        .collect(),
                    cx,
                );
                if this.session_baseline.is_some() {
                    let ranges: Vec<(usize, usize, ChangeKind)> = changes
                        .iter()
                        .filter(|change| change.kind != ChangeKind::Deleted)
                        .map(|change| {
                            (
                                change.start_line.saturating_sub(1),
                                change.end_line.saturating_sub(1),
                                change.kind,
                            )
                        })
                        .collect();
                    if ranges.is_empty() {
                        if let Some(tint) = &this.line_tint {
                            tint.clear(cx);
                        }
                    } else {
                        let provider = Rc::new(LineTintProvider { ranges });
                        match &this.line_tint {
                            Some(tint) => tint.set_provider(provider, cx),
                            None => {
                                let collection = state.update(cx, |state, cx| {
                                    state.create_line_decorations_collection(provider, cx)
                                });
                                this.line_tint = Some(collection);
                            }
                        }
                    }
                } else if let Some(tint) = &this.line_tint {
                    tint.clear(cx);
                }
                let first_line = changes.first().map(|change| change.start_line as u32);
                this.changes = summarize(&changes);
                this.line_changes = changes;
                // Drop any hover card whose change no longer exists.
                if let Some(hover) = &this.gutter_hover
                    && change_at_line(&this.line_changes, hover.start_line)
                        .is_none_or(|c| c.kind != hover.kind || c.end_line != hover.end_line)
                {
                    this.clear_gutter_hover(cx);
                }
                // Reveal the first change without stealing keyboard focus if the
                // user switched panes while the initial diff ran.
                if this.reveal_first
                    && !this.revealed_first
                    && let Some(line) = first_line
                {
                    this.revealed_first = true;
                    let at = state
                        .read(cx)
                        .text()
                        .position_to_offset(&Position::new(line.saturating_sub(1), 0));
                    state.update(cx, |state, cx| state.set_selected_range(at..at, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Move the cursor to the next (`forward == true`) or previous change,
    /// wrapping around. Returns whether a change existed to jump to.
    pub fn go_to_change(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Content::Ready(state) = &self.content else {
            return false;
        };
        let current_line = state.read(cx).cursor_position().line as usize + 1;
        let Some(target) = adjacent_change(&self.line_changes, current_line, forward) else {
            return false;
        };
        let target_line = target.start_line as u32;
        self.close_diff_view(cx);
        self.go_to_line(target_line, window, cx);
        cx.notify();
        true
    }

    /// Track the pointer over the gutter to show what a changed line used to be.
    pub(super) fn editor_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.diff_view.is_some() || self.line_changes.is_empty() {
            self.clear_gutter_hover(cx);
            return;
        }
        let (Content::Ready(state), Some(source)) = (&self.content, self.baseline.source()) else {
            self.clear_gutter_hover(cx);
            return;
        };
        let state_ref = state.read(cx);
        let hit = state_ref.hit_test(event.position);
        let Some(InputHit { area: InputHitArea::Gutter { .. }, row: Some(row), .. }) = hit else {
            self.clear_gutter_hover(cx);
            return;
        };
        let Some(change) = change_at_line(&self.line_changes, row + 1) else {
            self.clear_gutter_hover(cx);
            return;
        };
        // Already showing the hover for this exact change: leave it steady.
        if self.gutter_hover.as_ref().is_some_and(|shown| {
            shown.start_line == change.start_line
                && shown.end_line == change.end_line
                && shown.kind == change.kind
        }) {
            return;
        }
        let anchor = match state_ref.row_bounds(row) {
            Some(bounds) => point(event.position.x + px(14.), bounds.bottom() + px(2.)),
            None => event.position + point(px(14.), px(4.)),
        };
        let start_line = change.start_line;
        let end_line = change.end_line;
        let kind = change.kind;
        let hover = ChangeHover::for_change(change, source);
        let needs_highlight = !hover.old_lines.is_empty();
        let old_lines = if needs_highlight { hover.old_lines.clone() } else { Vec::new() };
        self.clear_blame_hover(cx);
        self.hover_request = self.hover_request.wrapping_add(1);
        let request_id = self.hover_request;
        self.gutter_hover =
            Some(GutterHover { start_line, end_line, kind, hover, anchor, coloured: Vec::new() });
        cx.notify();

        if needs_highlight {
            let path = self.path.to_string_lossy().into_owned();
            cx.spawn(async move |this, cx| {
                let coloured = cx
                    .background_executor()
                    .spawn(async move {
                        let joined = old_lines.join("\n");
                        if joined.len() <= 16_000 {
                            vcs_view::colour_lines(&path, &joined)
                        } else {
                            Vec::new()
                        }
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.hover_request == request_id
                        && let Some(shown) = &mut this.gutter_hover
                    {
                        shown.coloured = coloured;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// Toggle the read-only baseline-vs-buffer diff view over the editor.
    pub(super) fn toggle_diff_view(&mut self, cx: &mut Context<Self>) {
        if self.diff_view.is_some() {
            self.close_diff_view(cx);
            return;
        }
        let (BaselineState::Ready { content, source }, Content::Ready(state)) =
            (&self.baseline, &self.content)
        else {
            return;
        };
        let baseline = content.clone();
        let source = *source;
        // O(1) rope snapshot; materialise and lay out the diff off the main thread.
        let rope = state.read(cx).text().clone();
        self.clear_gutter_hover(cx);
        self.clear_blame_hover(cx);
        self.clear_blame_pinned(cx);
        let file_path = self.path.to_string_lossy().into_owned();
        self.diff_request = self.diff_request.wrapping_add(1);
        let request = self.diff_request;
        self.diff_view = Some(DiffOverlay { source, shown: None, side_by_side: false, request });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let parts = cx
                .background_executor()
                .spawn(async move {
                    let current = rope.to_string();
                    vcs_view::lay_out(FileDiff {
                        file_path,
                        original_content: baseline,
                        modified_content: current,
                        language: "",
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request == request
                    && let Some(overlay) = &mut this.diff_view
                    && overlay.request == request
                {
                    overlay.shown = Some(ShownDiff::from(parts));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Header bar shown in session-change mode: path, dirty dot, counts,
    /// previous/next change buttons, and Diff toggle.
    pub(super) fn render_session_header(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.session_baseline.as_ref()?;
        let worktree = self
            .format
            .as_ref()
            .map(|f| f.worktree_path.as_str())
            .or(Some(session.request.workspace_path.as_str()));
        let header_path = display_path_for_header(&self.path.to_string_lossy(), worktree);
        let controls: AnyElement = match &self.baseline {
            BaselineState::Loading | BaselineState::None => div()
                .debug_selector(|| "editor-session-status".to_owned())
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child("Finding session changes…")
                .into_any_element(),
            BaselineState::Unavailable => div()
                .debug_selector(|| "editor-session-status".to_owned())
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child("No earlier version")
                .into_any_element(),
            BaselineState::Ready { source, .. } => {
                let (added, removed) = self.changes;
                let has_changes = !self.line_changes.is_empty();
                let diff_open = self.diff_view.is_some();
                let mut bar = div().flex().items_center().gap_1p5().flex_none();
                if has_changes {
                    bar = bar.child(
                        div()
                            .debug_selector(|| "editor-session-counts".to_owned())
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .child(div().text_color(theme::green()).child(format!("+{added}")))
                            .child(div().text_color(theme::red()).child(format!("−{removed}"))),
                    );
                } else {
                    bar = bar.child(
                        div()
                            .debug_selector(|| "editor-session-counts".to_owned())
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("No changes"),
                    );
                }
                if *source == BaselineSource::Commit {
                    bar = bar.child(
                        div()
                            .debug_selector(|| "editor-session-vs-commit".to_owned())
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child("vs commit"),
                    );
                }
                let prev = header_button("editor-prev-change", "↑", !has_changes).when(
                    has_changes,
                    |btn| {
                        btn.on_click(cx.listener(|this, _, window, cx| {
                            this.go_to_change(false, window, cx);
                        }))
                    },
                );
                let next = header_button("editor-next-change", "↓", !has_changes).when(
                    has_changes,
                    |btn| {
                        btn.on_click(cx.listener(|this, _, window, cx| {
                            this.go_to_change(true, window, cx);
                        }))
                    },
                );
                let diff = header_button(
                    "editor-toggle-diff",
                    if diff_open { "Hide diff" } else { "Diff" },
                    false,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_diff_view(cx)));
                let annotate = header_button(
                    "editor-toggle-annotate",
                    if self.is_blame_open() { "Hide annotate" } else { "Annotate" },
                    false,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_git_annotate(cx)));
                bar.child(prev).child(next).child(annotate).child(diff).into_any_element()
            }
        };
        Some(
            div()
                .debug_selector(|| "editor-session-header".to_owned())
                .flex_none()
                .h(px(28.))
                .px_3()
                .flex()
                .items_center()
                .gap_2()
                .bg(theme::crust())
                .border_b_1()
                .border_color(theme::surface0())
                .text_size(px(12.))
                .text_color(theme::subtext())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(div().truncate().child(header_path))
                        .children(
                            self.dirty
                                .then(|| div().flex_none().text_color(theme::yellow()).child("●")),
                        ),
                )
                .child(controls)
                .into_any_element(),
        )
    }

    /// Read-only baseline-vs-buffer diff shown when "Diff" is active.
    pub(super) fn render_diff_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let overlay = self.diff_view.as_ref()?;
        let heading = format!("{} → current buffer (read-only)", baseline_label(overlay.source));
        let mode_label = if overlay.side_by_side { "Inline" } else { "Side by side" };
        let body = match &overlay.shown {
            Some(shown) => vcs_view::render_diff(Some(shown), overlay.side_by_side),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::overlay())
                .child("Computing diff…")
                .into_any_element(),
        };
        Some(
            div()
                .debug_selector(|| "editor-diff-overlay".to_owned())
                .size_full()
                .flex()
                .flex_col()
                .bg(theme::pane_background(false))
                .child(
                    div()
                        .flex_none()
                        .h(px(26.))
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_2()
                        .border_b_1()
                        .border_color(theme::surface0())
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child(div().flex_1().truncate().child(heading))
                        .child(header_button("editor-diff-mode", mode_label, false).on_click(
                            cx.listener(|this, _, _, cx| {
                                if let Some(overlay) = &mut this.diff_view {
                                    overlay.side_by_side = !overlay.side_by_side;
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(
                            header_button("editor-diff-back", "Back to editor", false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.close_diff_view(cx);
                                }),
                            ),
                        ),
                )
                .child(div().flex_1().min_h_0().child(body))
                .into_any_element(),
        )
    }

    /// Hover card anchored beside a gutter change mark showing what the lines
    /// used to be (or that they were added).
    pub(super) fn render_gutter_hover(&self) -> Option<AnyElement> {
        let hovered = self.gutter_hover.as_ref()?;
        let badge_color = match hovered.hover.kind {
            ChangeKind::Added => theme::green(),
            ChangeKind::Modified => theme::blue(),
            ChangeKind::Deleted => theme::red(),
        };
        let mut card = div()
            .debug_selector(|| "editor-change-hover".to_owned())
            .max_w(px(560.))
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(theme::surface1())
            .shadow_md()
            .px_2p5()
            .py_1p5()
            .text_size(px(12.))
            .text_color(theme::text())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(11.))
                    .child(div().text_color(badge_color).child(hovered.hover.verb))
                    .child(div().text_color(theme::overlay()).child("·"))
                    .child(div().text_color(theme::subtext()).child(hovered.hover.heading.clone())),
            );
        if !hovered.hover.old_lines.is_empty() {
            let mut code = div()
                .mt_1p5()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(theme::crust())
                .max_h(px(360.))
                .overflow_hidden()
                .flex()
                .flex_col()
                .text_size(px(12.))
                .text_color(theme::subtext());
            for (index, raw_line) in hovered.hover.old_lines.iter().enumerate() {
                let shown = raw_line.replace('\t', "    ");
                let text = if shown.is_empty() { " ".to_owned() } else { shown };
                let runs: Vec<(Range<usize>, HighlightStyle)> = hovered
                    .coloured
                    .get(index)
                    .into_iter()
                    .flatten()
                    .filter(|(range, _)| {
                        range.start <= range.end
                            && range.end <= text.len()
                            && text.is_char_boundary(range.start)
                            && text.is_char_boundary(range.end)
                    })
                    .map(|(range, colour)| (range.clone(), HighlightStyle::color(*colour)))
                    .collect();
                let line_el = if runs.is_empty() {
                    div().whitespace_nowrap().child(SharedString::from(text))
                } else {
                    div().whitespace_nowrap().child(StyledText::new(text).with_highlights(runs))
                };
                code = code.child(line_el);
            }
            card = card.child(code);
        }
        if hovered.hover.truncated > 0 {
            card = card.child(
                div()
                    .mt_1()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(format!("… {} more lines", hovered.hover.truncated)),
            );
        }
        Some(
            deferred(
                anchored()
                    .position(hovered.anchor)
                    .anchor(Anchor::TopLeft)
                    .snap_to_window()
                    .child(card),
            )
            .into_any_element(),
        )
    }
}

#[cfg(any(test, feature = "test-support"))]
impl EditorView {
    pub fn line_changes(&self) -> &[tempest_core::line_changes::LineChange] {
        &self.line_changes
    }

    pub fn baseline_source(&self) -> Option<BaselineSource> {
        self.baseline.source()
    }

    pub fn baseline_unavailable(&self) -> bool {
        matches!(self.baseline, BaselineState::Unavailable)
    }

    pub fn hovered_change(&self) -> Option<&ChangeHover> {
        self.gutter_hover.as_ref().map(|hover| &hover.hover)
    }

    pub fn diff_view_open(&self) -> bool {
        self.diff_view.is_some()
    }

    pub fn row_gutter_point(&self, row: usize, cx: &App) -> Option<Point<Pixels>> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let bounds = state.read(cx).row_bounds(row)?;
        Some(point(bounds.origin.x + px(4.), bounds.center().y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use tempest_core::agents::claude_project_dir_name;
    use tempest_history::insights::service::AgentKind;

    const TEST_SESSION: &str = "55555555-6666-7777-8888-999999999999";

    fn wait_until(
        cx: &mut VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn make_claude_fixture(
        root: &std::path::Path,
        work: &std::path::Path,
        file_name: &str,
        baseline: &str,
        current: &str,
    ) -> (PathBuf, SessionBaselineContext) {
        std::fs::create_dir_all(work).unwrap();
        let file = work.join(file_name);
        std::fs::write(&file, current).unwrap();

        let claude = root.join("claude");
        let backup_dir = claude.join("file-history").join(TEST_SESSION);
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("bak@v1"), baseline).unwrap();

        let work_str = work.to_string_lossy().into_owned();
        let project_dir = claude.join("projects").join(claude_project_dir_name(&work_str));
        std::fs::create_dir_all(&project_dir).unwrap();
        let snapshot = json!({
            "type": "file-history-snapshot",
            "snapshot": {
                "trackedFileBackups": {
                    file_name: {
                        "version": 1,
                        "backupFileName": "bak@v1",
                        "realParentDir": work_str,
                    }
                }
            }
        });
        std::fs::write(project_dir.join(format!("{TEST_SESSION}.jsonl")), format!("{snapshot}\n"))
            .unwrap();

        let service = Service::new(claude, root.join("codex"), root.join("brain"));
        let ctx = SessionBaselineContext {
            request: Request {
                workspace_path: work_str,
                agent_kind: Some(AgentKind::Claude),
                session_id: Some(TEST_SESSION.to_owned()),
            },
            history: Default::default(),
            service: Arc::new(Mutex::new(service)),
            host: None,
        };
        (file, ctx)
    }

    #[gpui_kit::test]
    fn session_markers_reveal_first_step_between_changes_and_toggle_diff(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let before = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\n";
        let after = "line 1\nline 2\nLINE THREE\nline 4\nline 5\nline 6\nline 7\nline 9\nline 10\n";
        let (file, session) = make_claude_fixture(&root, &work, "a.rs", before, after);

        let (view, cx): (Entity<EditorView>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                EditorView::open(file, None, None, None, None, Some(session), window, cx)
            });

        wait_until(cx, "session baseline and markers computed", |cx| {
            view.read_with(cx, |v, _| {
                v.baseline_source() == Some(BaselineSource::SessionStart)
                    && !v.line_changes().is_empty()
            })
        });

        // 1 modified (line 3), 1 deleted (line 8 -> sits on line 8 = "line 9"), 1 added (line 9 = "line 10").
        view.read_with(cx, |v, cx| {
            assert_eq!(v.change_summary(), (2, 2));
            assert_eq!(v.line_changes().len(), 3);
            assert_eq!(v.line_changes()[0].kind, ChangeKind::Modified);
            assert_eq!(v.line_changes()[0].start_line, 3);
            assert_eq!(v.line_changes()[1].kind, ChangeKind::Deleted);
            assert_eq!(v.line_changes()[1].start_line, 8);
            assert_eq!(v.line_changes()[2].kind, ChangeKind::Added);
            assert_eq!(v.line_changes()[2].start_line, 9);
            // `reveal_first` moved the cursor to the first change (1-based line 3 -> 0-based 2).
            assert_eq!(v.cursor_line(cx), Some(2));
        });

        assert!(cx.debug_bounds("editor-session-header").is_some());
        assert!(cx.debug_bounds("editor-session-vs-commit").is_none());

        // Clicking Next steps 3 -> 8 -> 9 -> wraps to 3.
        let click = |name: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(name).unwrap_or_else(|| panic!("{name} not drawn")).center();
            cx.simulate_click(at, Modifiers::default());
            cx.run_until_parked();
        };
        click("editor-next-change", cx);
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(7));
        click("editor-next-change", cx);
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(8));
        click("editor-next-change", cx);
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(2));

        // Clicking Prev wraps backwards 3 -> 9 -> 8 -> 3.
        click("editor-prev-change", cx);
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(8));
        click("editor-prev-change", cx);
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(7));
        click("editor-prev-change", cx);
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(2));

        // Alt+F5 / Shift+Alt+F5 navigate from the keyboard too.
        view.update_in(cx, |v, window, cx| v.focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("alt-f5");
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(7));
        cx.simulate_keystrokes("shift-alt-f5");
        assert_eq!(view.read_with(cx, |v, cx| v.cursor_line(cx)), Some(2));

        // Diff toggle opens the read-only diff overlay, and Back closes it.
        click("editor-toggle-diff", cx);
        wait_until(cx, "diff overlay rendered", |cx| {
            view.read_with(cx, |v, _| v.diff_view_open())
                && cx.debug_bounds("editor-diff-overlay").is_some()
        });
        click("editor-diff-back", cx);
        assert!(!view.read_with(cx, |v, _| v.diff_view_open()));
    }

    #[gpui_kit::test]
    fn hovering_the_gutter_on_a_changed_line_shows_old_text(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let before = "first\nold line\nthird\n";
        let after = "first\nnew line\nthird\nadded line\n";
        let (file, session) = make_claude_fixture(&root, &work, "b.rs", before, after);

        let (view, cx): (Entity<EditorView>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                EditorView::open(file, Some(1), None, None, None, Some(session), window, cx)
            });

        wait_until(cx, "markers ready", |cx| {
            view.read_with(cx, |v, _| v.line_changes().len() == 2)
        });

        // Hover over the gutter of row 1 (1-based line 2, modified).
        let mod_pt = view.read_with(cx, |v, cx| v.row_gutter_point(1, cx)).expect("row 1 laid out");
        cx.simulate_mouse_move(mod_pt, None, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            let hover = v.hovered_change().expect("hover card shown on modified line");
            assert_eq!(hover.verb, "Changed");
            assert_eq!(hover.heading, "before this session:");
            assert_eq!(hover.old_lines, ["old line"]);
        });
        assert!(cx.debug_bounds("editor-change-hover").is_some());

        // Hover over the gutter of row 3 (1-based line 4, added).
        let add_pt = view.read_with(cx, |v, cx| v.row_gutter_point(3, cx)).expect("row 3 laid out");
        cx.simulate_mouse_move(add_pt, None, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            let hover = v.hovered_change().expect("hover card shown on added line");
            assert_eq!(hover.verb, "Added");
            assert_eq!(hover.heading, "not in the version from before this session");
            assert!(hover.old_lines.is_empty());
        });

        // Hover over the gutter of row 0 (1-based line 1, unchanged) clears the card.
        let same_pt =
            view.read_with(cx, |v, cx| v.row_gutter_point(0, cx)).expect("row 0 laid out");
        cx.simulate_mouse_move(same_pt, None, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.hovered_change().is_none()));
        assert!(cx.debug_bounds("editor-change-hover").is_none());
    }

    #[gpui_kit::test]
    fn unavailable_session_baseline_shows_no_earlier_version(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("untracked");
        std::fs::create_dir_all(&work).unwrap();
        let file = work.join("orphan.txt");
        std::fs::write(&file, "just text\n").unwrap();

        let service = Service::new(root.join("claude"), root.join("codex"), root.join("brain"));
        let session = SessionBaselineContext {
            request: Request {
                workspace_path: work.to_string_lossy().into_owned(),
                agent_kind: Some(AgentKind::Claude),
                session_id: Some("missing-session".to_owned()),
            },
            history: Default::default(),
            service: Arc::new(Mutex::new(service)),
            host: None,
        };

        let (view, cx): (Entity<EditorView>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                EditorView::open(file, None, None, None, None, Some(session), window, cx)
            });

        wait_until(cx, "baseline marked unavailable", |cx| {
            view.read_with(cx, |v, _| v.baseline_unavailable())
        });
        assert!(cx.debug_bounds("editor-session-status").is_some());
    }

    #[gpui_kit::test]
    fn commit_fallback_shows_vs_commit_badge_and_commit_hover_label(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out =
                std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Tester"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        let file = repo.join("main.rs");
        std::fs::write(&file, "fn main() {\n    println!(\"old\");\n}\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "initial"]);
        std::fs::write(&file, "fn main() {\n    println!(\"new\");\n}\n").unwrap();

        let service = Service::new(root.join("claude"), root.join("codex"), root.join("brain"));
        let session = SessionBaselineContext {
            request: Request {
                workspace_path: repo.to_string_lossy().into_owned(),
                agent_kind: Some(AgentKind::Claude),
                session_id: Some("no-transcript".to_owned()),
            },
            history: Default::default(),
            service: Arc::new(Mutex::new(service)),
            host: None,
        };

        let (view, cx): (Entity<EditorView>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                EditorView::open(file, Some(1), None, None, None, Some(session), window, cx)
            });

        wait_until(cx, "commit fallback baseline computed", |cx| {
            view.read_with(cx, |v, _| {
                v.baseline_source() == Some(BaselineSource::Commit) && v.line_changes().len() == 1
            })
        });
        assert!(cx.debug_bounds("editor-session-vs-commit").is_some());

        let pt = view.read_with(cx, |v, cx| v.row_gutter_point(1, cx)).expect("row 1 laid out");
        cx.simulate_mouse_move(pt, None, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            let hover = v.hovered_change().expect("hover shown");
            assert_eq!(hover.verb, "Changed");
            assert_eq!(hover.heading, "in the last commit:");
            assert_eq!(hover.old_lines, ["    println!(\"old\");"]);
        });
    }

    #[gpui_kit::test]
    fn switching_session_clears_markers_and_reveal_first_does_not_steal_focus(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let work = root.join("work");
        let before = "a\nb\nc\nd\n";
        let after = "a\nB\nc\nd\n";
        let (file, session_a) = make_claude_fixture(&root, &work, "f.rs", before, after);

        // Hold keyboard focus on an unrelated handle while the editor opens and reveals line 2.
        let other_focus = cx.update(|cx| cx.focus_handle());
        let (view, cx): (Entity<EditorView>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                other_focus.focus(window, cx);
                EditorView::open(file, None, None, None, None, Some(session_a), window, cx)
            });

        wait_until(cx, "session A markers ready", |cx| {
            view.read_with(cx, |v, _| {
                v.baseline_source() == Some(BaselineSource::SessionStart)
                    && v.line_changes().len() == 1
            })
        });
        view.read_with(cx, |v, cx| {
            // Cursor moved to the first changed line (1-based line 2 -> 0-based 1)...
            assert_eq!(v.cursor_line(cx), Some(1));
        });
        // ...without stealing keyboard focus from the other pane.
        assert!(cx.update(|window, _| other_focus.is_focused(window)));

        // Switching to a session with no baseline clears markers and bumps the diff generation.
        let before_gen = view.read_with(cx, |v, _| v.changes_request);
        let session_b = SessionBaselineContext {
            request: Request {
                workspace_path: work.to_string_lossy().into_owned(),
                agent_kind: Some(AgentKind::Claude),
                session_id: Some("missing-session-b".to_owned()),
            },
            history: Default::default(),
            service: Arc::new(Mutex::new(Service::new(
                root.join("claude"),
                root.join("codex"),
                root.join("brain"),
            ))),
            host: None,
        };
        view.update(cx, |v, cx| v.set_session_baseline(session_b, cx));
        assert!(view.read_with(cx, |v, _| v.changes_request > before_gen));
        assert!(view.read_with(cx, |v, _| v.line_changes().is_empty()));
        assert_eq!(view.read_with(cx, |v, _| v.change_summary()), (0, 0));

        wait_until(cx, "session B baseline unavailable", |cx| {
            view.read_with(cx, |v, _| v.baseline_unavailable())
        });
        assert!(view.read_with(cx, |v, _| v.line_changes().is_empty()));
    }
}
