//! The AI Context panel under a diff: what agents did to the file that
//! is shown. The whole conversation of each session that changed it,
//! with every change marked where it was made; Prev and Next go from
//! one change to the next. Also which files in a list have any.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, Context, DispatchPhase, Entity, ListAlignment, ListOffset, ListState,
    MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, SharedString, WeakEntity, canvas, div, list,
    px,
};
use parking_lot::Mutex;
use tempest_core::config::{PathResolver, Paths, home_dir};
use tempest_core::diff::{self, Row, RowKind};
use tempest_core::time::now_ms;
use tempest_history::Aggregator;
use tempest_history::ai_context::{self, ChangeDetail, FileContext, Timeline};
use tempest_history::antigravity_store::AntigravityStore;
use tempest_history::claude_store::ClaudeStore;
use tempest_history::codex_store::CodexStore;
use tempest_history::pi_store::PiStore;
use tempest_history::vibe_store::VibeStore;

use crate::diff_render::plain_unified_row;
use crate::history_view::{ago, readable};
use crate::theme;
use crate::widgets::button;
use tempest_core::file_links::{ChatLink, linkify_markdown, parse_markdown_link};

/// Every agent's past sessions. Reading them blocks, so [`History::aggregator`]
/// is only ever called on a background executor.
#[derive(Clone, Default)]
pub struct History(Arc<HistoryInner>);

/// What registers the providers.
type Opener = Box<dyn FnOnce(&mut Aggregator) + Send>;

#[derive(Default)]
struct HistoryInner {
    aggregator: OnceLock<Aggregator>,
    /// Registers the providers, on the first access: finding `rg` and
    /// `sqlite3` waits on the login shell's `PATH`.
    open: Mutex<Option<Opener>>,
}

impl History {
    /// The providers, opened first if this is the first time.
    pub fn aggregator(&self) -> &Aggregator {
        self.0.aggregator.get_or_init(|| {
            let mut aggregator = Aggregator::default();
            if let Some(open) = self.0.open.lock().take() {
                open(&mut aggregator);
            }
            aggregator
        })
    }
}

impl From<Aggregator> for History {
    fn from(aggregator: Aggregator) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(aggregator);
        Self(Arc::new(HistoryInner { aggregator: cell, open: Mutex::default() }))
    }
}

/// The four providers, reading the agents' own directories and keeping
/// their caches in Tempest's data directory. Nothing is done here, on the
/// main thread: the providers are made on the first [`History::aggregator`],
/// and nothing is scanned until the first question is asked.
pub fn open_history(paths: &Paths) -> History {
    let paths = paths.clone();
    let open = move |aggregator: &mut Aggregator| {
        let (home, resolver) = (home_dir(), PathResolver::default());
        aggregator.register(Box::new(ClaudeStore::new(
            home.join(".claude"),
            paths.history_cache_file(),
            &resolver,
        )));
        aggregator.register(Box::new(CodexStore::new(
            home.join(".codex/sessions"),
            paths.codex_history_cache_file(),
            &resolver,
        )));
        aggregator.register(Box::new(PiStore::new(
            home.join(".pi/agent/sessions"),
            paths.pi_history_cache_file(),
            &resolver,
        )));
        aggregator.register(Box::new(AntigravityStore::new(
            &home.join(".gemini/antigravity-cli"),
            paths.antigravity_history_cache_file(),
            &resolver,
        )));
        aggregator.register(Box::new(VibeStore::new(
            tempest_core::agents::vibe_home_dir().join("logs/session"),
            paths.vibe_history_cache_file(),
        )));
    };
    History(Arc::new(HistoryInner {
        aggregator: OnceLock::new(),
        open: Mutex::new(Some(Box::new(open))),
    }))
}

/// The most lines of a written file that are shown.
const MAX_WRITE_LINES: usize = 300;
/// The most characters of a message that are shown, opened.
const MAX_MESSAGE_CHARS: usize = 4000;
/// A message longer than this, or of more lines, is folded until it is
/// asked for.
const FOLDED_CHARS: usize = 300;
const FOLDED_LINES: usize = 4;
/// How much of the height under the toolbar the panel takes, to begin
/// with and at the least and most (tempest2 starts at 0.3).
const RATIO: f32 = 0.4;
const RATIO_RANGE: (f32, f32) = (0.15, 0.85);

/// One row of the conversation.
#[derive(Clone, Debug, PartialEq)]
enum Item {
    /// Where a session starts, when more than one changed the file.
    Session { summary: String },
    Message {
        is_user: bool,
        when: String,
        text: SharedString,
        /// Whether the message is long enough to fold until it is asked for.
        long: bool,
    },
    /// A change to the file, by its place in the timeline.
    Change {
        change: usize,
        tool: String,
        summary: String,
        when: String,
        rows: Vec<Row>,
        /// What to say when there are no rows.
        note: String,
    },
}

