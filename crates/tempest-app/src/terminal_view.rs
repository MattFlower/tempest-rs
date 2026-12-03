//! Paints a [`Terminal`] and routes keys to it.

use std::cell::{Cell as StdCell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tempest_core::attention::answers_a_prompt;

use crate::theme;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, EventEmitter,
    FocusHandle, Font, FontStyle, FontWeight, Hsla, IntoElement, KeyDownEvent, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, ScrollDelta,
    ScrollEvent, ShapedLine, SharedString, StrikethroughStyle, Task, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, canvas, div, fill, font, point, prelude::*, px, rgb,
    size,
};
use gpui_kit::{Entity, Focusable, KeyBinding, actions};
use tempest_term::keys::{Key, Mods};
use tempest_term::mouse::{self, Button, MouseKind};
use tempest_term::osc::ProgressState;
use tempest_term::{
    Cell, ScrollAmount, SelectionKind, Snapshot, TermSize, Terminal, TerminalEvent, palette,
};

actions!(terminal, [SendTab, SendBackTab]);

/// The key context of a terminal, for the keys it binds over the window's.
pub const KEY_CONTEXT: &str = "Terminal";

/// Tab and Shift-Tab belong to the program in the terminal (a shell's or an
/// agent's completion), not to moving focus, which the window binds them to
/// and which, as a binding, would take them before the terminal saw them.
pub fn key_bindings() -> Vec<KeyBinding> {
    let context = Some(KEY_CONTEXT);
    vec![
        KeyBinding::new("tab", SendTab, context),
        KeyBinding::new("shift-tab", SendBackTab, context),
    ]
}

/// Where the grid was last painted, for turning pointer positions into cells.
#[derive(Clone, Copy)]
struct GridLayout {
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
}

fn button(button: MouseButton) -> Option<Button> {
    match button {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Right => Some(Button::Right),
        _ => None,
    }
}

/// A file dragged from the sidebar's tree. Dropped on a terminal, its
/// path is typed there.
#[derive(Clone)]
pub struct DraggedFile(pub String);

/// What follows the pointer while a file is dragged.
pub struct DraggedFileLabel(pub String);

impl Render for DraggedFileLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_0p5()
            .rounded_sm()
            .bg(rgb(0x313244))
            .text_color(rgb(0xcdd6f4))
            .text_size(px(12.))
            .child(self.0.clone())
    }
}

/// A path as a shell takes it whatever it holds, with a space after:
/// in single quotes, a quote inside written as `'\''`.
pub fn shell_quoted(path: &str) -> String {
    format!("'{}' ", path.replace('\'', "'\\''"))
}

/// What a terminal view tells whoever hosts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalViewEvent {
    /// The underlying PTY or hosted terminal started successfully.
    Started,
    /// Starting the program failed before a child process could run.
    SpawnFailed(String),
    /// The process has exited.
    Exited(Option<u32>),
    /// The process has exited and the user pressed a key.
    CloseRequested,
    /// A web address was clicked; with ⌘ held it is for a pane of ours.
    OpenUrl {
        url: String,
        in_pane: bool,
    },
    /// The user typed something that would answer a permission prompt.
    PromptAnswered,
    Cwd(String),
    Notification {
        title: String,
        body: Option<String>,
    },
    Progress {
        state: ProgressState,
        value: u8,
    },
}

impl EventEmitter<TerminalViewEvent> for TerminalView {}

/// Counters the benchmarks read back.
#[derive(Default)]
pub struct PaintStats {
    pub frames: u64,
    /// Keystroke sent → the frame showing its echo handed to the renderer.
    pub echo: Vec<Duration>,
    /// Time spent building and painting each frame.
    pub frame_cost: Vec<Duration>,
}

pub struct TerminalView {
    terminal: Terminal,
    focus: FocusHandle,
    font: Font,
    font_size: Pixels,
    stats: Rc<RefCell<PaintStats>>,
    exit_code: Option<Option<u32>>,
    layout: Rc<StdCell<Option<GridLayout>>>,
    /// A drag that is selecting text.
    selecting: bool,
    /// The button held down in a drag the program is being told about.
    reported_button: Option<Button>,
    last_reported_cell: Option<(u16, u16)>,
    /// The mouse is over a web address.
    over_link: bool,
    /// The cells of that address: a row, and the columns it runs between.
    link_under_pointer: Option<Vec<(u16, u16, u16)>>,
    /// Where the right-click menu is open, if it is.
    menu: Option<Point<Pixels>>,
    scroll_remainder: f32,
    /// Text an input method is composing, not yet sent to the program.
    composing: Rc<RefCell<String>>,
    /// Where the cursor was last painted, for placing input-method windows.
    cursor_bounds: Rc<StdCell<Option<Bounds<Pixels>>>>,
    /// The search bar, while it is open, and whether the last search found anything.
    search: Option<Entity<InputState>>,
    search_missed: bool,
    /// Every match of the search on the screen: a row and the columns it
    /// runs between.
    search_marks: Vec<(u16, u16, u16)>,
    /// How the bar looks for what is typed in it.
    search_options: tempest_term::SearchOptions,
    /// The remote machine this terminal runs on, or `None` for a local terminal.
    machine: Option<String>,
    _events: Task<()>,
}

