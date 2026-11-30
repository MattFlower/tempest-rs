//! Paints a [`Terminal`] and routes keys to it.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui_kit::{
    App, Bounds, Context, FocusHandle, Font, FontStyle, FontWeight, Hsla, IntoElement,
    KeyDownEvent, Pixels, Render, ShapedLine, SharedString, StrikethroughStyle, Task, TextAlign,
    TextRun, UnderlineStyle, Window, canvas, div, fill, font, point, prelude::*, px, rgb, size,
};
use tempest_term::keys::{Key, Mods};
use tempest_term::{Snapshot, TermSize, Terminal, TerminalEvent, palette};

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
                        TerminalEvent::Exit(code) => this.exit_code = Some(code),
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
        if modifiers.platform {
            match keystroke.key.as_str() {
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.terminal.paste(&text);
                    }
                }
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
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
            .child(grid)
    }
}