/// What was gathered off the main thread: the conversation, where each
/// change of the timeline is in it, and the prompt of its session.
#[derive(Debug, Default, PartialEq)]
struct Conversation {
    items: Vec<Item>,
    item_of_change: Vec<usize>,
    summaries: Vec<String>,
}

struct Loaded {
    file_path: String,
    items: Rc<Vec<Item>>,
    item_of_change: Vec<usize>,
    summaries: Vec<String>,
}

fn rows_of(detail: &ChangeDetail) -> Vec<Row> {
    match detail {
        ChangeDetail::Edit { old_string, new_string } => {
            diff::unified(old_string, new_string, diff::CONTEXT)
        }
        ChangeDetail::Write { full_content } => {
            let shown: String = full_content.split_inclusive('\n').take(MAX_WRITE_LINES).collect();
            let mut rows = diff::unified("", &shown, diff::CONTEXT);
            let total = full_content.lines().count();
            if total > MAX_WRITE_LINES {
                rows.push(Row {
                    kind: RowKind::Gap,
                    old_line: None,
                    new_line: None,
                    text: format!("{} more lines", total - MAX_WRITE_LINES),
                    marks: Vec::new(),
                });
            }
            rows
        }
        ChangeDetail::Unknown { .. } => Vec::new(),
    }
}

/// A message's text as it is shown opened: what a person would read,
/// cut if it is very long.
fn shown_message(text: &str) -> String {
    let plain = readable(text);
    let mut shown: String = plain.chars().take(MAX_MESSAGE_CHARS).collect();
    if plain.chars().count() > MAX_MESSAGE_CHARS {
        shown.push('…');
    }
    shown
}

/// Whether a message is long enough to fold until it is asked for.
fn is_long(text: &str) -> bool {
    text.lines().nth(FOLDED_LINES).is_some() || text.chars().count() > FOLDED_CHARS
}

/// Lay the sessions out as one conversation: every message that says
/// something, and each change to the file after the message it was
/// made in.
fn conversation(context: &FileContext, timeline: &Timeline, now: u64) -> Conversation {
    let place: HashMap<&str, usize> = timeline
        .changes
        .iter()
        .enumerate()
        .map(|(index, change)| (change.event_id.as_str(), index))
        .collect();
    let mut laid = Conversation {
        items: Vec::new(),
        item_of_change: vec![0; timeline.changes.len()],
        summaries: vec![String::new(); timeline.changes.len()],
    };
    for session in &context.sessions {
        if context.sessions.len() > 1 {
            laid.items.push(Item::Session { summary: shown_message(&session.session_summary) });
        }
        let mut events = session.file_changes.iter().peekable();
        for (index, message) in session.messages.iter().enumerate() {
            let text = shown_message(&message.text);
            if !text.is_empty() {
                let long = is_long(&text);
                laid.items.push(Item::Message {
                    is_user: message.kind == "user",
                    when: ago(message.timestamp.as_deref(), now),
                    text: SharedString::from(text),
                    long,
                });
            }
            while let Some(event) = events.next_if(|event| event.message_index <= index) {
                let Some(&change) = place.get(event.id.as_str()) else {
                    continue;
                };
                let detail = &timeline.changes[change].detail;
                laid.item_of_change[change] = laid.items.len();
                laid.summaries[change] = session.session_summary.clone();
                laid.items.push(Item::Change {
                    change,
                    tool: event.tool_name.clone(),
                    summary: event.input_summary.clone(),
                    when: ago(event.timestamp.as_deref(), now),
                    rows: rows_of(detail),
                    note: match detail {
                        ChangeDetail::Unknown { summary } => summary.clone(),
                        _ => "No differences".to_owned(),
                    },
                });
            }
        }
    }
    laid
}

fn gather(history: &History, file_path: &str, worktree: &str) -> Option<Conversation> {
    let context = ai_context::context_for_file(history.aggregator(), file_path, Some(worktree))?;
    let timeline = ai_context::timeline_of(&context);
    Some(conversation(&context, &timeline, now_ms()))
}

/// How much of a column the panel takes when its upper edge is dragged
/// to `y`.
fn ratio_at(top: f32, height: f32, y: f32) -> f32 {
    if height <= 0. {
        return RATIO;
    }
    ((top + height - y) / height).clamp(RATIO_RANGE.0, RATIO_RANGE.1)
}

/// Most cached `TextViewState` rows kept per loaded file so scrolling
/// never re-parses visible markdown while memory stays bounded.
const MAX_CACHED_MARKDOWN: usize = 256;

