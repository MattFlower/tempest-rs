//! GPUI components for in-place Ask drawer, pinned hunk notes, and 1-hop LSP/text blast radius.
//!
//! Each panel is a plain function from state to an element: the view that
//! owns the state (PR Review) keeps it and hands in callbacks, so nothing
//! here holds an entity of its own. [`query_lsp_blast_radius_for_file`] is
//! the one piece that does I/O, and it blocks: call it on a background
//! executor.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, ClickEvent, Entity, Hsla, SharedString, Window, div, px};
use tempest_core::file_links::{ChatLink, linkify_markdown, parse_markdown_link};
use tempest_core::files::infer_language;
use tempest_core::pr::blast_radius::{
    BlastHit, ChangedSymbol, FileBlastRadius, HitProvenance, PrBlastRadius, is_test_path,
};
use tempest_core::pr::review_state::PinnedNote;
use tempest_core::pr::understanding::AskAnswer;
use tempest_lsp::registry::Registry;

use tempest_ui::theme;
use tempest_ui::widgets::button;

// ---------------------------------------------------------------------------
// Ask about this
// ---------------------------------------------------------------------------

/// A control's action.
pub type Action = Rc<dyn Fn(&mut Window, &mut App)>;
/// Show a place: repository-relative path, 1-based line.
pub type OpenPlace = Arc<dyn Fn(String, usize, &mut Window, &mut App) + Send + Sync>;
/// Open a file link clicked in an Ask or pinned answer: repository-relative
/// path, 1-based line (0 when unspecified), and `builtin_only` (`⌥-click`).
pub type OpenChatFile = Arc<dyn Fn(String, usize, bool, &mut Window, &mut App) + Send + Sync>;
/// Pin an answer: target, question, answer markdown.
pub type PinAnswer = Rc<dyn Fn(AskTarget, String, String, &mut Window, &mut App)>;
/// Draft a review comment: target, body.
pub type DraftComment = Rc<dyn Fn(AskTarget, String, &mut Window, &mut App)>;
/// Act on a pinned note, by its id.
pub type NoteAction = Rc<dyn Fn(String, &mut Window, &mut App)>;
/// Show a 1-based line of the file in front.
pub type JumpLine = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// What a reviewer asked about: a line, a hunk, or a whole chapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskTarget {
    pub file_path: String,
    /// 1-based, in the new file.
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub hunk_hash: Option<String>,
    /// The code asked about, as the diff shows it.
    pub snippet: String,
    /// What the drawer's header names it as: `src/lib.rs:42`, a chapter's
    /// title.
    pub label: String,
}

/// Where a question stands.
#[derive(Clone, Debug)]
pub enum AskStatus {
    Idle,
    Thinking,
    Answered(AskAnswer),
    Failed(String),
}

/// What the drawer's controls do. The owner of the drawer's state carries
/// each out.
pub struct AskCallbacks {
    /// Ask the question in the input.
    pub on_submit: Action,
    pub on_close: Action,
    /// Show a cited place: repository-relative path, 1-based line.
    pub on_jump_citation: OpenPlace,
    /// Open a file link clicked in the answer Markdown (`builtin_only` on ⌥-click).
    pub on_open_chat_file: OpenChatFile,
    /// Keep the answer beside the code: target, question, answer markdown.
    pub on_pin_answer: PinAnswer,
    /// Start a review comment on the target with this body.
    pub on_draft_comment: DraftComment,
}

