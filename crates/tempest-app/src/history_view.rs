//! Chat History: every agent's past sessions, searchable, with the
//! conversation of the one that is chosen and a way to resume it.
//!
//! Sessions are read off the main thread; the view shows what came back.

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::text::{RangeHighlight, RenderedText, TextView, TextViewState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, EventEmitter, Hsla, ListAlignment, ListState, SharedString,
    Subscription, Window, canvas, div, list, px, uniform_list,
};
use tempest_core::attention::elapsed;
use tempest_core::diff::{self, Row, RowKind};
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_history::{ProviderId, Scope, SessionMessage, SessionSummary, ToolCallInfo};

use crate::ai_context_view::History;
use crate::theme;
use crate::vcs_view::button;

/// How long typing must pause before the search runs.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// How often the list is read again while the view is open.
const REFRESH: Duration = Duration::from_secs(30);
const LIST_WIDTH: f32 = 300.;
/// Below this pane width, switch to tempest2's one-column layout.
const NARROW_WIDTH: f32 = 600.;
const ROW_HEIGHT: f32 = 46.;
/// The most characters of one message that are shown.
const MAX_MESSAGE_CHARS: usize = 4000;
/// How much of a tool call's input is shown when it is opened.
const MAX_CALL_CHARS: usize = 60_000;
/// The most lines of a tool call's diff that are shown.
const MAX_DIFF_LINES: usize = 300;

pub enum HistoryViewEvent {
    /// Continue a session in a new tab: the agent, and what it resumes from.
    Resume(ProviderId, String),
}

const PROVIDERS: [(ProviderId, &str); 4] = [
    (ProviderId::Claude, "Claude"),
    (ProviderId::Codex, "Codex"),
    (ProviderId::Pi, "Pi"),
    (ProviderId::Antigravity, "Antigravity"),
];

pub struct HistoryView {
    history: History,
    /// The worktree "This Project" means, if one is selected.
    worktree: Option<String>,
    provider: ProviderId,
    scope: Scope,
    search: Entity<InputState>,
    sessions: Rc<Vec<SessionSummary>>,
    loading: bool,
    /// Whether search looks inside sessions, or only at first prompts.
    search_available: bool,
    selected: Option<String>,
    messages: Rc<Vec<SessionMessage>>,
    message_list: ListState,
    /// The tool calls shown in full: the message's place, and the call's in it.
    open_calls: Rc<std::collections::HashSet<(usize, usize)>>,
    /// Count requests, so an answer to an older one is ignored.
    sessions_request: u64,
    messages_request: u64,
    /// Look on disk for new and changed sessions before the next listing.
    rescan: bool,
    /// Whether the pane is narrow enough to show one column at a time.
    narrow: bool,
    /// In the narrow layout, whether the chosen session's messages are shown
    /// rather than the session list.
    showing_stream: bool,
}

impl EventEmitter<HistoryViewEvent> for HistoryView {}

/// How long ago a time was, for the list: `5m`, `3h`, `2d`.
pub(crate) fn ago(timestamp: Option<&str>, now: u64) -> String {
    match timestamp.and_then(parse_iso8601) {
        Some(then) if then >= 0 => elapsed(then as u64, now),
        _ => String::new(),
    }
}

/// What is between `<tag>` and `</tag>`, if the text has them.
fn tagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let after = text.split_once(&format!("<{tag}>"))?.1;
    Some(after.split_once(&format!("</{tag}>"))?.0)
}

/// The text without a tag and what it holds, wherever it appears.
fn without_tag(text: &str, tag: &str) -> String {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(&open) {
        kept.push_str(before);
        rest = after.split_once(&close).map_or("", |(_, after)| after);
    }
    kept.push_str(rest);
    kept
}

/// The text without terminal colour codes.
fn without_escapes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            // Up to the letter that ends the sequence.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

/// A message as a person would read it. Claude Code records slash
/// commands, their output and its own notes to the model as tagged
/// text: a command becomes `/name args`, its output loses its wrapper,
/// and the notes are dropped.
pub(crate) fn readable(text: &str) -> String {
    if let Some(name) = tagged(text, "command-name") {
        let args = tagged(text, "command-args").unwrap_or_default().trim();
        return format!("{} {args}", name.trim()).trim().to_owned();
    }
    let mut text = without_tag(text, "local-command-caveat");
    text = without_tag(&text, "system-reminder");
    for tag in ["local-command-stdout", "local-command-stderr"] {
        if let Some(inside) = tagged(&text, tag) {
            text = inside.to_owned();
        }
    }
    without_escapes(&text).trim().to_owned()
}

/// A message's text as it is shown: cut if it is very long.
fn shown_text(text: &str) -> String {
    let text = text.trim();
    let mut shown: String = text.chars().take(MAX_MESSAGE_CHARS).collect();
    if text.chars().count() > MAX_MESSAGE_CHARS {
        shown.push_str("\n…");
    }
    shown
}

