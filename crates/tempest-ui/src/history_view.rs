//! Chat History: every agent's past sessions, searchable, with the
//! conversation of the one that is chosen and a way to resume it.
//!
//! Sessions are read off the main thread; the view shows what came back.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::text::{RangeHighlight, RenderedText, TextView, TextViewState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, EventEmitter, Hsla, ListAlignment, ListOffset, ListState,
    SharedString, Subscription, Window, canvas, div, list, px, uniform_list,
};
use tempest_core::attention::elapsed;
use tempest_core::diff::{self, Row, RowKind};
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_history::{ProviderId, Scope, SessionMessage, SessionSummary, ToolCallInfo};

use crate::ai_context_view::History;
use crate::theme;
use crate::widgets::{button, interactive_chat_text};
use tempest_core::file_links::{ChatLink, linkify_markdown, parse_markdown_link};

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
/// Initial lines shown for an expanded tool-call diff before "Show more".
const PREVIEW_DIFF_LINES: usize = 80;
/// Upper bound for an expanded tool-call diff once "Show more" is clicked.
const MAX_FULL_DIFF_LINES: usize = 2000;
/// Largest JSON input (bytes) we attempt to diff; larger payloads fall back to raw text.
const MAX_DIFF_INPUT_BYTES: usize = 256 * 1024;
/// Most cached `HighlightedMarkdown` rows kept per session so scrolling never re-parses.
const MAX_CACHED_MARKDOWN: usize = 256;

/// One diff row prepared off the main thread: tabs expanded, long lines
/// bounded, and word-level change ranges mapped into `text`.
#[derive(Clone, Debug, PartialEq)]
struct CallDiffRow {
    kind: RowKind,
    text: SharedString,
    marks: Vec<std::ops::Range<usize>>,
}

/// Off-thread prepared body of an expanded tool call.
#[derive(Clone, Debug, PartialEq)]
enum CallPreview {
    Diff { rows: Vec<CallDiffRow>, hidden_lines: usize, expandable: bool },
    Raw(String),
}

type MarkdownCache = Rc<RefCell<HashMap<usize, Entity<HighlightedMarkdown>>>>;

pub enum HistoryViewEvent {
    /// Continue a session in a new tab: the agent, and what it resumes from.
    Resume(ProviderId, String),
    /// Open a web URL (`open_externally` on ⌘-click) or file link/path
    /// (`builtin_only` on ⌥-click) clicked in a chat message.
    OpenLink {
        link: ChatLink,
        session_cwd: Option<String>,
        open_externally: bool,
        builtin_only: bool,
    },
}

