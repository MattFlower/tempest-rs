//! The built-in editor: one file in a tab, for looking at code and making
//! small changes. Reading and writing the file happen off the main thread.

use std::path::PathBuf;

use gpui_kit::component::input::{Editor, EditorState, InputEvent, Position};
use gpui_kit::{
    Context, Entity, EventEmitter, FocusHandle, IntoElement, KeyDownEvent, Render, Subscription,
    Window, div, prelude::*, px,
};
use tempest_core::config::write_atomic;
use tempest_core::files::{infer_language, is_text};

use crate::theme;

/// Files larger than this are not opened: the editor holds the whole text.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

pub enum EditorViewEvent {
    /// The file gained or lost unsaved changes.
    DirtyChanged,
}

enum Content {
    Loading,
    Failed(String),
    Ready(Entity<EditorState>),
}

pub struct EditorView {
    path: PathBuf,
    content: Content,
    dirty: bool,
    /// Why the last save failed, shown until the next one works.
    save_error: Option<String>,
    focus: FocusHandle,
    _changes: Option<Subscription>,
}

impl EventEmitter<EditorViewEvent> for EditorView {}

/// The name the highlighter knows a language by, from Tempest's name for it.
fn highlighter_language(path: &str) -> &'static str {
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

fn read(path: &PathBuf) -> Result<String, String> {
    let size = std::fs::metadata(path).map_err(|error| error.to_string())?.len();
    if size > MAX_BYTES {
        return Err(format!("This file is too large to open here ({} MB).", size / (1024 * 1024)));
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if !is_text(&bytes) {
        return Err("This file is not text.".to_owned());
    }
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

impl EditorView {
    /// Open `path`, with the cursor on `line` (1-based) if given.
    pub fn new(
        path: PathBuf,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let file = path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let text = cx.background_executor().spawn(async move { read(&file) }).await;
            let _ = this.update_in(cx, |this, window, cx| this.loaded(text, line, window, cx));
        })
        .detach();
        Self {
            path,
            content: Content::Loading,
            dirty: false,
            save_error: None,
            focus: cx.focus_handle(),
            _changes: None,
        }
    }

    fn loaded(
        &mut self,
        text: Result<String, String>,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                self.content = Content::Failed(error);
                cx.notify();
                return;
            }
        };
        let language = highlighter_language(&self.path.to_string_lossy());
        let had_focus = self.focus.is_focused(window);
        let state = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .line_number(true)
                .searchable(true)
                .default_value(text)
        });
        self._changes = Some(cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && !this.dirty {
                this.dirty = true;
                cx.emit(EditorViewEvent::DirtyChanged);
                cx.notify();
            }
        }));
        state.update(cx, |state, cx| {
            if let Some(line) = line.filter(|line| *line > 0) {
                state.set_cursor_position(Position::new(line - 1, 0), window, cx);
            } else if had_focus {
                state.focus(window, cx);
            }
        });
        self.content = Content::Ready(state);
        cx.notify();
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Where keyboard focus goes for this tab.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.content {
            Content::Ready(state) => state.update(cx, |state, cx| state.focus(window, cx)),
            _ => self.focus.focus(window, cx),
        }
    }

    /// Write the text back to its file.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let text = state.read(cx).value().to_string();
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let written = cx
                .background_executor()
                .spawn(async move { write_atomic(&path, text.as_bytes()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match written {
                    Ok(()) => {
                        this.save_error = None;
                        // Anything typed while the write ran marks it dirty again.
                        this.dirty = false;
                        cx.emit(EditorViewEvent::DirtyChanged);
                    }
                    Err(error) => this.save_error = Some(format!("Could not save: {error}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if keystroke.key == "s" && modifiers.platform && !modifiers.shift && !modifiers.alt {
            self.save(cx);
            cx.stop_propagation();
        }
    }
}

impl Render for EditorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let message = |text: String| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::overlay())
                .child(text)
                .into_any_element()
        };
        let body = match &self.content {
            Content::Loading => message("Opening…".to_owned()),
            Content::Failed(error) => message(error.clone()),
            Content::Ready(state) => {
                Editor::new(state).h_full().appearance(false).into_any_element()
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key_down))
            .bg(theme::terminal_background())
            .child(div().flex_1().overflow_hidden().child(body))
            .children(self.save_error.clone().map(|error| {
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .bg(theme::surface0())
                    .child(error)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_named_as_the_highlighter_knows_them() {
        assert_eq!(highlighter_language("a/b.rs"), "rust");
        assert_eq!(highlighter_language("App.tsx"), "tsx");
        assert_eq!(highlighter_language("app.ts"), "typescript");
        assert_eq!(highlighter_language("run.sh"), "bash");
        assert_eq!(highlighter_language("Makefile"), "make");
        assert_eq!(highlighter_language("Cargo.toml"), "toml");
        assert_eq!(highlighter_language("setup.ini"), "ini");
        assert_eq!(highlighter_language("LICENSE"), "text");
    }

    #[test]
    fn only_text_of_a_sane_size_is_opened() {
        let dir = std::env::temp_dir().join(format!("tempest-editor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("a.txt");
        std::fs::write(&text, "hello\n").unwrap();
        assert_eq!(read(&text).unwrap(), "hello\n");
        let binary = dir.join("b.bin");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        assert_eq!(read(&binary).unwrap_err(), "This file is not text.");
        assert!(read(&dir.join("missing")).is_err());
        let _ = std::fs::remove_file(&text);
        let _ = std::fs::remove_file(&binary);
        let _ = std::fs::remove_dir(&dir);
    }
}
