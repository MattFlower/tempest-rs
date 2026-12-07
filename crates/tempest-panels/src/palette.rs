//! The command palette's state and list. `AppView` owns it, feeds it keys
//! and runs what it picks.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{App, ClickEvent, Entity, IntoElement, SharedString, Window, div, prelude::*, px};
use tempest_core::commands::{COMMANDS, Command, KeybindingOverrides, effective_keystroke_for};
use tempest_core::fuzzy::fuzzy_match;
use tempest_core::keystroke::format_keystroke;

use std::sync::Arc;

use tempest_ui::theme;

/// Text with the characters a query matched picked out.
fn marked(text: &str, matched: &[usize]) -> gpui_kit::StyledText {
    let style = gpui_kit::HighlightStyle {
        color: Some(theme::blue()),
        font_weight: Some(gpui_kit::FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let highlights = marked_ranges(text, matched).into_iter().map(|range| (range, style));
    gpui_kit::StyledText::new(text.to_owned()).with_highlights(highlights.collect::<Vec<_>>())
}

/// The bytes of the characters at some positions, runs joined.
fn marked_ranges(text: &str, matched: &[usize]) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (index, (start, c)) in text.char_indices().enumerate() {
        if !matched.contains(&index) {
            continue;
        }
        let end = start + c.len_utf8();
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }
    ranges
}

/// The files "Go to File" chooses from.
pub struct FileList {
    /// The worktree they are in.
    pub root: String,
    /// Which editor the chosen file opens in; `None` follows the settings.
    pub editor: Option<tempest_core::pane::EditorType>,
    /// Paths relative to the worktree.
    pub files: Arc<Vec<String>>,
    /// The worktree is still being read.
    pub loading: bool,
    /// The list is of files opened lately, newest first, as full paths.
    pub recent: bool,
    /// Set when the list is of scripts to run, not files: one for each
    /// entry of `files`, which then holds what is shown for it.
    pub scripts: Option<Arc<Vec<ScriptChoice>>>,
}

/// A script "Run Script" offers.
#[derive(Clone, Debug)]
pub struct ScriptChoice {
    /// Where it is declared: the repository's settings or a build file.
    pub source: &'static str,
    pub name: String,
    pub script: Option<String>,
    pub script_path: Option<String>,
    pub parameters: Vec<tempest_core::config::ScriptParameter>,
    pub output_behavior: tempest_core::types::ScriptOutputBehavior,
}

impl ScriptChoice {
    /// What the list shows and matches: the source, then the name.
    pub fn shown(&self) -> String {
        format!("{}/{}", self.source, self.name)
    }
}

/// What a click on a row of the palette does, given the row's place.
pub type Pick<'a> = &'a mut dyn FnMut(usize) -> OnClick;

/// What a click does.
pub type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// How many files are offered at once.
const MAX_FILE_MATCHES: usize = 50;

/// One file offered, with the characters of it the query matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMatch {
    pub file: String,
    pub matched: Vec<usize>,
}

/// The files that matched a query, best first: what the list shows and
/// the keys choose from, until the query or the files change.
pub struct FileMatches {
    pub query: String,
    /// The list they were found in, to tell when it has been replaced.
    files: Arc<Vec<String>>,
    pub found: Vec<FileMatch>,
}

/// The files matching a query, best first, as Tempest 2 ranks them. With
/// no query, the first few. Run off the main thread: the list can be long.
pub fn match_files(query: &str, files: &[String], recent: bool) -> Vec<FileMatch> {
    let query = query.trim();
    if query.is_empty() {
        let first = files.iter().take(MAX_FILE_MATCHES);
        return first.map(|file| FileMatch { file: file.clone(), matched: Vec::new() }).collect();
    }
    let mut scored: Vec<(i32, &String, Vec<usize>)> = files
        .iter()
        .filter_map(|file| {
            let found = fuzzy_match(query, file)?;
            Some((found.score, file, found.indices))
        })
        .collect();
    // Recent files stay newest first: that order is their point.
    if !recent {
        // Among equals, the shorter path is the likelier target.
        scored.sort_by_key(|(score, file, _)| (std::cmp::Reverse(*score), file.len()));
    }
    scored
        .into_iter()
        .take(MAX_FILE_MATCHES)
        .map(|(_, file, matched)| FileMatch { file: file.clone(), matched })
        .collect()
}

