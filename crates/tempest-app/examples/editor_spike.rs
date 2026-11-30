//! Phase 0 spike: gpui-component's code editor on a real file.
//!
//! `cargo run --release -p tempest-app --example editor_spike -- [FILE]`
//!
//! With no file it opens a generated 20,000-line Rust file. Prints how long
//! the editor took to build and how long the first frames took. Things to
//! check by hand: scrolling smoothness, typing, cmd-f search, folding.

use std::time::Instant;

use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::{
    App, AppContext, Context, Entity, IntoElement, Render, Window, WindowOptions, div, prelude::*,
};

struct Spike {
    editor: Entity<EditorState>,
    opened: Instant,
    frames: u32,
}

impl Render for Spike {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames += 1;
        if self.frames <= 3 {
            let (opened, frame) = (self.opened, self.frames);
            let started = Instant::now();
            window.on_next_frame(move |_, _| {
                println!(
                    "frame {frame}: rendered in {:.1}ms, {:.0}ms after open",
                    started.elapsed().as_secs_f64() * 1000.,
                    opened.elapsed().as_secs_f64() * 1000.
                );
            });
            cx.notify();
        }
        div().size_full().child(Editor::new(&self.editor).h_full())
    }
}

fn generated() -> String {
    (0..2000)
        .map(|i| {
            format!(
                "/// Item {i}.\npub fn function_{i}(input: &str) -> Option<usize> {{\n    let trimmed = input.trim();\n    if trimmed.is_empty() {{\n        return None;\n    }}\n    // A comment with some words in it.\n    Some(trimmed.len() + {i})\n}}\n\n"
            )
        })
        .collect()
}

fn main() {
    let path = std::env::args().nth(1);
    let (text, language) = match &path {
        Some(path) => {
            let language = match path.rsplit('.').next() {
                Some("ts" | "tsx") => "typescript",
                Some("rs") => "rust",
                _ => "plaintext",
            };
            (std::fs::read_to_string(path).expect("read file"), language)
        }
        None => (generated(), "rust"),
    };
    println!(
        "{} lines, {} bytes, {language}",
        text.lines().count(),
        text.len()
    );

    gpui_kit::application().run(move |cx: &mut App| {
        gpui_kit::init(cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let opened = Instant::now();
            let editor = cx.new(|cx| {
                EditorState::new(window, cx)
                    .language(language)
                    .default_value(text.clone())
            });
            println!(
                "editor state built in {:.1}ms",
                opened.elapsed().as_secs_f64() * 1000.
            );
            cx.new(|_| Spike {
                editor,
                opened,
                frames: 0,
            })
        })
        .expect("open window");
        cx.activate(true);
    });
}