impl HistoryView {
    pub fn new(
        history: History,
        worktree: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search sessions…"));
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.load_sessions(true, cx);
            }
        })
        .detach();
        // Sessions that are running grow and new ones appear.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                let reloaded = this.update(cx, |this, cx| {
                    this.rescan = true;
                    this.load_sessions(false, cx)
                });
                if reloaded.is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut view = Self {
            history,
            scope: if worktree.is_some() { Scope::Project } else { Scope::All },
            worktree,
            provider: ProviderId::Claude,
            search,
            sessions: Rc::new(Vec::new()),
            loading: false,
            search_available: true,
            selected: None,
            messages: Rc::new(Vec::new()),
            message_list: ListState::new(0, ListAlignment::Top, px(600.)),
            open_calls: Default::default(),
            sessions_request: 0,
            messages_request: 0,
            rescan: false,
            narrow: false,
            showing_stream: false,
        };
        view.load_sessions(false, cx);
        view
    }

    /// The selected worktree changed.
    pub fn set_worktree(&mut self, worktree: Option<String>, cx: &mut Context<Self>) {
        if self.worktree == worktree {
            return;
        }
        if worktree.is_none() {
            self.scope = Scope::All;
        }
        self.worktree = worktree;
        self.load_sessions(false, cx);
    }

    /// List the sessions again: those matching the search, if there is one.
    fn load_sessions(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.sessions_request += 1;
        let request = self.sessions_request;
        let (history, provider, scope) = (self.history.clone(), self.provider, self.scope);
        let worktree = self.worktree.clone().filter(|_| scope == Scope::Project);
        let query = self.search.read(cx).value().trim().to_owned();
        let rescan = std::mem::take(&mut self.rescan);
        self.loading = true;
        cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(DEBOUNCE).await;
                let current = this.read_with(cx, |this, _| this.sessions_request == request);
                if !current.unwrap_or(false) {
                    return;
                }
            }
            let found = cx
                .background_executor()
                .spawn(async move {
                    let mut history = history.lock();
                    let provider = history.provider(provider)?;
                    if rescan {
                        provider.refresh();
                    }
                    let sessions = if query.is_empty() {
                        provider.sessions(scope, worktree.as_deref())
                    } else {
                        provider.search(&query, scope, worktree.as_deref())
                    };
                    Some((sessions, provider.search_available()))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.sessions_request != request {
                    return;
                }
                this.loading = false;
                let (sessions, search_available) = found.unwrap_or_default();
                this.search_available = search_available;
                // A session that is no longer listed cannot stay chosen.
                if this
                    .selected
                    .as_ref()
                    .is_some_and(|path| !sessions.iter().any(|s| &s.file_path == path))
                {
                    this.selected = None;
                    this.showing_stream = false;
                    this.messages = Rc::new(Vec::new());
                    this.message_list.reset(0);
                }
                this.sessions = Rc::new(sessions);
                // Development aid, for screenshots: TEMPEST_HISTORY_SELECT=1
                // opens the newest session.
                if this.selected.is_none()
                    && std::env::var_os("TEMPEST_HISTORY_SELECT").is_some()
                    && let Some(first) = this.sessions.first().map(|s| s.file_path.clone())
                {
                    this.select_session(first, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn select_session(&mut self, file_path: String, cx: &mut Context<Self>) {
        self.messages_request += 1;
        let request = self.messages_request;
        self.selected = Some(file_path.clone());
        self.showing_stream = true;
        self.messages = Rc::new(Vec::new());
        self.message_list.reset(0);
        let history = self.history.clone();
        cx.spawn(async move |this, cx| {
            let messages = cx
                .background_executor()
                .spawn(async move {
                    let messages = history.lock().messages(&file_path);
                    // What has nothing to show is left out here, once.
                    messages
                        .into_iter()
                        .map(|message| SessionMessage { text: readable(&message.text), ..message })
                        .filter(|m| !m.text.is_empty() || !m.tool_calls.is_empty())
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.messages_request != request {
                    return;
                }
                this.open_calls = Default::default();
                // Development aid, for screenshots: TEMPEST_HISTORY_OPEN_CALLS=1
                // shows the first few messages' tool calls in full.
                if std::env::var_os("TEMPEST_HISTORY_OPEN_CALLS").is_some() {
                    let all = messages.iter().enumerate().take(12).flat_map(|(index, message)| {
                        (0..message.tool_calls.len()).map(move |call| (index, call))
                    });
                    this.open_calls = Rc::new(all.collect());
                }
                this.message_list.reset(messages.len());
                this.messages = Rc::new(messages);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn resume(&mut self, cx: &mut Context<Self>) {
        let Some(file_path) = self.selected.clone() else {
            return;
        };
        let (history, provider) = (self.history.clone(), self.provider);
        cx.spawn(async move |this, cx| {
            let id = cx
                .background_executor()
                .spawn(async move { history.lock().provider(provider)?.resume_id(&file_path) })
                .await;
            if let Some(id) = id {
                let _ = this.update(cx, |_, cx| cx.emit(HistoryViewEvent::Resume(provider, id)));
            }
        })
        .detach();
    }

    // --- Rendering ---

    fn selected_summary(&self) -> Option<&SessionSummary> {
        self.selected.as_ref().and_then(|path| self.sessions.iter().find(|s| &s.file_path == path))
    }

    fn render_list(&self, full_width: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut providers = div().px_2().pt_2().flex().flex_wrap().gap_1();
        for (provider, label) in PROVIDERS {
            let on = self.provider == provider;
            providers = providers.child(
                button(SharedString::from(format!("history-{label}")), label)
                    .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.provider != provider {
                            this.provider = provider;
                            this.selected = None;
                            this.showing_stream = false;
                            this.messages = Rc::new(Vec::new());
                            this.message_list.reset(0);
                            this.load_sessions(false, cx);
                        }
                    })),
            );
        }
        let scope = |id: &'static str, label: &'static str, scope: Scope, enabled: bool| {
            let on = self.scope == scope;
            button(id, label)
                .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                .when(!enabled, |button| button.text_color(theme::overlay()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if enabled && this.scope != scope {
                        this.scope = scope;
                        this.load_sessions(false, cx);
                    }
                }))
        };
        let searching = !self.search.read(cx).value().trim().is_empty();
        let note = if self.sessions.is_empty() {
            Some(if self.loading {
                "Loading…"
            } else if searching {
                "No matching sessions"
            } else {
                "No sessions"
            })
        } else {
            None
        };
        let (sessions, selected) = (self.sessions.clone(), self.selected.clone());
        let view = cx.entity().downgrade();
        let now = now_ms();
        let rows = uniform_list("history-sessions", sessions.len(), move |range, _, _| {
            range
                .map(|index| {
                    let session = &sessions[index];
                    let (file_path, view) = (session.file_path.clone(), view.clone());
                    let mut detail = ago(session.modified_at.as_deref(), now);
                    if let Some(branch) = &session.git_branch {
                        detail = format!("{detail} · {branch}");
                    }
                    div()
                        .id(index)
                        .w_full()
                        .h(px(ROW_HEIGHT))
                        .px_3()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .cursor_pointer()
                        .when(selected.as_ref() == Some(&session.file_path), |row| {
                            row.bg(theme::surface1())
                        })
                        .hover(|style| style.bg(theme::surface0()))
                        .on_click(move |_, _, cx| {
                            let file_path = file_path.clone();
                            let _ = view.update(cx, |this, cx| this.select_session(file_path, cx));
                        })
                        .child(
                            div().truncate().text_size(px(12.)).child(session.first_prompt.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(detail),
                        )
                })
                .collect::<Vec<_>>()
        });
        div()
            .debug_selector(|| "history-list".to_owned())
            .when(full_width, |column| column.w_full())
            .when(!full_width, |column| {
                column.w(px(LIST_WIDTH)).flex_none().border_r_1().border_color(theme::surface0())
            })
            .h_full()
            .flex()
            .flex_col()
            .child(providers)
            .child(
                div()
                    .px_2()
                    .pt_1()
                    .flex()
                    .gap_1()
                    .child(scope("history-project", "This Project", Scope::Project, self.worktree.is_some()))
                    .child(scope("history-all", "All Projects", Scope::All, true)),
            )
            .child(
                div().m_2().rounded_md().border_1().border_color(theme::surface1()).child(Input::new(&self.search).appearance(false)),
            )
            .when(searching && !self.search_available, |column| {
                column.child(
                    div()
                        .px_3()
                        .pb_2()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child("Install ripgrep to search inside sessions; only first prompts are searched."),
                )
            })
            .children(note.map(|note| div().p_3().text_size(px(12.)).text_color(theme::overlay()).child(note)))
            .child(div().flex_1().overflow_hidden().child(rows.size_full()))
            .into_any_element()
    }

    fn render_stream(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(summary) = self.selected_summary() else {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_color(theme::overlay())
                .child(div().text_size(px(13.)).child("Select a Session"))
                .child(
                    div()
                        .text_size(px(12.))
                        .child("Choose a session from the list to view its messages."),
                )
                .into_any_element();
        };
        let mut detail = ago(summary.modified_at.as_deref(), now_ms());
        if !detail.is_empty() {
            detail.push_str(" ago");
        }
        detail = format!("{detail} · {} messages", self.messages.len());
        let header = div()
            .flex_none()
            .px_4()
            .py_2()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .child(div().truncate().text_size(px(13.)).child(summary.first_prompt.clone()))
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(detail)),
            )
            .child(
                div()
                    .id("history-resume")
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(theme::blue())
                    .text_size(px(12.))
                    .on_click(cx.listener(|this, _, _, cx| this.resume(cx)))
                    .child("Resume in new tab"),
            );
        let messages = self.messages.clone();
        let (open, view) = (self.open_calls.clone(), cx.weak_entity());
        let query: Rc<str> = self.search.read(cx).value().trim().into();
        let stream = list(self.message_list.clone(), move |index, window, cx| {
            message_row(&messages[index], index, &open, &view, &query, window, cx)
                .into_any_element()
        })
        .size_full();
        div()
            .debug_selector(|| "history-stream".to_owned())
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().overflow_hidden().child(stream))
            .into_any_element()
    }
}

impl HistoryView {
    /// Show a tool call in full, or fold it back to its summary.
    fn toggle_call(&mut self, message: usize, call: usize, cx: &mut Context<Self>) {
        let calls = Rc::make_mut(&mut self.open_calls);
        if !calls.remove(&(message, call)) {
            calls.insert((message, call));
        }
        // That row is another height now.
        self.message_list.remeasure_items(message..message + 1);
        cx.notify();
    }
}

/// A markdown message's `TextViewState`, with what was searched for
/// painted behind its matches in the rendered text.
struct HighlightedMarkdown {
    state: Entity<TextViewState>,
    /// The parse the current highlights were computed for.
    rendered: Option<RenderedText>,
    /// The search text and highlight colour those highlights were computed for.
    query: String,
    color: Hsla,
    _observe: Subscription,
}

impl HighlightedMarkdown {
    fn new(text: &str, query: &str, color: Hsla, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| TextViewState::markdown(text, cx));
        // A message longer than TextViewState's synchronous limit parses off
        // the main thread and notifies when that parse lands; apply the
        // search highlights again once it does.
        let _observe = cx.observe(&state, |this, state, cx| {
            this.apply_if_needed(&state, cx);
        });
        let mut this =
            Self { state: state.clone(), rendered: None, query: query.to_owned(), color, _observe };
        this.apply_if_needed(&state, cx);
        this
    }

    fn sync(&mut self, text: &str, query: &str, color: Hsla, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| state.set_text(text, cx));
        if self.query != query || self.color != color {
            self.query.clear();
            self.query.push_str(query);
            self.color = color;
            self.rendered = None;
        }
        let state = self.state.clone();
        self.apply_if_needed(&state, cx);
    }

    fn apply_if_needed(&mut self, state: &Entity<TextViewState>, cx: &mut Context<Self>) {
        let rendered = state.read(cx).rendered_text();
        if self.rendered.as_ref() == Some(&rendered) {
            return;
        }
        self.rendered = Some(rendered.clone());
        let query = self.query.clone();
        let color = self.color;
        state.update(cx, |state, cx| {
            if query.is_empty() {
                state.clear_range_highlights(cx);
            } else {
                let highlights = occurrences(rendered.as_str(), &query)
                    .into_iter()
                    .map(|range| RangeHighlight::new(range, color));
                let _ = state.set_range_highlights(highlights, cx);
            }
        });
    }
}