const PROVIDERS: [(ProviderId, &str); 5] = [
    (ProviderId::Claude, "Claude"),
    (ProviderId::Codex, "Codex"),
    (ProviderId::Pi, "Pi"),
    (ProviderId::Antigravity, "Antigravity"),
    (ProviderId::Vibe, "Mistral Vibe"),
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
    open_calls: Rc<HashSet<(usize, usize)>>,
    /// Prepared previews (diff or raw text) built off the main thread for opened calls.
    prepared_calls: Rc<HashMap<(usize, usize), CallPreview>>,
    /// Cached markdown entities per message index so scrolling never re-parses.
    markdown_states: MarkdownCache,
    /// Message indices matching the current search query (text or tool calls).
    matches: Rc<Vec<usize>>,
    match_set: Rc<HashSet<usize>>,
    current_match: usize,
    /// Count requests, so an answer to an older one is ignored.
    sessions_request: u64,
    messages_request: u64,
    matches_request: u64,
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
pub fn ago(timestamp: Option<&str>, now: u64) -> String {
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
pub fn readable(text: &str) -> String {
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
                this.recompute_matches(cx);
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
            prepared_calls: Default::default(),
            markdown_states: Rc::default(),
            matches: Rc::new(Vec::new()),
            match_set: Rc::default(),
            current_match: 0,
            sessions_request: 0,
            messages_request: 0,
            matches_request: 0,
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

    /// Clear the chosen session and invalidate any in-flight message or match loads.
    fn clear_selection(&mut self) {
        self.messages_request += 1;
        self.matches_request += 1;
        self.selected = None;
        self.showing_stream = false;
        self.messages = Rc::new(Vec::new());
        self.open_calls = Default::default();
        self.prepared_calls = Default::default();
        self.markdown_states.borrow_mut().clear();
        self.matches = Rc::new(Vec::new());
        self.match_set = Rc::default();
        self.current_match = 0;
        self.message_list.reset(0);
    }

    /// Recompute which loaded messages match the current search query off-thread.
    fn recompute_matches(&mut self, cx: &mut Context<Self>) {
        self.matches_request += 1;
        let matches_req = self.matches_request;
        let messages_req = self.messages_request;
        let query = self.search.read(cx).value().trim().to_owned();
        if query.is_empty() || self.messages.is_empty() {
            self.matches = Rc::new(Vec::new());
            self.match_set = Rc::default();
            self.current_match = 0;
            cx.notify();
            return;
        }
        let messages = (*self.messages).clone();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { matching_messages(&messages, &query) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.matches_request != matches_req || this.messages_request != messages_req {
                    return;
                }
                this.set_matches(found);
                cx.notify();
            });
        })
        .detach();
    }

    fn set_matches(&mut self, found: Vec<usize>) {
        let first = found.first().copied();
        self.match_set = Rc::new(found.iter().copied().collect());
        self.matches = Rc::new(found);
        self.current_match = 0;
        if let Some(item_ix) = first {
            self.message_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
        }
    }

    fn step_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let next = self
            .current_match
            .saturating_add_signed(delta)
            .min(self.matches.len().saturating_sub(1));
        self.current_match = next;
        let item_ix = self.matches[next];
        self.message_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
        cx.notify();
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
                    let provider = history.aggregator().provider(provider)?;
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
                    // A refresh committed after the user changed query or scope;
                    // re-query the current filter against the freshly scanned store
                    // so newly indexed sessions are not missed until the next tick.
                    if rescan && this.provider == provider {
                        this.load_sessions(false, cx);
                    }
                    return;
                }
                if this.provider != provider {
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
                    this.clear_selection();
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
        self.matches_request += 1;
        let request = self.messages_request;
        self.selected = Some(file_path.clone());
        self.showing_stream = true;
        self.messages = Rc::new(Vec::new());
        self.open_calls = Default::default();
        self.prepared_calls = Default::default();
        self.markdown_states.borrow_mut().clear();
        self.matches = Rc::new(Vec::new());
        self.match_set = Rc::default();
        self.current_match = 0;
        self.message_list.reset(0);
        let history = self.history.clone();
        let query = self.search.read(cx).value().trim().to_owned();
        let open_all = std::env::var_os("TEMPEST_HISTORY_OPEN_CALLS").is_some();
        cx.spawn(async move |this, cx| {
            let loaded_path = file_path.clone();
            let search_query = query.clone();
            let (messages, matches, open_calls, prepared_calls) = cx
                .background_executor()
                .spawn(async move {
                    let messages = history.aggregator().messages(&loaded_path);
                    // What has nothing to show is left out here, once.
                    let messages: Vec<SessionMessage> = messages
                        .into_iter()
                        .map(|message| SessionMessage { text: readable(&message.text), ..message })
                        .filter(|m| !m.text.is_empty() || !m.tool_calls.is_empty())
                        .collect();
                    let matches = matching_messages(&messages, &search_query);
                    let mut open_calls = HashSet::new();
                    let mut prepared_calls = HashMap::new();
                    // Development aid, for screenshots: TEMPEST_HISTORY_OPEN_CALLS=1
                    // pre-prepares the first few messages' tool calls off-thread.
                    if open_all {
                        for (index, message) in messages.iter().enumerate().take(12) {
                            for (number, call) in message.tool_calls.iter().enumerate() {
                                if call.input.as_deref().is_some_and(|i| !i.trim().is_empty()) {
                                    open_calls.insert((index, number));
                                    prepared_calls
                                        .insert((index, number), prepare_call_preview(call, false));
                                }
                            }
                        }
                    }
                    (messages, matches, open_calls, prepared_calls)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.messages_request != request
                    || this.selected.as_deref() != Some(file_path.as_str())
                {
                    return;
                }
                this.open_calls = Rc::new(open_calls);
                this.prepared_calls = Rc::new(prepared_calls);
                this.markdown_states.borrow_mut().clear();
                this.message_list.reset(messages.len());
                this.messages = Rc::new(messages);
                // Re-read the live query in case the user typed while the file loaded.
                let live_query = this.search.read(cx).value().trim().to_owned();
                if live_query == query {
                    this.set_matches(matches);
                } else {
                    this.recompute_matches(cx);
                }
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
                .spawn(
                    async move { history.aggregator().provider(provider)?.resume_id(&file_path) },
                )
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
                            this.sessions = Rc::new(Vec::new());
                            this.clear_selection();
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
        let match_bar = (!self.matches.is_empty()).then(|| {
            let total = self.matches.len();
            let current = self.current_match.min(total - 1);
            let can_prev = current > 0;
            let can_next = current + 1 < total;
            let label = if total == 1 {
                "1 of 1 match".to_owned()
            } else {
                format!("{} of {total} matches", current + 1)
            };
            div()
                .debug_selector(|| "history-match-bar".to_owned())
                .flex_none()
                .px_4()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .bg(theme::yellow().opacity(0.08))
                .border_b_1()
                .border_color(theme::surface0())
                .text_size(px(11.))
                .child(div().flex_1().text_color(theme::subtext()).child(label))
                .child(
                    div()
                        .id("history-match-prev")
                        .debug_selector(|| "history-match-prev".to_owned())
                        .px_1()
                        .rounded_sm()
                        .when(can_prev, |b| b.cursor_pointer().hover(|s| s.bg(theme::surface0())))
                        .text_color(if can_prev { theme::text() } else { theme::overlay() })
                        .on_click(cx.listener(|this, _, _, cx| this.step_match(-1, cx)))
                        .child("▲"),
                )
                .child(
                    div()
                        .id("history-match-next")
                        .debug_selector(|| "history-match-next".to_owned())
                        .px_1()
                        .rounded_sm()
                        .when(can_next, |b| b.cursor_pointer().hover(|s| s.bg(theme::surface0())))
                        .text_color(if can_next { theme::text() } else { theme::overlay() })
                        .on_click(cx.listener(|this, _, _, cx| this.step_match(1, cx)))
                        .child("▼"),
                )
        });
        let messages = self.messages.clone();
        let open = self.open_calls.clone();
        let prepared = self.prepared_calls.clone();
        let markdown_states = self.markdown_states.clone();
        let match_set = self.match_set.clone();
        let view = cx.weak_entity();
        let session_cwd = summary.cwd.clone();
        let query: Rc<str> = self.search.read(cx).value().trim().into();
        let stream = list(self.message_list.clone(), move |index, _, cx| {
            message_row(
                &messages[index],
                index,
                match_set.contains(&index),
                &open,
                &prepared,
                &markdown_states,
                &view,
                session_cwd.as_deref(),
                &query,
                cx,
            )
            .into_any_element()
        })
        .size_full();
        div()
            .debug_selector(|| "history-stream".to_owned())
            .size_full()
            .flex()
            .flex_col()
            .children(match_bar)
            .child(header)
            .child(div().flex_1().overflow_hidden().child(stream))
            .into_any_element()
    }
}

impl HistoryView {
    /// Show a tool call in full, or fold it back to its summary.
    /// Diff / raw preview preparation runs on the background executor so paint
    /// never parses JSON or runs `diff::unified` on the main thread.
    fn toggle_call(&mut self, message: usize, call: usize, cx: &mut Context<Self>) {
        let key = (message, call);
        let calls = Rc::make_mut(&mut self.open_calls);
        if calls.remove(&key) {
            self.message_list.remeasure_items(message..message + 1);
            cx.notify();
            return;
        }
        calls.insert(key);
        if !self.prepared_calls.contains_key(&key) {
            self.spawn_call_preview(message, call, false, cx);
        }
        // That row is another height now.
        self.message_list.remeasure_items(message..message + 1);
        cx.notify();
    }

    /// Expand a truncated tool-call diff up to `MAX_FULL_DIFF_LINES` off-thread.
    fn expand_diff(&mut self, message: usize, call: usize, cx: &mut Context<Self>) {
        self.spawn_call_preview(message, call, true, cx);
    }

    fn spawn_call_preview(
        &mut self,
        message: usize,
        call: usize,
        full: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(call_info) =
            self.messages.get(message).and_then(|m| m.tool_calls.get(call)).cloned()
        else {
            return;
        };
        let request = self.messages_request;
        cx.spawn(async move |this, cx| {
            let preview = cx
                .background_executor()
                .spawn(async move { prepare_call_preview(&call_info, full) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.messages_request != request {
                    return;
                }
                Rc::make_mut(&mut this.prepared_calls).insert((message, call), preview);
                this.message_list.remeasure_items(message..message + 1);
                cx.notify();
            });
        })
        .detach();
    }
}

/// A markdown message's `TextViewState`, with file paths linkified and what
/// was searched for painted behind its matches in the rendered text.
struct HighlightedMarkdown {
    state: Entity<TextViewState>,
    raw_text: String,
    /// The parse the current highlights were computed for.
    rendered: Option<RenderedText>,
    /// The search text and highlight colour those highlights were computed for.
    query: String,
    color: Hsla,
    _observe: Subscription,
}

impl HighlightedMarkdown {
    fn new(text: &str, query: &str, color: Hsla, cx: &mut Context<Self>) -> Self {
        let linked = linkify_markdown(text);
        let state = cx.new(|cx| TextViewState::markdown(&linked, cx));
        // A message longer than TextViewState's synchronous limit parses off
        // the main thread and notifies when that parse lands; apply the
        // search highlights again once it does.
        let _observe = cx.observe(&state, |this, state, cx| {
            this.apply_if_needed(&state, cx);
        });
        let mut this = Self {
            state: state.clone(),
            raw_text: text.to_owned(),
            rendered: None,
            query: query.to_owned(),
            color,
            _observe,
        };
        this.apply_if_needed(&state, cx);
        this
    }

    fn sync(&mut self, text: &str, query: &str, color: Hsla, cx: &mut Context<Self>) {
        if self.raw_text != text {
            self.raw_text.clear();
            self.raw_text.push_str(text);
            let linked = linkify_markdown(text);
            self.state.update(cx, |state, cx| state.set_text(&linked, cx));
        }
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
    index: usize,
    text: &str,
    query: &str,
    cache: &MarkdownCache,
    view: &gpui_kit::WeakEntity<HistoryView>,
    session_cwd: Option<&str>,
    cx: &mut App,
) -> TextView {
    let color = theme::yellow().opacity(0.35);
    let holder = {
        let mut states = cache.borrow_mut();
        if !states.contains_key(&index) && states.len() >= MAX_CACHED_MARKDOWN {
            states.clear();
        }
        states
            .entry(index)
            .or_insert_with(|| cx.new(|cx| HighlightedMarkdown::new(text, query, color, cx)))
            .clone()
    };
    holder.update(cx, |this, cx| this.sync(text, query, color, cx));
    let state = holder.read(cx).state.clone();
    let view = view.clone();
    let cwd = session_cwd.map(str::to_owned);
    TextView::new(&state).selectable(true).on_link_click(move |url, event, _, cx| {
        if let Some(link) = parse_markdown_link(url.as_ref()) {
            let mods = event.modifiers();
            let open_externally = crate::keys::command_held(&mods);
            let builtin_only = mods.alt;
            let cwd = cwd.clone();
            let _ = view.update(cx, |_, cx| {
                cx.emit(HistoryViewEvent::OpenLink {
                    link,
                    session_cwd: cwd,
                    open_externally,
                    builtin_only,
                });
            });
        }
    })
}

/// Which messages in a session match `query` (in text or any tool call's name,
/// summary, or input), case-insensitively — matching tempest2's `MessageStream`.
fn matching_messages(messages: &[SessionMessage], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let contains = |text: &str| text.to_lowercase().contains(&needle);
    messages
        .iter()
        .enumerate()
        .filter(|(_, msg)| {
            contains(&msg.text)
                || msg.tool_calls.iter().any(|tc| {
                    contains(&tc.tool)
                        || contains(&tc.summary)
                        || tc.input.as_deref().is_some_and(contains)
                })
        })
        .map(|(index, _)| index)
        .collect()
}

/// Prepare a tool call's expanded preview (diff or bounded raw text) off the main thread.
fn prepare_call_preview(call: &ToolCallInfo, full: bool) -> CallPreview {
    let limit = if full { MAX_FULL_DIFF_LINES } else { PREVIEW_DIFF_LINES };
    if let Some((rows, hidden_lines)) = tool_call_diff(call, limit) {
        let rows = rows
            .into_iter()
            .map(|row| {
                if row.kind == RowKind::Gap {
                    return CallDiffRow {
                        kind: RowKind::Gap,
                        text: SharedString::from(row.text),
                        marks: Vec::new(),
                    };
                }
                let expanded = diff::expand_tabs_line(&row.text, Some(diff::MAX_DISPLAY_COLS));
                let marks = expanded.map_raw_ranges(&row.marks);
                CallDiffRow { kind: row.kind, text: SharedString::from(expanded.text), marks }
            })
            .collect();
        return CallPreview::Diff { rows, hidden_lines, expandable: !full && hidden_lines > 0 };
    }
    let raw = call.input.as_deref().unwrap_or_default();
    CallPreview::Raw(raw.chars().take(MAX_CALL_CHARS).collect())
}

/// A tool call's change as unified diff rows (up to `limit` rows, plus the
/// count of omitted rows), when it is an Edit or Write with something to compare.
fn tool_call_diff(call: &ToolCallInfo, limit: usize) -> Option<(Vec<Row>, usize)> {
    // Check the tool name and payload size before parsing JSON.
    if !matches!(call.tool.as_str(), "Edit" | "Write") {
        return None;
    }
    let raw = call.input.as_deref()?;
    if raw.len() > MAX_DIFF_INPUT_BYTES {
        return None;
    }
    let input: serde_json::Value = serde_json::from_str(raw).ok()?;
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
                            marks: Vec::new(),
                        });
                    }
                    rows.extend(part);
                }
                rows
            }
        }
        "Write" => {
            let content = input.get("content").and_then(|v| v.as_str())?;
            let shown: String = content.split_inclusive('\n').take(limit).collect();
            let rows = diff::unified("", &shown, diff::CONTEXT);
            if rows.is_empty() {
                return None;
            }
            let total = content.lines().count();
            return Some((rows, total.saturating_sub(limit)));
        }
        _ => return None,
    };
    if rows.is_empty() {
        return None;
    }
    let hidden = rows.len().saturating_sub(limit);
    if hidden > 0 {
        rows.truncate(limit);
    }
    Some((rows, hidden))
}

