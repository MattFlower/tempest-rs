//! The built-in editor: one file in a tab, for looking at code and making
//! small changes. Reading and writing the file happen off the main thread.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use gpui_kit::component::input::{Editor, EditorState, InputEvent, Position};
use gpui_kit::{
    Context, Entity, EventEmitter, FocusHandle, IntoElement, KeyDownEvent, Render, Subscription,
    Task, Window, div, prelude::*, px,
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
    /// When the file was last written, as of our last read or save of it.
    disk: Option<SystemTime>,
    /// The file changed on disk while there were unsaved changes here.
    changed_on_disk: bool,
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

fn modified(path: &PathBuf) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok()
}

/// How often an open file is checked for changes made elsewhere: an agent
/// in the next pane, usually.
const DISK_CHECK: Duration = Duration::from_secs(1);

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
            let reading = file.clone();
            let (text, written) = cx
                .background_executor()
                .spawn(async move { (read(&reading), modified(&reading)) })
                .await;
            let opened = this.update_in(cx, |this, window, cx| {
                this.disk = written;
                this.loaded(text, line, window, cx)
            });
            if opened.is_err() {
                return;
            }
            // Then watch for changes made elsewhere, for as long as the tab lives.
            loop {
                cx.background_executor().timer(DISK_CHECK).await;
                let checking = file.clone();
                let written =
                    cx.background_executor().spawn(async move { modified(&checking) }).await;
                let alive =
                    this.update_in(cx, |this, window, cx| this.disk_checked(written, window, cx));
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
        Self {
            path,
            content: Content::Loading,
            dirty: false,
            save_error: None,
            disk: None,
            changed_on_disk: false,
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

    /// The file's write time was looked up. If it moved, show the new
    /// contents, unless that would throw away unsaved changes: then say so
    /// and let the user choose.
    fn disk_checked(
        &mut self,
        written: Option<SystemTime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if written.is_none() || written == self.disk || !matches!(self.content, Content::Ready(_)) {
            return;
        }
        self.disk = written;
        if self.dirty {
            self.changed_on_disk = true;
            cx.notify();
        } else {
            self.reload(window, cx);
        }
    }

    /// Replace the text with the file's, keeping the cursor where it was.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let text = cx.background_executor().spawn(async move { read(&path) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let (Ok(text), Content::Ready(state)) = (text, &this.content) else {
                    return;
                };
                state.update(cx, |state, cx| {
                    if state.value().as_ref() == text {
                        return;
                    }
                    let cursor = state.cursor_position();
                    let focused = gpui_kit::Focusable::focus_handle(state, cx).is_focused(window);
                    state.set_value(text, window, cx);
                    // Restoring the cursor takes focus; only keep it if it was here.
                    if focused {
                        state.set_cursor_position(cursor, window, cx);
                    }
                });
                this.changed_on_disk = false;
                if std::mem::take(&mut this.dirty) {
                    cx.emit(EditorViewEvent::DirtyChanged);
                }
                cx.notify();
            });
        })
        .detach();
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

    /// Write the text back to its file. Resolves to whether it was written.
    pub fn save(&mut self, cx: &mut Context<Self>) -> Task<bool> {
        let Content::Ready(state) = &self.content else {
            return Task::ready(false);
        };
        let text = state.read(cx).value().to_string();
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let written = cx
                .background_executor()
                .spawn(
                    async move { write_atomic(&path, text.as_bytes()).map(|()| modified(&path)) },
                )
                .await;
            this.update(cx, |this, cx| {
                let saved = match written {
                    Ok(written) => {
                        this.save_error = None;
                        // The write is ours, not a change made elsewhere.
                        this.disk = written;
                        this.changed_on_disk = false;
                        // Anything typed while the write ran marks it dirty again.
                        this.dirty = false;
                        cx.emit(EditorViewEvent::DirtyChanged);
                        true
                    }
                    Err(error) => {
                        this.save_error = Some(format!("Could not save: {error}"));
                        false
                    }
                };
                cx.notify();
                saved
            })
            .unwrap_or(false)
        })
    }

    /// The file's name, for messages about it.
    pub fn file_name(&self) -> String {
        self.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if keystroke.key == "s" && modifiers.platform && !modifiers.shift && !modifiers.alt {
            self.save(cx).detach();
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
            .children(self.changed_on_disk.then(|| {
                let choice = |id: &'static str, label: &'static str| {
                    div()
                        .id(id)
                        .px_2()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(theme::surface1())
                        .hover(|style| style.bg(theme::overlay()))
                        .child(label)
                };
                div()
                    .px_3()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .bg(theme::surface0())
                    .child(
                        div().flex_1().child(
                            "This file changed on disk, and there are unsaved changes here.",
                        ),
                    )
                    .child(
                        choice("editor-reload", "Reload from Disk")
                            .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                    )
                    .child(choice("editor-keep", "Keep My Changes").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.changed_on_disk = false;
                            cx.notify();
                        },
                    )))
            }))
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