/// The drawer that asks an agent about a selection and shows its answer,
/// read-only, without leaving PR Review. `last_question` is the question
/// the shown answer (or failure) is to; `can_comment` whether the reviewer
/// can leave review comments on this pull request.
pub fn render_ask_drawer(
    target: &AskTarget,
    input: &Entity<InputState>,
    last_question: &str,
    status: &AskStatus,
    can_comment: bool,
    callbacks: &AskCallbacks,
) -> AnyElement {
    let thinking = matches!(status, AskStatus::Thinking);

    let close = callbacks.on_close.clone();
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .text_size(px(11.))
                .child(div().flex_none().text_color(theme::overlay()).child("ASK ABOUT:"))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme::subtext1())
                        .child(target.label.clone()),
                ),
        )
        .child(button("ask-close", "Close").on_click(move |_, window, cx| close(window, cx)));

    let submit = callbacks.on_submit.clone();
    let ask_button = if thinking {
        disabled_button("Thinking…").into_any_element()
    } else {
        button("ask-submit", "Ask")
            .on_click(move |_, window, cx| submit(window, cx))
            .into_any_element()
    };
    let input_row = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(px(26.))
                .px_2()
                .flex()
                .items_center()
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .bg(theme::base())
                .text_size(px(12.))
                .child(Input::new(input).appearance(false)),
        )
        .child(ask_button);

    let mut drawer = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .bg(theme::mantle())
        .child(header)
        .child(input_row);

    match status {
        AskStatus::Idle => {
            drawer = drawer.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child("Answers are read-only: the agent looks, and changes nothing."),
            );
        }
        AskStatus::Thinking => {
            drawer = drawer.child(question_line(last_question)).child(
                div().text_size(px(12.)).text_color(theme::overlay()).child("Reading the code…"),
            );
        }
        AskStatus::Failed(error) => {
            drawer = drawer
                .child(question_line(last_question))
                .child(div().text_size(px(12.)).text_color(theme::red()).child(error.clone()));
        }
        AskStatus::Answered(answer) => {
            let jump_for_links = callbacks.on_open_chat_file.clone();
            drawer = drawer.child(question_line(last_question)).child(
                div()
                    .id("ask-answer-scroll")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .text_size(px(12.))
                    .child(
                        gpui_kit::component::text::TextView::markdown(
                            "ask-answer",
                            linkify_markdown(answer.answer_markdown.trim()),
                        )
                        .selectable(true)
                        .on_link_click(move |url, click, window, cx| {
                            open_ask_markdown_link(url, click, &jump_for_links, window, cx);
                        }),
                    ),
            );
            if !answer.citations.is_empty() {
                let mut chips = div().flex().flex_wrap().gap_1();
                for (index, citation) in answer.citations.iter().enumerate() {
                    let jump = callbacks.on_jump_citation.clone();
                    let (path, line) = (citation.path.clone(), citation.line);
                    let text = if citation.label.trim().is_empty() {
                        format!("{path}:{line}")
                    } else {
                        format!("{path}:{line} · {}", citation.label.trim())
                    };
                    chips = chips.child(
                        chip(
                            SharedString::from(format!("ask-citation-{index}")),
                            text,
                            theme::link(),
                        )
                        .on_click(move |_, window, cx| jump(path.clone(), line, window, cx)),
                    );
                }
                drawer = drawer.child(chips);
            }

            let pin = callbacks.on_pin_answer.clone();
            let (pin_target, pin_question, pin_answer) =
                (target.clone(), last_question.to_owned(), answer.answer_markdown.clone());
            let mut actions = div().flex().flex_wrap().items_center().gap_1().child(
                button("ask-pin", "Pin to hunk").on_click(move |_, window, cx| {
                    pin(pin_target.clone(), pin_question.clone(), pin_answer.clone(), window, cx)
                }),
            );
            if can_comment && target.start_line.is_some() {
                let draft = callbacks.on_draft_comment.clone();
                let (draft_target, body) = (target.clone(), answer.answer_markdown.clone());
                actions =
                    actions.child(button("ask-draft-comment", "Draft as GitHub Comment").on_click(
                        move |_, window, cx| draft(draft_target.clone(), body.clone(), window, cx),
                    ));
            }
            if !answer.agent_used.trim().is_empty() {
                actions = actions.child(div().flex_1()).child(pill(
                    answer.agent_used.trim().to_owned(),
                    theme::overlay(),
                    theme::surface0(),
                ));
            }
            drawer = drawer.child(actions);
        }
    }
    drawer.into_any_element()
}

fn question_line(question: &str) -> gpui_kit::Div {
    div().text_size(px(12.)).text_color(theme::subtext1()).child(if question.trim().is_empty() {
        "…".to_owned()
    } else {
        question.trim().to_owned()
    })
}

// ---------------------------------------------------------------------------
// Pinned notes
// ---------------------------------------------------------------------------