fn diff_row(row: &CallDiffRow) -> gpui_kit::Div {
    if row.kind == RowKind::Gap {
        return div()
            .min_w_full()
            .h(px(16.))
            .px_2()
            .flex()
            .items_center()
            .bg(theme::surface0())
            .text_color(theme::overlay())
            .child(row.text.clone());
    }
    let (bg, mark_bg, fg, prefix) = match row.kind {
        RowKind::Added => (
            Some(theme::green().opacity(0.14)),
            Some(theme::green().opacity(0.32)),
            theme::green(),
            "+",
        ),
        RowKind::Removed => {
            (Some(theme::red().opacity(0.14)), Some(theme::red().opacity(0.32)), theme::red(), "−")
        }
        RowKind::Context => (None, None, theme::subtext(), " "),
        RowKind::Gap => unreachable!(),
    };
    let content = if let (Some(mark_bg), false) = (mark_bg, row.marks.is_empty()) {
        let style =
            gpui_kit::HighlightStyle { background_color: Some(mark_bg), ..Default::default() };
        gpui_kit::StyledText::new(row.text.clone())
            .with_highlights(row.marks.iter().map(|r| (r.clone(), style)).collect::<Vec<_>>())
            .into_any_element()
    } else {
        row.text.clone().into_any_element()
    };
    div()
        .min_w_full()
        .h(px(16.))
        .px_2()
        .flex()
        .items_center()
        .gap_1p5()
        .text_color(fg)
        .when_some(bg, |line, bg| line.bg(bg))
        .child(div().flex_none().child(prefix))
        .child(div().flex_none().whitespace_nowrap().child(content))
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

#[allow(clippy::too_many_arguments)]
fn message_row(
    message: &SessionMessage,
    index: usize,
    is_match: bool,
    open: &Rc<HashSet<(usize, usize)>>,
    prepared: &Rc<HashMap<(usize, usize), CallPreview>>,
    markdown_states: &MarkdownCache,
    view: &gpui_kit::WeakEntity<HistoryView>,
    session_cwd: Option<&str>,
    query: &str,
    cx: &mut App,
) -> gpui_kit::Div {
    let effective_cwd = message.cwd.as_deref().filter(|c| !c.is_empty()).or(session_cwd);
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
        .when(is_match, |row| row.bg(theme::yellow().opacity(0.08)))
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
                // as it was typed, with file paths and URLs clickable.
                .map(|bubble| {
                    if message.kind == "assistant" {
                        bubble.child(highlighted_markdown(
                            index,
                            &text,
                            query,
                            markdown_states,
                            view,
                            effective_cwd,
                            cx,
                        ))
                    } else {
                        // What was searched for is picked out in what was typed.
                        let found = occurrences(&text, query);
                        let style = gpui_kit::HighlightStyle {
                            background_color: Some(theme::yellow().opacity(0.35)),
                            ..Default::default()
                        };
                        let search_highlights =
                            found.into_iter().map(|range| (range, style)).collect::<Vec<_>>();
                        let click_view = view.clone();
                        let cwd = effective_cwd.map(str::to_owned);
                        bubble.child(interactive_chat_text(
                            SharedString::from(format!("history-user-msg-{index}")),
                            text,
                            search_highlights,
                            move |link, modifiers, _, cx| {
                                let open_externally = crate::keys::command_held(&modifiers);
                                let builtin_only = modifiers.alt;
                                let cwd = cwd.clone();
                                let _ = click_view.update(cx, |_, cx| {
                                    cx.emit(HistoryViewEvent::OpenLink {
                                        link,
                                        session_cwd: cwd,
                                        open_externally,
                                        builtin_only,
                                    });
                                });
                            },
                        ))
                    }
                }),
        );
    }
    for (number, call) in message.tool_calls.iter().enumerate() {
        // A call with more to it than its summary opens to show all of it.
        let has_input = call.input.as_deref().is_some_and(|input| !input.trim().is_empty());
        let is_open = has_input && open.contains(&(index, number));
        let click_view = view.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("history-call-{index}-{number}")))
                .debug_selector(move || format!("history-call-{index}-{number}"))
                .px_2()
                .flex()
                .gap_2()
                .text_size(px(11.))
                .when(has_input, |line| {
                    line.cursor_pointer().rounded_sm().hover(|style| style.bg(theme::surface0()))
                })
                .on_click(move |_, _, cx| {
                    let _ = click_view.update(cx, |this, cx| this.toggle_call(index, number, cx));
                })
                .child(div().flex_none().text_color(theme::blue()).child(call.tool.clone()))
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .font_family(crate::theme::mono_font())
                        .text_color(theme::subtext())
                        .child(call.summary.lines().next().unwrap_or_default().to_owned()),
                ),
        );
        if is_open {
            match prepared.get(&(index, number)) {
                Some(CallPreview::Diff { rows, hidden_lines, expandable }) => {
                    let expand_view = view.clone();
                    let hidden = *hidden_lines;
                    let can_expand = *expandable;
                    row = row.child(
                        div()
                            .mx_2()
                            .rounded_md()
                            .bg(theme::mantle())
                            .border_1()
                            .border_color(theme::surface0())
                            .overflow_hidden()
                            .font_family(crate::theme::mono_font())
                            .text_size(px(11.))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "history-call-diff-{index}-{number}"
                                    )))
                                    .debug_selector(move || {
                                        format!("history-call-diff-{index}-{number}")
                                    })
                                    .w_full()
                                    .py_1()
                                    .overflow_x_scroll()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .min_w_full()
                                            .children(rows.iter().map(diff_row)),
                                    ),
                            )
                            .when(hidden > 0, |box_div| {
                                let label = if can_expand {
                                    format!("Show {hidden} more lines")
                                } else {
                                    format!("{hidden} more lines")
                                };
                                box_div.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "history-diff-more-{index}-{number}"
                                        )))
                                        .debug_selector(move || {
                                            format!("history-diff-more-{index}-{number}")
                                        })
                                        .w_full()
                                        .px_2()
                                        .py_1()
                                        .bg(theme::surface0())
                                        .text_color(if can_expand {
                                            theme::blue()
                                        } else {
                                            theme::overlay()
                                        })
                                        .when(can_expand, |btn| {
                                            btn.cursor_pointer()
                                                .hover(|s| s.bg(theme::surface1()))
                                                .on_click(move |_, _, cx| {
                                                    let _ = expand_view.update(cx, |this, cx| {
                                                        this.expand_diff(index, number, cx)
                                                    });
                                                })
                                        })
                                        .child(label),
                                )
                            }),
                    );
                }
                Some(CallPreview::Raw(text)) => {
                    row = row.child(
                        div()
                            .mx_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(theme::mantle())
                            .border_1()
                            .border_color(theme::surface0())
                            .font_family(crate::theme::mono_font())
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(text.clone()),
                    );
                }
                None => {
                    row = row.child(
                        div()
                            .mx_2()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(theme::mantle())
                            .border_1()
                            .border_color(theme::surface0())
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("Loading…"),
                    );
                }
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
        let history = History::from(aggregator);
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
                if let HistoryViewEvent::Resume(provider, id) = event {
                    *seen.borrow_mut() = Some((*provider, id.clone()));
                }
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
        let (edit, hidden) = tool_call_diff(
            &call(
                "Edit",
                Some(json!({"file_path": "/ws/a.rs", "old_string": "a\nb\n", "new_string": "a\nc\n"})),
            ),
            PREVIEW_DIFF_LINES,
        )
        .unwrap();
        assert_eq!(hidden, 0);
        let kinds: Vec<RowKind> = edit.iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [RowKind::Context, RowKind::Removed, RowKind::Added]);
        assert_eq!((edit[1].text.as_str(), edit[2].text.as_str()), ("b", "c"));

        // Pi multi-edit shape separates each edit with a gap.
        let (pi, hidden) = tool_call_diff(
            &call(
                "Edit",
                Some(json!({
                    "path": "/ws/a.rs",
                    "edits": [
                        {"oldText": "one", "newText": "ONE"},
                        {"oldText": "two", "newText": "TWO"},
                    ],
                })),
            ),
            PREVIEW_DIFF_LINES,
        )
        .unwrap();
        assert_eq!(hidden, 0);
        let kinds: Vec<RowKind> = pi.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            [RowKind::Removed, RowKind::Added, RowKind::Gap, RowKind::Removed, RowKind::Added]
        );

        // Pi single-edit shape, including tab expansion and word-level marks.
        let pi_single = call(
            "Edit",
            Some(
                json!({"path": "/ws/a.rs", "oldText": "\tlet x = old;", "newText": "\tlet x = new;"}),
            ),
        );
        match prepare_call_preview(&pi_single, false) {
            CallPreview::Diff { rows, hidden_lines: 0, expandable: false } => {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].text.as_ref(), "    let x = old;");
                assert_eq!(rows[1].text.as_ref(), "    let x = new;");
                assert_eq!(rows[0].marks.as_slice(), std::slice::from_ref(&(12..15)));
                assert_eq!(rows[1].marks.as_slice(), std::slice::from_ref(&(12..15)));
            }
            other => panic!("expected marked Diff, got {other:?}"),
        }

        // Long Write starts as an expandable preview and expands when asked.
        let content: String = (0..PREVIEW_DIFF_LINES + 10).map(|n| format!("line {n}\n")).collect();
        let write_call = call("Write", Some(json!({"content": content})));
        match prepare_call_preview(&write_call, false) {
            CallPreview::Diff { rows, hidden_lines, expandable } => {
                assert_eq!(rows.len(), PREVIEW_DIFF_LINES);
                assert_eq!(rows[0].kind, RowKind::Added);
                assert_eq!(hidden_lines, 10);
                assert!(expandable);
            }
            other => panic!("expected Diff preview, got {other:?}"),
        }
        match prepare_call_preview(&write_call, true) {
            CallPreview::Diff { rows, hidden_lines, expandable } => {
                assert_eq!(rows.len(), PREVIEW_DIFF_LINES + 10);
                assert_eq!(hidden_lines, 0);
                assert!(!expandable);
            }
            other => panic!("expected full Diff, got {other:?}"),
        }

        // Oversized inputs fall back to raw preview without diffing.
        let huge = "a".repeat(MAX_DIFF_INPUT_BYTES + 100);
        assert!(matches!(
            prepare_call_preview(&call("Write", Some(json!({"content": huge}))), false),
            CallPreview::Raw(_)
        ));

        // Unchanged edits, non-edit tools and missing/malformed inputs fall back.
        assert!(
            tool_call_diff(
                &call("Edit", Some(json!({"old_string": "same", "new_string": "same"}))),
                PREVIEW_DIFF_LINES,
            )
            .is_none()
        );
        assert!(
            tool_call_diff(&call("Bash", Some(json!({"command": "ls"}))), PREVIEW_DIFF_LINES)
                .is_none()
        );
        assert!(tool_call_diff(&call("Edit", None), PREVIEW_DIFF_LINES).is_none());
    }

    #[test]
    fn matching_messages_finds_text_and_tool_call_hits() {
        let messages = vec![
            SessionMessage {
                kind: "user".into(),
                text: "Check the router".into(),
                tool_calls: Vec::new(),
                timestamp: None,
                cwd: None,
            },
            SessionMessage {
                kind: "assistant".into(),
                text: "Done.".into(),
                tool_calls: vec![ToolCallInfo {
                    tool: "Edit".into(),
                    summary: "/ws/auth.rs".into(),
                    input: Some(r#"{"old_string":"secret_token","new_string":"tok"}"#.into()),
                    input_param_count: 2,
                }],
                timestamp: None,
                cwd: None,
            },
        ];
        assert_eq!(matching_messages(&messages, "ROUTER"), [0]);
        assert_eq!(matching_messages(&messages, "auth.rs"), [1]);
        assert_eq!(matching_messages(&messages, "secret_token"), [1]);
        assert_eq!(matching_messages(&messages, "edit"), [1]);
        assert!(matching_messages(&messages, "  ").is_empty());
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
        let history = History::from(aggregator);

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

        // Set a search query, choose the session, and wait for messages + matches to load.
        view.update_in(cx, |v, window, cx| {
            v.search.update(cx, |input, cx| input.set_value("login", window, cx));
            v.select_session(session_path.clone(), cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("history-back").is_some());
        assert!(cx.debug_bounds("history-stream").is_some());
        assert!(cx.debug_bounds("history-list").is_none());

        // Match bar counts both matching messages and steps between them.
        assert!(cx.debug_bounds("history-match-bar").is_some());
        assert_eq!(view.read_with(cx, |v, _| (*v.matches).clone()), vec![0, 1]);
        assert_eq!(view.read_with(cx, |v, _| v.current_match), 0);
        let next = cx.debug_bounds("history-match-next").unwrap().center();
        cx.simulate_click(next, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.current_match), 1);
        let prev = cx.debug_bounds("history-match-prev").unwrap().center();
        cx.simulate_click(prev, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.current_match), 0);

        // Clicking the loaded Edit tool call prepares its diff off-thread and draws it.
        let call_row = cx.debug_bounds("history-call-1-0").expect("Edit call drawn").center();
        cx.simulate_click(call_row, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("history-call-diff-1-0").is_some());
        view.read_with(cx, |v, _| {
            let Some(CallPreview::Diff { rows, hidden_lines, .. }) = v.prepared_calls.get(&(1, 0))
            else {
                panic!("expected prepared Diff for (1, 0)");
            };
            assert_eq!(rows.len(), 2);
            assert_eq!(*hidden_lines, 0);
        });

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

        // Clearing selection invalidates in-flight message loads.
        let req_before = view.read_with(cx, |v, _| v.messages_request);
        view.update(cx, |v, cx| {
            v.clear_selection();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.messages_request > req_before));
        assert!(view.read_with(cx, |v, _| v.messages.is_empty()));
    }

    #[gpui_kit::test]
    fn changing_scope_during_refresh_requeries_newly_indexed_sessions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tempest_history::{HistoryProvider, ProviderId};

        /// Simulates a scope switch reading the pre-refresh snapshot while a
        /// refresh is in flight, then verifies the follow-up requery sees the
        /// post-refresh state.
        struct RefreshRaceProvider {
            refreshed: AtomicBool,
            all_scope_calls: AtomicUsize,
        }

        impl HistoryProvider for RefreshRaceProvider {
            fn id(&self) -> ProviderId {
                ProviderId::Claude
            }
            fn search_available(&self) -> bool {
                false
            }
            fn initialize(&self) {}
            fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
                let initial = SessionSummary {
                    file_path: "/ws/app/s1.jsonl".into(),
                    first_prompt: "Initial".into(),
                    created_at: None,
                    modified_at: Some("2026-01-01T10:00:00Z".into()),
                    git_branch: None,
                    cwd: Some("/ws/app".into()),
                };
                if scope == Scope::Project {
                    return if workspace == Some("/ws/app") { vec![initial] } else { Vec::new() };
                }
                let call = self.all_scope_calls.fetch_add(1, Ordering::SeqCst);
                if call == 0 || !self.refreshed.load(Ordering::SeqCst) {
                    vec![initial]
                } else {
                    vec![
                        SessionSummary {
                            file_path: "/ws/other/s2.jsonl".into(),
                            first_prompt: "Freshly indexed".into(),
                            created_at: None,
                            modified_at: Some("2026-01-02T10:00:00Z".into()),
                            git_branch: None,
                            cwd: Some("/ws/other".into()),
                        },
                        initial,
                    ]
                }
            }
            fn search(
                &self,
                query: &str,
                scope: Scope,
                workspace: Option<&str>,
            ) -> Vec<SessionSummary> {
                let query = query.to_lowercase();
                self.sessions(scope, workspace)
                    .into_iter()
                    .filter(|s| s.first_prompt.to_lowercase().contains(&query))
                    .collect()
            }
            fn messages(&self, _: &str) -> Vec<SessionMessage> {
                Vec::new()
            }
            fn owns(&self, _: &str) -> bool {
                true
            }
            fn sessions_touching_file(
                &self,
                _: &str,
                _: Scope,
                _: Option<&str>,
            ) -> Vec<SessionSummary> {
                Vec::new()
            }
            fn refresh(&self) {
                self.refreshed.store(true, Ordering::SeqCst);
            }
            fn resume_id(&self, _: &str) -> Option<String> {
                None
            }
        }

        cx.update(gpui_kit::init);
        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(RefreshRaceProvider {
            refreshed: AtomicBool::new(false),
            all_scope_calls: AtomicUsize::new(0),
        }));
        let history = History::from(aggregator);

        let (view, cx) = cx.add_window_view(|window, cx| {
            HistoryView::new(history, Some("/ws/app".into()), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.sessions.len()), 1);

        // Start a refresh, then change scope to All before the refresh finishes
        // updating the view; the first Scope::All read sees the pre-refresh
        // snapshot and the completed refresh must trigger a requery.
        view.update(cx, |v, cx| {
            v.rescan = true;
            v.load_sessions(false, cx);
            v.scope = Scope::All;
            v.load_sessions(false, cx);
        });
        cx.run_until_parked();

        let prompts: Vec<String> =
            view.read_with(cx, |v, _| v.sessions.iter().map(|s| s.first_prompt.clone()).collect());
        assert_eq!(prompts, ["Freshly indexed", "Initial"]);
    }

    #[gpui_kit::test]
    fn linkified_markdown_preserves_rendered_text_for_search_highlights(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let text = "Updated `crates/tempest-ui/src/history_view.rs:42` and PLAN.md.";
        let holder = cx.new(|cx| {
            HighlightedMarkdown::new(text, "history_view.rs", theme::yellow().opacity(0.35), cx)
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let state = holder.read(cx).state.clone();
            let rendered = state.read(cx).rendered_text();
            assert!(
                rendered.as_str().contains("crates/tempest-ui/src/history_view.rs:42"),
                "rendered text must keep full path and line: {}",
                rendered.as_str()
            );
            assert!(rendered.as_str().contains("PLAN.md"), "{}", rendered.as_str());
            let ranges = occurrences(rendered.as_str(), "history_view.rs");
            assert_eq!(ranges.len(), 1);
            assert_eq!(&rendered.as_str()[ranges[0].clone()], "history_view.rs");
        });
    }
}