fn highlighted_markdown(
    key: SharedString,
    text: &str,
    query: &str,
    window: &mut Window,
    cx: &mut App,
) -> TextView {
    let color = theme::yellow().opacity(0.35);
    let holder =
        window.use_keyed_state(key, cx, |_, cx| HighlightedMarkdown::new(text, query, color, cx));
    holder.update(cx, |this, cx| this.sync(text, query, color, cx));
    let state = holder.read(cx).state.clone();
    TextView::new(&state).selectable(true)
}

/// A tool call's change as unified diff rows, when it is an Edit or Write
/// with something to compare.
fn tool_call_diff(call: &ToolCallInfo) -> Option<Vec<Row>> {
    let input: serde_json::Value = serde_json::from_str(call.input.as_deref()?).ok()?;
    let mut rows = match call.tool.as_str() {
        "Edit" => {
            if let (Some(old), Some(new)) = (
                input.get("old_string").and_then(|v| v.as_str()),
                input.get("new_string").and_then(|v| v.as_str()),
            ) {
                diff::unified(old, new, diff::CONTEXT)
            } else if let (Some(old), Some(new)) = (
                input.get("oldText").and_then(|v| v.as_str()),
                input.get("newText").and_then(|v| v.as_str()),
            ) {
                diff::unified(old, new, diff::CONTEXT)
            } else {
                let edits = input.get("edits").and_then(|v| v.as_array())?;
                // Pi shape: { path, edits: [{ oldText, newText }, ...] }
                let mut rows = Vec::new();
                for edit in edits {
                    let (Some(old), Some(new)) = (
                        edit.get("oldText").and_then(|v| v.as_str()),
                        edit.get("newText").and_then(|v| v.as_str()),
                    ) else {
                        continue;
                    };
                    let part = diff::unified(old, new, diff::CONTEXT);
                    if part.is_empty() {
                        continue;
                    }
                    if !rows.is_empty() {
                        rows.push(Row {
                            kind: RowKind::Gap,
                            old_line: None,
                            new_line: None,
                            text: "⋯".to_owned(),
                        });
                    }
                    rows.extend(part);
                }
                rows
            }
        }
        "Write" => {
            let content = input.get("content").and_then(|v| v.as_str())?;
            let shown: String = content.split_inclusive('\n').take(MAX_DIFF_LINES).collect();
            let mut rows = diff::unified("", &shown, diff::CONTEXT);
            let total = content.lines().count();
            if total > MAX_DIFF_LINES {
                rows.push(Row {
                    kind: RowKind::Gap,
                    old_line: None,
                    new_line: None,
                    text: format!("{} more lines", total - MAX_DIFF_LINES),
                });
            }
            return (!rows.is_empty()).then_some(rows);
        }
        _ => return None,
    };
    if rows.is_empty() {
        return None;
    }
    if rows.len() > MAX_DIFF_LINES {
        let more = rows.len() - MAX_DIFF_LINES;
        rows.truncate(MAX_DIFF_LINES);
        rows.push(Row {
            kind: RowKind::Gap,
            old_line: None,
            new_line: None,
            text: format!("{more} more lines"),
        });
    }
    Some(rows)
}

