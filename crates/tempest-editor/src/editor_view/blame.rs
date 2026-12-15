//! Git Annotate (`git blame`) left-side gutter, hover card, and pinned commit
//! detail popover for the built-in editor.
//!
//! All `git blame` and `git show` subprocess calls run off the main thread.
//! Painting aligns each annotation row directly against `EditorState::row_bounds`
//! in the same frame so scrolling, soft-wrap, and font-size changes never drift.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::EditorState;
use gpui_kit::component::native_menu::NativeMenu;
use gpui_kit::{
    Action, Anchor, AnyElement, App, Bounds, ClipboardItem, ContentMask, Context, Entity, Font,
    Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollDelta, ScrollEvent,
    SharedString, TextAlign, TextRun, Window, anchored, canvas, deferred, div, fill, point,
    prelude::*, px, size,
};
use tempest_core::config::PathResolver;
use tempest_core::time;
use tempest_core::vcs::git_blame::{
    BlameCommit, BlameFile, abbreviate_author, format_blame_date, format_relative_time, git_blame,
    git_commit_message,
};

use super::{Content, EditorView, FileStore};
use tempest_ui::theme;

/// Width of the left-side Git Annotate gutter in logical pixels.
pub(super) const BLAME_GUTTER_WIDTH: f32 = 244.0;
/// Width of the recency heat strip along the left edge of the gutter.
const HEAT_BAR_WIDTH: f32 = 3.0;
/// Delay before re-running `git blame --contents -` after buffer edits.
const BLAME_REFRESH_DELAY: Duration = Duration::from_millis(400);

gpui_kit::actions!(tempest_editor, [ToggleGitAnnotate]);

/// Action emitted from the blame gutter's right-click menu to copy a commit SHA.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = tempest_editor, no_json)]
pub(super) struct CopyBlameHash(pub String);

/// Active Git Annotate state for this editor.
pub(super) struct BlameState {
    pub loading: bool,
    pub data: Option<Arc<BlameFile>>,
}

/// Lightweight hover card for a row under the pointer in the blame gutter.
pub(super) struct BlameHover {
    pub row: usize,
    pub commit_idx: usize,
    pub anchor: Point<Pixels>,
}

/// Interactive commit detail card pinned by clicking a row in the blame gutter.
pub(super) struct BlamePinned {
    pub row: usize,
    pub commit_idx: usize,
    pub anchor: Point<Pixels>,
    /// `None` while `git show` is loading the full commit message off-thread.
    pub full_message: Option<Result<String, String>>,
    pub copied: bool,
}

fn blame_header_button(id: &'static str, label: &'static str) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .cursor_pointer()
        .text_size(px(11.))
        .text_color(theme::subtext())
        .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
        .child(label)
}

fn heat_color(blame: &BlameFile, commit: &BlameCommit) -> Hsla {
    if commit.is_uncommitted {
        return theme::green().opacity(0.75);
    }
    let heat = blame.commit_heat(commit).unwrap_or(0.5);
    theme::blue().opacity(0.18 + heat * 0.67)
}

impl EditorView {
    /// Whether Git Annotate is currently enabled for this editor.
    pub fn is_blame_open(&self) -> bool {
        self.blame.is_some()
    }

    /// Toggle the left-side Git Annotate gutter on or off.
    pub fn toggle_git_annotate(&mut self, cx: &mut Context<Self>) {
        if self.blame.is_some() {
            self.close_git_annotate(cx);
            return;
        }
        if !matches!(self.content, Content::Ready(_)) {
            return;
        }
        self.close_diff_view(cx);
        self.clear_gutter_hover(cx);
        self.said = None;
        self.notice = None;
        self.blame = Some(BlameState { loading: true, data: None });
        self.refresh_blame(cx);
        cx.notify();
    }

    /// Close Git Annotate and clear any hover/pinned commit cards.
    pub fn close_git_annotate(&mut self, cx: &mut Context<Self>) {
        self.blame_request = self.blame_request.wrapping_add(1);
        self.blame_detail_request = self.blame_detail_request.wrapping_add(1);
        self.blame_refresh_scheduled = false;
        let changed = self.blame.take().is_some()
            | self.blame_hover.take().is_some()
            | self.blame_pinned.take().is_some();
        if changed {
            cx.notify();
        }
    }

