//! Pop-out Console Log window displaying captured process `stderr` and `stdout`
//! lines with live streaming updates, stream/text filtering, copy, and clear.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Copy as InputCopy, Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Entity, FocusHandle, Focusable, KeyDownEvent,
    ListAlignment, ListState, SharedString, Subscription, Task, Window, div, list, px,
};
use tempest_core::console_log::{
    ConsoleEntry, ConsoleFilter, ConsoleLog, ConsoleSnapshot, ConsoleStream, ConsoleSubscription,
    StreamFilter, filter_entries, format_entries_plain, format_entry_plain, format_local_clock,
};
use tempest_ui::theme;

/// Minimum delay between live UI refreshes so log bursts never thrash paint.
const LIVE_COALESCE: Duration = Duration::from_millis(50);
/// How long the footer shows the "Copied…" confirmation message.
const COPIED_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

/// Pop-out window view for inspecting captured console output.
pub struct ConsoleLogView {
    log: ConsoleLog,
    _log_subscription: ConsoleSubscription,
    _watcher: Task<()>,
    focus_handle: FocusHandle,
    filter_input: Entity<InputState>,
    _filter_sub: Subscription,
    stream_filter: StreamFilter,
    snapshot: ConsoleSnapshot,
    visible: Rc<Vec<ConsoleEntry>>,
    list_state: ListState,
    auto_scroll: bool,
    selected_id: Option<u64>,
    copied_feedback: Option<SharedString>,
    copied_clear_task: Option<Task<()>>,
}