pub struct Palette {
    pub input: Entity<InputState>,
    pub selected: usize,
    /// Set when the palette is choosing a file rather than a command.
    pub files: Option<FileList>,
    /// The files that matched the query last looked for.
    pub file_matches: Option<FileMatches>,
    /// The query and list being looked in, and the looking, dropped (and
    /// so stopped) when another begins.
    pub matching: Option<(String, Arc<Vec<String>>, gpui_kit::Task<()>)>,
    /// What to do once the files matching the query as it is are found.
    pub pending: Option<Pending>,
}

/// An action asked for while the matches were still being looked for,
/// with what it was asked for in: done only if they are still so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub action: PaletteAction,
    /// The query when it was asked for.
    pub query: String,
    /// The worktree selected when it was asked for.
    pub worktree: Option<String>,
}

/// What was asked of a file palette before its matches were found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    /// Open the file selected (Enter).
    Choose,
    /// Open it in a pane to one side.
    Beside { left: bool },
}

impl Palette {
    pub fn new(files: Option<FileList>, window: &mut Window, cx: &mut App) -> Self {
        use tempest_core::pane::EditorType;
        let placeholder = match files.as_ref().map(|list| list.editor) {
            _ if files.as_ref().is_some_and(|list| list.scripts.is_some()) => "Run a script…",
            _ if files.as_ref().is_some_and(|list| list.recent) => "Open a recent file…",
            Some(Some(EditorType::Neovim)) => "Open with Neovim…",
            Some(Some(EditorType::BuiltIn)) => "Open with the built-in editor…",
            Some(None) => "Go to file…",
            None => "Type a command…",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        Self { input, selected: 0, files, file_matches: None, matching: None, pending: None }
    }

    /// The query as typed, without the spaces around it.
    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    /// The files matching the query, best first, as last found: those of
    /// an earlier query while a newer one is still being looked for.
    pub fn file_matches(&self) -> &[FileMatch] {
        self.file_matches.as_ref().map_or(&[], |matches| matches.found.as_slice())
    }

    /// The query and list to look for files in, when what was found is
    /// not of them: `None` when it is, or the palette is not of files.
    pub fn file_matches_wanted(&self, cx: &App) -> Option<(String, Arc<Vec<String>>, bool)> {
        let list = self.files.as_ref()?;
        let query = self.query(cx);
        let current = self.file_matches.as_ref().is_some_and(|matches| {
            matches.query == query && Arc::ptr_eq(&matches.files, &list.files)
        });
        (!current).then(|| (query, list.files.clone(), list.recent))
    }

    /// Keep what was found for a query in a list, if they are still the
    /// palette's. Returns whether they were.
    pub fn found_files(
        &mut self,
        query: String,
        files: Arc<Vec<String>>,
        found: Vec<FileMatch>,
        cx: &App,
    ) -> bool {
        let still = self.query(cx) == query
            && self.files.as_ref().is_some_and(|list| Arc::ptr_eq(&list.files, &files));
        if still {
            // A selection moved through the rows of an earlier query stays
            // on one that is there.
            self.selected = self.selected.min(found.len().saturating_sub(1));
            self.file_matches = Some(FileMatches { query, files, found });
        }
        still
    }

    /// The list of files, for the palette in its file mode.
    pub fn render_files(&self, pick: Pick) -> impl IntoElement {
        let matches = self.file_matches();
        let mut list = div().id("palette-files").max_h(px(360.)).overflow_y_scroll().py_1();
        let scripts = self.files.as_ref().is_some_and(|list| list.scripts.is_some());
        if matches.is_empty() {
            let loading = self.files.as_ref().is_some_and(|list| list.loading);
            list = list.child(div().px_3().py_2().text_color(theme::overlay()).child(if loading {
                "Reading the worktree…"
            } else if scripts {
                "No matching scripts"
            } else if self.files.as_ref().is_some_and(|list| list.recent) {
                "No recent files"
            } else {
                "No matching files"
            }));
        }
        for (index, FileMatch { file, matched }) in matches.iter().enumerate() {
            // A script's name may hold a slash; its source does not.
            let split = if scripts { file.split_once('/') } else { file.rsplit_once('/') };
            let (folder, name) = match split {
                Some((folder, name)) => (folder.to_owned(), name.to_owned()),
                None => (String::new(), file.clone()),
            };
            // The characters that matched, in the name and in the folder.
            let name_starts = file.chars().count() - name.chars().count();
            let in_name: Vec<usize> =
                matched.iter().filter_map(|index| index.checked_sub(name_starts)).collect();
            let whole_folder = folder.chars().count();
            // A recent file's folder is shown from the worktree down.
            let root = self.files.as_ref().map(|list| list.root.as_str()).unwrap_or_default();
            let folder = match folder.strip_prefix(root) {
                Some(inside) if !root.is_empty() => inside.trim_start_matches('/').to_owned(),
                _ => folder,
            };
            // The folder may be shown without the worktree's part of it.
            let hidden = whole_folder - folder.chars().count();
            let in_folder: Vec<usize> = matched
                .iter()
                .filter(|index| **index < whole_folder)
                .filter_map(|index| index.checked_sub(hidden))
                .collect();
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
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(pick(index))
                    .when(index == self.selected, |row| row.bg(theme::surface1()))
                    .child(div().flex_none().child(marked(&name, &in_name)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child(marked(&folder, &in_folder)),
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
        query: &str,
        overrides: Option<&KeybindingOverrides>,
        pick: Pick,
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
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(pick(index))
                    .when(index == self.selected, |row| row.bg(theme::surface1()))
                    .child(marked(
                        command.label,
                        &fuzzy_match(query.trim(), command.label)
                            .map(|found| found.indices)
                            .unwrap_or_default(),
                    ))
                    .child(div().text_size(px(12.)).text_color(theme::overlay()).child(shortcut)),
            );
        }
        self.frame(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matched_characters_become_byte_ranges() {
        assert_eq!(marked_ranges("palette", &[0, 1, 4]), [0..2, 4..5]);
        // Positions count characters; ranges count bytes.
        assert_eq!(marked_ranges("été.rs", &[1, 2, 5]), [2..5, 7..8]);
        assert!(marked_ranges("abc", &[9]).is_empty());
    }

    #[test]
    fn files_are_ranked_by_score_then_length_and_recent_ones_keep_their_order() {
        let files: Vec<String> =
            ["src/lib/main.rs", "src/main.rs", "main.rs", "docs/notes.md", "src/mainly.rs"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        let shown = |found: Vec<FileMatch>| -> Vec<String> {
            found.into_iter().map(|found| found.file).collect()
        };
        // What the list showed before matching moved off the main thread.
        let mut expected: Vec<(i32, &String)> = files
            .iter()
            .filter_map(|file| Some((fuzzy_match("main", file)?.score, file)))
            .collect();
        expected.sort_by_key(|(score, file)| (std::cmp::Reverse(*score), file.len()));
        let expected: Vec<String> = expected.into_iter().map(|(_, file)| file.clone()).collect();
        assert_eq!(shown(match_files(" main ", &files, false)), expected);
        assert!(!expected.contains(&"docs/notes.md".to_owned()));
        // Recent files are filtered, not reordered.
        assert_eq!(
            shown(match_files("main", &files, true)),
            ["src/lib/main.rs", "src/main.rs", "main.rs", "src/mainly.rs"]
        );
        // The characters matched come with each, for the highlight.
        let found = match_files("main", &files, false);
        for found in &found {
            assert_eq!(
                Some(&found.matched),
                fuzzy_match("main", &found.file).map(|f| f.indices).as_ref()
            );
        }
        // No query: the first few, as listed.
        let many: Vec<String> = (0..80).map(|n| format!("f{n}")).collect();
        let first = shown(match_files("", &many, false));
        assert_eq!(first, many[..MAX_FILE_MATCHES]);
    }
}
