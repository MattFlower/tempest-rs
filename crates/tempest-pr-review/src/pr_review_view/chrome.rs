//! The shapes PR Review's toolbars are built from, so that every bar on
//! the screen uses the same few: a page tab, a status item, a toolbar
//! button and a toggle, a divider between groups, and a segmented pill.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::*;
use gpui_kit::{Hsla, SharedString, div, px};

use tempest_ui::theme;

/// The height of every toolbar row, so bars line up from one to the next.
pub(super) const BAR_HEIGHT: f32 = 34.;

/// One of the pages under the header: a label, an optional count, and a
/// line under it when it is the page shown.
pub(super) fn page_tab(
    id: &'static str,
    label: &'static str,
    count: Option<String>,
    on: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .h_full()
        .px_2()
        .flex()
        .items_center()
        .gap_1p5()
        .cursor_pointer()
        .border_b_2()
        .border_color(if on { theme::blue() } else { gpui_kit::transparent_black() })
        .text_size(px(12.5))
        .text_color(if on { theme::text() } else { theme::subtext() })
        .hover(|style| style.text_color(theme::text()))
        .child(label)
        .children(count.map(|count| {
            div()
                .px_1p5()
                .rounded_full()
                .bg(theme::surface0())
                .text_size(px(10.5))
                .text_color(theme::subtext())
                .child(count)
        }))
}

/// A fact about the pull request: an icon in the fact's colour, then the
/// words in the ordinary muted text. No box: a row of these reads as one
/// line of status rather than as a row of buttons.
pub(super) fn status_item(
    id: &'static str,
    icon: IconName,
    text: String,
    color: Hsla,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(11.5))
        .text_color(theme::subtext())
        .child(Icon::new(icon).with_size(px(12.)).text_color(color))
        .child(text)
}

/// A toolbar button: a ghost button with an icon and, if given, a label.
pub(super) fn tool_button(
    id: impl Into<SharedString>,
    icon: IconName,
    label: Option<&str>,
    tooltip: impl Into<SharedString>,
) -> Button {
    let id: SharedString = id.into();
    let selector = id.to_string();
    let mut button = Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .tooltip(tooltip)
        .debug_selector(move || selector);
    if let Some(label) = label {
        button = button.label(label.to_owned());
    }
    button
}

/// A thin upright line between groups in a toolbar.
pub(super) fn divider() -> gpui_kit::Div {
    div().w(px(1.)).h(px(16.)).mx_1().flex_none().bg(theme::surface1())
}

/// One choice in a row of filters: highlighted when chosen.
pub(super) fn seg_pill(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let id: SharedString = id.into();
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
        .h(px(20.))
        .px_2()
        .flex()
        .items_center()
        .rounded_md()
        .cursor_pointer()
        .text_size(px(11.))
        .when(on, |el| el.bg(theme::surface1()).text_color(theme::text()))
        .when(!on, |el| el.text_color(theme::subtext()))
        .hover(|el| el.bg(theme::surface0()).text_color(theme::text()))
        .child(label.into())
}