impl ConsoleLogView {
    pub fn new(log: ConsoleLog, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter log…"));
        let _filter_sub = cx.subscribe(&filter_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.recompute_visible(true, cx);
            }
        });

        let (tx, mut rx) = futures::channel::mpsc::channel::<()>(1);
        let wakeup_pending = Arc::new(AtomicBool::new(false));
        let pending_tx = wakeup_pending.clone();
        let tx = parking_lot::Mutex::new(tx);
        let _log_subscription = log.subscribe(move || {
            if !pending_tx.swap(true, Ordering::AcqRel) {
                let _ = tx.lock().try_send(());
            }
        });

        let pending_rx = wakeup_pending;
        let _watcher = cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                cx.background_executor().timer(LIVE_COALESCE).await;
                // Drain before clearing `pending_rx` so a wakeup sent after
                // `store(false)` is never consumed without resetting the flag.
                while rx.try_recv().is_ok() {}
                pending_rx.store(false, Ordering::Release);
                if this.update(cx, |this, cx| this.sync_from_log(cx)).is_err() {
                    break;
                }
            }
        });

        let snapshot = log.snapshot();
        let initial_len = snapshot.entries.len();
        let visible = Rc::new(snapshot.entries.clone());
        let list_state = ListState::new(initial_len, ListAlignment::Top, px(400.));
        if initial_len > 0 {
            list_state.scroll_to_reveal_item(initial_len - 1);
        }

        Self {
            log,
            _log_subscription,
            _watcher,
            focus_handle,
            filter_input,
            _filter_sub,
            stream_filter: StreamFilter::All,
            snapshot,
            visible,
            list_state,
            auto_scroll: true,
            selected_id: None,
            copied_feedback: None,
            copied_clear_task: None,
        }
    }

    /// Pull the latest entries from [`ConsoleLog`] if its revision changed.
    pub fn sync_from_log(&mut self, cx: &mut Context<Self>) {
        if self.log.revision() == self.snapshot.revision {
            return;
        }
        self.snapshot = self.log.snapshot();
        self.recompute_visible(false, cx);
    }

    /// Set the active stream filter (`All`, `Errors`, `Output`).
    pub fn set_stream_filter(&mut self, filter: StreamFilter, cx: &mut Context<Self>) {
        if self.stream_filter == filter {
            return;
        }
        self.stream_filter = filter;
        self.recompute_visible(true, cx);
    }

    /// Toggle automatic scrolling to newly arriving entries.
    pub fn toggle_auto_scroll(&mut self, cx: &mut Context<Self>) {
        self.auto_scroll = !self.auto_scroll;
        if self.auto_scroll && !self.visible.is_empty() {
            self.list_state.scroll_to_reveal_item(self.visible.len() - 1);
        }
        cx.notify();
    }

    /// Clear all captured console entries.
    pub fn clear_log(&mut self, cx: &mut Context<Self>) {
        self.selected_id = None;
        self.log.clear();
        self.sync_from_log(cx);
    }

    /// Reset stream filter and text query back to showing all entries.
    pub fn reset_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stream_filter = StreamFilter::All;
        self.filter_input.update(cx, |input, cx| input.set_value("", window, cx));
        self.recompute_visible(true, cx);
    }

    /// Copy the selected line (if any) or all currently visible lines to the clipboard.
    pub fn copy_visible_or_selected(&mut self, cx: &mut Context<Self>) {
        let (text, feedback) = if let Some(selected) =
            self.selected_id.and_then(|id| self.visible.iter().find(|entry| entry.id == id))
        {
            (format_entry_plain(selected), "Copied 1 line".to_owned())
        } else if !self.visible.is_empty() {
            let refs: Vec<&ConsoleEntry> = self.visible.iter().collect();
            let count = refs.len();
            let label = if count == 1 {
                "Copied 1 line".to_owned()
            } else {
                format!("Copied {count} lines")
            };
            (format_entries_plain(&refs), label)
        } else {
            return;
        };

        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_copied_feedback(feedback, cx);
    }

    fn copy_entry(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(entry) = self.visible.iter().find(|entry| entry.id == id) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(format_entry_plain(entry)));
        self.set_copied_feedback("Copied 1 line".to_owned(), cx);
    }

    fn set_copied_feedback(&mut self, message: String, cx: &mut Context<Self>) {
        self.copied_feedback = Some(message.into());
        self.copied_clear_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                this.copied_feedback = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toggle_selected(&mut self, id: u64, cx: &mut Context<Self>) {
        self.selected_id = if self.selected_id == Some(id) { None } else { Some(id) };
        cx.notify();
    }

    fn recompute_visible(&mut self, force_reset: bool, cx: &mut Context<Self>) {
        let query = self.filter_input.read(cx).value().to_string();
        let filter = ConsoleFilter { stream: self.stream_filter, query };
        let next: Vec<ConsoleEntry> =
            filter_entries(&self.snapshot.entries, &filter).into_iter().cloned().collect();

        let old_len = self.visible.len();
        let new_len = next.len();

        // Compute incremental splice plan (front evictions + back appends) so
        // GPUI preserves the scroll anchor when Follow is turned off.
        let incremental_splice = if force_reset {
            None
        } else if old_len == 0 {
            Some((0usize, new_len))
        } else if new_len == 0 {
            None
        } else if let Some(evicted) = self.visible.iter().position(|entry| entry.id == next[0].id) {
            let overlap = old_len - evicted;
            if next.len() >= overlap && self.visible[old_len - 1].id == next[overlap - 1].id {
                Some((evicted, new_len - overlap))
            } else {
                None
            }
        } else {
            None
        };

        if let Some(selected) = self.selected_id
            && !self.snapshot.entries.iter().any(|entry| entry.id == selected)
        {
            self.selected_id = None;
        }

        self.visible = Rc::new(next);
        if let Some((evicted, appended)) = incremental_splice {
            if evicted > 0 {
                self.list_state.splice(0..evicted, 0);
            }
            if appended > 0 {
                let tail = old_len - evicted;
                self.list_state.splice(tail..tail, appended);
            }
        } else {
            self.list_state.reset(new_len);
        }

        if self.auto_scroll && new_len > 0 {
            self.list_state.scroll_to_reveal_item(new_len - 1);
        }
        cx.notify();
    }

    fn is_filter_focused(&self, window: &Window, cx: &App) -> bool {
        self.filter_input.read(cx).focus_handle(cx).is_focused(window)
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mods = event.keystroke.modifiers;
        let cmd = if cfg!(target_os = "macos") { mods.platform } else { mods.control };
        let key = event.keystroke.key.as_str();

        if cmd && !mods.alt && !mods.shift {
            match key {
                "w" => {
                    cx.stop_propagation();
                    window.remove_window();
                    return;
                }
                "f" => {
                    cx.stop_propagation();
                    self.filter_input.read(cx).focus_handle(cx).focus(window, cx);
                    return;
                }
                "k" => {
                    cx.stop_propagation();
                    self.clear_log(cx);
                    return;
                }
                "c" if !self.is_filter_focused(window, cx) => {
                    cx.stop_propagation();
                    self.copy_visible_or_selected(cx);
                    return;
                }
                _ => {}
            }
        }

        if key == "escape" && self.is_filter_focused(window, cx) {
            cx.stop_propagation();
            if !self.filter_input.read(cx).value().is_empty() {
                self.filter_input.update(cx, |input, cx| input.set_value("", window, cx));
                self.recompute_visible(true, cx);
            } else {
                self.focus_handle.focus(window, cx);
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn visible_messages_for_test(&self) -> Vec<String> {
        self.visible.iter().map(|entry| entry.message.clone()).collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn stream_filter_for_test(&self) -> StreamFilter {
        self.stream_filter
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_id_for_test(&self) -> Option<u64> {
        self.selected_id
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn filter_input_for_test(&self) -> Entity<InputState> {
        self.filter_input.clone()
    }

    fn render_title_bar(&self) -> AnyElement {
        let left = div()
            .flex()
            .items_center()
            .gap_2()
            .child(Icon::new(IconName::SquareTerminal).with_size(px(14.)).text_color(theme::blue()))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("Console Log"),
            );

        let err_count = self.snapshot.stderr_count;
        let right = div().pr_2().flex().items_center().gap_2().child(
            div()
                .px_2()
                .py_0p5()
                .rounded_full()
                .text_size(px(11.))
                .bg(if err_count > 0 { theme::red().opacity(0.16) } else { theme::surface0() })
                .text_color(if err_count > 0 { theme::red() } else { theme::subtext() })
                .child(if err_count == 1 {
                    "1 error".to_owned()
                } else {
                    format!("{err_count} errors")
                }),
        );

        TitleBar::new().child(left).child(div().flex_1()).child(right).into_any_element()
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = self.snapshot.entries.len();
        let errors = self.snapshot.stderr_count;
        let output = self.snapshot.stdout_count;
        let query_non_empty = !self.filter_input.read(cx).value().is_empty();
        let has_selected =
            self.selected_id.is_some_and(|id| self.visible.iter().any(|entry| entry.id == id));

        let filter_pill = |id: &'static str,
                           label: String,
                           target: StreamFilter,
                           accent: Option<gpui_kit::Hsla>,
                           cx: &mut Context<Self>| {
            let active = self.stream_filter == target;
            div()
                .id(id)
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_md()
                .text_size(px(11.))
                .flex()
                .items_center()
                .gap_1p5()
                .bg(if active { theme::surface1() } else { theme::base() })
                .text_color(if active { theme::text() } else { theme::subtext() })
                .hover(|s| s.bg(theme::surface1()))
                .when_some(accent, |el, color| {
                    el.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(color))
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_stream_filter(target, cx);
                }))
        };

        let stream_pills = div()
            .flex()
            .items_center()
            .gap_1()
            .p_0p5()
            .rounded_md()
            .bg(theme::base())
            .border_1()
            .border_color(theme::surface0())
            .child(filter_pill(
                "console-filter-all",
                format!("All ({total})"),
                StreamFilter::All,
                None,
                cx,
            ))
            .child(filter_pill(
                "console-filter-stderr",
                format!("Errors ({errors})"),
                StreamFilter::StderrOnly,
                (errors > 0).then(theme::red),
                cx,
            ))
            .child(filter_pill(
                "console-filter-stdout",
                format!("Output ({output})"),
                StreamFilter::StdoutOnly,
                None,
                cx,
            ));

        let search_box = div()
            .flex_1()
            .min_w(px(120.))
            .max_w(px(340.))
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .rounded_md()
            .bg(theme::base())
            .border_1()
            .border_color(theme::surface0())
            .child(Icon::new(IconName::Search).with_size(px(12.)).text_color(theme::overlay()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.filter_input).small().appearance(false)),
            )
            .when(query_non_empty, |el| {
                el.child(
                    Button::new("console-filter-clear")
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Clear filter")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.filter_input
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            this.recompute_visible(true, cx);
                        })),
                )
            });

        let follow_btn = {
            let mut btn = Button::new("console-follow")
                .xsmall()
                .icon(IconName::ArrowDown)
                .label("Follow")
                .tooltip("Automatically scroll to newest log entries")
                .on_click(cx.listener(|this, _, _, cx| this.toggle_auto_scroll(cx)));
            btn = if self.auto_scroll { btn.outline() } else { btn.ghost() };
            btn
        };

        let copy_btn = Button::new("console-copy")
            .ghost()
            .xsmall()
            .icon(IconName::Copy)
            .label(if has_selected { "Copy Line" } else { "Copy All" })
            .disabled(self.visible.is_empty())
            .tooltip(if has_selected {
                "Copy the selected log line (⌘C)"
            } else {
                "Copy all visible log lines (⌘C)"
            })
            .on_click(cx.listener(|this, _, _, cx| this.copy_visible_or_selected(cx)));

        let clear_btn = Button::new("console-clear")
            .ghost()
            .xsmall()
            .icon(IconName::Trash)
            .label("Clear")
            .disabled(self.snapshot.entries.is_empty())
            .tooltip("Clear captured console entries (⌘K)")
            .on_click(cx.listener(|this, _, _, cx| this.clear_log(cx)));

        div()
            .w_full()
            .px_3()
            .py_1p5()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(stream_pills)
            .child(search_box)
            .child(div().flex_1().min_w(px(8.)))
            .child(follow_btn)
            .child(copy_btn)
            .child(clear_btn)
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.visible.is_empty() {
            let has_entries = !self.snapshot.entries.is_empty();
            return div()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(theme::crust())
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .p_6()
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .with_size(px(28.))
                        .text_color(theme::overlay()),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(if has_entries {
                            "No matching console entries"
                        } else {
                            "No console output yet"
                        }),
                )
                .child(div().text_size(px(12.)).text_color(theme::subtext()).child(
                    if has_entries {
                        "Try clearing the filter or switching streams."
                    } else {
                        "Errors and messages written by Tempest will appear here automatically."
                    },
                ))
                .when(has_entries, |el| {
                    el.child(
                        div().pt_1().child(
                            Button::new("console-reset-filter")
                                .outline()
                                .small()
                                .label("Reset Filter")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_filter(window, cx);
                                })),
                        ),
                    )
                })
                .into_any_element();
        }

        let entries = self.visible.clone();
        let selected_id = self.selected_id;
        let view = cx.entity().downgrade();
        let mono = theme::mono_font();

        let rows = list(self.list_state.clone(), move |index, _, _| {
            let Some(entry) = entries.get(index) else {
                return div().into_any_element();
            };
            let entry_id = entry.id;
            let is_err = entry.stream == ConsoleStream::Stderr;
            let is_selected = selected_id == Some(entry_id);
            let time = format_local_clock(entry.timestamp_ms);
            let select_view = view.clone();
            let copy_view = view.clone();

            let row_bg = if is_selected {
                theme::blue().opacity(0.16)
            } else if is_err {
                theme::red().opacity(0.05)
            } else {
                gpui_kit::transparent_black()
            };

            let badge = div()
                .flex_none()
                .w(px(34.))
                .text_center()
                .rounded_sm()
                .px_1()
                .py(px(1.))
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .bg(if is_err { theme::red().opacity(0.18) } else { theme::surface0() })
                .text_color(if is_err { theme::red() } else { theme::subtext() })
                .child(if is_err { "ERR" } else { "OUT" });

            div()
                .id(("console-row", entry_id))
                .w_full()
                .px_3()
                .py(px(3.))
                .bg(row_bg)
                .hover(|s| {
                    s.bg(if is_selected {
                        theme::blue().opacity(0.22)
                    } else {
                        theme::surface0().opacity(0.45)
                    })
                })
                .border_b_1()
                .border_color(theme::surface0().opacity(0.35))
                .flex()
                .items_start()
                .gap_2()
                .font_family(mono.clone())
                .text_size(px(12.))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    let _ = select_view.update(cx, |this, cx| this.toggle_selected(entry_id, cx));
                })
                .child(
                    div()
                        .flex_none()
                        .w(px(86.))
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child(time),
                )
                .child(badge)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if is_err { theme::text() } else { theme::subtext1() })
                        .child(entry.message.clone()),
                )
                .when(is_selected, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                Button::new(("console-copy-row", entry_id))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Copy)
                                    .tooltip("Copy line")
                                    .on_click(move |_, _, cx| {
                                        let _ = copy_view
                                            .update(cx, |this, cx| this.copy_entry(entry_id, cx));
                                    }),
                            ),
                    )
                })
                .into_any_element()
        })
        .size_full();

        div()
            .id("console-log-list")
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(theme::crust())
            .child(rows)
            .into_any_element()
    }

    fn render_footer(&self) -> AnyElement {
        let total = self.snapshot.entries.len();
        let shown = self.visible.len();
        let mut summary = if shown == total {
            if total == 1 { "1 entry".to_owned() } else { format!("{total} entries") }
        } else {
            format!("Showing {shown} of {total} entries")
        };
        if self.snapshot.dropped_entries > 0 {
            summary.push_str(&format!(" · {} older dropped", self.snapshot.dropped_entries));
        }
        if self.selected_id.is_some_and(|id| self.visible.iter().any(|entry| entry.id == id)) {
            summary.push_str(" · 1 line selected");
        }

        let right = if let Some(feedback) = &self.copied_feedback {
            div().text_color(theme::green()).child(feedback.clone())
        } else {
            let hint = if cfg!(target_os = "macos") {
                "⌘F filter · ⌘C copy · ⌘K clear · ⌘W close"
            } else {
                "Ctrl+F filter · Ctrl+C copy · Ctrl+K clear · Ctrl+W close"
            };
            div().text_color(theme::overlay()).child(hint)
        };

        div()
            .w_full()
            .px_3()
            .py_1()
            .bg(theme::mantle())
            .border_t_1()
            .border_color(theme::surface0())
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(11.))
            .text_color(theme::subtext())
            .child(summary)
            .child(right)
            .into_any_element()
    }
}