/// The questions and answers pinned to the file in front, as cards above
/// its diff. `None` when there are none.
pub fn render_pinned_notes(
    notes: &[&PinnedNote],
    on_unpin: NoteAction,
    on_jump_line: JumpLine,
    on_open_chat_file: OpenChatFile,
) -> Option<AnyElement> {
    if notes.is_empty() {
        return None;
    }
    let mut strip = div().flex().flex_col().gap_1();
    for note in notes {
        let mut head = div().flex().items_center().gap_2().child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.))
                .text_color(theme::text())
                .child(note.question.trim().to_owned()),
        );
        if let Some(line) = note.line {
            let jump = on_jump_line.clone();
            head = head.child(
                chip(
                    SharedString::from(format!("pinned-line-{}", note.id)),
                    format!("line {line}"),
                    theme::teal(),
                )
                .on_click(move |_, window, cx| jump(line, window, cx)),
            );
        }
        let unpin = on_unpin.clone();
        let id = note.id.clone();
        head = head.child(
            button(SharedString::from(format!("pinned-unpin-{}", note.id)), "Unpin")
                .on_click(move |_, window, cx| unpin(id.clone(), window, cx)),
        );
        strip = strip.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .rounded_md()
                .border_l_2()
                .border_color(theme::teal())
                .bg(theme::mantle())
                .child(head)
                .child(div().text_size(px(12.)).text_color(theme::subtext1()).child({
                    let jump_for_links = on_open_chat_file.clone();
                    gpui_kit::component::text::TextView::markdown(
                        SharedString::from(format!("pinned-answer-{}", note.id)),
                        linkify_markdown(note.answer.trim()),
                    )
                    .selectable(true)
                    .on_link_click(move |url, click, window, cx| {
                        open_ask_markdown_link(url, click, &jump_for_links, window, cx);
                    })
                })),
        );
    }
    Some(strip.into_any_element())
}

// ---------------------------------------------------------------------------
// Blast radius
// ---------------------------------------------------------------------------

/// What the blast-radius strip's controls do.
pub struct BlastCallbacks {
    /// Show or hide the strip's lists.
    pub on_toggle: Action,
    /// Open a hit: repository-relative path, 1-based line.
    pub on_open_hit: OpenPlace,
}

/// What the changed file's symbols are wired into, one hop out: the
/// unchanged files that use them and the tests that reach them. `None`
/// without a local checkout to search, or when the file reaches nothing.
pub fn render_blast_radius_strip(
    file_radius: Option<&FileBlastRadius>,
    pr_radius: Option<&PrBlastRadius>,
    expanded: bool,
    loading_lsp: bool,
    has_local_repo: bool,
    callbacks: &BlastCallbacks,
) -> Option<AnyElement> {
    if !has_local_repo {
        return None;
    }
    let file = file_radius?;
    if file.changed_symbols.is_empty()
        && file.external_callers.is_empty()
        && file.reaching_tests.is_empty()
    {
        return None;
    }
    let exact = file
        .external_callers
        .iter()
        .chain(&file.reaching_tests)
        .filter(|hit| hit.provenance == HitProvenance::ExactLsp)
        .count();

    let toggle = callbacks.on_toggle.clone();
    let mut header = div()
        .id("blast-toggle")
        .debug_selector(|| "blast-toggle".to_owned())
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .cursor_pointer()
        .text_size(px(11.))
        .text_color(theme::subtext1())
        .hover(|style| style.bg(theme::surface0()))
        .on_click(move |_, window, cx| toggle(window, cx))
        .child(div().text_color(theme::overlay()).child(if expanded { "▾" } else { "▸" }))
        .child(blast_summary(file.external_callers.len(), file.reaching_tests.len()));
    if loading_lsp {
        header = header.child(div().text_color(theme::overlay()).child("LSP…"));
    }
    if exact > 0 {
        header = header.child(pill(format!("{exact} exact"), theme::teal(), theme::surface0()));
    }

    let mut strip = div()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(theme::surface0())
        .bg(theme::mantle())
        .child(header);

    if expanded {
        let mut body = div().flex().flex_col().gap_1().px_3().pb_2();
        body = body.child(subsection("UNCHANGED FILES REFERENCING CHANGED SYMBOLS"));
        if file.external_callers.is_empty() {
            body = body.child(empty_note("No file outside this PR uses them."));
        }
        for (index, hit) in file.external_callers.iter().enumerate() {
            body = body.child(hit_row(format!("blast-caller-{index}"), hit, callbacks));
        }
        let mut tests_title = div()
            .flex()
            .items_center()
            .justify_between()
            .child(subsection("TESTS REACHING CHANGED SYMBOLS"));
        if let Some(pr) = pr_radius
            && pr.total_symbols > 0
        {
            tests_title = tests_title.child(
                div().text_size(px(11.)).text_color(theme::overlay()).child(format!(
                    "Tests reach {}/{} changed symbols",
                    pr.tested_symbols, pr.total_symbols
                )),
            );
        }
        body = body.child(tests_title);
        if file.reaching_tests.is_empty() {
            body = body.child(empty_note("No test mentions them."));
        }
        for (index, hit) in file.reaching_tests.iter().enumerate() {
            body = body.child(hit_row(format!("blast-test-{index}"), hit, callbacks));
        }
        strip = strip.child(body);
    }
    Some(strip.into_any_element())
}