impl TerminalView {
    pub fn with_machine(mut self, machine: Option<String>) -> Self {
        self.machine = machine;
        self
    }

    pub fn new(
        terminal: Terminal,
        mut events: UnboundedReceiver<TerminalEvent>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let task = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let alive = this.update(cx, |this, cx| {
                    match event {
                        // What is on the screen has changed: an address that
                        // was under the pointer may not be there now. It is
                        // looked for again when the pointer next moves.
                        TerminalEvent::Wakeup => {
                            // And the marks of a search follow what is there.
                            if let Some(input) = &this.search {
                                let text = input.read(cx).value().to_string();
                                this.search_marks =
                                    this.terminal.visible_matches(&text, this.search_options);
                            }
                            this.link_under_pointer = None;
                            this.over_link = false;
                            this.last_reported_cell = None;
                        }
                        TerminalEvent::Bell | TerminalEvent::Title(_) => {}
                        TerminalEvent::Started => {
                            cx.emit(TerminalViewEvent::Started);
                        }
                        TerminalEvent::SpawnFailed(message) => {
                            cx.emit(TerminalViewEvent::SpawnFailed(message));
                        }
                        TerminalEvent::Exit(code) => {
                            this.exit_code = Some(code);
                            let shown = code.map_or(-1, i64::from);
                            this.terminal.print(&format!(
                                "\r\n\x1b[33m[Process exited with code {shown}. Press any key to close.]\x1b[0m"
                            ));
                            cx.emit(TerminalViewEvent::Exited(code));
                        }
                        TerminalEvent::Cwd(path) => cx.emit(TerminalViewEvent::Cwd(path)),
                        // As when copying in an editor over ssh.
                        TerminalEvent::Clipboard(text) => {
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text))
                        }
                        TerminalEvent::Notification { title, body } => {
                            cx.emit(TerminalViewEvent::Notification { title, body })
                        }
                        TerminalEvent::Progress { state, value } => {
                            cx.emit(TerminalViewEvent::Progress { state, value })
                        }
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        Self {
            terminal,
            focus,
            font: font(terminal_font_family(cx)),
            font_size: px(14.),
            stats: Rc::default(),
            exit_code: None,
            layout: Rc::default(),
            selecting: false,
            reported_button: None,
            last_reported_cell: None,
            over_link: false,
            link_under_pointer: None,
            menu: None,
            scroll_remainder: 0.,
            composing: Rc::default(),
            cursor_bounds: Rc::default(),
            search: None,
            search_missed: false,
            search_marks: Vec::new(),
            search_options: Default::default(),
            machine: None,
            _events: task,
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    pub fn stats(&self) -> Rc<RefCell<PaintStats>> {
        self.stats.clone()
    }

    pub fn exit_code(&self) -> Option<Option<u32>> {
        self.exit_code
    }

    /// Open the search bar, or go back to it.
    #[cfg(test)]
    pub(crate) fn menu_is_open(&self) -> bool {
        self.menu.is_some()
    }

    /// The right-click menu: copy, paste, find.
    fn render_menu(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let position = self.menu?;
        let can_copy = self.terminal.selection_text().is_some();
        let item = |id: &'static str, label: &'static str, keys: &'static str, enabled: bool| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .flex()
                .items_center()
                .gap_6()
                .text_size(px(12.))
                .text_color(if enabled { theme::text() } else { theme::overlay() })
                .when(enabled, |item| {
                    item.cursor_pointer().hover(|style| style.bg(theme::surface1()))
                })
                .child(div().flex_1().child(label))
                .child(div().text_color(theme::overlay()).child(keys))
        };
        let list = div()
            .min_w(px(170.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.menu = None;
                cx.notify();
            }))
            .child(item("terminal-menu-copy", "Copy", "⌘C", can_copy).on_click(cx.listener(
                |this, _, _, cx| {
                    this.menu = None;
                    if let Some(text) = this.terminal.selection_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.notify();
                },
            )))
            .child(item("terminal-menu-paste", "Paste", "⌘V", true).on_click(cx.listener(
                |this, _, window, cx| {
                    this.menu = None;
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        this.terminal.paste(&text);
                    }
                    this.focus.focus(window, cx);
                    cx.notify();
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("terminal-menu-find", "Find…", "⌘F", true).on_click(cx.listener(
                |this, _, window, cx| {
                    this.menu = None;
                    this.open_search(window, cx);
                    cx.notify();
                },
            )));
        Some(
            gpui_kit::deferred(gpui_kit::anchored().position(position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = match &self.search {
            Some(input) => input.clone(),
            None => {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
                cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
                    // Enter goes to the next match, Shift+Enter to the one before.
                    InputEvent::PressEnter { shift, .. } => this.search_again(&input, !*shift, cx),
                    InputEvent::Change => {
                        // As the text changes, look again from where the view is.
                        this.terminal.clear_selection();
                        this.search_again(&input, true, cx);
                    }
                    _ => {}
                })
                .detach();
                self.search = Some(input.clone());
                input
            }
        };
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Open the search bar and look for some text.
    pub fn find(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_search(window, cx);
        if let Some(input) = self.search.clone() {
            input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
            self.search_again(&input, true, cx);
        }
    }

    fn search_again(&mut self, input: &Entity<InputState>, forward: bool, cx: &mut Context<Self>) {
        let text = input.read(cx).value().to_string();
        self.search_missed =
            !text.is_empty() && !self.terminal.search_with(&text, forward, self.search_options);
        // After the search, which may have scrolled: every match now on
        // the screen is marked, the chosen one being the selection.
        self.search_marks = self.terminal.visible_matches(&text, self.search_options);
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        self.search_missed = false;
        self.search_marks.clear();
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        // Keys typed into the search bar are its own, but for Escape.
        if let Some(search) = &self.search
            && search.read(cx).focus_handle(cx).is_focused(window)
        {
            if keystroke.key == "escape" {
                self.close_search(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        // Once the process has exited, any key closes the tab.
        if self.exit_code.is_some() && !modifiers.platform {
            cx.emit(TerminalViewEvent::CloseRequested);
            cx.stop_propagation();
            return;
        }
        if modifiers.platform {
            match keystroke.key.as_str() {
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.terminal.paste(&text);
                    }
                }
                "f" => self.open_search(window, cx),
                "c" => match self.terminal.selection_text() {
                    Some(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                    None => return,
                },
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        // Shift with the paging keys reads the scrollback, as in most terminals.
        if modifiers.shift && !modifiers.control && !modifiers.alt {
            let amount = match keystroke.key.as_str() {
                "pageup" => Some(ScrollAmount::PageUp),
                "pagedown" => Some(ScrollAmount::PageDown),
                "home" => Some(ScrollAmount::Top),
                "end" => Some(ScrollAmount::Bottom),
                _ => None,
            };
            if let Some(amount) = amount {
                self.terminal.scroll(amount);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        // While an input method is composing, the keys belong to it.
        if !self.composing.borrow().is_empty() {
            return;
        }
        // Plain typing is left alone here: it arrives as text through the
        // input handler, which is also how composed characters arrive.
        let named =
            matches!(keystroke.key.as_str(), "enter" | "tab" | "backspace" | "escape" | "delete");
        if !modifiers.control && !modifiers.alt && !named && keystroke.key_char.is_some() {
            return;
        }
        self.terminal.clear_selection();
        let key = Key {
            key: &keystroke.key,
            text: keystroke.key_char.as_deref(),
            mods: Mods {
                control: modifiers.control,
                alt: modifiers.alt,
                shift: modifiers.shift,
                platform: modifiers.platform,
            },
        };
        let typed = match keystroke.key.as_str() {
            "enter" => "\r",
            "escape" => "\x1b",
            "c" if modifiers.control => "\x03",
            _ if modifiers.control || modifiers.alt => "",
            _ => keystroke.key_char.as_deref().unwrap_or_default(),
        };
        if answers_a_prompt(typed) {
            cx.emit(TerminalViewEvent::PromptAnswered);
        }
        if self.terminal.send_key(key) {
            cx.stop_propagation();
        }
    }

    /// Tab, or Shift-Tab, to the program. Only for the terminal itself: in
    /// its search bar the keys are the bar's.
    fn send_tab(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || !self.composing.borrow().is_empty() {
            cx.propagate();
            return;
        }
        self.terminal.clear_selection();
        let key = Key {
            key: "tab",
            text: Some("\t"),
            mods: Mods { control: false, alt: false, shift: back, platform: false },
        };
        self.terminal.send_key(key);
        cx.notify();
    }

    // --- Mouse ---

    /// The cell under a window position, clamped to the grid.
    fn cell_at(&self, position: Point<Pixels>) -> Cell {
        let Some(layout) = self.layout.get() else {
            return Cell::default();
        };
        let x = f32::from(position.x - layout.origin.x) / f32::from(layout.cell_width);
        let y = f32::from(position.y - layout.origin.y) / f32::from(layout.line_height);
        Cell { row: y.max(0.) as u16, col: x.max(0.) as u16, right_half: x.max(0.).fract() >= 0.5 }
    }

    fn mods(modifiers: Modifiers) -> Mods {
        Mods {
            control: modifiers.control,
            alt: modifiers.alt,
            shift: modifiers.shift,
            platform: modifiers.platform,
        }
    }

    fn report(&self, kind: MouseKind, position: Point<Pixels>, modifiers: Modifiers) -> bool {
        let cell = self.cell_at(position);
        self.terminal.report_mouse(mouse::MouseEvent {
            kind,
            row: cell.row,
            col: cell.col,
            mods: Self::mods(modifiers),
        })
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let Some(button) = button(event.button) else {
            return;
        };
        if self.report(MouseKind::Press(button), event.position, event.modifiers) {
            self.reported_button = Some(button);
            return;
        }
        // A right-click the program did not want opens the menu.
        if button == Button::Right {
            self.menu = Some(event.position);
            cx.notify();
            return;
        }
        if button != Button::Left {
            return;
        }
        let cell = self.cell_at(event.position);
        if event.modifiers.shift && self.terminal.selection_text().is_some() {
            self.terminal.update_selection(cell);
        } else {
            let kind = match event.click_count {
                0 | 1 => SelectionKind::Cells,
                2 => SelectionKind::Words,
                _ => SelectionKind::Lines,
            };
            self.terminal.start_selection(cell, kind);
        }
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            if event.pressed_button == Some(MouseButton::Left) {
                self.terminal.update_selection(self.cell_at(event.position));
                cx.notify();
            } else {
                self.selecting = false;
            }
            return;
        }
        // Report each cell once, not every pixel of movement.
        let cell = self.cell_at(event.position);
        if self.last_reported_cell != Some((cell.row, cell.col)) {
            self.last_reported_cell = Some((cell.row, cell.col));
            // The pointer shows that an address can be clicked.
            // And the address is underlined, where it is.
            let link = self
                .terminal
                .link_span_at(cell)
                .filter(|link| link.url.starts_with("http://") || link.url.starts_with("https://"))
                .map(|link| link.cells);
            if link != self.link_under_pointer {
                self.over_link = link.is_some();
                self.link_under_pointer = link;
                cx.notify();
            }
            self.report(MouseKind::Move(self.reported_button), event.position, event.modifiers);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(button) = self.reported_button.take() {
            self.report(MouseKind::Release(button), event.position, event.modifiers);
            return;
        }
        if std::mem::take(&mut self.selecting) {
            // A click that selected nothing clears the selection, and
            // follows the address under it if there is one.
            if self.terminal.selection_text().is_none() {
                self.terminal.clear_selection();
                if let Some(url) = self.terminal.link_at(self.cell_at(event.position))
                    && (url.starts_with("http://") || url.starts_with("https://"))
                {
                    cx.emit(TerminalViewEvent::OpenUrl { url, in_pane: event.modifiers.platform });
                }
            }
            cx.notify();
        }
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line_height = self.layout.get().map_or(px(17.), |layout| layout.line_height);
        let lines = match event.delta {
            ScrollDelta::Lines(lines) => lines.y,
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / f32::from(line_height),
        };
        // Trackpads send many small deltas; carry the remainder between them.
        self.scroll_remainder += lines;
        let whole = self.scroll_remainder.trunc();
        self.scroll_remainder -= whole;
        let cell = self.cell_at(event.position);
        if self.terminal.wheel(whole as i32, cell, Self::mods(event.modifiers)) {
            cx.notify();
        }
    }
}

/// The first installed font from tempest2's terminal font list.
fn terminal_font_family(cx: &App) -> SharedString {
    static FAMILY: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    let family = FAMILY.get_or_init(|| {
        let installed = cx.text_system().all_font_names();
        ["MesloLGS Nerd Font", "SF Mono", "Menlo", "Monaco", "Courier New"]
            .into_iter()
            .find(|family| installed.iter().any(|name| name == family))
            .unwrap_or("Menlo")
    });
    SharedString::from(*family)
}

fn color(rgb_value: u32) -> Hsla {
    rgb(rgb_value).into()
}

/// A frame laid out and ready to paint.
struct Frame {
    snapshot: Snapshot,
    lines: Vec<(u16, u16, ShapedLine)>,
    cell_width: Pixels,
    line_height: Pixels,
    started: Instant,
}

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let terminal = self.terminal.clone();
        let layout = self.layout.clone();
        let base_font = self.font.clone();
        let font_size = self.font_size;
        let composing_font = self.font.clone();
        let composing_font_size = self.font_size;
        let stats = self.stats.clone();
        let composing = self.composing.clone();
        let cursor_bounds = self.cursor_bounds.clone();
        let underlined = self.link_under_pointer.clone().unwrap_or_default();
        let marks = self.search_marks.clone();
        let focus = self.focus.clone();
        let this = cx.entity();

        let grid = canvas(
            move |bounds: Bounds<Pixels>, window: &mut Window, _cx: &mut App| {
                let started = Instant::now();
                let text_system = window.text_system().clone();
                let font_id = text_system.resolve_font(&base_font);
                let cell_width =
                    text_system.em_advance(font_id, font_size).unwrap_or(font_size * 0.6);
                let line_height = (font_size * 1.2).round();

                let cols = (bounds.size.width / cell_width).floor().max(2.) as u16;
                let rows = (bounds.size.height / line_height).floor().max(1.) as u16;
                terminal.resize(TermSize {
                    cols,
                    rows,
                    cell_width: f32::from(cell_width).round() as u16,
                    cell_height: f32::from(line_height) as u16,
                });

                layout.set(Some(GridLayout { origin: bounds.origin, cell_width, line_height }));

                let snapshot = terminal.snapshot();
                let lines = snapshot
                    .runs
                    .iter()
                    .map(|run| {
                        let style = run.style;
                        let mut run_font = base_font.clone();
                        if style.bold {
                            run_font.weight = FontWeight::BOLD;
                        }
                        if style.italic {
                            run_font.style = FontStyle::Italic;
                        }
                        let text_run = TextRun {
                            len: run.text.len(),
                            font: run_font,
                            color: color(style.fg),
                            background_color: None,
                            underline: style.underline.then(|| UnderlineStyle {
                                thickness: px(1.),
                                color: None,
                                wavy: false,
                            }),
                            strikethrough: style
                                .strikethrough
                                .then(|| StrikethroughStyle { thickness: px(1.), color: None }),
                        };
                        let line = text_system.shape_line(
                            SharedString::from(run.text.clone()),
                            font_size,
                            &[text_run],
                            None,
                        );
                        (run.row, run.col, line)
                    })
                    .collect();
                Frame { snapshot, lines, cell_width, line_height, started }
            },
            move |bounds: Bounds<Pixels>, frame: Frame, window: &mut Window, cx: &mut App| {
                let Frame { snapshot, lines, cell_width, line_height, started } = frame;
                let cell_origin = |row: u16, col: u16| {
                    point(
                        bounds.origin.x + cell_width * col as f32,
                        bounds.origin.y + line_height * row as f32,
                    )
                };
                for background in &snapshot.backgrounds {
                    let rect = Bounds::new(
                        cell_origin(background.row, background.col),
                        size(cell_width * background.cells as f32, line_height),
                    );
                    window.paint_quad(fill(rect, color(background.color)));
                }
                window.handle_input(&focus, ElementInputHandler::new(bounds, this.clone()), cx);
                cursor_bounds.set(snapshot.cursor.map(|cursor| {
                    Bounds::new(cell_origin(cursor.row, cursor.col), size(cell_width, line_height))
                }));
                if let (Some(rect), Some(cursor)) = (cursor_bounds.get(), snapshot.cursor) {
                    use tempest_term::CursorKind;
                    let paint = color(cursor.color);
                    // A terminal that does not have the keys shows where
                    // its cursor is without claiming them.
                    let shape =
                        if focus.is_focused(window) { cursor.shape } else { CursorKind::Hollow };
                    let thin = px(2.);
                    match shape {
                        CursorKind::Block => window.paint_quad(fill(rect, paint.opacity(0.6))),
                        CursorKind::Beam => window.paint_quad(fill(
                            Bounds::new(rect.origin, size(thin, rect.size.height)),
                            paint,
                        )),
                        CursorKind::Underline => window.paint_quad(fill(
                            Bounds::new(
                                point(rect.origin.x, rect.origin.y + rect.size.height - thin),
                                size(rect.size.width, thin),
                            ),
                            paint,
                        )),
                        CursorKind::Hollow => window.paint_quad(gpui_kit::outline(
                            rect,
                            paint.opacity(0.8),
                            gpui_kit::BorderStyle::Solid,
                        )),
                    }
                }
                for (row, col, line) in &lines {
                    let _ = line.paint(
                        cell_origin(*row, *col),
                        line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
                // Where a search matches, lit a little behind the text.
                for (row, from, to) in &marks {
                    window.paint_quad(fill(
                        Bounds::new(
                            cell_origin(*row, *from),
                            size(cell_width * (to - from) as f32, line_height),
                        ),
                        gpui_kit::rgb(0xf0d399).opacity(0.28),
                    ));
                }
                // The address under the pointer, underlined along its length.
                for (row, from, to) in &underlined {
                    let start = cell_origin(*row, *from);
                    window.paint_quad(fill(
                        Bounds::new(
                            point(start.x, start.y + line_height - px(2.)),
                            size(cell_width * (to - from) as f32, px(1.)),
                        ),
                        color(palette::DEFAULT_FG).opacity(0.8),
                    ));
                }

                // Text being composed sits at the cursor, underlined, over
                // whatever is there.
                let composing = composing.borrow().clone();
                if let (false, Some(rect)) = (composing.is_empty(), cursor_bounds.get()) {
                    let run = TextRun {
                        len: composing.len(),
                        font: composing_font.clone(),
                        color: color(palette::DEFAULT_FG),
                        background_color: None,
                        underline: Some(UnderlineStyle {
                            thickness: px(1.),
                            color: None,
                            wavy: false,
                        }),
                        strikethrough: None,
                    };
                    let line = window.text_system().shape_line(
                        SharedString::from(composing),
                        composing_font_size,
                        &[run],
                        None,
                    );
                    let backdrop = Bounds::new(rect.origin, size(line.width, line_height));
                    window.paint_quad(fill(backdrop, color(palette::DEFAULT_BG)));
                    let _ = line.paint(rect.origin, line_height, TextAlign::Left, None, window, cx);
                }

                let mut stats = stats.borrow_mut();
                stats.frames += 1;
                stats.frame_cost.push(started.elapsed());
                if let Some(latency) = snapshot.echo_latency {
                    // `latency` ran up to the snapshot; add layout and paint.
                    stats.echo.push(latency + started.elapsed());
                }
            },
        )
        .size_full();

        div()
            .size_full()
            .bg(rgb(palette::DEFAULT_BG))
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &SendTab, window, cx| this.send_tab(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SendBackTab, window, cx| this.send_tab(true, window, cx)),
            )
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
            .when(self.over_link, |view| view.cursor_pointer())
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll_wheel))
            // A file dropped here, from the tree or from the Finder, is
            // typed as its path, only when it belongs to the same machine.
            .on_drop(cx.listener(|this, file: &DraggedFile, window, cx| {
                let typed = match tempest_core::hosts::parse_host_path(&file.0) {
                    Some((machine, remote_path)) => {
                        (this.machine.as_deref() == Some(machine)).then_some(remote_path)
                    }
                    None => this.machine.is_none().then_some(file.0.as_str()),
                };
                if let Some(path) = typed {
                    this.terminal.paste(&shell_quoted(path));
                    this.focus.focus(window, cx);
                }
            }))
            .on_drop(cx.listener(|this, files: &gpui_kit::ExternalPaths, window, cx| {
                if this.machine.is_some() {
                    return;
                }
                let typed: String = files
                    .paths()
                    .iter()
                    .map(|path| shell_quoted(&path.to_string_lossy()))
                    .collect();
                this.terminal.paste(&typed);
                this.focus.focus(window, cx);
            }))
            .relative()
            .child(grid)
            .children(self.render_menu(cx))
            .children(self.search.as_ref().map(|input| {
                let step =
                    |id: &'static str, label: &'static str, forward: bool| {
                        let input = input.clone();
                        div()
                            .id(id)
                            .px_1p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x45475a)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.search_again(&input, forward, cx)
                            }))
                            .child(label)
                    };
                let options = self.search_options;
                let option =
                    |id: &'static str,
                     label: &'static str,
                     tip: &'static str,
                     on: bool,
                     change: fn(&mut tempest_term::SearchOptions)| {
                        let input = input.clone();
                        div()
                            .id(id)
                            .px_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_size(px(11.))
                            .when(on, |chip| chip.bg(rgb(0x585b70)))
                            .when(!on, |chip| chip.text_color(rgb(0x7f849c)))
                            .hover(|style| style.bg(rgb(0x45475a)))
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                change(&mut this.search_options);
                                // Looked for again as it now stands, from the top.
                                this.terminal.clear_selection();
                                this.search_again(&input, true, cx);
                            }))
                            .child(label)
                    };
                div()
                    .absolute()
                    .top_1()
                    .right_3()
                    .w(px(360.))
                    .px_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(if self.search_missed { 0xf38ba8 } else { 0x45475a }))
                    .bg(rgb(0x313244))
                    .text_size(px(12.))
                    .text_color(rgb(0xcdd6f4))
                    .occlude()
                    // A click here is for the bar, not the terminal under it.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(div().flex_1().child(Input::new(input).appearance(false)))
                    .child(option(
                        "terminal-find-case",
                        "Aa",
                        "Match Case",
                        options.case_sensitive,
                        |o| o.case_sensitive = !o.case_sensitive,
                    ))
                    .child(option(
                        "terminal-find-word",
                        "W",
                        "Whole Word",
                        options.whole_word,
                        |o| o.whole_word = !o.whole_word,
                    ))
                    .child(option(
                        "terminal-find-regex",
                        ".*",
                        "Regular Expression",
                        options.regex,
                        |o| o.regex = !o.regex,
                    ))
                    .child(step("terminal-find-previous", "↑", false))
                    .child(step("terminal-find-next", "↓", true))
                    .child(
                        div()
                            .id("terminal-find-close")
                            .px_1p5()
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_search(window, cx)),
                            )
                            .child("×"),
                    )
            }))
    }
}

