//! Small UI primitives and helpers shared across Tempest's view crates.

use gpui_kit::prelude::*;
use gpui_kit::{App, ClickEvent, Hsla, SharedString, Window, div, px};
use tempest_core::files::infer_language;
use tempest_core::vcs::git_changes::ChangeType;

use crate::{ai_context_view, theme};

/// An agent target that browser picks and diff comments can send messages to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickAgent {
    pub id: String,
    pub label: String,
    /// It runs on another machine, where this machine's files are not.
    pub remote: bool,
    /// Expected worktree path, agent kind, and concrete hosted terminal address
    /// (`tN` or `machine/tN`) captured at selection time so asynchronous sends
    /// validate exact target identity instead of routing by terminal ID alone.
    pub worktree: Option<String>,
    pub kind: Option<String>,
    pub address: Option<String>,
    /// Pinned SSH machine target and permanent core id for remote hosted agents.
    pub machine_target: Option<String>,
    pub machine_id: Option<String>,
    /// Pinned per-terminal instance nonce and creation timestamp.
    pub instance: Option<String>,
    pub created_ms: Option<u64>,
}

/// Tree-sitter highlighter language name for a file path.
pub fn highlighter_language(path: &str) -> &'static str {
    if path.to_ascii_lowercase().ends_with(".tsx") {
        return "tsx";
    }
    match infer_language(path) {
        "shell" => "bash",
        "makefile" => "make",
        "plaintext" => "text",
        // Tempest 2 showed TOML with the INI grammar; there is a real one here.
        "ini" if path.to_ascii_lowercase().ends_with(".toml") => "toml",
        other => other,
    }
}

/// Allow only `http://` and `https://` URLs with a non-empty host and no
/// control characters, delegating to the UTF-8-safe helper in `tempest_core`.
pub fn safe_http_url(raw: &str) -> Option<&str> {
    tempest_core::pr::checks::safe_http_url(raw)
}

pub fn open_safe_markdown_link(url: &SharedString, _: &ClickEvent, _: &mut Window, cx: &mut App) {
    if let Some(safe) = safe_http_url(url.as_ref()) {
        cx.open_url(safe);
    }
}

pub fn change_mark(change: ChangeType) -> (&'static str, Hsla) {
    match change {
        ChangeType::Added => ("A", theme::green()),
        ChangeType::Deleted => ("D", theme::red()),
        ChangeType::Modified => ("M", theme::blue()),
        ChangeType::Renamed => ("R", theme::blue()),
        ChangeType::Copied => ("C", theme::blue()),
        ChangeType::Untracked => ("?", theme::green()),
    }
}

/// A path as a file name and the directory it is in.
pub fn split_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, name)) => (name, dir),
        None => (path, ""),
    }
}

pub fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    // Shaped as the small outlined buttons of the worktree toolbar are.
    let id: SharedString = id.into();
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
        .h(px(22.))
        .px_2()
        .flex_none()
        .flex()
        .items_center()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(theme::subtext1())
        .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
        .active(|style| style.bg(theme::surface1()))
        .child(label.into())
}

/// A check box as drawn beside an on-or-off choice: filled and ticked when on.
pub fn check_box(on: bool) -> gpui_kit::Div {
    use gpui_kit::component::Sizable as _;
    div()
        .size(px(14.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(if on { theme::blue() } else { theme::overlay() })
        .when(on, |square| {
            square.bg(theme::blue()).text_color(theme::crust()).child(
                gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Check)
                    .with_size(px(11.)),
            )
        })
}

pub fn section(title: String) -> gpui_kit::Div {
    div()
        .px_3()
        .pt_2()
        .pb_1()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.))
        .text_color(theme::overlay())
        .child(title)
}

/// One file in a list: its change, its name, and the directory it is in.
pub fn file_row(
    id: String,
    path: &str,
    change: ChangeType,
    selected: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    file_row_marked(id, path, change, selected, false)
}

/// The same, with the marker of a file an agent changed.
pub fn file_row_marked(
    id: String,
    path: &str,
    change: ChangeType,
    selected: bool,
    ai: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (name, dir) = split_path(path);
    let (mark, color) = change_mark(change);
    div()
        .id(SharedString::from(id))
        .mx_1()
        .px_2()
        .h(px(24.))
        .flex()
        .items_center()
        .gap_2()
        .rounded_sm()
        .cursor_pointer()
        .text_size(px(12.))
        .when(selected, |row| row.bg(theme::surface1()))
        .hover(|style| style.bg(theme::surface0()))
        .child(div().w(px(10.)).flex_none().text_color(color).child(mark))
        .child(div().flex_none().max_w(px(180.)).truncate().child(name.to_owned()))
        .when(ai, |row| row.child(ai_context_view::marker()))
        .child(
            div()
                .flex_1()
                .truncate()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(dir.to_owned()),
        )
}