impl Focusable for ConsoleLogView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ConsoleLogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("console-log-window")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(|this, _: &InputCopy, window, cx| {
                if !this.is_filter_focused(window, cx) {
                    this.copy_visible_or_selected(cx);
                }
            }))
            .size_full()
            .bg(theme::base())
            .text_color(theme::text())
            .flex()
            .flex_col()
            .child(self.render_title_bar())
            .child(self.render_toolbar(cx))
            .child(self.render_body(cx))
            .child(self.render_footer())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    fn open_console_view(
        log: ConsoleLog,
        cx: &mut TestAppContext,
    ) -> (Entity<ConsoleLogView>, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        cx.add_window_view(|window, cx| ConsoleLogView::new(log, window, cx))
    }

    #[gpui_kit::test]
    fn displays_filters_copies_and_clears_entries(cx: &mut TestAppContext) {
        let log = ConsoleLog::new();
        log.push_at(ConsoleStream::Stderr, 1_000, "tempest: first failure");
        log.push_at(ConsoleStream::Stdout, 2_000, "ordinary output");
        log.push_at(ConsoleStream::Stderr, 3_000, "tempest: second failure");

        let (view, cx) = open_console_view(log.clone(), cx);
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(
                view.visible_messages_for_test(),
                vec!["tempest: first failure", "ordinary output", "tempest: second failure"]
            );
        });

        // Filter to stderr only.
        view.update(cx, |view, cx| view.set_stream_filter(StreamFilter::StderrOnly, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.visible_messages_for_test(),
                vec!["tempest: first failure", "tempest: second failure"]
            );
        });

        // Apply text query via ⌘F + typing immediately without manually focusing
        // the view first, verifying shortcuts work as soon as Console Log opens.
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-f" } else { "ctrl-f" });
        cx.simulate_input("second");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.visible_messages_for_test(), vec!["tempest: second failure"]);
        });

        // Copy visible filtered entry to clipboard.
        view.update(cx, |view, cx| view.copy_visible_or_selected(cx));
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("clipboard should contain copied log entry");
        assert!(copied.contains("[stderr] tempest: second failure"), "got: {copied}");

        // Reset filter restores all entries; selecting one row copies just that row.
        view.update_in(cx, |view, window, cx| view.reset_filter(window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.visible_messages_for_test().len(), 3);
        });
        let first_id = log.snapshot().entries[0].id;
        view.update(cx, |view, cx| {
            view.toggle_selected(first_id, cx);
            view.copy_visible_or_selected(cx);
        });
        let copied_single = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("clipboard should contain copied single line");
        assert!(copied_single.contains("tempest: first failure"), "got: {copied_single}");
        assert!(!copied_single.contains("second failure"), "got: {copied_single}");

        // Clear log empties the view and underlying buffer.
        view.update(cx, |view, cx| view.clear_log(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.visible_messages_for_test().is_empty());
        });
        assert!(log.is_empty());
    }

    #[gpui_kit::test]
    fn receives_live_updates_from_console_log(cx: &mut TestAppContext) {
        let log = ConsoleLog::new();
        let (view, cx) = open_console_view(log.clone(), cx);
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.visible_messages_for_test().is_empty()));

        log.push(ConsoleStream::Stderr, "live runtime error");
        // Advance past LIVE_COALESCE so the background timer completes.
        cx.executor().advance_clock(Duration::from_millis(60));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert_eq!(view.visible_messages_for_test(), vec!["live runtime error"]);
        });
    }

    #[gpui_kit::test]
    fn eviction_preserves_scroll_position_when_follow_is_off(cx: &mut TestAppContext) {
        let log = ConsoleLog::with_limits(200, 1024 * 1024);
        for i in 1..=200 {
            log.push_at(ConsoleStream::Stderr, i, &format!("line-{i}"));
        }
        let (view, cx) = open_console_view(log.clone(), cx);
        cx.run_until_parked();

        // Turn Follow off and anchor the scroll position well away from the bottom.
        view.update(cx, |view, cx| {
            view.toggle_auto_scroll(cx);
            view.list_state.scroll_to(gpui_kit::ListOffset { item_ix: 60, offset_in_item: px(0.) });
            cx.notify();
        });
        cx.run_until_parked();
        let (before_ix, anchored_id) = view.read_with(cx, |view, _| {
            let ix = view.list_state.logical_scroll_top().item_ix;
            assert!(ix >= 20, "expected scroll top away from top, got {ix}");
            (ix, view.visible[ix].id)
        });

        // Push 10 new lines, evicting the oldest 10 from the front.
        for i in 201..=210 {
            log.push_at(ConsoleStream::Stderr, i, &format!("line-{i}"));
        }
        view.update(cx, |view, cx| view.sync_from_log(cx));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            let top = view.list_state.logical_scroll_top().item_ix;
            assert_eq!(top, before_ix - 10, "scroll index should shift with front eviction");
            assert_eq!(
                view.visible[top].id, anchored_id,
                "scroll position should stay on the same entry after front eviction (top={top})"
            );
        });
    }
}
