//! Leaf types, GPUI actions, and stateless rendering helpers for the built-in
//! editor's left-side Git Annotate (`git blame`) gutter and commit cards.
//!
//! Kept free of `super::*` imports so `editor_view.rs -> editor_view/blame.rs`
//! stays acyclic.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::EditorState;
use gpui_kit::{
    Action, Anchor, AnyElement, App, Bounds, ContentMask, Entity, Font, FontWeight, Hsla,
    MouseButton, Pixels, Point, SharedString, TextAlign, TextRun, Window, anchored, canvas,
    deferred, div, fill, point, prelude::*, px, size,
};
use tempest_core::config::{AppConfig, PathResolver};
use tempest_core::time;
pub(super) use tempest_core::vcs::git_blame::BlameFile;
use tempest_core::vcs::git_blame::{
    BlameCommit, BlameError, BlameLine, abbreviate_author, format_blame_date, format_relative_time,
};
use tempest_ui::theme;

pub(super) fn run_local_blame(
    path: &Path,
    bytes: &[u8],
    config: &AppConfig,
) -> Result<BlameFile, BlameError> {
    tempest_core::vcs::git_blame(path, Some(bytes), config, &PathResolver::default())
}

pub(super) fn run_local_commit_message(
    path: &Path,
    hash: &str,
    config: &AppConfig,
) -> Result<String, BlameError> {
    tempest_core::vcs::git_commit_message(path, hash, config, &PathResolver::default())
}

/// Width of the left-side Git Annotate gutter in logical pixels.
pub(super) const BLAME_GUTTER_WIDTH: f32 = 244.0;
/// Width of the recency heat strip along the left edge of the gutter.
const HEAT_BAR_WIDTH: f32 = 3.0;
/// Delay before re-running `git blame --contents -` after buffer edits.
pub(super) const BLAME_REFRESH_DELAY: Duration = Duration::from_millis(400);

gpui_kit::actions!(tempest_editor, [ToggleGitAnnotate]);

/// Action emitted from the blame gutter's right-click menu to copy a commit SHA.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = tempest_editor, no_json)]
pub(super) struct CopyBlameHash(pub String);

/// Active Git Annotate state for one editor.
pub(super) struct BlameState {
    pub loading: bool,
    /// True while a background `git blame` process is currently executing.
    pub in_flight: bool,
    /// True when edits or VCS changes occurred while a blame run was in flight.
    pub dirty: bool,
    /// True when an explicit refresh/save/reload wants an immediate follow-up
    /// run as soon as the current in-flight run completes.
    pub refresh_immediately: bool,
    pub data: Option<Arc<BlameFile>>,
}

/// Lightweight hover card for a row under the pointer in the blame gutter.
pub(super) struct BlameHover {
    pub row: usize,
    pub commit_idx: usize,
    pub commit_hash: String,
}

/// Interactive commit detail card pinned by clicking a row in the blame gutter.
pub(super) struct BlamePinned {
    pub row: usize,
    pub commit_idx: usize,
    pub commit_hash: String,
    /// `None` while `git show` is loading the full commit message off-thread.
    pub full_message: Option<Result<String, String>>,
    pub copied: bool,
}

