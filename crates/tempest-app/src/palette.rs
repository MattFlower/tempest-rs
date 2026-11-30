//! The command palette's state and list. `AppView` owns it, feeds it keys
//! and runs what it picks.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{App, Entity, IntoElement, SharedString, Window, div, prelude::*, px};
use tempest_core::commands::{COMMANDS, Command, KeybindingOverrides, effective_keystroke_for};
use tempest_core::fuzzy::fuzzy_match;
use tempest_core::keystroke::format_keystroke;

use crate::theme;

pub struct Palette {
    pub input: Entity<InputState>,
    pub selected: usize,
}

impl Palette {
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Type a command…"));
        Self { input, selected: 0 }
    }

    /// Commands matching the query, best first. With no query, registry order.
    pub fn matches(&self, available: &dyn Fn(&str) -> bool, cx: &App) -> Vec<&'static Command> {
        let query = self.input.read(cx).value();
        let query = query.trim();
        let mut scored: Vec<(i32, &'static Command)> = COMMANDS
            .iter()
            .filter(|command| available(command.id))
            .filter_map(|command| Some((fuzzy_match(query, command.label)?.score, command)))
            .collect();
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().map(|(_, command)| command).collect()
    }

    pub fn move_selection(&mut self, step: isize, count: usize) {
        if count > 0 {
            self.selected = (self.selected as isize + step).rem_euclid(count as isize) as usize;
        }
    }

    pub fn render(
        &self,
        matches: &[&'static Command],
        overrides: Option<&KeybindingOverrides>,
    ) -> impl IntoElement {
        let mut list = div()
            .id("palette-list")
            .max_h(px(360.))
            .overflow_y_scroll()
            .py_1();
        if matches.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_color(theme::overlay())
                    .child("No matching commands"),
            );
        }
        for (index, command) in matches.iter().enumerate() {
            let shortcut = effective_keystroke_for(command.id, overrides)
                .map(format_keystroke)
                .unwrap_or_default();
            list = list.child(
                div()
                    .id(SharedString::from(format!("palette-{}", command.id)))
                    .mx_1()
                    .px_3()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .justify_between()
                    .rounded_md()
                    .text_size(px(13.))
                    .when(index == self.selected, |row| row.bg(theme::surface1()))
                    .child(command.label)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child(shortcut),
                    ),
            );
        }
        div()
            .w(px(560.))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .child(div().p_2().child(Input::new(&self.input).appearance(false)))
            .child(div().h(px(1.)).bg(theme::surface1()))
            .child(list)
    }
}
