//! Chat History: every agent's past sessions, searchable, with the
//! conversation of the one that is chosen and a way to resume it.
//!
//! Sessions are read off the main thread; the view shows what came back.

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, ListAlignment, ListState, SharedString, Window, div,
    list, px, uniform_list,
};
use tempest_core::attention::elapsed;
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_history::{ProviderId, Scope, SessionMessage, SessionSummary};

use crate::ai_context_view::History;
use crate::theme;
use crate::vcs_view::button;

/// How long typing must pause before the search runs.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// How often the list is read again while the view is open.
const REFRESH: Duration = Duration::from_secs(30);
const LIST_WIDTH: f32 = 300.;
const ROW_HEIGHT: f32 = 46.;
/// The most characters of one message that are shown.
const MAX_MESSAGE_CHARS: usize = 4000;
/// How much of a tool call's input is shown when it is opened.
const MAX_CALL_CHARS: usize = 60_000;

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
    /// The workspace "This Project" means, if one is selected.
    workspace: Option<String>,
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
        workspace: Option<String>,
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
            scope: if workspace.is_some() { Scope::Project } else { Scope::All },
            workspace,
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
        };
        view.load_sessions(false, cx);
        view
    }

    /// The selected workspace changed.
    pub fn set_workspace(&mut self, workspace: Option<String>, cx: &mut Context<Self>) {
        if self.workspace == workspace {
            return;
        }
        if workspace.is_none() {
            self.scope = Scope::All;
        }
        self.workspace = workspace;
        self.load_sessions(false, cx);
    }

    /// List the sessions again: those matching the search, if there is one.
    fn load_sessions(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.sessions_request += 1;
        let request = self.sessions_request;
        let (history, provider, scope) = (self.history.clone(), self.provider, self.scope);
        let workspace = self.workspace.clone().filter(|_| scope == Scope::Project);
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
                        provider.sessions(scope, workspace.as_deref())
                    } else {
                        provider.search(&query, scope, workspace.as_deref())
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

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut providers = div().px_2().pt_2().flex().gap_1();
        for (provider, label) in PROVIDERS {
            let on = self.provider == provider;
            providers = providers.child(
                button(SharedString::from(format!("history-{label}")), label)
                    .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.provider != provider {
                            this.provider = provider;
                            this.selected = None;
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
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0())
            .child(providers)
            .child(
                div()
                    .px_2()
                    .pt_1()
                    .flex()
                    .gap_1()
                    .child(scope("history-project", "This Project", Scope::Project, self.workspace.is_some()))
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
        let summary = self
            .selected
            .as_ref()
            .and_then(|path| self.sessions.iter().find(|s| &s.file_path == path));
        let Some(summary) = summary else {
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
        let stream = list(self.message_list.clone(), move |index, _, _| {
            message_row(&messages[index], index, &open, &view, &query).into_any_element()
        })
        .size_full();
        div()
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
                        bubble.child(
                            gpui_kit::component::text::TextView::markdown(
                                SharedString::from(format!("history-message-{index}")),
                                text,
                            )
                            .selectable(true),
                        )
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
    row
}

impl Render for HistoryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .bg(theme::base())
            .child(self.render_list(cx))
            .child(div().flex_1().h_full().overflow_hidden().child(self.render_stream(cx)))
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

        // Another workspace has none of these; every project has both.
        view.update(cx, |view, cx| view.set_workspace(Some("/ws/other".into()), cx));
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
}