fn diff_row(row: &Row) -> gpui_kit::Div {
    if row.kind == RowKind::Gap {
        return div()
            .w_full()
            .h(px(16.))
            .px_2()
            .flex()
            .items_center()
            .bg(theme::surface0())
            .text_color(theme::overlay())
            .child(row.text.clone());
    }
    let (bg, fg, prefix) = match row.kind {
        RowKind::Added => (Some(theme::green().opacity(0.14)), theme::green(), "+"),
        RowKind::Removed => (Some(theme::red().opacity(0.14)), theme::red(), "−"),
        RowKind::Context => (None, theme::subtext(), " "),
        RowKind::Gap => unreachable!(),
    };
    let text = row.text.replace('\t', "    ");
    div()
        .w_full()
        .h(px(16.))
        .px_2()
        .flex()
        .items_center()
        .gap_1p5()
        .text_color(fg)
        .when_some(bg, |line, bg| line.bg(bg))
        .child(div().flex_none().child(prefix))
        .child(div().flex_1().min_w_0().whitespace_nowrap().overflow_hidden().child(text))
}

/// Where some text appears in another, whatever the case: byte ranges
/// of `text`, none of them overlapping.
fn occurrences(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let wanted: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    // Each character with where it starts and ends, compared in lower
    // case one for one, so that the ranges are of the text as it is.
    let letters: Vec<(usize, usize, char)> = text
        .char_indices()
        .map(|(at, c)| (at, at + c.len_utf8(), c.to_lowercase().next().unwrap_or(c)))
        .collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at + wanted.len() <= letters.len() {
        if letters[at..at + wanted.len()].iter().map(|(_, _, c)| c).eq(wanted.iter()) {
            found.push(letters[at].0..letters[at + wanted.len() - 1].1);
            at += wanted.len();
        } else {
            at += 1;
        }
    }
    found
}