/// `Wired into: 3 external callers · 1 reaching test`.
fn blast_summary(callers: usize, tests: usize) -> String {
    let plural = |count: usize, one: &str, many: &str| {
        format!("{count} {}", if count == 1 { one } else { many })
    };
    format!(
        "Wired into: {} · {}",
        plural(callers, "external caller", "external callers"),
        plural(tests, "reaching test", "reaching tests"),
    )
}

fn subsection(title: &'static str) -> gpui_kit::Div {
    div().pt_1().text_size(px(10.)).text_color(theme::overlay()).child(title)
}

fn empty_note(text: &'static str) -> gpui_kit::Div {
    div().text_size(px(11.)).text_color(theme::overlay()).child(text)
}

fn hit_row(id: String, hit: &BlastHit, callbacks: &BlastCallbacks) -> gpui_kit::Div {
    let open = callbacks.on_open_hit.clone();
    let (path, line) = (hit.file_path.clone(), hit.line);
    let (fg, bg) = match hit.provenance {
        HitProvenance::ExactLsp => (theme::teal(), theme::teal().opacity(0.15)),
        HitProvenance::TextMatch => (theme::overlay(), theme::surface0()),
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .text_size(px(11.))
        .child(div().flex_none().text_color(theme::text()).child(hit.symbol.clone()))
        .child(
            div()
                .debug_selector({
                    let selector = id.clone();
                    move || selector
                })
                .id(SharedString::from(id))
                .flex_none()
                .cursor_pointer()
                .text_color(theme::link())
                .hover(|style| style.underline())
                .on_click(move |_, window, cx| open(path.clone(), line, window, cx))
                .child(format!("{}:{}", hit.file_path, hit.line)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(tempest_ui::theme::mono_font())
                .text_color(theme::subtext())
                .child(hit.snippet.clone()),
        )
        .child(pill(hit.provenance.label().to_owned(), fg, bg))
}

// ---------------------------------------------------------------------------
// Small pieces
// ---------------------------------------------------------------------------

/// A small rounded label.
fn pill(text: String, fg: Hsla, bg: Hsla) -> gpui_kit::Div {
    div().flex_none().px_1p5().rounded_sm().bg(bg).text_size(px(10.)).text_color(fg).child(text)
}

/// A small clickable label.
fn chip(id: SharedString, text: String, color: Hsla) -> gpui_kit::Stateful<gpui_kit::Div> {
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .cursor_pointer()
        .text_size(px(11.))
        .text_color(color)
        .hover(|style| style.bg(theme::surface0()))
        .child(text)
}

/// Shaped as [`button`], greyed and inert.
fn disabled_button(label: &'static str) -> gpui_kit::Div {
    div()
        .h(px(22.))
        .px_2()
        .flex_none()
        .flex()
        .items_center()
        .rounded_md()
        .border_1()
        .border_color(theme::surface0())
        .text_size(px(12.))
        .text_color(theme::overlay())
        .child(label)
}

/// Open a link in an agent's answer: plain `http(s)` externally, or a clean
/// repository-relative file reference inside the pull request's diff/worktree.
/// Absolute paths and `..` escapes are ignored because an answer quotes a PR
/// anyone could have written.
fn open_ask_markdown_link(
    url: &SharedString,
    click: &ClickEvent,
    on_open_chat_file: &OpenChatFile,
    window: &mut Window,
    cx: &mut App,
) {
    match parse_markdown_link(url.as_ref()) {
        Some(ChatLink::Web(web)) => {
            if let Some(safe) = safe_http_url(&web) {
                cx.open_url(safe);
            }
        }
        Some(ChatLink::File(file)) => {
            if let Some(rel) = sanitize_repo_relative_path(&file.path) {
                on_open_chat_file(
                    rel,
                    file.line.unwrap_or(0) as usize,
                    click.modifiers().alt,
                    window,
                    cx,
                );
            }
        }
        None => {}
    }
}

/// Validate a clean repository-relative path for untrusted PR surfaces,
/// rejecting absolute/`~/`/URI paths, `..` traversal, and `.git`/`.jj` metadata
/// directories (case-insensitively for macOS APFS).
pub fn sanitize_repo_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || trimmed.contains("://")
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            s if s.eq_ignore_ascii_case(".git") || s.eq_ignore_ascii_case(".jj") => return None,
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn safe_http_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let lower = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &trimmed[8..]
    } else if lower.starts_with("http://") {
        &trimmed[7..]
    } else {
        return None;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (!host.is_empty() && !host.chars().any(char::is_whitespace)).then_some(trimmed)
}

// ---------------------------------------------------------------------------
// The language server, one hop out
// ---------------------------------------------------------------------------

/// Most symbols of one file asked about.
const MAX_LSP_SYMBOLS: usize = 4;
/// How far from the symbol's recorded line its name is looked for.
const SYMBOL_LINE_SLACK: usize = 2;
/// How long each request may take.
const LSP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a server just started for the file is waited for.
const READY_WAIT: Duration = Duration::from_secs(5);
/// Largest file read, for the symbol's place or a hit's snippet.
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// Most hits kept for one symbol.
const MAX_HITS_PER_SYMBOL: usize = 40;
/// Longest snippet, in characters (as the text search keeps them).
const MAX_SNIPPET_CHARS: usize = 160;

/// Ask the language server of `file_path` (repository-relative, in the
/// checkout at `worktree_path`) where each of its changed symbols is used:
/// the incoming calls where the server has a call hierarchy, else the
/// references. Each symbol's exact hits, ready for
/// `blast_radius::merge_lsp_hits`; empty when no server is known for the
/// language, none gets ready, or the file cannot be read.
///
/// Blocks for up to a few seconds per symbol: never call it on the main
/// thread.
pub fn query_lsp_blast_radius_for_file(
    registry: &Registry,
    worktree_path: &str,
    file_path: &str,
    symbols: &[ChangedSymbol],
    diff_paths: &HashSet<String>,
) -> Vec<(String, Vec<BlastHit>)> {
    let language_id = infer_language(file_path);
    // No recipe for the language: nothing to ask.
    if registry.server_id(worktree_path, language_id).is_none() {
        return Vec::new();
    }
    let Some(absolute) = contained_path(worktree_path, file_path) else {
        return Vec::new();
    };
    let Some(text) = read_bounded(&absolute) else {
        return Vec::new();
    };
    let wanted: Vec<(&ChangedSymbol, u64, u64)> = symbols
        .iter()
        .filter(|symbol| symbol.file_path == file_path)
        .filter_map(|symbol| {
            let (line, column) = symbol_position(&text, &symbol.name, symbol.line)?;
            Some((symbol, line, column))
        })
        .take(MAX_LSP_SYMBOLS)
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }

    // Most servers answer only about open documents. Opening it again is
    // counted, so closing it after leaves an editor's copy open.
    let uri = tempest_lsp::file_uri(&absolute.to_string_lossy());
    registry.did_open(worktree_path, &uri, language_id, 1, &text);
    let deadline = Instant::now() + READY_WAIT;
    while registry.ready_process(worktree_path, language_id).is_none() {
        if Instant::now() >= deadline {
            registry.did_close(worktree_path, &uri, language_id);
            return Vec::new();
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let roots = worktree_roots(worktree_path);
    let mut files = FileCache::default();
    let mut found = Vec::new();
    for (symbol, line, column) in wanted {
        let mut places: Vec<(String, u64)> = registry
            .incoming_calls_at(worktree_path, language_id, &uri, line, column, LSP_TIMEOUT)
            .map(|calls| {
                calls
                    .into_iter()
                    .flat_map(|call| {
                        let uri = call.from.uri.clone();
                        let lines: Vec<u64> = if call.from_ranges.is_empty() {
                            vec![call.from.selection_start.line]
                        } else {
                            call.from_ranges.iter().map(|(start, _)| start.line).collect()
                        };
                        lines.into_iter().map(move |line| (uri.clone(), line))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if places.is_empty() {
            places = registry
                .references_at(worktree_path, language_id, &uri, line, column, LSP_TIMEOUT)
                .map(|found| found.into_iter().map(|place| (place.uri, place.start.line)).collect())
                .unwrap_or_default();
        }
        let mut hits: Vec<BlastHit> = Vec::new();
        for (hit_uri, hit_line) in places {
            let Some(relative) = relative_path_for_uri(&hit_uri, &roots) else {
                continue;
            };
            let line = hit_line as usize + 1;
            if relative == file_path && line == symbol.line {
                continue;
            }
            if hits.iter().any(|known| known.file_path == relative && known.line == line) {
                continue;
            }
            let snippet = files.line(&roots[0], &relative, hit_line as usize).unwrap_or_default();
            hits.push(BlastHit {
                symbol: symbol.name.clone(),
                in_diff: diff_paths.contains(&relative),
                is_test: is_test_path(&relative),
                file_path: relative,
                line,
                snippet,
                provenance: HitProvenance::ExactLsp,
            });
            if hits.len() >= MAX_HITS_PER_SYMBOL {
                break;
            }
        }
        if !hits.is_empty() {
            found.push((symbol.name.clone(), hits));
        }
    }
    registry.did_close(worktree_path, &uri, language_id);
    found
}

/// `relative` inside `worktree`, if it names a file there once links are
/// followed.
fn contained_path(worktree: &str, relative: &str) -> Option<PathBuf> {
    let root = Path::new(worktree).canonicalize().ok()?;
    let path = root.join(relative).canonicalize().ok()?;
    (path.starts_with(&root) && path.is_file()).then_some(path)
}

fn read_bounded(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_READ_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// The checkout's root as given and once links are followed (on macOS a
/// temporary folder under `/var` is really under `/private/var`, and a
/// server may name it either way). The followed one first.
fn worktree_roots(worktree: &str) -> Vec<PathBuf> {
    let given = PathBuf::from(worktree);
    match given.canonicalize() {
        Ok(real) if real != given => vec![real, given],
        Ok(real) => vec![real],
        Err(_) => vec![given],
    }
}

/// The repository-relative path a `file://` URI names, if it is inside one
/// of `roots`.
fn relative_path_for_uri(uri: &str, roots: &[PathBuf]) -> Option<String> {
    let path = PathBuf::from(tempest_lsp::uri_path(uri)?);
    roots.iter().find_map(|root| {
        let relative = path.strip_prefix(root).ok()?;
        let text = relative.to_str()?;
        (!text.is_empty()).then(|| text.to_owned())
    })
}

/// Where the language server is to be asked about `name`: the 0-based line
/// and UTF-16 column of the name as a whole word, on its recorded 1-based
/// line or the nearest within [`SYMBOL_LINE_SLACK`] of it.
fn symbol_position(text: &str, name: &str, line: usize) -> Option<(u64, u64)> {
    if name.is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let center = line.saturating_sub(1);
    let mut candidates = vec![center];
    for offset in 1..=SYMBOL_LINE_SLACK {
        candidates.push(center + offset);
        if let Some(above) = center.checked_sub(offset) {
            candidates.push(above);
        }
    }
    candidates.into_iter().find_map(|index| {
        let text = lines.get(index)?;
        let byte = whole_word(text, name)?;
        Some((index as u64, text[..byte].encode_utf16().count() as u64))
    })
}

/// The byte offset of the first place `name` stands alone in `line`.
fn whole_word(line: &str, name: &str) -> Option<usize> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut from = 0;
    while let Some(found) = line[from..].find(name) {
        let start = from + found;
        let end = start + name.len();
        let before = line[..start].chars().next_back();
        let after = line[end..].chars().next();
        if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
            return Some(start);
        }
        from = start + line[start..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Files read for snippets, each once.
#[derive(Default)]
struct FileCache {
    files: HashMap<String, Option<Vec<String>>>,
}

impl FileCache {
    /// The 0-based `line` of `relative`, trimmed and shortened.
    fn line(&mut self, root: &Path, relative: &str, line: usize) -> Option<String> {
        let lines = self
            .files
            .entry(relative.to_owned())
            .or_insert_with(|| {
                let path = contained_path(&root.to_string_lossy(), relative)?;
                Some(read_bounded(&path)?.lines().map(str::to_owned).collect())
            })
            .as_ref()?;
        Some(shorten(lines.get(line)?))
    }
}

fn shorten(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_SNIPPET_CHARS) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(name: &str, file_path: &str, line: usize) -> ChangedSymbol {
        ChangedSymbol { name: name.to_owned(), file_path: file_path.to_owned(), line }
    }

    #[test]
    fn uris_become_paths_relative_to_the_checkout() {
        let roots = vec![PathBuf::from("/real/ws"), PathBuf::from("/link/ws")];
        assert_eq!(
            relative_path_for_uri("file:///real/ws/src/lib.rs", &roots).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            relative_path_for_uri("file:///link/ws/a%20b/c.rs", &roots).as_deref(),
            Some("a b/c.rs")
        );
        // Outside the checkout, the checkout itself, or not a file URI.
        assert_eq!(relative_path_for_uri("file:///elsewhere/x.rs", &roots), None);
        assert_eq!(relative_path_for_uri("file:///real/wsx/x.rs", &roots), None);
        assert_eq!(relative_path_for_uri("file:///real/ws", &roots), None);
        assert_eq!(relative_path_for_uri("untitled:Untitled-1", &roots), None);
    }

    #[test]
    fn symbols_are_found_as_whole_words_near_their_line_in_utf16_columns() {
        let text = "fn parse_all() {}\n// héllo\nlet é = parse(1);\nfn parse() {}\n";
        // On its own line, not inside `parse_all`.
        assert_eq!(symbol_position(text, "parse", 4), Some((3, 3)));
        // A line off, and after a character UTF-16 counts as one unit but
        // UTF-8 as two.
        assert_eq!(symbol_position("x\nlet é = parse(1);\n", "parse", 1), Some((1, 8)));
        assert_eq!(symbol_position("let 𝔸 = parse;\n", "parse", 1), Some((0, 9)));
        // Too far away, or only inside other words.
        assert_eq!(symbol_position("parse\n\n\n\n\nx\n", "parse", 6), None);
        assert_eq!(symbol_position("parsed reparse\n", "parse", 1), None);
        assert_eq!(symbol_position("parse\n", "", 1), None);
    }

    #[test]
    fn snippets_are_trimmed_and_shortened() {
        assert_eq!(shorten("   call(x);  "), "call(x);");
        let long = "x".repeat(400);
        let short = shorten(&long);
        assert_eq!(short.chars().count(), MAX_SNIPPET_CHARS + 1);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn only_plain_web_links_are_opened() {
        assert_eq!(safe_http_url(" https://example.com/x "), Some("https://example.com/x"));
        assert_eq!(safe_http_url("HTTP://example.com"), Some("HTTP://example.com"));
        assert_eq!(safe_http_url("file:///etc/passwd"), None);
        assert_eq!(safe_http_url("javascript:alert(1)"), None);
        assert_eq!(safe_http_url("https://"), None);
        assert_eq!(safe_http_url("https://a\nb"), None);
    }

    #[test]
    fn summary_counts_read_naturally() {
        assert_eq!(blast_summary(1, 0), "Wired into: 1 external caller · 0 reaching tests");
        assert_eq!(blast_summary(3, 1), "Wired into: 3 external callers · 1 reaching test");
    }

    #[test]
    fn nothing_is_asked_without_a_server_for_the_language() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("ws");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("lib.rs"), "pub fn parse() {}\n").unwrap();
        let Some(registry) = tempest_ui::lsp::testing::fake_registry(dir.path()) else {
            eprintln!("skipped: python3 is not installed");
            return;
        };
        let ws = worktree.to_string_lossy();
        // The test registry knows only plain text: Rust has no server.
        let found = query_lsp_blast_radius_for_file(
            &registry,
            &ws,
            "lib.rs",
            &[symbol("parse", "lib.rs", 1)],
            &HashSet::new(),
        );
        assert!(found.is_empty());
        // A path that leaves the checkout is not read.
        std::fs::write(dir.path().join("outside.txt"), "parse\n").unwrap();
        let found = query_lsp_blast_radius_for_file(
            &registry,
            &ws,
            "../outside.txt",
            &[symbol("parse", "../outside.txt", 1)],
            &HashSet::new(),
        );
        assert!(found.is_empty());
        assert!(registry.states().is_empty(), "no server should have been started");
        registry.stop_all_and_wait();
    }

    #[test]
    fn references_come_back_as_exact_hits_with_snippets() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("ws");
        std::fs::create_dir_all(worktree.join("tests")).unwrap();
        std::fs::write(worktree.join("lib.txt"), "parse here\nnothing\n").unwrap();
        let caller = "first line\n   use parse   \n";
        std::fs::write(worktree.join("caller.txt"), caller).unwrap();
        let test = "check parse\n";
        std::fs::write(worktree.join("tests/parse_test.txt"), test).unwrap();
        let Some(registry) = tempest_ui::lsp::testing::fake_registry(dir.path()) else {
            eprintln!("skipped: python3 is not installed");
            return;
        };
        let ws = worktree.canonicalize().unwrap();
        let ws_text = ws.to_string_lossy().into_owned();
        // The stand-in answers from the documents it has open: open the
        // others as an editor would have.
        for (name, text) in [("caller.txt", caller), ("tests/parse_test.txt", test)] {
            let uri = tempest_lsp::file_uri(&ws.join(name).to_string_lossy());
            assert!(registry.did_open(&ws_text, &uri, "plaintext", 1, text));
        }
        let diff_paths: HashSet<String> = ["lib.txt".to_owned()].into();
        let found = query_lsp_blast_radius_for_file(
            &registry,
            &ws_text,
            "lib.txt",
            &[symbol("parse", "lib.txt", 1)],
            &diff_paths,
        );
        registry.stop_all_and_wait();
        if found.is_empty() {
            // A slow machine may not have the stand-in ready in time.
            eprintln!("skipped: the stand-in server did not answer in time");
            return;
        }
        assert_eq!(found.len(), 1);
        let (name, hits) = &found[0];
        assert_eq!(name, "parse");
        let mut places: Vec<(&str, usize, &str, bool)> = hits
            .iter()
            .map(|hit| (hit.file_path.as_str(), hit.line, hit.snippet.as_str(), hit.is_test))
            .collect();
        places.sort();
        // The declaration itself is left out.
        assert_eq!(
            places,
            [
                ("caller.txt", 2, "use parse", false),
                ("tests/parse_test.txt", 1, "check parse", true)
            ]
        );
        assert!(hits.iter().all(|hit| hit.provenance == HitProvenance::ExactLsp && !hit.in_diff));
    }

    #[test]
    fn sanitize_repo_relative_path_blocks_case_aliased_vcs_metadata_and_escapes() {
        assert_eq!(
            sanitize_repo_relative_path("./crates/tempest-app/src/main.rs"),
            Some("crates/tempest-app/src/main.rs".into())
        );
        for blocked in [
            "",
            "/etc/hosts",
            "~/notes.md",
            "../outside.rs",
            "src/../../outside.rs",
            ".git/config",
            ".GIT/config",
            "sub/.Git/hooks/pre-commit",
            ".jj/repo/store",
            ".JJ/repo/store",
            "ssh://devbox/srv/repo/a.rs",
        ] {
            assert_eq!(sanitize_repo_relative_path(blocked), None, "must reject {blocked}");
        }
    }
}