    /// Hide the blame hover card without affecting a pinned commit card.
    pub(super) fn clear_blame_hover(&mut self, cx: &mut Context<Self>) {
        if self.blame_hover.take().is_some() {
            cx.notify();
        }
    }

    /// Dismiss the pinned commit detail card and cancel any pending `git show`.
    pub(super) fn clear_blame_pinned(&mut self, cx: &mut Context<Self>) {
        self.blame_detail_request = self.blame_detail_request.wrapping_add(1);
        if self.blame_pinned.take().is_some() {
            cx.notify();
        }
    }

    /// Copy `hash` to the system clipboard and briefly acknowledge it.
    pub(super) fn copy_blame_hash(&mut self, hash: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(hash.to_owned()));
        let short: String = hash.chars().take(8).collect();
        self.said = Some(format!("Copied commit {short}."));
        if let Some(pinned) = &mut self.blame_pinned {
            pinned.copied = true;
        }
        cx.notify();
    }

    /// Schedule a debounced blame refresh after buffer edits so typing does not
    /// spawn `git blame` on every keystroke.
    pub(super) fn schedule_blame_refresh(&mut self, cx: &mut Context<Self>) {
        if self.blame.is_none() || std::mem::replace(&mut self.blame_refresh_scheduled, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BLAME_REFRESH_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.blame_refresh_scheduled = false;
                if this.blame.is_some() {
                    this.refresh_blame(cx);
                }
            });
        })
        .detach();
    }

    /// Run `git blame --porcelain --contents -` off the main thread for the
    /// current editor buffer and update the annotation gutter.
    pub(super) fn refresh_blame(&mut self, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let Some(blame) = &mut self.blame else {
            return;
        };
        blame.loading = true;
        self.blame_request = self.blame_request.wrapping_add(1);
        let request_id = self.blame_request;
        let revision = self.text_revision;
        let store = self.store.clone();
        let config = self.format.as_ref().map(|f| f.config.clone()).unwrap_or_default();
        // O(1) rope snapshot; materialize bytes on the background executor.
        let rope = state.read(cx).text().clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let text = rope.to_string();
                    let bytes = text.as_bytes();
                    match &store {
                        FileStore::Local(path) => {
                            git_blame(path, Some(bytes), &config, &PathResolver::default())
                        }
                        FileStore::Remote { host, remote_path } => {
                            host.git_blame(remote_path, Some(bytes))
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.blame_request != request_id {
                    return;
                }
                let Some(blame_state) = &mut this.blame else {
                    return;
                };
                match result {
                    Ok(file) => {
                        let data = Arc::new(file);
                        // Drop hover/pinned cards if their row/commit no longer matches.
                        if let Some(hover) = &this.blame_hover
                            && data
                                .line_info(hover.row)
                                .is_none_or(|(l, _)| l.commit != hover.commit_idx)
                        {
                            this.blame_hover = None;
                        }
                        if let Some(pinned) = &this.blame_pinned
                            && data
                                .line_info(pinned.row)
                                .is_none_or(|(l, _)| l.commit != pinned.commit_idx)
                        {
                            this.blame_pinned = None;
                            this.blame_detail_request = this.blame_detail_request.wrapping_add(1);
                        }
                        blame_state.data = Some(data);
                        blame_state.loading = false;
                        // If the user kept typing while `git blame` ran, schedule another pass.
                        if this.text_revision != revision {
                            this.schedule_blame_refresh(cx);
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        let had_data = blame_state.data.is_some();
                        if !had_data {
                            this.blame = None;
                            this.blame_hover = None;
                            this.blame_pinned = None;
                        } else {
                            blame_state.loading = false;
                        }
                        this.said = None;
                        this.notice = Some(format!("Git Annotate: {error}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Resolve a window-coordinate Y position inside the blame gutter to a
    /// visible 0-based buffer row using `EditorState::row_bounds`.
    fn blame_row_at_y(&self, y: Pixels, cx: &App) -> Option<(usize, Bounds<Pixels>)> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let state_ref = state.read(cx);
        let visible = state_ref.visible_row_range()?;
        for row in visible {
            if let Some(bounds) = state_ref.row_bounds(row)
                && y >= bounds.origin.y
                && y < bounds.bottom()
            {
                return Some((row, bounds));
            }
        }
        None
    }

    fn blame_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let line_height = state.read(cx).line_height().unwrap_or(px(20.));
        let delta_y = match event.delta {
            ScrollDelta::Pixels(p) => f64::from(f32::from(p.y)),
            ScrollDelta::Lines(l) => f64::from(l.y) * f64::from(f32::from(line_height)),
        };
        if delta_y != 0.0 {
            state.update(cx, |s, cx| s.scroll_by_y_f64(delta_y, cx));
            self.clear_blame_hover(cx);
            cx.notify();
        }
    }

    fn blame_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = self.blame.as_ref().and_then(|b| b.data.clone()) else {
            self.clear_blame_hover(cx);
            return;
        };
        let Some((row, row_bounds)) = self.blame_row_at_y(event.position.y, cx) else {
            self.clear_blame_hover(cx);
            return;
        };
        let Some((line, _)) = data.line_info(row) else {
            self.clear_blame_hover(cx);
            return;
        };
        self.clear_gutter_hover(cx);
        if self.blame_hover.as_ref().is_some_and(|h| h.row == row && h.commit_idx == line.commit) {
            return;
        }
        let anchor = point(row_bounds.origin.x + px(4.), row_bounds.origin.y);
        self.blame_hover = Some(BlameHover { row, commit_idx: line.commit, anchor });
        cx.notify();
    }

    fn blame_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let Some(data) = self.blame.as_ref().and_then(|b| b.data.clone()) else {
            return;
        };
        let Some((row, row_bounds)) = self.blame_row_at_y(event.position.y, cx) else {
            self.clear_blame_pinned(cx);
            return;
        };
        let Some((line, commit)) = data.line_info(row) else {
            self.clear_blame_pinned(cx);
            return;
        };
        // Clicking the already-pinned row toggles the commit card closed.
        if self.blame_pinned.as_ref().is_some_and(|p| p.row == row && p.commit_idx == line.commit) {
            self.clear_blame_pinned(cx);
            return;
        }
        let anchor = point(row_bounds.origin.x + px(4.), row_bounds.origin.y);
        self.blame_hover = None;
        self.blame_detail_request = self.blame_detail_request.wrapping_add(1);
        let request_id = self.blame_detail_request;

        if commit.is_uncommitted {
            self.blame_pinned = Some(BlamePinned {
                row,
                commit_idx: line.commit,
                anchor,
                full_message: Some(Ok("Modified in working tree or unsaved buffer.".to_owned())),
                copied: false,
            });
            cx.notify();
            return;
        }

        let hash = commit.hash.clone();
        self.blame_pinned = Some(BlamePinned {
            row,
            commit_idx: line.commit,
            anchor,
            full_message: None,
            copied: false,
        });
        cx.notify();

        let store = self.store.clone();
        let config = self.format.as_ref().map(|f| f.config.clone()).unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let message = cx
                .background_executor()
                .spawn(async move {
                    match &store {
                        FileStore::Local(path) => {
                            git_commit_message(path, &hash, &config, &PathResolver::default())
                        }
                        FileStore::Remote { host, remote_path } => {
                            host.git_commit_message(remote_path, &hash)
                        }
                    }
                    .map_err(|err| err.to_string())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.blame_detail_request == request_id
                    && let Some(pinned) = &mut this.blame_pinned
                {
                    pinned.full_message = Some(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn blame_context_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let mut menu = NativeMenu::new();
        if let Some(data) = self.blame.as_ref().and_then(|b| b.data.as_ref())
            && let Some((row, _)) = self.blame_row_at_y(event.position.y, cx)
            && let Some((_, commit)) = data.line_info(row)
            && !commit.is_uncommitted
        {
            menu = menu
                .menu(
                    format!("Copy Commit Hash ({})", commit.short_hash),
                    Box::new(CopyBlameHash(commit.hash.clone())),
                )
                .separator();
        }
        menu = menu.menu("Close Git Annotate", Box::new(ToggleGitAnnotate));
        menu.show(event.position, window, cx);
    }

    /// Slim header bar shown above the editor when Git Annotate is active
    /// outside session-change mode (session mode places its toggle button in
    /// the session header instead).
    pub(super) fn render_blame_header(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.session_baseline.is_some() || self.diff_view.is_some() {
            return None;
        }
        let blame = self.blame.as_ref()?;
        let status = match (&blame.data, blame.loading) {
            (None, _) => "Loading…".to_owned(),
            (Some(data), true) => format!("{} lines · Updating…", data.lines.len()),
            (Some(data), false) => {
                let committed = data.commits.iter().filter(|c| !c.is_uncommitted).count();
                let noun = if committed == 1 { "commit" } else { "commits" };
                format!("{committed} {noun}")
            }
        };
        Some(
            div()
                .debug_selector(|| "editor-blame-header".to_owned())
                .flex_none()
                .h(px(26.))
                .px_3()
                .flex()
                .items_center()
                .gap_2()
                .bg(theme::crust())
                .border_b_1()
                .border_color(theme::surface0())
                .text_size(px(11.))
                .text_color(theme::subtext())
                .child(div().font_weight(gpui_kit::FontWeight::MEDIUM).child("Git Annotate"))
                .child(div().text_color(theme::overlay()).child("·"))
                .child(div().text_color(theme::overlay()).child(status))
                .child(div().flex_1())
                .child(
                    blame_header_button("editor-blame-refresh", "Refresh")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_blame(cx))),
                )
                .child(
                    blame_header_button("editor-blame-close", "Close")
                        .on_click(cx.listener(|this, _, _, cx| this.close_git_annotate(cx))),
                )
                .into_any_element(),
        )
    }

    /// Left-side Git Annotate gutter painted pixel-aligned with `EditorState`'s
    /// laid-out buffer rows.
    pub(super) fn render_blame_gutter(
        &self,
        state: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let blame = self.blame.as_ref()?;
        let data = blame.data.clone();
        let loading = blame.loading;
        let state_for_paint = state.clone();
        let hovered_commit = self.blame_hover.as_ref().map(|h| h.commit_idx);
        let pinned_commit = self.blame_pinned.as_ref().map(|p| p.commit_idx);

        let painter = canvas(
            |_, _, _| (),
            move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
                let mono = theme::mono_font();
                let ui_font = window.text_style().font_family.clone();
                let text_system = window.text_system().clone();
                let font_size = px(11.);

                let Some(data) = &data else {
                    if loading {
                        let label = SharedString::from("Loading annotations…");
                        let run = TextRun {
                            len: label.len(),
                            font: Font {
                                family: ui_font,
                                features: Default::default(),
                                fallbacks: None,
                                weight: Default::default(),
                                style: Default::default(),
                            },
                            color: theme::overlay(),
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = text_system.shape_line(label, font_size, &[run], None);
                        let _ = shaped.paint(
                            point(bounds.origin.x + px(12.), bounds.origin.y + px(8.)),
                            px(18.),
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                    return;
                };

                let (line_height, cursor_row, visible_rows) = {
                    let state_ref = state_for_paint.read(cx);
                    let Some(visible) = state_ref.visible_row_range() else {
                        return;
                    };
                    let line_height = state_ref.line_height().unwrap_or(px(20.));
                    let cursor_row = state_ref.cursor_position().line as usize;
                    let rows: Vec<(usize, Bounds<Pixels>)> = visible
                        .filter_map(|row| state_ref.row_bounds(row).map(|b| (row, b)))
                        .collect();
                    (line_height, cursor_row, rows)
                };
                let active_commit = hovered_commit
                    .or(pinned_commit)
                    .or_else(|| data.line_info(cursor_row).map(|(l, _)| l.commit));

                let mono_font = Font {
                    family: mono,
                    features: Default::default(),
                    fallbacks: None,
                    weight: Default::default(),
                    style: Default::default(),
                };
                let sans_font = Font {
                    family: ui_font,
                    features: Default::default(),
                    fallbacks: None,
                    weight: Default::default(),
                    style: Default::default(),
                };
                let mono_id = text_system.resolve_font(&mono_font);
                let approx_char_w =
                    f32::from(text_system.layout_width(mono_id, font_size, 'm')).max(6.0);

                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    let mut last_commit: Option<usize> = None;
                    for (row, row_bounds) in visible_rows {
                        let row_top = row_bounds.origin.y;
                        let row_height = row_bounds.size.height;
                        let Some((line, commit)) = data.line_info(row) else {
                            continue;
                        };
                        let is_active_commit = active_commit == Some(line.commit);
                        let is_cursor_row = row == cursor_row;

                        if is_active_commit {
                            let tint = if commit.is_uncommitted {
                                theme::green().opacity(0.11)
                            } else {
                                theme::blue().opacity(0.11)
                            };
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(bounds.origin.x, row_top),
                                    size(bounds.size.width, row_height),
                                ),
                                tint,
                            ));
                        } else if is_cursor_row {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(bounds.origin.x, row_top),
                                    size(bounds.size.width, row_height),
                                ),
                                theme::surface0().opacity(0.35),
                            ));
                        }

                        // Left recency heat bar.
                        window.paint_quad(fill(
                            Bounds::new(
                                point(bounds.origin.x, row_top),
                                size(px(HEAT_BAR_WIDTH), row_height),
                            ),
                            heat_color(data, commit),
                        ));

                        let group_start = data.is_group_start(row);
                        if group_start && row > 0 {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(bounds.origin.x + px(HEAT_BAR_WIDTH), row_top),
                                    size(bounds.size.width - px(HEAT_BAR_WIDTH), px(1.)),
                                ),
                                theme::surface0().opacity(0.65),
                            ));
                        }

                        // Show text on the first row of each commit block, plus
                        // the top visible row when a block started above viewport.
                        let show_label = group_start || last_commit != Some(line.commit);
                        last_commit = Some(line.commit);
                        if !show_label {
                            continue;
                        }

                        let gutter_w = f32::from(bounds.size.width);
                        let left_x = bounds.origin.x + px(HEAT_BAR_WIDTH + 6.0);
                        let right_pad = px(8.0);

                        // 1. Short commit hash (7 chars) on the left.
                        let hash_text: SharedString = if commit.is_uncommitted {
                            SharedString::from("·······")
                        } else {
                            SharedString::from(
                                commit.short_hash.chars().take(7).collect::<String>(),
                            )
                        };
                        let hash_color = if commit.is_uncommitted {
                            theme::green().opacity(0.8)
                        } else if is_active_commit {
                            theme::blue()
                        } else {
                            theme::overlay()
                        };
                        let hash_run = TextRun {
                            len: hash_text.len(),
                            font: mono_font.clone(),
                            color: hash_color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let hash_line =
                            text_system.shape_line(hash_text, font_size, &[hash_run], None);
                        let hash_w = hash_line.width;
                        let _ = hash_line.paint(
                            point(left_x, row_top),
                            line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );

                        // 2. Date right-aligned.
                        let date_text: SharedString = if commit.is_uncommitted {
                            SharedString::from("local")
                        } else {
                            SharedString::from(format_blame_date(commit.author_time))
                        };
                        let date_run = TextRun {
                            len: date_text.len(),
                            font: mono_font.clone(),
                            color: if is_active_commit {
                                theme::subtext()
                            } else {
                                theme::overlay()
                            },
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let date_line =
                            text_system.shape_line(date_text, font_size, &[date_run], None);
                        let date_w = date_line.width;
                        let date_x = bounds.right() - right_pad - date_w;
                        let _ = date_line.paint(
                            point(date_x, row_top),
                            line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );

                        // 3. Author name in the remaining middle space.
                        let author_x = left_x + hash_w + px(6.0);
                        let avail_w = f32::from(date_x - author_x - px(6.0)).max(0.0);
                        if avail_w >= approx_char_w * 2.0 && gutter_w >= 140.0 {
                            let max_chars =
                                ((avail_w / (approx_char_w * 0.92)).floor() as usize).max(2);
                            let raw_author = if commit.is_uncommitted {
                                "Uncommitted"
                            } else if commit.author.is_empty() {
                                "Unknown"
                            } else {
                                commit.author.as_str()
                            };
                            let author_text =
                                SharedString::from(abbreviate_author(raw_author, max_chars));
                            let author_color = if commit.is_uncommitted {
                                theme::green()
                            } else if is_active_commit || is_cursor_row {
                                theme::text()
                            } else {
                                theme::subtext()
                            };
                            let author_run = TextRun {
                                len: author_text.len(),
                                font: sans_font.clone(),
                                color: author_color,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            };
                            let author_line =
                                text_system.shape_line(author_text, font_size, &[author_run], None);
                            let _ = author_line.paint(
                                point(author_x, row_top),
                                line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }
                    }
                });
            },
        )
        .size_full();

        Some(
            div()
                .id("editor-blame-gutter")
                .debug_selector(|| "editor-blame-gutter".to_owned())
                .flex_none()
                .w(px(BLAME_GUTTER_WIDTH))
                .h_full()
                .overflow_hidden()
                .bg(theme::crust())
                .border_r_1()
                .border_color(theme::surface0())
                .cursor_pointer()
                .on_scroll(cx.listener(Self::blame_scroll_wheel))
                .on_mouse_move(cx.listener(Self::blame_mouse_move))
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    if !hovered {
                        this.clear_blame_hover(cx);
                    }
                }))
                .on_mouse_down(MouseButton::Left, cx.listener(Self::blame_mouse_down))
                .on_mouse_down(MouseButton::Right, cx.listener(Self::blame_context_menu))
                .child(painter)
                .into_any_element(),
        )
    }

    /// Floating commit card: pinned interactive popover takes precedence over
    /// the lightweight hover card.
    pub(super) fn render_blame_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let data = self.blame.as_ref()?.data.as_ref()?;
        let now_secs = (time::now_ms() / 1000) as i64;

        if let Some(pinned) = &self.blame_pinned {
            let (line, commit) = data.line_info(pinned.row)?;
            let mut card = div()
                .id("editor-blame-pinned")
                .debug_selector(|| "editor-blame-pinned".to_owned())
                .w(px(420.))
                .max_w(px(520.))
                .rounded_md()
                .bg(theme::surface0())
                .border_1()
                .border_color(theme::surface1())
                .shadow_md()
                .occlude()
                .px_3()
                .py_2()
                .text_size(px(12.))
                .text_color(theme::text())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            if commit.is_uncommitted {
                card = card
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme::green())
                                    .child("Not Committed Yet"),
                            )
                            .child(blame_header_button("blame-pinned-close", "Close").on_click(
                                cx.listener(|this, _, _, cx| this.clear_blame_pinned(cx)),
                            )),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child("Line modified in the working tree or unsaved editor buffer."),
                    );
            } else {
                let date = format_blame_date(commit.author_time);
                let age = format_relative_time(commit.author_time, now_secs);
                let hash_for_copy = commit.hash.clone();
                let copy_label = if pinned.copied { "Copied" } else { "Copy hash" };
                let body_block: AnyElement = match &pinned.full_message {
                    None => div()
                        .mt_2()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child("Loading commit message…")
                        .into_any_element(),
                    Some(Ok(message)) => div()
                        .id("blame-pinned-body")
                        .mt_2()
                        .px_2()
                        .py_1p5()
                        .rounded_sm()
                        .bg(theme::crust())
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .text_size(px(11.))
                        .text_color(theme::text())
                        .child(SharedString::from(message.clone()))
                        .into_any_element(),
                    Some(Err(_)) => div()
                        .mt_2()
                        .text_size(px(12.))
                        .text_color(theme::text())
                        .child(SharedString::from(commit.summary.clone()))
                        .into_any_element(),
                };
                let author_line = if commit.author_mail.is_empty() {
                    commit.author.clone()
                } else {
                    format!("{} <{}>", commit.author, commit.author_mail)
                };
                card = card
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .font_family(theme::mono_font())
                                    .text_size(px(11.))
                                    .text_color(theme::blue())
                                    .child(commit.short_hash.clone()),
                            )
                            .child(div().text_size(px(11.)).text_color(theme::overlay()).child("·"))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(11.))
                                    .text_color(theme::subtext())
                                    .child(format!("{date} ({age})")),
                            )
                            .child(blame_header_button("blame-copy-hash", copy_label).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.copy_blame_hash(&hash_for_copy, cx);
                                }),
                            ))
                            .child(blame_header_button("blame-pinned-close", "Close").on_click(
                                cx.listener(|this, _, _, cx| this.clear_blame_pinned(cx)),
                            )),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(author_line),
                    )
                    .child(body_block)
                    .when(!line.filename.is_empty(), |card| {
                        card.child(
                            div().mt_1p5().text_size(px(10.)).text_color(theme::overlay()).child(
                                format!(
                                    "{}:{} (line {})",
                                    line.filename, line.orig_line, line.final_line
                                ),
                            ),
                        )
                    });
            }

            return Some(
                deferred(
                    anchored()
                        .position(pinned.anchor)
                        .anchor(Anchor::TopLeft)
                        .snap_to_window()
                        .child(card),
                )
                .into_any_element(),
            );
        }

        let hover = self.blame_hover.as_ref()?;
        let (line, commit) = data.line_info(hover.row)?;
        let mut card = div()
            .debug_selector(|| "editor-blame-hover".to_owned())
            .max_w(px(420.))
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(theme::surface1())
            .shadow_md()
            .px_2p5()
            .py_1p5()
            .text_size(px(12.))
            .text_color(theme::text());

        if commit.is_uncommitted {
            card = card
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme::green())
                        .child("Not Committed Yet"),
                )
                .child(
                    div()
                        .mt_0p5()
                        .text_size(px(11.))
                        .text_color(theme::subtext())
                        .child("Modified in working tree or unsaved buffer"),
                );
        } else {
            let date = format_blame_date(commit.author_time);
            let age = format_relative_time(commit.author_time, now_secs);
            card = card
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.))
                        .child(
                            div()
                                .font_family(theme::mono_font())
                                .text_color(theme::blue())
                                .child(commit.short_hash.clone()),
                        )
                        .child(div().text_color(theme::overlay()).child("·"))
                        .child(div().text_color(theme::subtext()).child(commit.author.clone()))
                        .child(div().text_color(theme::overlay()).child("·"))
                        .child(div().text_color(theme::overlay()).child(format!("{date} ({age})"))),
                )
                .child(
                    div()
                        .mt_1()
                        .text_size(px(12.))
                        .text_color(theme::text())
                        .child(SharedString::from(commit.summary.clone())),
                )
                .child(div().mt_1().text_size(px(10.)).text_color(theme::overlay()).child(
                    format!("Line {} · Click for full message & copy hash", line.final_line),
                ));
        }

        Some(
            deferred(
                anchored()
                    .position(hover.anchor)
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
    pub fn blame_file(&self) -> Option<&BlameFile> {
        self.blame.as_ref().and_then(|b| b.data.as_deref())
    }

    pub fn blame_loading(&self) -> bool {
        self.blame.as_ref().is_some_and(|b| b.loading)
    }

    pub fn blame_hovered_row(&self) -> Option<usize> {
        self.blame_hover.as_ref().map(|h| h.row)
    }

    pub fn blame_pinned_row(&self) -> Option<usize> {
        self.blame_pinned.as_ref().map(|p| p.row)
    }

    pub fn blame_pinned_message(&self) -> Option<&str> {
        self.blame_pinned
            .as_ref()
            .and_then(|p| p.full_message.as_ref())
            .and_then(|res| res.as_deref().ok())
    }

    pub fn blame_row_point(&self, row: usize, cx: &App) -> Option<Point<Pixels>> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let bounds = state.read(cx).row_bounds(row)?;
        Some(point(bounds.origin.x - px(40.), bounds.center().y))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use gpui_kit::{Entity, MouseButton, TestAppContext, VisualTestContext};

    use crate::editor_view::EditorView;

    fn wait_until(
        cx: &mut VisualTestContext,
        what: &str,
        mut ready: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready(cx) {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn init_git_repo(dir: &std::path::Path) -> PathBuf {
        let run = |args: &[&str], author: &str, email: &str, date: &str| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", author)
                .env("GIT_AUTHOR_EMAIL", email)
                .env("GIT_COMMITTER_NAME", author)
                .env("GIT_COMMITTER_EMAIL", email)
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init"], "Alice Dev", "alice@example.com", "1700000000 +0000");
        let file = dir.join("sample.rs");
        std::fs::write(&file, "fn one() {}\nfn two() {}\n").unwrap();
        run(&["add", "sample.rs"], "Alice Dev", "alice@example.com", "1700000000 +0000");
        run(
            &["commit", "-m", "Add initial functions\n\nBody explaining commit one."],
            "Alice Dev",
            "alice@example.com",
            "1700000000 +0000",
        );
        std::fs::write(&file, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
        run(
            &["commit", "-am", "Add third function"],
            "Bob Ops",
            "bob@example.com",
            "1700086400 +0000",
        );
        file
    }

    fn open_editor(
        file: PathBuf,
        cx: &mut TestAppContext,
    ) -> (Entity<EditorView>, &mut VisualTestContext) {
        cx.update(gpui_kit::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(file, None, None, None, None, window, cx)
        });
        wait_until(cx, "editor ready", |cx| view.read_with(cx, |v, cx| v.ready_text(cx).is_some()));
        (view, cx)
    }

    #[gpui_kit::test]
    fn toggle_git_annotate_loads_pins_and_tracks_live_edits(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = init_git_repo(dir.path());
        let (view, cx) = open_editor(file, cx);

        // Toggle Git Annotate via run_command.
        view.update_in(cx, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        wait_until(cx, "blame data loaded", |cx| {
            view.read_with(cx, |v, _| v.is_blame_open() && v.blame_file().is_some())
        });

        view.read_with(cx, |v, _| {
            let blame = v.blame_file().expect("blame loaded");
            assert_eq!(blame.lines.len(), 3);
            assert_eq!(blame.line_info(0).unwrap().1.author, "Alice Dev");
            assert_eq!(blame.line_info(2).unwrap().1.author, "Bob Ops");
        });

        // Paint a frame so EditorState computes row_bounds and BlameGutter aligns.
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });

        // Hover row 0 in the blame gutter.
        let pt0 = view.read_with(cx, |v, cx| v.blame_row_point(0, cx)).expect("row 0 point");
        cx.simulate_mouse_move(pt0, None, Default::default());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.blame_hovered_row(), Some(0));
        });

        // Click row 0 to pin commit detail card and load full commit message.
        cx.simulate_mouse_down(pt0, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(pt0, MouseButton::Left, Default::default());
        wait_until(cx, "pinned commit message loaded", |cx| {
            view.read_with(cx, |v, _| {
                v.blame_pinned_row() == Some(0)
                    && v.blame_pinned_message()
                        .is_some_and(|m| m.contains("Body explaining commit one."))
            })
        });

        // Clicking the same row again toggles the pinned commit card closed.
        cx.simulate_mouse_down(pt0, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(pt0, MouseButton::Left, Default::default());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.is_blame_open());
            assert_eq!(v.blame_pinned_row(), None);
        });

        // Re-pin row 0, then Escape closes only the pinned card (keeping blame gutter open).
        cx.simulate_mouse_down(pt0, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(pt0, MouseButton::Left, Default::default());
        wait_until(cx, "re-pinned row 0", |cx| {
            view.read_with(cx, |v, _| v.blame_pinned_row() == Some(0))
        });
        view.update_in(cx, |v, window, cx| v.focus(window, cx));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.is_blame_open());
            assert_eq!(v.blame_pinned_row(), None);
        });

        // Live edit marks the modified line as uncommitted after refresh.
        view.update_in(cx, |v, window, cx| {
            v.set_text_for_test("fn one() {}\nfn two_edited() {}\nfn three() {}\n", window, cx);
            v.refresh_blame(cx);
        });
        wait_until(cx, "live edit reflected in blame", |cx| {
            view.read_with(cx, |v, _| {
                v.blame_file().and_then(|b| b.line_info(1)).is_some_and(|(_, c)| c.is_uncommitted)
            })
        });

        // Toggle off cleanly removes blame state.
        view.update_in(cx, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        view.read_with(cx, |v, _| {
            assert!(!v.is_blame_open());
            assert!(v.blame_file().is_none());
            assert!(v.blame_pinned_row().is_none());
        });
    }

    #[gpui_kit::test]
    fn git_annotate_on_untracked_file_closes_gutter_and_reports_notice(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _ = init_git_repo(dir.path());
        let untracked = dir.path().join("untracked.rs");
        std::fs::write(&untracked, "fn brand_new() {}\n").unwrap();
        let (view, cx) = open_editor(untracked, cx);

        view.update_in(cx, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        wait_until(cx, "untracked error reported", |cx| {
            view.read_with(cx, |v, _| {
                !v.is_blame_open()
                    && v.notice.as_deref().is_some_and(|n| n.contains("not tracked by Git"))
            })
        });
    }
}