fn message_row(
    message: &SessionMessage,
    index: usize,
    open: &Rc<std::collections::HashSet<(usize, usize)>>,
    view: &gpui_kit::WeakEntity<HistoryView>,
    query: &str,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let (who, color) = match message.kind.as_str() {
        "user" => ("You", theme::green()),
        "assistant" => ("Agent", theme::blue()),
        _ => ("System", theme::overlay()),
    };
    let is_user = message.kind == "user";
    let text = shown_text(&message.text);
    let mut row = div()
        .w_full()
        .px_4()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_size(px(11.)).text_color(color).child(who));
    if !text.is_empty() {
        row = row.child(
            div()
                .px_2()
                .py_1()
                .rounded_md()
                .text_size(px(12.))
                .when(is_user, |bubble| {
                    bubble.border_1().border_color(theme::surface1()).bg(theme::surface0())
                })
                // An agent writes markdown; what the user typed is shown
                // as it was typed.
                .map(|bubble| {
                    if message.kind == "assistant" {
                        let key = SharedString::from(format!(
                            "history-message-{}-{index}",
                            view.entity_id()
                        ));
                        bubble.child(highlighted_markdown(key, &text, query, window, cx))
                    } else {
                        // What was searched for is picked out in what was typed.
                        let found = occurrences(&text, query);
                        let style = gpui_kit::HighlightStyle {
                            background_color: Some(theme::yellow().opacity(0.35)),
                            ..Default::default()
                        };
                        bubble.child(gpui_kit::StyledText::new(text).with_highlights(
                            found.into_iter().map(|range| (range, style)).collect::<Vec<_>>(),
                        ))
                    }
                }),
        );
    }
    for (number, call) in message.tool_calls.iter().enumerate() {
        // A call with more to it than its summary opens to show all of it.
        let whole = call.input.as_deref().filter(|input| !input.trim().is_empty());
        let is_open = whole.is_some() && open.contains(&(index, number));
        let view = view.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("history-call-{index}-{number}")))
                .px_2()
                .flex()
                .gap_2()
                .text_size(px(11.))
                .when(whole.is_some(), |line| {
                    line.cursor_pointer().rounded_sm().hover(|style| style.bg(theme::surface0()))
                })
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| this.toggle_call(index, number, cx));
                })
                .child(div().flex_none().text_color(theme::blue()).child(call.tool.clone()))
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .font_family("Menlo")
                        .text_color(theme::subtext())
                        .child(call.summary.lines().next().unwrap_or_default().to_owned()),
                ),
        );
        if let (true, Some(whole)) = (is_open, whole) {
            if let Some(rows) = tool_call_diff(call) {
                row = row.child(
                    div()
                        .mx_2()
                        .py_1()
                        .rounded_md()
                        .bg(theme::mantle())
                        .border_1()
                        .border_color(theme::surface0())
                        .overflow_hidden()
                        .font_family("Menlo")
                        .text_size(px(11.))
                        .children(rows.iter().map(diff_row)),
                );
            } else {
                row = row.child(
                    div()
                        .mx_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(theme::mantle())
                        .border_1()
                        .border_color(theme::surface0())
                        .font_family("Menlo")
                        .text_size(px(11.))
                        .text_color(theme::subtext())
                        // All of it, up to a size the list can still lay out.
                        .child(whole.chars().take(MAX_CALL_CHARS).collect::<String>()),
                );
            }
        }
    }
    row
}

