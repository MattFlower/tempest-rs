//! The AI Context panel under a diff: what agents did to the file that
//! is shown, one change at a time, with the conversation around it.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, SharedString, div, px};
use parking_lot::Mutex;
use tempest_core::config::{PathResolver, Paths, home_dir};
use tempest_core::diff::{self, Row, RowKind};
use tempest_history::ai_context::{self, ChangeDetail, FileContext, Timeline};
use tempest_history::antigravity_store::AntigravityStore;
use tempest_history::claude_store::ClaudeStore;
use tempest_history::codex_store::CodexStore;
use tempest_history::pi_store::PiStore;
use tempest_history::{Aggregator, SessionMessage};

use crate::theme;
use crate::vcs_view::{button, unified_row};

/// Every agent's past sessions. Reading them blocks, so the lock is only
/// ever taken on a background executor.
pub(crate) type History = Arc<Mutex<Aggregator>>;

/// The four providers, reading the agents' own directories and keeping
/// their caches in Tempest's data directory. Nothing is scanned until
/// the first question is asked.
pub(crate) fn open_history(paths: &Paths) -> History {
    let (home, resolver) = (home_dir(), PathResolver::default());
    let mut aggregator = Aggregator::default();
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
    Arc::new(Mutex::new(aggregator))
}

/// The most lines of a written file that are shown.
const MAX_WRITE_LINES: usize = 300;
/// The most characters of a message that are shown.
const MAX_MESSAGE_CHARS: usize = 600;

struct Loaded {
    file_path: String,
    context: FileContext,
    timeline: Timeline,
    /// The diff of each change, in the timeline's order.
    rows: Vec<Rc<Vec<Row>>>,
}

/// What was gathered off the main thread.
struct Gathered {
    context: FileContext,
    timeline: Timeline,
    rows: Vec<Vec<Row>>,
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
                });
            }
            rows
        }
        ChangeDetail::Unknown { .. } => Vec::new(),
    }
}

fn gather(history: &History, file_path: &str, workspace: &str) -> Option<Gathered> {
    let context = ai_context::context_for_file(&mut history.lock(), file_path, Some(workspace))?;
    let timeline = ai_context::timeline_of(&context);
    let rows = timeline.changes.iter().map(|change| rows_of(&change.detail)).collect();
    Some(Gathered { context, timeline, rows })
}

/// A view's AI Context: what is loaded for the file it shows, and which
/// change is in front.
pub(crate) struct AiContext {
    history: Option<History>,
    loaded: Option<Loaded>,
    index: usize,
    /// The file being asked about, so an answer for another is ignored.
    wanted: Option<String>,
}

impl AiContext {
    /// Without a history there is never anything to show.
    pub fn new(history: Option<History>) -> Self {
        Self { history, loaded: None, index: 0, wanted: None }
    }

    /// What was found may no longer be so (the file was changed, or
    /// committed): the next `load` asks again, even for the same file.
    pub fn stale(&mut self) {
        self.wanted = None;
    }

    pub fn has_content(&self) -> bool {
        self.loaded.is_some()
    }
}

/// Find out what agents did to a file (an absolute path) in a workspace,
/// for the view whose AI Context `get` returns. `None` clears the panel.
pub(crate) fn load<V: 'static>(
    view: &mut V,
    cx: &mut Context<V>,
    get: fn(&mut V) -> &mut AiContext,
    file_path: Option<String>,
    workspace: String,
) {
    let state = get(view);
    if state.wanted == file_path {
        return;
    }
    state.wanted = file_path.clone();
    state.loaded = None;
    state.index = 0;
    let (Some(history), Some(file_path)) = (state.history.clone(), file_path) else {
        return;
    };
    cx.spawn(async move |this, cx| {
        let asked = file_path.clone();
        let gathered = cx
            .background_executor()
            .spawn(async move { gather(&history, &asked, &workspace) })
            .await;
        let _ = this.update(cx, |view, cx| {
            let state = get(view);
            if state.wanted.as_deref() != Some(file_path.as_str()) {
                return;
            }
            state.loaded = gathered.map(|gathered| Loaded {
                file_path,
                context: gathered.context,
                timeline: gathered.timeline,
                rows: gathered.rows.into_iter().map(Rc::new).collect(),
            });
            // Start on the latest change.
            state.index =
                state.loaded.as_ref().map_or(0, |l| l.timeline.changes.len().saturating_sub(1));
            cx.notify();
        });
    })
    .detach();
}