type MarkdownStates = Rc<RefCell<HashMap<usize, Entity<TextViewState>>>>;

/// A view's AI Context: what is loaded for the file it shows, which
/// change is in front, and which of the files it lists have any.
pub struct AiContext {
    history: Option<History>,
    loaded: Option<Loaded>,
    index: usize,
    /// The file being asked about, so an answer for another is ignored.
    wanted: Option<String>,
    /// Monotonic load generation so stale completions never overwrite newer loads.
    load_request: u64,
    list: ListState,
    /// The long messages that are opened, by their place.
    opened: Rc<HashSet<usize>>,
    /// Cached markdown states by item index, cleared when `loaded` changes.
    markdown_states: MarkdownStates,
    /// The listed files (full paths) agents changed, and the list that
    /// was asked about.
    marked: HashSet<String>,
    marks_wanted: Option<Vec<String>>,
    marks_request: u64,
    ratio: f32,
    dragging: bool,
}

impl AiContext {
    /// Without a history there is never anything to show.
    pub fn new(history: Option<History>) -> Self {
        Self {
            history,
            loaded: None,
            index: 0,
            wanted: None,
            load_request: 0,
            list: ListState::new(0, ListAlignment::Top, px(600.)),
            opened: Rc::default(),
            markdown_states: Rc::default(),
            marked: HashSet::new(),
            marks_wanted: None,
            marks_request: 0,
            ratio: RATIO,
            dragging: false,
        }
    }

    /// What was found may no longer be so (the file was changed, or
    /// committed): the next `load` and `mark` ask again, even for the
    /// same files.
    pub fn stale(&mut self) {
        self.wanted = None;
        self.marks_wanted = None;
    }

    /// Whether an agent changed this file (a full path) of the list
    /// last given to `mark`.
    pub fn is_marked(&self, file_path: &str) -> bool {
        self.marked.contains(file_path)
    }

    /// Take up a share of the height remembered from before.
    pub fn set_ratio(&mut self, ratio: f32) {
        if ratio.is_finite() {
            self.ratio = ratio.clamp(RATIO_RANGE.0, RATIO_RANGE.1);
        }
    }

    /// Put a change in front, and bring it into view with the message
    /// before it.
    fn go_to(&mut self, index: usize, scroll: bool) {
        let Some(loaded) = &self.loaded else {
            return;
        };
        self.index = index.min(loaded.item_of_change.len().saturating_sub(1));
        if let (true, Some(&item)) = (scroll, loaded.item_of_change.get(self.index)) {
            self.list
                .scroll_to(ListOffset { item_ix: item.saturating_sub(1), offset_in_item: px(0.) });
        }
    }

    fn toggle_message(&mut self, item: usize) {
        let opened = Rc::make_mut(&mut self.opened);
        if !opened.remove(&item) {
            opened.insert(item);
        }
        // That row is another height now.
        self.list.remeasure_items(item..item + 1);
    }
}

/// Find out what agents did to a file (an absolute path) in a worktree,
/// for the view whose AI Context `get` returns. `None` clears the panel.
pub fn load<V: 'static>(
    view: &mut V,
    cx: &mut Context<V>,
    get: fn(&mut V) -> &mut AiContext,
    file_path: Option<String>,
    worktree: String,
) {
    let state = get(view);
    // Always honour an explicit clear, even after `stale()` cleared `wanted`.
    let Some(file_path) = file_path else {
        state.load_request += 1;
        state.wanted = None;
        if state.loaded.take().is_some() {
            state.index = 0;
            state.opened = Rc::default();
            state.markdown_states.borrow_mut().clear();
            state.list.reset(0);
            cx.notify();
        }
        return;
    };
    if state.wanted.as_deref() == Some(file_path.as_str()) {
        return;
    }
    state.load_request += 1;
    let request = state.load_request;
    // The same file asked about again keeps what is shown until the
    // answer comes, so that a refresh does not make the panel blink.
    let same =
        state.loaded.as_ref().map(|loaded| loaded.file_path.as_str()) == Some(file_path.as_str());
    state.wanted = Some(file_path.clone());
    if !same {
        state.loaded = None;
        state.index = 0;
        state.opened = Rc::default();
        state.markdown_states.borrow_mut().clear();
        state.list.reset(0);
    }
    let Some(history) = state.history.clone() else {
        state.loaded = None;
        return;
    };
    cx.spawn(async move |this, cx| {
        let asked = file_path.clone();
        let gathered = cx
            .background_executor()
            .spawn(async move { gather(&history, &asked, &worktree) })
            .await;
        let _ = this.update(cx, |view, cx| {
            let state = get(view);
            if state.load_request != request {
                return;
            }
            let unchanged = match (&state.loaded, &gathered) {
                (Some(loaded), Some(gathered)) => {
                    same && *loaded.items == gathered.items
                        && loaded.item_of_change == gathered.item_of_change
                }
                _ => false,
            };
            if unchanged {
                return;
            }
            state.loaded = gathered.map(|gathered| Loaded {
                file_path,
                items: Rc::new(gathered.items),
                item_of_change: gathered.item_of_change,
                summaries: gathered.summaries,
            });
            state.opened = Rc::default();
            state.markdown_states.borrow_mut().clear();
            let (items, changes) = state
                .loaded
                .as_ref()
                .map_or((0, 0), |loaded| (loaded.items.len(), loaded.item_of_change.len()));
            state.list.reset(items);
            // Start on the latest change.
            state.go_to(changes.saturating_sub(1), true);
            cx.notify();
        });
    })
    .detach();
}