/// Text input from the system: typed characters, dead keys, the emoji
/// picker, dictation, and input methods that compose text before
/// committing it (shown at the cursor until then).
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let composing = self.composing.borrow();
        (!composing.is_empty()).then(|| 0..composing.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.composing.borrow_mut().clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing.borrow_mut().clear();
        if self.exit_code.is_some() {
            cx.emit(TerminalViewEvent::CloseRequested);
        } else if !text.is_empty() {
            self.terminal.clear_selection();
            self.terminal.write(text.as_bytes());
            if answers_a_prompt(text) {
                cx.emit(TerminalViewEvent::PromptAnswered);
            }
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        *self.composing.borrow_mut() = new_text.to_owned();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Where the input method should put its candidate window: at the cursor.
        self.cursor_bounds.get()
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{TestAppContext, VisualTestContext};
    use tempest_term::SpawnOptions;

    /// A terminal running `cat -v`, which echoes what it receives with
    /// control characters made visible, in a focused test window.
    fn cat_terminal(
        cx: &mut TestAppContext,
    ) -> (Terminal, gpui_kit::Entity<TerminalView>, &mut VisualTestContext) {
        // `-v` shows control characters as text, for the tests to see.
        terminal_running("cat -v", cx)
    }

    /// A terminal view on a program that repeats what it is sent. It is
    /// returned once the program is ready: sent sooner, text would be
    /// echoed by the terminal itself, or reach the program in pieces.
    fn terminal_running<'a>(
        program: &str,
        cx: &'a mut TestAppContext,
    ) -> (Terminal, gpui_kit::Entity<TerminalView>, &'a mut VisualTestContext) {
        cx.executor().allow_parking();
        let script = format!("stty -echo; printf 'ready\\n'; {program}");
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), script],
            ..Default::default()
        };
        let (terminal, events) = Terminal::spawn(options, TermSize::new(80, 24)).unwrap();
        let handle = terminal.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let view = TerminalView::new(handle, events, cx);
            view.focus_handle().focus(window, cx);
            view
        });
        wait_for(&terminal, cx, "ready");
        (terminal, view, cx)
    }

    fn wait_for(terminal: &Terminal, cx: &mut VisualTestContext, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            let snapshot = terminal.snapshot();
            let text: Vec<&str> = snapshot.runs.iter().map(|run| run.text.as_str()).collect();
            if text.iter().any(|run| run.contains(needle)) {
                return;
            }
            assert!(Instant::now() < deadline, "never saw {needle:?} in {text:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui_kit::test]
    fn typed_text_and_special_keys_reach_the_program(cx: &mut TestAppContext) {
        let (terminal, _view, cx) = cat_terminal(cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        wait_for(&terminal, cx, "hello");

        // Control and arrow keys are encoded by the terminal itself.
        cx.simulate_keystrokes("ctrl-a up");
        cx.simulate_input("x");
        cx.simulate_keystrokes("enter");
        wait_for(&terminal, cx, "^A^[[Ax");
    }

    #[gpui_kit::test]
    fn tab_goes_to_the_program_not_to_the_next_control(cx: &mut TestAppContext) {
        // As in the app: the component library's bindings, in which Tab
        // moves focus, and the terminal inside the library's root view.
        cx.update(gpui_kit::init);
        cx.update(|cx| cx.bind_keys(key_bindings()));
        cx.executor().allow_parking();
        let script = "stty -echo; printf 'ready\\n'; cat -v";
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            ..Default::default()
        };
        let (terminal, events) = Terminal::spawn(options, TermSize::new(80, 24)).unwrap();
        let handle = terminal.clone();
        let mut view = None;
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let terminal_view = cx.new(|cx| TerminalView::new(handle, events, cx));
            terminal_view.read(cx).focus_handle().focus(window, cx);
            view = Some(terminal_view.clone());
            gpui_kit::base::Root::new(terminal_view, window, cx)
        });
        let view = view.unwrap();
        wait_for(&terminal, cx, "ready");

        cx.simulate_input("a");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("b");
        cx.simulate_keystrokes("shift-tab enter");
        // `cat -v` leaves a tab as it is; Shift-Tab is CSI Z.
        wait_for(&terminal, cx, "b^[[Z");
        let text: String = terminal.snapshot().runs.iter().map(|run| run.text.as_str()).collect();
        // Once each: as a binding and as a key, Tab would come out twice.
        assert!(text.contains("a\tb^[[Z"), "not one Tab between a and b: {text:?}");
        let still_focused = cx.update(|window, cx| view.read(cx).focus_handle().is_focused(window));
        assert!(still_focused, "Tab moved the focus away from the terminal");
    }

    #[gpui_kit::test]
    fn the_search_bar_finds_text_and_keeps_its_keys_to_itself(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (terminal, view, cx) = cat_terminal(cx);
        cx.simulate_input("alpha beta");
        cx.simulate_keystrokes("enter");
        wait_for(&terminal, cx, "beta");

        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("beta");
        cx.run_until_parked();
        // What was typed went to the bar, which found it.
        assert_eq!(terminal.selection_text().as_deref(), Some("beta"));
        view.read_with(cx, |view, _| assert!(view.search.is_some() && !view.search_missed));
        cx.simulate_input("x");
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.search_missed));

        // Escape closes the bar, and keys are the program's again. Sending a
        // fresh line through `cat -v` acts as an ordered FIFO barrier: if any
        // search keystrokes or Escape had leaked to the PTY, they would appear
        // before `gamma` on the same line.
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.search.is_none()));
        cx.simulate_input("gamma");
        cx.simulate_keystrokes("enter");
        wait_for(&terminal, cx, "gamma");

        let lines: Vec<String> = {
            let snapshot = terminal.snapshot();
            let mut by_row: std::collections::BTreeMap<u16, Vec<&str>> = Default::default();
            for run in &snapshot.runs {
                by_row.entry(run.row).or_default().push(run.text.as_str());
            }
            by_row.into_values().map(|runs| runs.join(" ")).collect()
        };
        let alpha_row = lines
            .iter()
            .position(|line| line == "alpha beta")
            .unwrap_or_else(|| panic!("missing alpha beta line in {lines:?}"));
        assert_eq!(
            lines.get(alpha_row + 1).map(String::as_str),
            Some("gamma"),
            "keys typed into the search bar leaked to the PTY: {lines:?}"
        );
    }

    #[test]
    fn a_dropped_path_is_quoted_for_the_shell() {
        assert_eq!(shell_quoted("/a/b c.txt"), "'/a/b c.txt' ");
        assert_eq!(shell_quoted("/it's/$HOME"), "'/it'\\''s/$HOME' ");
    }

    #[gpui_kit::test]
    fn a_right_click_opens_a_menu_that_pastes(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (terminal, view, cx) = cat_terminal(cx);
        // With its line ending: the program is given whole lines.
        cx.write_to_clipboard(ClipboardItem::new_string("pasted-text\n".into()));
        let place = point(px(60.), px(60.));
        cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.menu, Some(place)));
        // The second item, a little below where the menu opened.
        cx.simulate_click(place + point(px(30.), px(44.)), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.menu.is_none()));
        wait_for(&terminal, cx, "pasted-text");
    }

    #[gpui_kit::test]
    fn composed_text_is_sent_only_when_committed(cx: &mut TestAppContext) {
        // Plain `cat`: with `-v`, a character whose bytes arrive in two
        // reads is shown as its bytes.
        let (terminal, view, cx) = terminal_running("cat", cx);
        // An input method marks text while the user composes...
        view.update_in(cx, |view, window, cx| {
            view.replace_and_mark_text_in_range(None, "nihon", None, window, cx);
            assert_eq!(view.marked_text_range(window, cx), Some(0..5));
        });
        // ...during which keys go to the input method, not the program.
        let before = terminal.bytes_read();
        cx.simulate_keystrokes("backspace");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(terminal.bytes_read(), before);
        // Committing sends the result and ends the composition.
        view.update_in(cx, |view, window, cx| {
            view.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(view.marked_text_range(window, cx), None);
        });
        cx.simulate_keystrokes("enter");
        // Wide characters are laid out one per run.
        wait_for(&terminal, cx, "本");
    }
}
