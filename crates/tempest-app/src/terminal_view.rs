//! Paints a [`Terminal`] and routes keys to it.

use std::cell::{Cell as StdCell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, EventEmitter, FocusHandle, Font, FontStyle, FontWeight,
    Hsla, IntoElement, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, ScrollDelta, ScrollEvent, ShapedLine, SharedString,
    StrikethroughStyle, Task, TextAlign, TextRun, UnderlineStyle, Window, canvas, div, fill, font,
    point, prelude::*, px, rgb, size,
};
use tempest_term::keys::{Key, Mods};
use tempest_term::mouse::{self, Button, MouseKind};
use tempest_term::osc::ProgressState;
use tempest_term::{
    Cell, ScrollAmount, SelectionKind, Snapshot, TermSize, Terminal, TerminalEvent, palette,
};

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

/// What a terminal view tells whoever hosts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalViewEvent {
    /// The process has exited and the user pressed a key.
    CloseRequested,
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
    scroll_remainder: f32,
    _events: Task<()>,
}

impl TerminalView {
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
                        TerminalEvent::Wakeup | TerminalEvent::Bell | TerminalEvent::Title(_) => {}
                        TerminalEvent::Exit(code) => {
                            this.exit_code = Some(code);
                            let code = code.map_or(-1, i64::from);
                            this.terminal.print(&format!(
                                "\r\n\x1b[33m[Process exited with code {code}. Press any key to close.]\x1b[0m"
                            ));
                        }
                        TerminalEvent::Cwd(path) => cx.emit(TerminalViewEvent::Cwd(path)),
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
            scroll_remainder: 0.,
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

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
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
        if self.terminal.send_key(key) {
            cx.stop_propagation();
        }
    }

    // --- Mouse ---

    /// The cell under a window position, clamped to the grid.
    fn cell_at(&self, position: Point<Pixels>) -> Cell {
        let Some(layout) = self.layout.get() else {
            return Cell::default();
        };
        let x = f32::from(position.x - layout.origin.x) / f32::from(layout.cell_width);
        let y = f32::from(position.y - layout.origin.y) / f32::from(layout.line_height);
        Cell {
            row: y.max(0.) as u16,
            col: x.max(0.) as u16,
            right_half: x.max(0.).fract() >= 0.5,
        }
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
            self.report(
                MouseKind::Move(self.reported_button),
                event.position,
                event.modifiers,
            );
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(button) = self.reported_button.take() {
            self.report(MouseKind::Release(button), event.position, event.modifiers);
            return;
        }
        if std::mem::take(&mut self.selecting) {
            // A click that selected nothing clears the selection.
            if self.terminal.selection_text().is_none() {
                self.terminal.clear_selection();
            }
            cx.notify();
        }
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line_height = self
            .layout
            .get()
            .map_or(px(17.), |layout| layout.line_height);
        let lines = match event.delta {
            ScrollDelta::Lines(lines) => lines.y,
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / f32::from(line_height),
        };
        // Trackpads send many small deltas; carry the remainder between them.
        self.scroll_remainder += lines;
        let whole = self.scroll_remainder.trunc();
        self.scroll_remainder -= whole;
        let cell = self.cell_at(event.position);
        if self
            .terminal
            .wheel(whole as i32, cell, Self::mods(event.modifiers))
        {
            cx.notify();
        }
    }
}

/// The first installed font from tempest2's terminal font list.
fn terminal_font_family(cx: &App) -> SharedString {
    static FAMILY: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    let family = FAMILY.get_or_init(|| {
        let installed = cx.text_system().all_font_names();
        [
            "MesloLGS Nerd Font",
            "SF Mono",
            "Menlo",
            "Monaco",
            "Courier New",
        ]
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
        let stats = self.stats.clone();

        let grid = canvas(
            move |bounds: Bounds<Pixels>, window: &mut Window, _cx: &mut App| {
                let started = Instant::now();
                let text_system = window.text_system().clone();
                let font_id = text_system.resolve_font(&base_font);
                let cell_width = text_system
                    .em_advance(font_id, font_size)
                    .unwrap_or(font_size * 0.6);
                let line_height = (font_size * 1.2).round();

                let cols = (bounds.size.width / cell_width).floor().max(2.) as u16;
                let rows = (bounds.size.height / line_height).floor().max(1.) as u16;
                terminal.resize(TermSize {
                    cols,
                    rows,
                    cell_width: f32::from(cell_width).round() as u16,
                    cell_height: f32::from(line_height) as u16,
                });

                layout.set(Some(GridLayout {
                    origin: bounds.origin,
                    cell_width,
                    line_height,
                }));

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
                            strikethrough: style.strikethrough.then(|| StrikethroughStyle {
                                thickness: px(1.),
                                color: None,
                            }),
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
                Frame {
                    snapshot,
                    lines,
                    cell_width,
                    line_height,
                    started,
                }
            },
            move |bounds: Bounds<Pixels>, frame: Frame, window: &mut Window, cx: &mut App| {
                let Frame {
                    snapshot,
                    lines,
                    cell_width,
                    line_height,
                    started,
                } = frame;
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
                if let Some(cursor) = snapshot.cursor {
                    let rect = Bounds::new(
                        cell_origin(cursor.row, cursor.col),
                        size(cell_width, line_height),
                    );
                    window.paint_quad(fill(rect, color(cursor.color).opacity(0.6)));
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
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll_wheel))
            .child(grid)
    }
}