/// Find out which of the files a view lists (absolute paths) agents
/// changed, for the marker beside them.
pub fn mark<V: 'static>(
    view: &mut V,
    cx: &mut Context<V>,
    get: fn(&mut V) -> &mut AiContext,
    mut files: Vec<String>,
    worktree: String,
) {
    files.sort_unstable();
    files.dedup();
    let state = get(view);
    if state.marks_wanted.as_ref() == Some(&files) {
        return;
    }
    state.marks_wanted = Some(files.clone());
    state.marks_request += 1;
    let request = state.marks_request;
    let Some(history) = state.history.clone().filter(|_| !files.is_empty()) else {
        state.marked.clear();
        return;
    };
    cx.spawn(async move |this, cx| {
        let found = cx
            .background_executor()
            .spawn(async move {
                ai_context::files_with_context(history.aggregator(), &files, Some(&worktree))
            })
            .await;
        let _ = this.update(cx, |view, cx| {
            let state = get(view);
            if state.marks_request == request {
                state.marked = found;
                cx.notify();
            }
        });
    })
    .detach();
}

/// The marker beside a file an agent changed.
pub fn marker() -> impl IntoElement {
    div()
        .id("ai-marker")
        .flex_none()
        .px_1()
        .rounded_full()
        .bg(theme::mauve())
        .text_color(theme::base())
        .text_size(px(9.))
        .font_weight(gpui_kit::FontWeight::BOLD)
        .tooltip(|window, cx| {
            gpui_kit::component::tooltip::Tooltip::new("An agent has edited this file")
                .build(window, cx)
        })
        .child("AI")
}

fn when_label(when: &str) -> Option<gpui_kit::Div> {
    (!when.is_empty()).then(|| {
        div().flex_none().text_size(px(11.)).text_color(theme::overlay()).child(when.to_owned())
    })
}