pub(super) fn blame_header_button(
    id: &'static str,
    label: &'static str,
) -> gpui_kit::Stateful<gpui_kit::Div> {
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

/// Resolve a window-coordinate Y position inside the blame gutter to a visible
/// 0-based buffer row using `EditorState::row_bounds`.
pub(super) fn blame_row_at_y(state: &EditorState, y: Pixels) -> Option<(usize, Bounds<Pixels>)> {
    let visible = state.visible_row_range()?;
    for row in visible {
        if let Some(bounds) = state.row_bounds(row)
            && y >= bounds.origin.y
            && y < bounds.bottom()
        {
            return Some((row, bounds));
        }
    }
    None
}

/// Paint the left-side Git Annotate gutter canvas aligned directly to
/// `EditorState::row_bounds` in the same frame.
pub(super) fn paint_blame_gutter_canvas(
    state: Entity<EditorState>,
    data: Option<Arc<BlameFile>>,
    loading: bool,
    hovered_commit: Option<usize>,
    pinned_commit: Option<usize>,
) -> AnyElement {
    canvas(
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
                let state_ref = state.read(cx);
                let Some(visible) = state_ref.visible_row_range() else {
                    return;
                };
                let line_height = state_ref.line_height().unwrap_or(px(20.));
                let cursor_row = state_ref.cursor_position().line as usize;
                let rows: Vec<(usize, Bounds<Pixels>)> =
                    visible.filter_map(|row| state_ref.row_bounds(row).map(|b| (row, b))).collect();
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
                let mut last_labeled_commit: Option<usize> = None;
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
                    // For a partially scrolled wrapped line whose top is above
                    // the viewport, clamp the label inside the visible portion
                    // (or defer to the next row if less than one line height fits).
                    let show_label = group_start || last_labeled_commit != Some(line.commit);
                    if !show_label {
                        continue;
                    }
                    let label_y = row_top.max(bounds.origin.y);
                    if label_y + line_height > row_bounds.bottom() {
                        continue;
                    }
                    last_labeled_commit = Some(line.commit);

                    let gutter_w = f32::from(bounds.size.width);
                    let left_x = bounds.origin.x + px(HEAT_BAR_WIDTH + 6.0);
                    let right_pad = px(8.0);

                    // 1. Short commit hash (7 chars) on the left.
                    let hash_text: SharedString = if commit.is_uncommitted {
                        SharedString::from("·······")
                    } else {
                        SharedString::from(commit.short_hash.chars().take(7).collect::<String>())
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
                    let hash_line = text_system.shape_line(hash_text, font_size, &[hash_run], None);
                    let hash_w = hash_line.width;
                    let _ = hash_line.paint(
                        point(left_x, label_y),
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
                        color: if is_active_commit { theme::subtext() } else { theme::overlay() },
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let date_line = text_system.shape_line(date_text, font_size, &[date_run], None);
                    let date_w = date_line.width;
                    let date_x = bounds.right() - right_pad - date_w;
                    let _ = date_line.paint(
                        point(date_x, label_y),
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
                            point(author_x, label_y),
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
    .size_full()
    .into_any_element()
}

/// Build the slim header bar shown above the editor when Git Annotate is active
/// outside session-change mode.
pub(super) fn build_blame_header(
    blame: &BlameState,
    refresh_button: AnyElement,
    close_button: AnyElement,
) -> AnyElement {
    let status = match (&blame.data, blame.loading) {
        (None, _) => "Loading…".to_owned(),
        (Some(data), true) => format!("{} lines · Updating…", data.lines.len()),
        (Some(data), false) => {
            let committed = data.commits.iter().filter(|c| !c.is_uncommitted).count();
            let noun = if committed == 1 { "commit" } else { "commits" };
            format!("{committed} {noun}")
        }
    };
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
        .child(div().font_weight(FontWeight::MEDIUM).child("Git Annotate"))
        .child(div().text_color(theme::overlay()).child("·"))
        .child(div().text_color(theme::overlay()).child(status))
        .child(div().flex_1())
        .child(refresh_button)
        .child(close_button)
        .into_any_element()
}

/// Build the pinned interactive commit detail card anchored at `anchor`.
pub(super) fn build_blame_pinned_card(
    line: &BlameLine,
    commit: &BlameCommit,
    pinned: &BlamePinned,
    anchor: Point<Pixels>,
    copy_button: Option<AnyElement>,
    close_button: AnyElement,
) -> AnyElement {
    let now_secs = (time::now_ms() / 1000) as i64;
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
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::green())
                            .child("Not Committed Yet"),
                    )
                    .child(close_button),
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
            Some(Err(err)) => div()
                .mt_2()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text())
                        .child(SharedString::from(commit.summary.clone())),
                )
                .child(
                    div()
                        .debug_selector(|| "blame-pinned-error".to_owned())
                        .text_size(px(11.))
                        .text_color(theme::red())
                        .child(format!("Could not load full commit message: {err}")),
                )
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
                    .children(copy_button)
                    .child(close_button),
            )
            .child(div().mt_1().text_size(px(11.)).text_color(theme::subtext()).child(author_line))
            .child(body_block)
            .when(!line.filename.is_empty(), |card| {
                card.child(div().mt_1p5().text_size(px(10.)).text_color(theme::overlay()).child(
                    format!("{}:{} (line {})", line.filename, line.orig_line, line.final_line),
                ))
            });
    }

    deferred(anchored().position(anchor).anchor(Anchor::TopLeft).snap_to_window().child(card))
        .into_any_element()
}

/// Build the lightweight hover preview card anchored at `anchor`.
pub(super) fn build_blame_hover_card(
    line: &BlameLine,
    commit: &BlameCommit,
    anchor: Point<Pixels>,
) -> AnyElement {
    let now_secs = (time::now_ms() / 1000) as i64;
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
                    .font_weight(FontWeight::MEDIUM)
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
            .child(
                div().mt_1().text_size(px(10.)).text_color(theme::overlay()).child(format!(
                    "Line {} · Click for full message & copy hash",
                    line.final_line
                )),
            );
    }

    deferred(anchored().position(anchor).anchor(Anchor::TopLeft).snap_to_window().child(card))
        .into_any_element()
}
