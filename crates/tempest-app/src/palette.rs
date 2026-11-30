//! The command palette's state and list. `AppView` owns it, feeds it keys
//! and runs what it picks.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{App, Entity, IntoElement, SharedString, Window, div, prelude::*, px};
use tempest_core::commands::{COMMANDS, Command, KeybindingOverrides, effective_keystroke_for};
use tempest_core::fuzzy::fuzzy_match;
use tempest_core::keystroke::format_keystroke;

use std::sync::Arc;

use crate::theme;

/// The files "Go to File" chooses from.
pub struct FileList {
    /// The workspace they are in.
    pub root: String,
    /// Which editor the chosen file opens in; `None` follows the settings.
    pub editor: Option<tempest_core::pane::EditorType>,
    /// Paths relative to the workspace.
    pub files: Arc<Vec<String>>,
    /// The workspace is still being read.
    pub loading: bool,
}

/// How many files are offered at once.
const MAX_FILE_MATCHES: usize = 50;

pub struct Palette {
    pub input: Entity<InputState>,
    pub selected: usize,
    /// Set when the palette is choosing a file rather than a command.
    pub files: Option<FileList>,
}

impl Palette {
    pub fn new(files: Option<FileList>, window: &mut Window, cx: &mut App) -> Self {
        use tempest_core::pane::EditorType;
        let placeholder = match files.as_ref().map(|list| list.editor) {
            Some(Some(EditorType::Neovim)) => "Open with Neovim…",
            Some(Some(EditorType::BuiltIn)) => "Open with the built-in editor…",
            Some(None) => "Go to file…",
            None => "Type a command…",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        Self { input, selected: 0, files }
    }

    /// Files matching the query, best first. With no query, the first few.
    pub fn file_matches(&self, cx: &App) -> Vec<String> {
        let Some(list) = &self.files else {
            return Vec::new();
        };
        let query = self.input.read(cx).value();
        let query = query.trim();
        if query.is_empty() {
            return list.files.iter().take(MAX_FILE_MATCHES).cloned().collect();
        }
        let mut scored: Vec<(i32, &String)> = list
            .files
            .iter()
            .filter_map(|file| Some((fuzzy_match(query, file)?.score, file)))
            .collect();
        // Among equals, the shorter path is the likelier target.
        scored.sort_by_key(|(score, file)| (std::cmp::Reverse(*score), file.len()));
        scored.into_iter().take(MAX_FILE_MATCHES).map(|(_, file)| file.clone()).collect()
    }

    /// The list of files, for the palette in its file mode.
    pub fn render_files(&self, matches: &[String]) -> impl IntoElement {
        let mut list = div().id("palette-files").max_h(px(360.)).overflow_y_scroll().py_1();
        if matches.is_empty() {
            let loading = self.files.as_ref().is_some_and(|list| list.loading);
            list = list.child(div().px_3().py_2().text_color(theme::overlay()).child(if loading {
                "Reading the workspace…"
            } else {
                "No matching files"
            }));
        }
        for (index, file) in matches.iter().enumerate() {
            let (folder, name) = match file.rsplit_once('/') {
                Some((folder, name)) => (folder.to_owned(), name.to_owned()),
                None => (String::new(), file.clone()),
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("palette-file-{index}")))
                    .mx_1()
                    .px_3()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded_md()
                    .text_size(px(13.))
                    .when(index == self.selected, |row| row.bg(theme::surface1()))
                    .child(div().flex_none().child(name))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child(folder),
                    ),
            );
        }
        self.frame(list)
    }

    fn frame(&self, list: impl IntoElement) -> impl IntoElement {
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
        let mut list = div().id("palette-list").max_h(px(360.)).overflow_y_scroll().py_1();
        if matches.is_empty() {
            list = list.child(
                div().px_3().py_2().text_color(theme::overlay()).child("No matching commands"),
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
                    .child(div().text_size(px(12.)).text_color(theme::overlay()).child(shortcut)),
            );
        }
        self.frame(list)
    }
}