/// One row of the conversation, as it is drawn.
#[allow(clippy::too_many_arguments)]
fn item_row<V: 'static>(
    item: &Item,
    index: usize,
    current: bool,
    opened: bool,
    markdown_states: &MarkdownStates,
    view: &WeakEntity<V>,
    get: fn(&mut V) -> &mut AiContext,
    on_link: fn(&mut V, ChatLink, gpui_kit::Modifiers, &mut Context<V>),
    cx: &mut App,
) -> AnyElement {
    match item {
        Item::Session { summary } => div()
            .pt_2()
            .pb_1()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(11.))
            .text_color(theme::overlay())
            .child(div().flex_none().child("SESSION"))
            .child(div().flex_1().truncate().child(summary.clone()))
            .into_any_element(),
        Item::Message { is_user, when, text, long } => {
            let clamped = *long && !opened;
            let md_state = {
                let mut states = markdown_states.borrow_mut();
                if !states.contains_key(&index) && states.len() >= MAX_CACHED_MARKDOWN {
                    states.clear();
                }
                states
                    .entry(index)
                    .or_insert_with(|| {
                        let linked = linkify_markdown(text.as_ref());
                        cx.new(|cx| TextViewState::markdown(&linked, cx))
                    })
                    .clone()
            };
            let link_view = view.clone();
            let body = TextView::new(&md_state)
                .selectable(true)
                .on_link_click(move |url, event, _, cx| {
                    if let Some(link) = parse_markdown_link(url.as_ref()) {
                        let mods = event.modifiers();
                        let _ = link_view.update(cx, |view, cx| {
                            on_link(view, link, mods, cx);
                        });
                    }
                })
                .when(clamped, |md| md.max_lines(FOLDED_LINES));
            let view = view.clone();
            div()
                .pb_1p5()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(if *is_user { theme::teal() } else { theme::blue() })
                                .child(if *is_user { "You" } else { "Agent" }),
                        )
                        .children(when_label(when)),
                )
                .child(
                    div()
                        .debug_selector(move || format!("ai-message-bubble-{index}"))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .text_size(px(12.))
                        .when(*is_user, |bubble| {
                            bubble
                                .border_1()
                                .border_color(theme::teal().opacity(0.3))
                                .bg(theme::teal().opacity(0.1))
                        })
                        .child(body)
                        .when(*long, |bubble| {
                            bubble.child(
                                div()
                                    .id(SharedString::from(format!("ai-more-{index}")))
                                    .debug_selector(move || format!("ai-more-{index}"))
                                    .mt_1()
                                    .cursor_pointer()
                                    .text_size(px(11.))
                                    .text_color(theme::blue())
                                    .on_click(move |_, _, cx: &mut App| {
                                        let _ = view.update(cx, |view, cx| {
                                            get(view).toggle_message(index);
                                            cx.notify();
                                        });
                                    })
                                    .child(if opened { "Show less" } else { "Show more" }),
                            )
                        }),
                )
                .into_any_element()
        }
        Item::Change { change, tool, summary, when, rows, note } => {
            let (view, change) = (view.clone(), *change);
            let mauve = theme::mauve();
            let header = div()
                .id(SharedString::from(format!("ai-change-{change}")))
                .px_2()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .text_size(px(12.))
                .on_click(move |_, _, cx: &mut App| {
                    let _ = view.update(cx, |view, cx| {
                        get(view).go_to(change, false);
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .flex_none()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(mauve)
                        .child(tool.clone()),
                )
                .child(div().flex_1().truncate().child(summary.clone()))
                .children(when_label(when))
                .when(current, |header| {
                    header.child(
                        div()
                            .flex_none()
                            .px_1p5()
                            .rounded_full()
                            .bg(mauve)
                            .text_color(theme::base())
                            .text_size(px(10.))
                            .font_weight(gpui_kit::FontWeight::BOLD)
                            .child("CURRENT"),
                    )
                });
            let body = if rows.is_empty() {
                div().p_2().text_size(px(12.)).text_color(theme::overlay()).child(note.clone())
            } else {
                div()
                    .bg(theme::base())
                    .font_family(crate::theme::mono_font())
                    .children(rows.iter().map(plain_unified_row))
            };
            div()
                .pb_1p5()
                .child(
                    div()
                        .rounded_md()
                        .border_1()
                        .border_color(if current { mauve } else { mauve.opacity(0.25) })
                        .bg(mauve.opacity(if current { 0.15 } else { 0.05 }))
                        .overflow_hidden()
                        .child(header)
                        .child(body),
                )
                .into_any_element()
        }
    }
}

/// The panel, or `None` when no agent changed the file.
pub fn render<V: 'static>(
    state: &AiContext,
    cx: &mut Context<V>,
    get: fn(&mut V) -> &mut AiContext,
    on_link: fn(&mut V, ChatLink, gpui_kit::Modifiers, &mut Context<V>),
) -> Option<AnyElement> {
    let loaded = state.loaded.as_ref()?;
    let count = loaded.item_of_change.len();
    let index = state.index.min(count.checked_sub(1)?);

    let step = |id: &'static str, label: &'static str, by: isize, enabled: bool| {
        button(id, label).when(!enabled, |button| button.text_color(theme::overlay())).on_click(
            cx.listener(move |view, _, _, cx| {
                let state = get(view);
                state.go_to(state.index.saturating_add_signed(by), true);
                cx.notify();
            }),
        )
    };
    let header = div()
        .h(px(28.))
        .flex_none()
        .px_3()
        .flex()
        .items_center()
        .gap_2()
        .border_b_1()
        .border_color(theme::surface0())
        .text_size(px(12.))
        .child(div().flex_none().text_color(theme::mauve()).child("AI Context"))
        .child(
            div()
                .flex_1()
                .truncate()
                .text_color(theme::subtext())
                .child(shown_message(&loaded.summaries[index])),
        )
        .child(
            div()
                .flex_none()
                .text_color(theme::subtext())
                .child(format!("Change {} of {count}", index + 1)),
        )
        .child(step("ai-prev", "Prev", -1, index > 0))
        .child(step("ai-next", "Next", 1, index + 1 < count));

    let (items, opened, markdown_states, view) = (
        loaded.items.clone(),
        state.opened.clone(),
        state.markdown_states.clone(),
        cx.weak_entity(),
    );
    let current = loaded.item_of_change[index];
    let rows = list(state.list.clone(), move |at, _, cx| {
        item_row(
            &items[at],
            at,
            at == current,
            opened.contains(&at),
            &markdown_states,
            &view,
            get,
            on_link,
            cx,
        )
    })
    .size_full();
    Some(
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().overflow_hidden().px_3().pt_2().child(rows))
            .into_any_element(),
    )
}