/// A message's text as it is shown: tags the harness adds are dropped,
/// and long text is cut.
fn shown_message(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    // Drop `<system-reminder>…</system-reminder>` and the like, whole.
    while let Some(open) = rest.find('<') {
        plain.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let closing = format!("</{name}>");
        match (name.is_empty(), after.find(&closing)) {
            (false, Some(end)) => rest = &after[end + closing.len()..],
            _ => {
                plain.push('<');
                rest = after;
            }
        }
    }
    plain.push_str(rest);
    let plain = plain.trim();
    let mut shown: String = plain.chars().take(MAX_MESSAGE_CHARS).collect();
    if plain.chars().count() > MAX_MESSAGE_CHARS {
        shown.push('…');
    }
    shown
}

fn bubble(message: &SessionMessage) -> Option<gpui_kit::Div> {
    let text = shown_message(&message.text);
    if text.is_empty() {
        return None;
    }
    let is_user = message.kind == "user";
    Some(
        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(if is_user { theme::green() } else { theme::blue() })
                    .child(if is_user { "You" } else { "Agent" }),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_size(px(12.))
                    .when(is_user, |bubble| {
                        bubble.border_1().border_color(theme::surface1()).bg(theme::surface0())
                    })
                    .child(text),
            ),
    )
}

/// The panel, or `None` when no agent changed the file.
pub(crate) fn render<V: 'static>(
    state: &AiContext,
    cx: &mut Context<V>,
    get: fn(&mut V) -> &mut AiContext,
) -> Option<AnyElement> {
    let loaded = state.loaded.as_ref()?;
    let count = loaded.timeline.changes.len();
    let index = state.index.min(count.checked_sub(1)?);
    let change = &loaded.timeline.changes[index];
    let session = loaded.context.sessions.iter().find(|session| session.id == change.session_id)?;
    let event = session.file_changes.iter().find(|event| event.id == change.event_id)?;

    let step = |id: &'static str, label: &'static str, by: isize, enabled: bool| {
        button(id, label).when(!enabled, |button| button.text_color(theme::overlay())).on_click(
            cx.listener(move |view, _, _, cx| {
                let state = get(view);
                let last =
                    state.loaded.as_ref().map_or(0, |l| l.timeline.changes.len().saturating_sub(1));
                state.index = state.index.saturating_add_signed(by).min(last);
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
        .child(div().flex_none().text_color(theme::blue()).child("AI Context"))
        .child(
            div()
                .flex_1()
                .truncate()
                .text_color(theme::subtext())
                .child(session.session_summary.clone()),
        )
        .child(
            div()
                .flex_none()
                .text_color(theme::subtext())
                .child(format!("Change {} of {count}", index + 1)),
        )
        .child(step("ai-prev", "Prev", -1, index > 0))
        .child(step("ai-next", "Next", 1, index + 1 < count));

    // What was said before the change, the change, and what was said after.
    let start = event.message_index.saturating_sub(2);
    let mut body = div()
        .id(SharedString::from(format!("ai-context-{}-{index}", loaded.file_path)))
        .flex_1()
        .overflow_y_scroll()
        .p_3()
        .flex()
        .flex_col()
        .gap_2();
    for (offset, message) in
        session.messages.iter().enumerate().skip(start).take(event.message_index - start + 2)
    {
        body = body.children(bubble(message));
        if offset != event.message_index {
            continue;
        }
        let rows = loaded.rows[index].clone();
        let mut shown =
            div().rounded_md().border_1().border_color(theme::surface1()).overflow_hidden().child(
                div()
                    .px_2()
                    .py_1()
                    .flex()
                    .gap_2()
                    .bg(theme::surface0())
                    .text_size(px(11.))
                    .child(div().text_color(theme::blue()).child(change.tool_name.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_color(theme::subtext())
                            .child(event.input_summary.clone()),
                    ),
            );
        if rows.is_empty() {
            let note = match &change.detail {
                ChangeDetail::Unknown { summary } => summary.clone(),
                _ => "No differences".to_owned(),
            };
            shown = shown
                .child(div().p_2().text_size(px(12.)).text_color(theme::overlay()).child(note));
        } else {
            shown = shown.child(
                div().font_family("Menlo").children(rows.iter().map(|row| unified_row(row, None))),
            );
        }
        body = body.child(shown);
    }
    Some(
        div()
            .size_full()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(theme::surface0())
            .child(header)
            .child(body)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_shown_without_what_the_harness_adds() {
        assert_eq!(shown_message("  Fix the bug  "), "Fix the bug");
        assert_eq!(
            shown_message("Fix it<system-reminder>\nhidden\n</system-reminder> please"),
            "Fix it please"
        );
        assert_eq!(shown_message("a < b and c > d"), "a < b and c > d");
        assert_eq!(shown_message("Vec<String> stays"), "Vec<String> stays");
        assert_eq!(shown_message("<local-command-stdout>x</local-command-stdout>"), "");
        let long = "é".repeat(700);
        let shown = shown_message(&long);
        assert_eq!(shown.chars().count(), MAX_MESSAGE_CHARS + 1);
        assert!(shown.ends_with('…'));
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
}