impl Render for HistoryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let was_narrow = self.narrow;
        let view = cx.weak_entity();
        let measure = canvas(
            move |bounds, window, cx| {
                let width = f32::from(bounds.size.width);
                if width <= 0. {
                    return;
                }
                let now_narrow = width < NARROW_WIDTH;
                if now_narrow != was_narrow {
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.narrow != now_narrow {
                                this.narrow = now_narrow;
                                cx.notify();
                            }
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let content = if self.narrow {
            if self.showing_stream && self.selected_summary().is_some() {
                let back_bar = div()
                    .flex_none()
                    .px_2()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .bg(theme::mantle())
                    .border_b_1()
                    .border_color(theme::surface0())
                    .child(
                        div()
                            .id("history-back")
                            .debug_selector(|| "history-back".to_owned())
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .flex()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(theme::blue())
                            .hover(|style| style.bg(theme::surface0()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.showing_stream = false;
                                cx.notify();
                            }))
                            .child("◀")
                            .child("Sessions"),
                    );
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(back_bar)
                    .child(div().flex_1().min_h_0().overflow_hidden().child(self.render_stream(cx)))
                    .into_any_element()
            } else {
                self.render_list(true, cx)
            }
        } else {
            div()
                .size_full()
                .flex()
                .child(self.render_list(false, cx))
                .child(div().flex_1().h_full().overflow_hidden().child(self.render_stream(cx)))
                .into_any_element()
        };
        div().relative().size_full().bg(theme::base()).child(measure).child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_searched_for_is_found_in_a_message() {
        assert_eq!(occurrences("Fix the fix, FIXED", "fix"), [0..3, 8..11, 13..16]);
        // Ranges are bytes of the text as written.
        assert_eq!(occurrences("née Née", "née"), [0..4, 5..9]);
        assert_eq!(occurrences("aaaa", "aa"), [0..2, 2..4]);
        assert!(occurrences("anything", "").is_empty());
        assert!(occurrences("short", "much longer").is_empty());
    }
    use crate::ai_context_view::open_history;
    use serde_json::json;
    use tempest_core::config::{PathResolver, Paths};
    use tempest_history::Aggregator;
    use tempest_history::claude_store::ClaudeStore;

    #[test]
    fn times_and_long_messages_are_shortened() {
        let now = 1_767_323_045_000; // 2026-01-02T03:04:05Z
        assert_eq!(ago(Some("2026-01-02T03:03:05Z"), now), "1m");
        assert_eq!(ago(Some("2025-12-31T03:04:05Z"), now), "2d");
        assert_eq!(ago(Some("not a time"), now), "");
        assert_eq!(ago(None, now), "");
        assert_eq!(shown_text("  short  "), "short");
        // Claude Code's own records read as what was typed and what came back.
        assert_eq!(
            readable(
                "<command-name>/add-dir</command-name>\n <command-message>add-dir</command-message>\n <command-args>~/code/x</command-args>"
            ),
            "/add-dir ~/code/x"
        );
        assert_eq!(
            readable("<command-name>/model</command-name><command-args></command-args>"),
            "/model"
        );
        assert_eq!(readable("<local-command-caveat>Not for you.</local-command-caveat>"), "");
        assert_eq!(
            readable(
                "<local-command-stdout>Added \u{1b}[1m/x\u{1b}[22m as a directory</local-command-stdout>"
            ),
            "Added /x as a directory"
        );
        assert_eq!(
            readable("Fix it<system-reminder>hidden</system-reminder> please"),
            "Fix it please"
        );
        assert_eq!(readable("a < b, Vec<String>"), "a < b, Vec<String>");
        let long = "x".repeat(MAX_MESSAGE_CHARS + 10);
        assert!(shown_text(&long).ends_with("\n…"));
        let _ = open_history(&Paths::new("/nonexistent"));
    }

    #[gpui_kit::test]
    fn sessions_are_listed_read_and_resumed(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("claude/projects/-ws-app");
        std::fs::create_dir_all(&project).unwrap();
        let session = |id: &str, prompt: &str| {
            let lines = [
                json!({"type": "user", "timestamp": "2026-01-01T10:00:00Z", "gitBranch": "main", "message": {"content": prompt}}),
                json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "On it."}, {"type": "tool_use", "name": "Read", "input": {"file_path": "/ws/app/a.rs"}}]}}),
                json!({"type": "assistant", "message": {"content": []}}),
            ];
            let path = project.join(format!("{id}.jsonl"));
            std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>())
                .unwrap();
            path.to_string_lossy().into_owned()
        };
        let first = session("aaaa-1111", "Fix the login");
        session("bbbb-2222", "Tidy the tests");

        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(
            ClaudeStore::new(
                dir.path().join("claude"),
                dir.path().join("cache.json"),
                &PathResolver::default(),
            )
            .with_searcher(tempest_history::ripgrep::Ripgrep::unavailable()),
        ));
        let history: History = std::sync::Arc::new(parking_lot::Mutex::new(aggregator));
        let (view, cx) = cx.add_window_view(|window, cx| {
            HistoryView::new(history, Some("/ws/app".into()), window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.scope, Scope::Project);
            assert_eq!(view.sessions.len(), 2);
            assert!(!view.search_available);
        });

        // Choosing one shows its messages, without the empty one.
        view.update(cx, |view, cx| view.select_session(first.clone(), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.messages.len(), 2);
            assert_eq!(view.messages[1].tool_calls[0].summary, "/ws/app/a.rs");
        });

        // Resuming names the agent and the session's id.
        let resumed = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen = resumed.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &HistoryViewEvent, _| {
                let HistoryViewEvent::Resume(provider, id) = event;
                *seen.borrow_mut() = Some((*provider, id.clone()));
            })
            .detach();
        });
        view.update(cx, |view, cx| view.resume(cx));
        cx.run_until_parked();
        assert_eq!(*resumed.borrow(), Some((ProviderId::Claude, "aaaa-1111".to_owned())));

        // Another worktree has none of these; every project has both.
        view.update(cx, |view, cx| view.set_worktree(Some("/ws/other".into()), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.sessions.is_empty());
            assert_eq!(view.selected, None, "what is not listed is not chosen");
        });
        view.update(cx, |view, cx| {
            view.scope = Scope::All;
            view.load_sessions(false, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.sessions.len(), 2));
    }

    #[test]
    fn tool_call_changes_are_read_as_diffs() {
        let call = |tool: &str, input: Option<serde_json::Value>| ToolCallInfo {
            tool: tool.to_owned(),
            summary: "/ws/a.rs".to_owned(),
            input: input.map(|v| v.to_string()),
            input_param_count: 1,
        };

        // Claude / Codex / Antigravity Edit shape.
        let edit = tool_call_diff(&call(
            "Edit",
            Some(json!({"file_path": "/ws/a.rs", "old_string": "a\nb\n", "new_string": "a\nc\n"})),
        ))
        .unwrap();
        let kinds: Vec<RowKind> = edit.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [RowKind::Context, RowKind::Removed, RowKind::Added]);
        assert_eq!((edit[1].text.as_str(), edit[2].text.as_str()), ("b", "c"));

        // Pi multi-edit shape separates each edit with a gap.
        let pi = tool_call_diff(&call(
            "Edit",
            Some(json!({
                "path": "/ws/a.rs",
                "edits": [
                    {"oldText": "one", "newText": "ONE"},
                    {"oldText": "two", "newText": "TWO"},
                ],
            })),
        ))
        .unwrap();
        let kinds: Vec<RowKind> = pi.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            [RowKind::Removed, RowKind::Added, RowKind::Gap, RowKind::Removed, RowKind::Added]
        );

        // Pi single-edit shape.
        let pi_single = tool_call_diff(&call(
            "Edit",
            Some(json!({"path": "/ws/a.rs", "oldText": "x", "newText": "y"})),
        ))
        .unwrap();
        assert_eq!(pi_single.len(), 2);

        // Write shows added lines, capped at MAX_DIFF_LINES with a trailing gap.
        let content: String = (0..MAX_DIFF_LINES + 4).map(|n| format!("line {n}\n")).collect();
        let write = tool_call_diff(&call("Write", Some(json!({"content": content})))).unwrap();
        assert_eq!(write.len(), MAX_DIFF_LINES + 1);
        assert_eq!(write[0].kind, RowKind::Added);
        assert_eq!(write.last().unwrap().kind, RowKind::Gap);
        assert_eq!(write.last().unwrap().text, "4 more lines");

        // Unchanged edits, non-edit tools and missing/malformed inputs fall back.
        assert!(
            tool_call_diff(&call(
                "Edit",
                Some(json!({"old_string": "same", "new_string": "same"}))
            ))
            .is_none()
        );
        assert!(tool_call_diff(&call("Bash", Some(json!({"command": "ls"})))).is_none());
        assert!(tool_call_diff(&call("Edit", None)).is_none());
    }

    #[gpui_kit::test]
    fn assistant_markdown_highlights_what_was_searched_for(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let color = theme::yellow().opacity(0.35);

        // Short markdown parses synchronously and matches across emphasis.
        let holder = cx.new(|cx| {
            HighlightedMarkdown::new("Fix the **login** bug in `auth.rs`", "login", color, cx)
        });
        cx.run_until_parked();
        let rendered = holder.read_with(cx, |h, cx| h.state.read(cx).rendered_text());
        assert_eq!(occurrences(rendered.as_str(), "login").len(), 1);
        assert_eq!(holder.read_with(cx, |h, _| h.rendered.clone()), Some(rendered));

        // Changing and clearing the query updates the highlights.
        holder.update(cx, |h, cx| h.sync("Fix the **login** bug in `auth.rs`", "auth", color, cx));
        assert_eq!(holder.read_with(cx, |h, _| h.query.clone()), "auth");
        holder.update(cx, |h, cx| h.sync("Fix the **login** bug in `auth.rs`", "", color, cx));
        assert_eq!(holder.read_with(cx, |h, _| h.query.clone()), "");

        // A message larger than the synchronous parse cap (> 4 KiB) parses
        // off the main thread and receives its highlights once the parse lands.
        let big = format!("{} **needle**", "word ".repeat(900));
        assert!(big.len() > 4096);
        let big_holder = cx.new(|cx| HighlightedMarkdown::new(&big, "needle", color, cx));
        cx.run_until_parked();
        let big_rendered = big_holder.read_with(cx, |h, cx| h.state.read(cx).rendered_text());
        assert_eq!(occurrences(big_rendered.as_str(), "needle").len(), 1);
        assert_eq!(big_holder.read_with(cx, |h, _| h.rendered.clone()), Some(big_rendered));
    }

    #[gpui_kit::test]
    fn narrow_layout_switches_between_list_and_stream(cx: &mut gpui_kit::TestAppContext) {
        struct SizedHost {
            width: f32,
            child: Entity<HistoryView>,
        }
        impl Render for SizedHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(self.width)).h(px(600.)).child(self.child.clone())
            }
        }

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("claude/projects/-ws-app");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join("aaaa-1111.jsonl");
        let lines = [
            json!({"type": "user", "timestamp": "2026-01-01T10:00:00Z", "message": {"content": "Fix login"}}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "Fixed **login**."},
                {"type": "tool_use", "name": "Edit", "input": {"file_path": "/ws/app/a.rs", "old_string": "old", "new_string": "new"}},
            ]}}),
        ];
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let session_path = path.to_string_lossy().into_owned();

        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(
            ClaudeStore::new(
                dir.path().join("claude"),
                dir.path().join("cache.json"),
                &PathResolver::default(),
            )
            .with_searcher(tempest_history::ripgrep::Ripgrep::unavailable()),
        ));
        let history: History = std::sync::Arc::new(parking_lot::Mutex::new(aggregator));

        let (host, cx) = cx.add_window_view(|window, cx| {
            let child = cx.new(|cx| HistoryView::new(history, Some("/ws/app".into()), window, cx));
            SizedHost { width: 450., child }
        });
        cx.run_until_parked();
        let view = host.read_with(cx, |host, _| host.child.clone());

        // Narrow pane with no session chosen shows only the session list.
        assert!(view.read_with(cx, |v, _| v.narrow));
        assert!(cx.debug_bounds("history-list").is_some());
        assert!(cx.debug_bounds("history-stream").is_none());
        assert!(cx.debug_bounds("history-back").is_none());

        // Choosing a session switches to the stream with a Back button; opening
        // its Edit call renders the diff and a search query highlights in both
        // user text and assistant markdown without error.
        view.update_in(cx, |v, window, cx| {
            v.search.update(cx, |input, cx| input.set_value("login", window, cx));
            v.select_session(session_path.clone(), cx);
            v.toggle_call(1, 0, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("history-back").is_some());
        assert!(cx.debug_bounds("history-stream").is_some());
        assert!(cx.debug_bounds("history-list").is_none());

        // Clicking Back returns to the session list while keeping the selection.
        let back = cx.debug_bounds("history-back").unwrap().center();
        cx.simulate_click(back, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("history-list").is_some());
        assert!(cx.debug_bounds("history-stream").is_none());
        assert_eq!(view.read_with(cx, |v, _| v.selected.clone()), Some(session_path));

        // Widening the pane switches back to the two-column layout.
        host.update(cx, |host, cx| {
            host.width = 800.;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(!view.read_with(cx, |v, _| v.narrow));
        assert!(cx.debug_bounds("history-list").is_some());
        assert!(cx.debug_bounds("history-stream").is_some());
        assert!(cx.debug_bounds("history-back").is_none());
    }
}
