//! Tempest.
//!
//! ```text
//! tempest-app                      the application
//! tempest-app --bench-echo         terminal benchmarks; see bench.rs
//! tempest-app --bench-cat FILE
//! tempest-app --background N
//! ```

mod app_view;
mod bench;
mod terminal_view;
mod theme;

use gpui_kit::{
    App, AppContext, Bounds, KeyBinding, WindowBounds, WindowOptions, actions, px, size,
};

actions!(
    tempest,
    [Quit, NewShellTab, CloseTab, SplitPane, NextTab, PreviousTab]
);

fn main() {
    let mut bench_mode = None;
    let mut background = 0;
    let mut raw = std::env::args().skip(1);
    while let Some(arg) = raw.next() {
        match arg.as_str() {
            "--bench-echo" => bench_mode = Some(bench::Mode::BenchEcho),
            "--bench-cat" => {
                let file = raw.next().expect("--bench-cat needs a file");
                bench_mode = Some(bench::Mode::BenchCat(file));
            }
            "--background" => {
                background = raw
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("--background needs a count");
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    if let Some(mode) = bench_mode {
        return bench::run(bench::Args { mode, background });
    }

    gpui_kit::application().run(|cx: &mut App| {
        gpui_kit::init(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
        // Provisional bindings; the command registry and tempest2's keymap replace these.
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-t", NewShellTab, None),
            KeyBinding::new("cmd-w", CloseTab, None),
            KeyBinding::new("cmd-d", SplitPane, None),
            KeyBinding::new("cmd-shift-]", NextTab, None),
            KeyBinding::new("cmd-shift-[", PreviousTab, None),
        ]);

        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title("Tempest");
            cx.new(|cx| app_view::AppView::new(window, cx))
        })
        .expect("open window");
        cx.activate(true);
    });
}
