//! Find in Files: a panel over the window that searches the current
//! workspace as the query is typed and opens the match that is chosen.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, KeyDownEvent, SharedString, Window, anchored, deferred, div,
    point, px,
};
use tempest_core::config::PathResolver;
use tempest_core::find_in_files::{self, Query, SearchResult};

use super::AppView;
use crate::theme;

/// How long typing must pause before the search runs.
const DEBOUNCE: Duration = Duration::from_millis(200);
const WIDTH: f32 = 720.;

pub(super) struct FindPanel {
    input: Entity<InputState>,
    is_regex: bool,
    case_sensitive: bool,
    result: Option<SearchResult>,
    searching: bool,
    selected: usize,
    /// Counts searches, so an answer to an older one is ignored.
    request: u64,
}

/// A path as shown in the results: relative to the workspace.
fn shown_path(workspace: &str, file_path: &str) -> String {
    file_path
        .strip_prefix(workspace)
        .map(|below| below.trim_start_matches('/'))
        .unwrap_or(file_path)
        .to_owned()
}

impl AppView {
    pub(super) fn toggle_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.palette = None;
        let placeholder =
            if self.selected.is_some() { "Find in files…" } else { "Select a workspace first" };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.find_changed(cx),
            InputEvent::PressEnter { .. } => this.open_selected_match(window, cx),
            _ => {}
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.find = Some(FindPanel {
            input,
            is_regex: false,
            case_sensitive: false,
            result: None,
            searching: false,
            selected: 0,
            request: 0,
        });
        cx.notify();
    }

    /// Open the panel with a query already in it, for smoke tests.
    pub(super) fn find_for_testing(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.find.is_none() {
            self.toggle_find(window, cx);
        }
        if let Some(panel) = &self.find {
            panel.input.update(cx, |input, cx| input.set_value(query.to_owned(), window, cx));
        }
        self.find_changed(cx);
    }

    /// The query or its options changed: search again once typing pauses.
    fn find_changed(&mut self, cx: &mut Context<Self>) {
        // Never a folder on another machine: there is nothing here to search.
        let workspace =
            self.selected.clone().filter(|path| !tempest_core::hosts::is_host_path(path));
        let Some(panel) = &mut self.find else {
            return;
        };
        panel.request += 1;
        let request = panel.request;
        let text = panel.input.read(cx).value().trim().to_owned();
        let Some(workspace) = workspace.filter(|_| !text.is_empty()) else {
            panel.result = None;
            panel.searching = false;
            cx.notify();
            return;
        };
        panel.searching = true;
        let query = Query { text, is_regex: panel.is_regex, case_sensitive: panel.case_sensitive };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            // Typed past already: a newer search is on its way.
            let current = this.read_with(cx, |this, _| {
                this.find.as_ref().is_some_and(|panel| panel.request == request)
            });
            if !current.unwrap_or(false) {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move {
                    find_in_files::search(
                        &PathBuf::from(workspace),
                        &query,
                        &PathResolver::default(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(panel) = this.find.as_mut().filter(|panel| panel.request == request) {
                    panel.result = Some(result);
                    panel.searching = false;
                    panel.selected = 0;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn open_selected_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.find.take() else {
            return;
        };
        let chosen =
            panel.result.as_ref().and_then(|result| result.matches.get(panel.selected)).cloned();
        match chosen {
            Some(found) => {
                self.open_file(&found.file_path, Some(found.line_number), None, window, cx)
            }
            None => self.focus_current_tab(window, cx),
        }
        cx.notify();
    }

    /// Keys the panel handles itself. Returns whether the key was taken.
    pub(super) fn find_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = &mut self.find else {
            return false;
        };
        let count = panel.result.as_ref().map_or(0, |result| result.matches.len());
        match event.keystroke.key.as_str() {
            "escape" => self.toggle_find(window, cx),
            "down" => panel.selected = (panel.selected + 1).min(count.saturating_sub(1)),
            "up" => panel.selected = panel.selected.saturating_sub(1),
            "enter" => self.open_selected_match(window, cx),
            _ => return false,
        }
        cx.notify();
        true
    }

    pub(super) fn render_find(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = self.find.as_ref()?;
        let workspace = self.selected.clone().unwrap_or_default();
        let toggle = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .px_2()
                .py_0p5()
                .rounded_sm()
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(if on { theme::text() } else { theme::overlay() })
                .when(on, |toggle| toggle.bg(theme::surface1()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let mut list = div().id("find-results").max_h(px(420.)).overflow_y_scroll().py_1();
        let status = |text: String| div().px_3().py_2().text_color(theme::overlay()).child(text);
        match &panel.result {
            None if panel.searching => list = list.child(status("Searching…".into())),
            None => {}
            Some(SearchResult { error: Some(error), .. }) => {
                list =
                    list.child(div().px_3().py_2().text_color(theme::red()).child(error.clone()));
            }
            Some(result) if result.matches.is_empty() => {
                list = list.child(status("No results".into()))
            }
            Some(result) => {
                // Only the rows near the selection are built: a search can find hundreds.
                let first = panel.selected.saturating_sub(40);
                for (index, found) in result.matches.iter().enumerate().skip(first).take(120) {
                    let (path, line) = (found.file_path.clone(), found.line_number);
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("find-{index}")))
                            .mx_1()
                            .px_3()
                            .py_1()
                            .flex()
                            .items_center()
                            .gap_3()
                            .rounded_md()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .when(index == panel.selected, |row| row.bg(theme::surface1()))
                            .hover(|style| style.bg(theme::surface1()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.find = None;
                                this.open_file(&path, Some(line), None, window, cx);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(px(240.))
                                    .flex_none()
                                    .truncate()
                                    .text_color(theme::subtext())
                                    .child(format!(
                                        "{}:{}",
                                        shown_path(&workspace, &found.file_path),
                                        found.line_number
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .font_family("Menlo")
                                    .child(found.line_text.trim_start().to_owned()),
                            ),
                    );
                }
                if result.truncated {
                    list = list
                        .child(status("More matches than are shown; narrow the search.".into()));
                }
            }
        }
        let body = div()
            .w(px(WIDTH))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .child(
                div()
                    .p_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(&panel.input).appearance(false)))
                    .child(toggle("find-case", "Aa", panel.case_sensitive).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(panel) = &mut this.find {
                                panel.case_sensitive = !panel.case_sensitive;
                            }
                            this.find_changed(cx);
                        },
                    )))
                    .child(toggle("find-regex", ".*", panel.is_regex).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(panel) = &mut this.find {
                                panel.is_regex = !panel.is_regex;
                            }
                            this.find_changed(cx);
                        },
                    ))),
            )
            .child(div().h(px(1.)).bg(theme::surface1()))
            .child(list);
        let left = (window.viewport_size().width - px(WIDTH)) / 2.;
        Some(
            deferred(anchored().position(point(left, px(90.))).child(body))
                .with_priority(1)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_paths_are_shown_relative_to_the_workspace() {
        assert_eq!(shown_path("/ws/app", "/ws/app/src/main.rs"), "src/main.rs");
        assert_eq!(shown_path("/ws/app/", "/ws/app/src/main.rs"), "src/main.rs");
        assert_eq!(shown_path("/ws/app", "/elsewhere/x.rs"), "/elsewhere/x.rs");
    }
}