/// The column beside a view's lists: its diff, and under it, when an
/// agent changed the file, the panel, with an edge between them to
/// drag. `resized` is told the panel's share of the height when a drag
/// ends.
pub fn column<V: 'static>(
    diff: AnyElement,
    state: &AiContext,
    cx: &mut Context<V>,
    get: fn(&mut V) -> &mut AiContext,
    resized: fn(&mut V, f32, &mut Context<V>),
    on_link: fn(&mut V, ChatLink, gpui_kit::Modifiers, &mut Context<V>),
) -> gpui_kit::Div {
    let column = div().relative().flex_1().min_h_0().h_full().flex().flex_col().overflow_hidden();
    let diff = div().flex_1().min_h_0().overflow_hidden().child(diff);
    let Some(panel) = render(state, cx, get, on_link) else {
        return column.child(diff);
    };
    let edge = div()
        .id("ai-context-edge")
        .debug_selector(|| "ai-context-edge".to_owned())
        .h(px(4.))
        .w_full()
        .flex_none()
        .cursor(gpui_kit::CursorStyle::ResizeUpDown)
        .bg(theme::mauve().opacity(if state.dragging { 0.9 } else { 0.5 }))
        .hover(|style| style.bg(theme::mauve().opacity(0.9)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |view, _, _, cx| {
                get(view).dragging = true;
                cx.stop_propagation();
                cx.notify();
            }),
        );
    let column = column
        .child(diff)
        .child(edge)
        .child(div().h(gpui_kit::relative(state.ratio)).flex_none().child(panel));
    if !state.dragging {
        return column;
    }
    // While the edge is held, the mouse is followed wherever it goes in
    // the window, and the column's own place says what share that is.
    let view = cx.weak_entity();
    column.child(
        canvas(
            |_, _, _| (),
            move |bounds: Bounds<Pixels>, (), window, _| {
                let (top, height) = (f32::from(bounds.top()), f32::from(bounds.size.height));
                let moved = view.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let _ = moved.update(cx, |view, cx| {
                        let state = get(view);
                        if !state.dragging {
                            return;
                        }
                        if event.dragging() {
                            state.ratio = ratio_at(top, height, f32::from(event.position.y));
                        } else {
                            // Let go somewhere the release was not seen.
                            state.dragging = false;
                            let ratio = state.ratio;
                            resized(view, ratio, cx);
                        }
                        cx.notify();
                    });
                });
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let _ = view.update(cx, |view, cx| {
                        let state = get(view);
                        if std::mem::take(&mut state.dragging) {
                            let ratio = state.ratio;
                            resized(view, ratio, cx);
                            cx.notify();
                        }
                    });
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full(),
    )
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_helpers {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    /// A history with one Claude session, in which the agent was asked
    /// something long, edited `file` twice and wrote `other`.
    pub fn history_with_a_session(dir: &Path, worktree: &Path, file: &str, other: &str) -> History {
        let worktree = worktree.to_string_lossy().into_owned();
        let project = dir
            .join("claude/projects")
            .join(tempest_history::claude_cache::encode_workspace_path(&worktree));
        std::fs::create_dir_all(&project).unwrap();
        let path = |name: &str| format!("{worktree}/{name}");
        let edit = |old: &str, new: &str| json!({"type": "tool_use", "name": "Edit", "input": {"file_path": path(file), "old_string": old, "new_string": new}});
        let long = "Please look at this carefully. ".repeat(20);
        let lines = [
            json!({"type": "user", "timestamp": "2026-01-01T10:00:00Z", "cwd": worktree, "gitBranch": "main", "message": {"content": long}}),
            json!({"type": "assistant", "timestamp": "2026-01-01T10:01:00Z", "message": {"content": [{"type": "text", "text": "Editing."}, edit("two", "TWO")]}}),
            json!({"type": "user", "timestamp": "2026-01-01T10:02:00Z", "message": {"content": "And the first line"}}),
            json!({"type": "assistant", "timestamp": "2026-01-01T10:03:00Z", "message": {"content": [{"type": "text", "text": "Again."}, edit("one", "ONE"), {"type": "tool_use", "name": "Write", "input": {"file_path": path(other), "content": "new\n"}}]}}),
            json!({"type": "assistant", "timestamp": "2026-01-01T10:04:00Z", "message": {"content": [{"type": "text", "text": "Done."}]}}),
        ];
        std::fs::write(
            project.join("aaaa-1111.jsonl"),
            lines.iter().map(|line| format!("{line}\n")).collect::<String>(),
        )
        .unwrap();
        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(
            ClaudeStore::new(dir.join("claude"), dir.join("cache.json"), &PathResolver::default())
                .with_searcher(tempest_history::ripgrep::Ripgrep::unavailable()),
        ));
        History::from(aggregator)
    }

    impl AiContext {
        /// The conversation as a test reads it: `You`, `Agent` and the
        /// tool of each change, the one in front in brackets.
        pub fn outline(&self) -> Vec<String> {
            let Some(loaded) = &self.loaded else {
                return Vec::new();
            };
            let current = loaded.item_of_change.get(self.index).copied();
            loaded
                .items
                .iter()
                .enumerate()
                .map(|(at, item)| match item {
                    Item::Session { .. } => "Session".to_owned(),
                    Item::Message { is_user: true, .. } => "You".to_owned(),
                    Item::Message { .. } => "Agent".to_owned(),
                    Item::Change { tool, .. } if Some(at) == current => format!("[{tool}]"),
                    Item::Change { tool, .. } => tool.clone(),
                })
                .collect()
        }

        pub fn ratio(&self) -> f32 {
            self.ratio
        }

        pub fn step(&mut self, by: isize) {
            self.go_to(self.index.saturating_add_signed(by), true);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::test_helpers::history_with_a_session;
    use super::*;
    use serde_json::json;
    use tempest_history::ai_context::{FileChangeEvent, SessionContext, VersionChange};
    use tempest_history::{SessionMessage, ToolCallInfo};

    #[test]
    fn the_providers_are_made_on_the_first_access() {
        let dir = tempfile::tempdir().unwrap();
        let history = open_history(&Paths::new(dir.path()));
        assert!(history.0.open.lock().is_some(), "nothing is done when it is opened");
        let clone = history.clone();
        assert!(clone.aggregator().provider(tempest_history::ProviderId::Claude).is_some());
        assert!(history.0.open.lock().is_none());
        assert!(history.aggregator().provider(tempest_history::ProviderId::Antigravity).is_some());
    }

    #[test]
    fn messages_are_shown_without_what_the_harness_adds() {
        assert_eq!(shown_message("  Fix the bug  "), "Fix the bug");
        assert_eq!(
            shown_message("Fix it<system-reminder>\nhidden\n</system-reminder> please"),
            "Fix it please"
        );
        assert_eq!(shown_message("a < b and c > d"), "a < b and c > d");
        assert_eq!(shown_message("Vec<String> stays"), "Vec<String> stays");
        assert_eq!(
            shown_message("<command-name>/review</command-name><command-args>now</command-args>"),
            "/review now"
        );
        let long = "é".repeat(MAX_MESSAGE_CHARS + 100);
        let shown = shown_message(&long);
        assert_eq!(shown.chars().count(), MAX_MESSAGE_CHARS + 1);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn long_messages_are_folded() {
        assert!(!is_long("short"));
        assert!(!is_long("one\ntwo\nthree\nfour"));
        assert!(is_long("one\ntwo\nthree\nfour\nfive"));
        assert!(is_long(&"é".repeat(FOLDED_CHARS + 1)));
        assert!(!is_long(&"é".repeat(FOLDED_CHARS)));
    }

    #[test]
    fn a_change_is_laid_out_as_a_diff() {
        let edit = ChangeDetail::Edit { old_string: "a\nb\n".into(), new_string: "a\nc\n".into() };
        let kinds: Vec<RowKind> = rows_of(&edit).iter().map(|row| row.kind).collect();
        assert_eq!(kinds, [RowKind::Context, RowKind::Removed, RowKind::Added]);
        let content: String = (0..MAX_WRITE_LINES + 5).map(|n| format!("line {n}\n")).collect();
        let rows = rows_of(&ChangeDetail::Write { full_content: content });
        assert_eq!(rows.len(), MAX_WRITE_LINES + 1);
        assert_eq!(rows.last().unwrap().text, "5 more lines");
        assert!(rows_of(&ChangeDetail::Unknown { summary: "x".into() }).is_empty());
    }

    #[test]
    fn the_edge_gives_the_panel_a_share_of_the_height() {
        assert_eq!(ratio_at(100., 400., 300.), 0.5);
        assert_eq!(ratio_at(100., 400., 0.), RATIO_RANGE.1);
        assert_eq!(ratio_at(100., 400., 900.), RATIO_RANGE.0);
        assert_eq!(ratio_at(100., 0., 300.), RATIO);
    }

    #[test]
    fn every_message_is_laid_out_with_the_changes_where_they_were_made() {
        let message = |kind: &str, text: &str, calls: usize| SessionMessage {
            cwd: None,
            kind: kind.to_owned(),
            text: text.to_owned(),
            tool_calls: (0..calls)
                .map(|_| ToolCallInfo {
                    tool: "Edit".into(),
                    summary: "/ws/a.rs".into(),
                    input: Some(
                        json!({"file_path": "/ws/a.rs", "old_string": "a", "new_string": "b"})
                            .to_string(),
                    ),
                    input_param_count: 3,
                })
                .collect(),
            timestamp: None,
        };
        let event = |session: &str, message_index: usize, tool_call_index: usize| FileChangeEvent {
            id: format!("{session}#{message_index}.{tool_call_index}"),
            message_index,
            tool_call_index,
            tool_name: "Edit".into(),
            input_summary: "/ws/a.rs".into(),
            timestamp: None,
        };
        let context = FileContext {
            file_path: "/ws/a.rs".into(),
            total_changes: 3,
            sessions: vec![
                SessionContext {
                    id: "s1".into(),
                    session_summary: "First".into(),
                    cwd: None,
                    messages: vec![
                        message("user", "Fix it", 0),
                        // Says nothing, and changes the file twice.
                        message("assistant", "", 2),
                        message("assistant", "Done", 0),
                    ],
                    file_changes: vec![event("s1", 1, 0), event("s1", 1, 1)],
                },
                SessionContext {
                    id: "s2".into(),
                    session_summary: "Second".into(),
                    cwd: None,
                    messages: vec![message("user", "More", 0), message("assistant", "Sure", 1)],
                    file_changes: vec![event("s2", 1, 0)],
                },
            ],
        };
        let timeline = ai_context::timeline_of(&context);
        let _: &VersionChange = &timeline.changes[0];
        let laid = conversation(&context, &timeline, 0);
        let outline: Vec<&str> = laid
            .items
            .iter()
            .map(|item| match item {
                Item::Session { .. } => "session",
                Item::Message { is_user: true, .. } => "you",
                Item::Message { .. } => "agent",
                Item::Change { .. } => "change",
            })
            .collect();
        assert_eq!(
            outline,
            ["session", "you", "change", "change", "agent", "session", "you", "agent", "change"]
        );
        assert_eq!(laid.item_of_change, [2, 3, 8]);
        assert_eq!(laid.summaries, ["First", "First", "Second"]);
        let Item::Change { rows, .. } = &laid.items[2] else {
            panic!("a change");
        };
        assert_eq!(rows.len(), 2);
    }

    #[gpui_kit::test]
    fn messages_render_as_markdown_and_long_ones_fold(cx: &mut gpui_kit::TestAppContext) {
        struct PanelHost {
            ai: AiContext,
        }
        impl Render for PanelHost {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(600.)).h(px(400.)).children(render(
                    &self.ai,
                    cx,
                    |host| &mut host.ai,
                    |_, _, _, _| {},
                ))
            }
        }

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("ws");
        std::fs::create_dir_all(&worktree).unwrap();
        let history = history_with_a_session(dir.path(), &worktree, "a.txt", "b.txt");
        let file = worktree.join("a.txt").to_string_lossy().into_owned();
        let wt = worktree.to_string_lossy().into_owned();

        let (host, cx) = cx.add_window_view(|_, cx| {
            let mut host = PanelHost { ai: AiContext::new(Some(history)) };
            load(&mut host, cx, |host| &mut host.ai, Some(file), wt);
            host
        });
        cx.run_until_parked();

        // The first message in history_with_a_session is long (> FOLDED_CHARS);
        // bring it into view, measure its folded height, then click Show more
        // and verify the bubble grows.
        host.update(cx, |host, cx| {
            host.ai.list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
            cx.notify();
        });
        cx.run_until_parked();
        host.read_with(cx, |host, _| {
            let loaded = host.ai.loaded.as_ref().expect("context loaded");
            assert!(matches!(loaded.items[0], Item::Message { long: true, .. }));
            assert!(!host.ai.opened.contains(&0));
        });
        let folded_h = cx.debug_bounds("ai-message-bubble-0").expect("bubble drawn").size.height;
        let more_btn = cx.debug_bounds("ai-more-0").expect("Show more drawn").center();
        cx.simulate_click(more_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(host.read_with(cx, |host, _| host.ai.opened.contains(&0)));
        let expanded_h = cx.debug_bounds("ai-message-bubble-0").expect("bubble drawn").size.height;
        assert!(expanded_h > folded_h, "expanding must grow bubble: {expanded_h:?} > {folded_h:?}");

        // Calling stale() followed by load(None) must clear the panel rather
        // than short-circuiting on wanted == None.
        host.update(cx, |host, cx| {
            host.ai.stale();
            load(host, cx, |host| &mut host.ai, None, worktree.to_string_lossy().into_owned());
        });
        cx.run_until_parked();
        assert!(host.read_with(cx, |host, _| host.ai.loaded.is_none()));
    }
}
