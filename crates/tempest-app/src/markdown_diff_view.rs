//! A Markdown file's changes read rendered: the new document block by
//! block, added blocks on green, removed ones on red and faded, and
//! reworded ones with their removed words struck through and their added
//! words highlighted (`tempest_core::markdown_diff` works out which).

use gpui_kit::component::text::TextView;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, ClickEvent, ScrollHandle, SharedString, Window, div, px};
use tempest_core::markdown_diff::{BlockChange, DiffBlock};

use crate::theme;

/// The rendered diff, scrolling on its own. `id` names this view and the
/// file it shows, so each block's rendered state stays with its file.
pub(crate) fn render(
    id: &str,
    blocks: &[DiffBlock],
    scroll: &ScrollHandle,
    on_link: fn(&SharedString, &ClickEvent, &mut Window, &mut App),
) -> AnyElement {
    let count = |change| blocks.iter().filter(|block| block.change == change).count();
    let (added, removed, changed) =
        (count(BlockChange::Added), count(BlockChange::Removed), count(BlockChange::Changed));
    let summary = if added + removed + changed == 0 {
        "No differences in the rendered text".to_owned()
    } else {
        let mut parts = Vec::new();
        for (n, what) in [(changed, "changed"), (added, "added"), (removed, "removed")] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        format!("Blocks: {}", parts.join(", "))
    };
    let legend = div()
        .flex()
        .items_center()
        .gap_3()
        .pb_2()
        .mb_2()
        .border_b_1()
        .border_color(theme::surface0())
        .text_size(px(11.))
        .text_color(theme::overlay())
        .child(summary)
        .child(div().flex_1())
        .child(swatch(theme::blue(), "Changed"))
        .child(swatch(theme::green(), "Added"))
        .child(swatch(theme::red(), "Removed"));
    let mut column = div()
        .id(SharedString::from(format!("{id}-scroll")))
        .track_scroll(scroll)
        .size_full()
        .min_h_0()
        .overflow_y_scroll()
        .px_4()
        .py_3()
        .flex()
        .flex_col()
        .gap_1()
        .text_size(px(13.))
        .child(legend);
    for (index, block) in blocks.iter().enumerate() {
        column = column.child(render_block(id, index, block, on_link));
    }
    column.into_any_element()
}

fn swatch(color: gpui_kit::Hsla, label: &'static str) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().w(px(3.)).h(px(12.)).rounded_sm().bg(color))
        .child(label)
}

fn render_block(
    id: &str,
    index: usize,
    block: &DiffBlock,
    on_link: fn(&SharedString, &ClickEvent, &mut Window, &mut App),
) -> AnyElement {
    let (bar, background, faded) = match block.change {
        BlockChange::Unchanged => (None, None, false),
        BlockChange::Added => (Some(theme::green()), Some(theme::green().opacity(0.08)), false),
        BlockChange::Removed => (Some(theme::red()), Some(theme::red().opacity(0.08)), true),
        BlockChange::Changed => (Some(theme::blue()), None, false),
    };
    let text = TextView::markdown(
        SharedString::from(format!("{id}-block-{index}")),
        block.markdown.clone(),
    )
    .selectable(true)
    .on_link_click(on_link);
    div()
        .id(SharedString::from(format!("{id}-row-{index}")))
        .debug_selector({
            let kind = match block.change {
                BlockChange::Unchanged => "unchanged",
                BlockChange::Added => "added",
                BlockChange::Removed => "removed",
                BlockChange::Changed => "changed",
            };
            move || format!("markdown-diff-{kind}")
        })
        .w_full()
        .pl_3()
        .pr_2()
        .py_0p5()
        .rounded_r_sm()
        .border_l_3()
        .border_color(bar.unwrap_or(gpui_kit::transparent_black()))
        .when_some(background, |row, background| row.bg(background))
        .when(faded, |row| row.opacity(0.7))
        .child(text)
        .into_any_element()
}

/// Whether a Markdown diff toggle belongs on a file: it is Markdown and
/// has text to show.
pub(crate) fn offers_rendered(path: &str, binary: bool) -> bool {
    !binary && tempest_core::markdown_diff::is_markdown_path(path)
}
