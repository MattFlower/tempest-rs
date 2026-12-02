//! The Jujutsu view: the revision log with its graph on the left, the
//! chosen revision's description and files beneath it, and the diff of
//! the chosen file on the right.
//!
//! Every jj command runs on a background executor.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, Context, Entity, EventEmitter, MouseButton, PromptLevel,
    SharedString, Window, div, px,
};
use tempest_core::vcs::Tool;
use tempest_core::vcs::jj_changes::{
    self, Bookmark, ChangedFile, JjChanges, Log, Revision, parse_revset_bounds,
};

use crate::ai_context_view::{self, AiContext, History};
use crate::theme;
use crate::vcs_view::{ShownDiff, button, file_row_marked, lay_out, render_diff, section};

const LEFT_WIDTH: f32 = 430.;
const TOAST_TIME: Duration = Duration::from_secs(4);

pub enum JjViewEvent {
    /// Open this file (an absolute path) in the editor.
    OpenFile(String),
    /// The lists were dragged to this width, to be remembered.
    ListWidth(f32),
    /// The AI Context panel was dragged to this share of the height.
    AiPanelRatio(f32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preset {
    SinceBranch,
    Recent,
    Custom,
}

/// Something that needs one more choice before it runs.
#[derive(Clone, PartialEq, Eq)]
enum Overlay {
    /// Name a bookmark for the chosen revision.
    Bookmark,
    /// Choose where the chosen revision is rebased to.
    Rebase,
    /// Choose the revision this file is restored from.
    Restore(String),
    /// Choose a bookmark to push.
    Push,
}

pub struct JjView {
    worktree: PathBuf,
    tool: Tool,
    window: AnyWindowHandle,
    preset: Preset,
    revset: String,
    revset_error: Option<String>,
    /// The two ends of the revset, when it is a range.
    bounds: Option<(String, String)>,
    /// Showing everything the range changed, not one revision.
    range_mode: bool,
    log: Log,
    error: Option<String>,
    bookmarks: Vec<Bookmark>,
    selected: Option<String>,
    files: Vec<ChangedFile>,
    selected_file: Option<String>,
    diff: Option<ShownDiff>,
    side_by_side: bool,
    description: Entity<TextareaState>,
    /// What the description was when it was loaded, to tell if it was edited.
    loaded_description: String,
    custom: Entity<InputState>,
    bookmark_name: Entity<InputState>,
    overlay: Option<Overlay>,
    busy: Option<&'static str>,
    /// Counts the logs asked for.
    log_request: u64,
    /// Where the chosen revision's menu is open, if it is.
    menu: Option<gpui_kit::Point<gpui_kit::Pixels>>,
    toast: Option<(String, bool)>,
    toast_count: u64,
    /// Count requests, so an answer to an older one is ignored.
    files_request: u64,
    diff_request: u64,
    /// How wide the lists are, and where a drag of their edge last was.
    left_width: f32,
    width_drag: Option<gpui_kit::Pixels>,
    ai: AiContext,
    /// The theme in which `diff` was prepared; a mismatch triggers a refresh.
    theme_light: bool,
}

impl EventEmitter<JjViewEvent> for JjView {}

impl JjView {
    pub fn new(
        worktree: PathBuf,
        tool: Tool,
        history: Option<History>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let description =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Describe this change"));
        let custom = cx.new(|cx| InputState::new(window, cx).placeholder("Revset"));
        let bookmark_name = cx.new(|cx| InputState::new(window, cx).placeholder("Bookmark name"));
        cx.subscribe(&custom, |this, input, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                let revset = input.read(cx).value().trim().to_owned();
                this.set_custom_revset(revset, cx);
            }
        })
        .detach();
        cx.subscribe(&bookmark_name, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.set_bookmark(cx);
            }
        })
        .detach();
        let mut view = Self {
            worktree,
            tool,
            window: window.window_handle(),
            preset: Preset::SinceBranch,
            revset: jj_changes::DEFAULT_REVSET.to_owned(),
            revset_error: None,
            bounds: parse_revset_bounds(jj_changes::DEFAULT_REVSET),
            range_mode: true,
            log: Log::default(),
            error: None,
            bookmarks: Vec::new(),
            selected: None,
            files: Vec::new(),
            selected_file: None,
            diff: None,
            side_by_side: std::env::var_os("TEMPEST_VCS_SPLIT").is_some(),
            description,
            loaded_description: String::new(),
            custom,
            bookmark_name,
            overlay: None,
            busy: None,
            log_request: 0,
            menu: None,
            toast: None,
            toast_count: 0,
            files_request: 0,
            diff_request: 0,
            left_width: LEFT_WIDTH,
            width_drag: None,
            ai: AiContext::new(history),
            theme_light: theme::is_light(),
        };
        // Development aids, for screenshots: TEMPEST_VCS_SCOPE=recent starts
        // on recent revisions, TEMPEST_VCS_SELECT=path chooses a changed file.
        if std::env::var("TEMPEST_VCS_SCOPE").as_deref() == Ok("recent") {
            view.preset = Preset::Recent;
            view.revset = jj_changes::RECENT_REVSET.to_owned();
            view.bounds = None;
            view.range_mode = false;
        }
        view.selected_file = std::env::var("TEMPEST_VCS_SELECT").ok();
        view.refresh(cx);
        view
    }

    /// Run jj off the main thread and come back with what it said.
    fn run<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&JjChanges) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let (tool, worktree) = (self.tool.clone(), self.worktree.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { work(&JjChanges::new(&tool, &worktree)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn revision(&self, change_id: &str) -> Option<&Revision> {
        self.log.revisions.iter().find(|revision| revision.change_id == change_id)
    }

    fn selected_revision(&self) -> Option<&Revision> {
        self.selected.as_deref().and_then(|id| self.revision(id))
    }

    /// Take up a width for the lists remembered from before.
    pub fn set_list_width(&mut self, width: f32) {
        self.left_width = width.clamp(200., 900.);
    }

    /// Take up the AI Context panel's share of the height from before.
    pub fn set_ai_panel_ratio(&mut self, ratio: f32) {
        self.ai.set_ratio(ratio);
    }

    /// Read the log again, and everything that hangs off it.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let revset = self.revset.clone();
        self.ai.stale();
        // Only the last log asked for is shown, whichever comes back first.
        self.log_request += 1;
        let request = self.log_request;
        self.run(
            cx,
            move |jj| (jj.log(Some(&revset)), jj.bookmarks(), revset),
            move |this, (log, bookmarks, revset), cx| {
                if this.revset != revset || this.log_request != request {
                    return;
                }
                match log {
                    Ok(log) => {
                        this.log = log;
                        this.bookmarks = bookmarks;
                        this.error = None;
                        this.revset_error = None;
                    }
                    // What was listed before stays; the revset is what is wrong.
                    Err(error) if !this.log.revisions.is_empty() => {
                        this.revset_error = Some(error.0);
                        return;
                    }
                    Err(error) => {
                        this.error = Some(error.0);
                        return;
                    }
                }
                // A revision that is gone cannot stay chosen.
                if this.selected.as_deref().is_some_and(|id| this.revision(id).is_none()) {
                    this.selected = None;
                    // Nor can a panel go on offering to do things to it.
                    if matches!(this.overlay, Some(Overlay::Rebase | Overlay::Restore(_))) {
                        this.overlay = None;
                    }
                }
                if this.selected.is_none() && !this.range_mode {
                    // Start on the working copy.
                    let start = this
                        .log
                        .revisions
                        .iter()
                        .find(|revision| revision.is_working_copy)
                        .or(this.log.revisions.first())
                        .map(|revision| revision.change_id.clone());
                    match start {
                        Some(id) => return this.select_revision(id, cx),
                        None => this.files.clear(),
                    }
                }
                this.load_files(cx);
            },
        );
        cx.notify();
    }

    fn set_preset(&mut self, preset: Preset, cx: &mut Context<Self>) {
        self.preset = preset;
        self.revset_error = None;
        let revset = match preset {
            Preset::SinceBranch => jj_changes::DEFAULT_REVSET,
            Preset::Recent => jj_changes::RECENT_REVSET,
            // Waits for a revset to be entered.
            Preset::Custom => return cx.notify(),
        };
        self.show_revset(revset.to_owned(), preset == Preset::SinceBranch, cx);
    }

    fn set_custom_revset(&mut self, revset: String, cx: &mut Context<Self>) {
        if revset.is_empty() {
            return;
        }
        let is_range = parse_revset_bounds(&revset).is_some();
        self.show_revset(revset, is_range, cx);
    }

    fn show_revset(&mut self, revset: String, is_range: bool, cx: &mut Context<Self>) {
        self.bounds = if is_range { parse_revset_bounds(&revset) } else { None };
        self.range_mode = self.bounds.is_some();
        self.revset = revset;
        self.selected = None;
        self.selected_file = None;
        self.diff = None;
        self.files.clear();
        self.refresh(cx);
    }

    /// Go back from one revision to everything the range changed.
    fn show_range(&mut self, cx: &mut Context<Self>) {
        if self.bounds.is_none() {
            return;
        }
        self.range_mode = true;
        self.selected = None;
        self.selected_file = None;
        self.diff = None;
        self.load_files(cx);
        cx.notify();
    }

    fn select_revision(&mut self, change_id: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() != Some(&change_id) {
            self.selected_file = None;
            self.diff = None;
        }
        self.selected = Some(change_id.clone());
        self.range_mode = false;
        self.load_files(cx);
        // The log has only each description's first line.
        self.run(
            cx,
            {
                let change_id = change_id.clone();
                move |jj| jj.description(&change_id)
            },
            move |this, description, cx| {
                if this.selected.as_ref() != Some(&change_id) {
                    return;
                }
                let text = description.unwrap_or_else(|_| {
                    this.revision(&change_id).map(|r| r.description.clone()).unwrap_or_default()
                });
                this.loaded_description = text.clone();
                let input = this.description.clone();
                let _ = this.window.update(cx, |_, window, cx| {
                    input.update(cx, |input, cx| input.set_value(text, window, cx));
                });
            },
        );
        cx.notify();
    }

    /// The files of the chosen revision, or of the whole range.
    fn load_files(&mut self, cx: &mut Context<Self>) {
        self.files_request += 1;
        let request = self.files_request;
        let target = match (&self.selected, &self.bounds) {
            (Some(change_id), _) if !self.range_mode => Ok(change_id.clone()),
            (_, Some(bounds)) if self.range_mode => Err(bounds.clone()),
            _ => {
                self.files.clear();
                return;
            }
        };
        self.run(
            cx,
            move |jj| match target {
                Ok(change_id) => jj.changed_files(&change_id),
                Err((from, to)) => jj.range_changed_files(&from, &to),
            },
            move |this, files, cx| {
                if this.files_request != request {
                    return;
                }
                this.files = files.unwrap_or_default();
                let still = this
                    .selected_file
                    .as_ref()
                    .is_some_and(|path| this.files.iter().any(|file| &file.path == path));
                if !still {
                    this.selected_file = None;
                    this.diff = None;
                }
                // Which of them agents changed, for the marker.
                let listed = this
                    .files
                    .iter()
                    .map(|file| this.worktree.join(&file.path).to_string_lossy().into_owned())
                    .collect();
                let worktree = this.worktree.to_string_lossy().into_owned();
                ai_context_view::mark(this, cx, |view| &mut view.ai, listed, worktree);
                this.load_diff(cx);
            },
        );
    }

    fn load_diff(&mut self, cx: &mut Context<Self>) {
        self.diff_request += 1;
        let request = self.diff_request;
        let file = self
            .selected_file
            .as_ref()
            .map(|path| self.worktree.join(path).to_string_lossy().into_owned());
        let worktree = self.worktree.to_string_lossy().into_owned();
        ai_context_view::load(self, cx, |view| &mut view.ai, file, worktree);
        let Some(path) = self.selected_file.clone() else {
            self.diff = None;
            return;
        };
        let target = match (&self.selected, &self.bounds) {
            (Some(change_id), _) if !self.range_mode => Ok(change_id.clone()),
            (_, Some(bounds)) => Err(bounds.clone()),
            _ => return,
        };
        self.run(
            cx,
            move |jj| {
                lay_out(match target {
                    Ok(change_id) => jj.file_diff(&change_id, &path),
                    Err((from, to)) => jj.range_file_diff(&from, &to, &path),
                })
            },
            move |this, parts, _| {
                if this.diff_request == request {
                    this.diff = Some(parts.into());
                }
            },
        );
    }

    fn show_toast(&mut self, text: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.toast = Some((text.into(), is_error));
        self.toast_count += 1;
        let count = self.toast_count;
        // A failure stays until it is dismissed.
        if !is_error {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TOAST_TIME).await;
                let _ = this.update(cx, |this, cx| {
                    if this.toast_count == count {
                        this.toast = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Run something that changes the repository, say how it went, and
    /// read the log again.
    fn op(
        &mut self,
        label: &'static str,
        done: impl Into<String>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&JjChanges) -> Result<(), String> + Send + 'static,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(label);
        self.overlay = None;
        let done = done.into();
        self.run(cx, work, move |this, result, cx| {
            this.busy = None;
            match result {
                Ok(()) => this.show_toast(done, false, cx),
                Err(error) => this.show_toast(error, true, cx),
            }
            this.refresh(cx);
        });
        cx.notify();
    }

    fn save_description(&mut self, cx: &mut Context<Self>) {
        let Some(change_id) = self.selected.clone() else {
            return;
        };
        // Nothing is taken as saved that could not be started.
        if self.busy.is_some() {
            return;
        }
        let text = self.description.read(cx).value().trim_end().to_owned();
        self.loaded_description = text.clone();
        self.op("Describing…", "Description saved", cx, move |jj| jj.describe(&change_id, &text));
    }

    fn confirm_abandon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(revision) = self.selected_revision().cloned() else {
            return;
        };
        let name = if revision.description.is_empty() {
            revision.change_id.clone()
        } else {
            format!("{} ({})", revision.description, revision.change_id)
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Abandon “{name}”?"),
            Some("Its changes are dropped from the history. Undo brings them back."),
            &["Abandon", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.busy.is_some() {
                    return;
                }
                let change_id = revision.change_id.clone();
                this.selected = None;
                this.op("Abandoning…", "Abandoned", cx, move |jj| jj.abandon(&change_id));
            });
        })
        .detach();
    }

    fn set_bookmark(&mut self, cx: &mut Context<Self>) {
        let name = self.bookmark_name.read(cx).value().trim().to_owned();
        let Some(change_id) = self.selected.clone().filter(|_| !name.is_empty()) else {
            return;
        };
        let done = format!("Bookmark {name} set");
        self.op("Setting bookmark…", done, cx, move |jj| {
            jj.set_bookmark(&change_id, &name, true)
        });
    }

    fn open_overlay(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.as_ref() == Some(&overlay) {
            self.overlay = None;
        } else {
            if overlay == Overlay::Bookmark {
                // Start from the bookmark the revision already has.
                let current = self
                    .selected_revision()
                    .and_then(|revision| revision.bookmarks.first().cloned())
                    .unwrap_or_default();
                self.bookmark_name.update(cx, |input, cx| {
                    input.set_value(current, window, cx);
                    input.focus(window, cx);
                });
            }
            self.overlay = Some(overlay);
        }
        cx.notify();
    }

    fn confirm_restore(
        &mut self,
        file: String,
        source: Revision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.selected.clone() else {
            return;
        };
        self.overlay = None;
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Restore “{file}” from {}?", source.change_id),
            Some("The file in the chosen revision becomes what it is there. Undo brings it back."),
            &["Restore", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let done = format!("Restored {file}");
                this.op("Restoring…", done, cx, move |jj| {
                    jj.restore(&target, &source.change_id, &file)
                });
            });
        })
        .detach();
        cx.notify();
    }

    // --- Rendering ---

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let preset = |id: &'static str, label: &'static str, preset: Preset| {
            let on = self.preset == preset;
            button(id, label)
                .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_preset(preset, cx);
                    if preset == Preset::Custom {
                        this.custom.update(cx, |input, cx| input.focus(window, cx));
                    }
                }))
        };
        div()
            .h(px(34.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(preset("jj-since", "Since Branch Started", Preset::SinceBranch))
            .child(preset("jj-recent", "Recent Revisions", Preset::Recent))
            .child(preset("jj-custom", "Custom Revset…", Preset::Custom))
            .when(self.preset == Preset::Custom, |bar| {
                bar.child(
                    div()
                        .w(px(260.))
                        .rounded_sm()
                        .border_1()
                        .border_color(if self.revset_error.is_some() {
                            theme::red()
                        } else {
                            theme::surface1()
                        })
                        .child(Input::new(&self.custom).appearance(false)),
                )
            })
            .child(div().flex_1())
            .children(self.busy.map(|busy| {
                div().px_2().text_size(px(12.)).text_color(theme::overlay()).child(busy)
            }))
            .child(button("jj-new", "New").on_click(cx.listener(|this, _, _, cx| {
                this.op("Creating a change…", "New change", cx, |jj| jj.new_change(&[]))
            })))
            .child(button("jj-fetch", "Fetch").on_click(cx.listener(|this, _, _, cx| {
                this.op("Fetching…", "Fetched", cx, |jj| jj.fetch(None, true))
            })))
            .child(button("jj-push", "Push…").on_click(
                cx.listener(|this, _, window, cx| this.open_overlay(Overlay::Push, window, cx)),
            ))
            .child(button("jj-undo", "Undo").on_click(
                cx.listener(|this, _, _, cx| this.op("Undoing…", "Undone", cx, |jj| jj.undo())),
            ))
            .child(div().w(px(1.)).h(px(16.)).mx_1().bg(theme::surface1()))
            .child(
                button("jj-layout", if self.side_by_side { "Unified" } else { "Split" }).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.side_by_side = !this.side_by_side;
                        cx.notify();
                    }),
                ),
            )
            .child(
                button("jj-refresh", "Refresh")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .into_any_element()
    }

    fn render_log(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().id("jj-log").flex_1().overflow_y_scroll().py_1();
        if let Some(error) = &self.revset_error {
            list = list.child(
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(theme::red())
                    .child(error.clone()),
            );
        }
        if self.log.revisions.is_empty() {
            let text = match &self.error {
                Some(error) => error.clone(),
                None => "No revisions".to_owned(),
            };
            list =
                list.child(div().p_3().text_size(px(12.)).text_color(theme::overlay()).child(text));
        }
        let graph = |text: &str| {
            div()
                .flex_none()
                .font_family("Menlo")
                .text_size(px(12.))
                .text_color(theme::subtext())
                .whitespace_nowrap()
                // Spaces at the end of a text run are not laid out; keep the
                // columns of the graph by making them unbreakable.
                .child(text.replace(' ', "\u{a0}"))
        };
        // The graph is as wide as its widest row; pad the others so that
        // what follows lines up.
        let graph_width = self
            .log
            .revisions
            .iter()
            .map(|revision| revision.node_graph_prefix.chars().count())
            .max()
            .unwrap_or(0);
        for revision in &self.log.revisions {
            let change_id = revision.change_id.clone();
            let selected = !self.range_mode && self.selected.as_ref() == Some(&revision.change_id);
            let title = if revision.description.is_empty() {
                if revision.is_empty { "(empty)" } else { "(no description set)" }.to_owned()
            } else {
                revision.description.clone()
            };
            let dim = revision.is_immutable || revision.description.is_empty();
            let mut row = div()
                .id(SharedString::from(format!("rev-{}", revision.change_id)))
                .mx_1()
                .px_2()
                .h(px(22.))
                .flex()
                .items_center()
                .gap_2()
                .rounded_sm()
                .cursor_pointer()
                .text_size(px(12.))
                .when(selected, |row| row.bg(theme::surface1()))
                .hover(|style| style.bg(theme::surface0()))
                .on_click({
                    let change_id = change_id.clone();
                    cx.listener(move |this, _, _, cx| this.select_revision(change_id.clone(), cx))
                })
                // A right-click chooses the revision and offers what can
                // be done with it.
                .on_mouse_down(
                    gpui_kit::MouseButton::Right,
                    cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                        if this.selected.as_deref() != Some(change_id.as_str()) {
                            this.select_revision(change_id.clone(), cx);
                        }
                        this.menu = Some(event.position);
                        cx.notify();
                    }),
                )
                .child(graph(&format!("{:<graph_width$}", revision.node_graph_prefix)))
                .child(
                    div()
                        .flex_none()
                        .font_family("Menlo")
                        .text_color(if revision.is_working_copy {
                            theme::green()
                        } else {
                            theme::blue()
                        })
                        .child(revision.change_id.chars().take(8).collect::<String>()),
                )
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_color(if dim { theme::overlay() } else { theme::text() })
                        .child(title),
                );
            for name in revision.bookmarks.iter().chain(&revision.working_copies) {
                let is_bookmark = revision.bookmarks.contains(name);
                row = row.child(
                    div()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(theme::surface0())
                        .text_size(px(10.))
                        .text_color(if is_bookmark { theme::blue() } else { theme::green() })
                        .child(if is_bookmark { name.clone() } else { format!("{name}@") }),
                );
            }
            row = row.child(
                div()
                    .flex_none()
                    .text_size(px(10.))
                    .text_color(theme::overlay())
                    .child(revision.timestamp.replace(" ago", "")),
            );
            list = list.child(row);
            for line in &revision.trailing_graph_lines {
                list = list
                    .child(div().mx_1().px_2().h(px(16.)).flex().items_center().child(graph(line)));
            }
        }
        list.into_any_element()
    }

    /// The chosen revision: who and what, its description, what can be done to it.
    fn render_detail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let revision = self.selected_revision().filter(|_| !self.range_mode)?;
        let dirty = self.description.read(cx).value().trim_end() != self.loaded_description;
        let locked = revision.is_immutable;
        let action = |id: &'static str, label: &'static str, enabled: bool| {
            button(id, label).when(!enabled, |button| button.text_color(theme::overlay()))
        };
        Some(
            div()
                .flex_none()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .border_t_1()
                .border_color(theme::surface0())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(px(11.))
                        .child(
                            div()
                                .font_family("Menlo")
                                .text_color(theme::blue())
                                .child(revision.change_id.clone()),
                        )
                        .child(div().truncate().child(revision.author.clone()))
                        .child(div().flex_1())
                        .child(
                            div()
                                .font_family("Menlo")
                                .text_color(theme::overlay())
                                .child(revision.commit_id.clone()),
                        ),
                )
                .child(
                    div()
                        .h(px(72.))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .overflow_hidden()
                        .child(
                            Textarea::new(&self.description)
                                .appearance(false)
                                .h(px(72.))
                                .disabled(locked),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(action("jj-edit", "Edit", !locked).on_click(cx.listener(
                            move |this, _, _, cx| {
                                if let Some(id) = this.selected.clone().filter(|_| !locked) {
                                    this.op("Editing…", "Now editing", cx, move |jj| {
                                        jj.edit(&id)
                                    });
                                }
                            },
                        )))
                        .child(action("jj-new-on", "New on Top", true).on_click(cx.listener(
                            |this, _, _, cx| {
                                if let Some(id) = this.selected.clone() {
                                    this.op("Creating a change…", "New change", cx, move |jj| {
                                        jj.new_change(&[id])
                                    });
                                }
                            },
                        )))
                        .child(action("jj-bookmark", "Bookmark…", true).on_click(cx.listener(
                            |this, _, window, cx| this.open_overlay(Overlay::Bookmark, window, cx),
                        )))
                        .child(action("jj-rebase", "Rebase…", !locked).on_click(cx.listener(
                            move |this, _, window, cx| {
                                if !locked {
                                    this.open_overlay(Overlay::Rebase, window, cx)
                                }
                            },
                        )))
                        .child(action("jj-abandon", "Abandon", !locked).on_click(cx.listener(
                            move |this, _, window, cx| {
                                if !locked {
                                    this.confirm_abandon(window, cx)
                                }
                            },
                        )))
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("jj-describe")
                                .px_3()
                                .py_0p5()
                                .rounded_md()
                                .text_size(px(12.))
                                .when(dirty && !locked, |button| {
                                    button
                                        .cursor_pointer()
                                        .bg(theme::blue())
                                        .text_color(theme::text())
                                })
                                .when(!dirty || locked, |button| {
                                    button.bg(theme::surface0()).text_color(theme::overlay())
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if dirty && !locked {
                                        this.save_description(cx)
                                    }
                                }))
                                .child("Save"),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_files(&self, cx: &mut Context<Self>) -> AnyElement {
        let title = match (&self.bounds, self.range_mode) {
            (Some((from, to)), true) => format!("CHANGED IN {from}..{to}"),
            _ => format!("FILES ({})", self.files.len()),
        };
        let mut header = section(title);
        if self.bounds.is_some() && !self.range_mode {
            header = header.child(
                button("jj-range", "Show Whole Range")
                    .on_click(cx.listener(|this, _, _, cx| this.show_range(cx))),
            );
        }
        let mut list = div()
            .id("jj-files")
            .h(px(220.))
            .flex_none()
            .overflow_y_scroll()
            .border_t_1()
            .border_color(theme::surface0())
            .child(header);
        if self.files.is_empty() {
            list = list.child(
                div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("No files"),
            );
        }
        for file in &self.files {
            let (select, open, restore) = (file.path.clone(), file.path.clone(), file.path.clone());
            let selected = self.selected_file.as_ref() == Some(&file.path);
            let can_restore = !self.range_mode;
            list = list.child(
                file_row_marked(
                    format!("jj-file-{}", file.path),
                    &file.path,
                    file.change_type,
                    selected,
                    self.ai.is_marked(&self.worktree.join(&file.path).to_string_lossy()),
                )
                .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                    if event.click_count() > 1 {
                        let full = this.worktree.join(&open);
                        cx.emit(JjViewEvent::OpenFile(full.to_string_lossy().into_owned()));
                        return;
                    }
                    this.selected_file = Some(select.clone());
                    this.load_diff(cx);
                    cx.notify();
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _, window, cx| {
                        if can_restore {
                            this.open_overlay(Overlay::Restore(restore.clone()), window, cx)
                        }
                    }),
                ),
            );
        }
        list.into_any_element()
    }

    /// The menu of the chosen revision, where it was right-clicked.
    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let position = self.menu?;
        let revision = self.selected_revision()?.clone();
        let locked = revision.is_immutable;
        let item = |id: &'static str, label: &'static str, enabled: bool, danger: bool| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .text_color(match (enabled, danger) {
                    (false, _) => theme::overlay(),
                    (true, true) => theme::red(),
                    (true, false) => theme::text(),
                })
                .when(enabled, |item| {
                    item.cursor_pointer().hover(|style| style.bg(theme::surface1()))
                })
                .child(label)
        };
        let (edit_id, new_id, copy_id) =
            (revision.change_id.clone(), revision.change_id.clone(), revision.change_id.clone());
        let list = div()
            .min_w(px(190.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.menu = None;
                cx.notify();
            }))
            .child(item("jj-menu-edit", "Edit", !locked, false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.menu = None;
                    if !locked {
                        let id = edit_id.clone();
                        this.op("Editing…", "Now editing", cx, move |jj| jj.edit(&id));
                    }
                    cx.notify();
                },
            )))
            .child(item("jj-menu-new", "New Change on Top", true, false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.menu = None;
                    let id = new_id.clone();
                    this.op("Creating a change…", "New change", cx, move |jj| {
                        jj.new_change(&[id])
                    });
                },
            )))
            .child(item("jj-menu-bookmark", "Set Bookmark…", true, false).on_click(cx.listener(
                |this, _, window, cx| {
                    this.menu = None;
                    this.open_overlay(Overlay::Bookmark, window, cx);
                },
            )))
            .child(item("jj-menu-rebase", "Rebase onto…", !locked, false).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.menu = None;
                    if !locked {
                        this.open_overlay(Overlay::Rebase, window, cx);
                    }
                    cx.notify();
                },
            )))
            .child(item("jj-menu-copy", "Copy Change ID", true, false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.menu = None;
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_id.clone()));
                    cx.notify();
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("jj-menu-abandon", "Abandon…", !locked, true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.menu = None;
                    if !locked {
                        this.confirm_abandon(window, cx);
                    }
                    cx.notify();
                },
            )));
        Some(
            gpui_kit::deferred(gpui_kit::anchored().position(position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    fn render_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let overlay = self.overlay.clone()?;
        let mut panel = div()
            .id("jj-overlay")
            .absolute()
            .top(px(40.))
            .left(px(self.left_width + 12.))
            .w(px(420.))
            .max_h(px(420.))
            .overflow_y_scroll()
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude();
        let choice = |id: String, label: String, detail: String| {
            div()
                .id(SharedString::from(id))
                .mx_1()
                .px_2()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .rounded_sm()
                .cursor_pointer()
                .text_size(px(12.))
                .hover(|style| style.bg(theme::surface1()))
                .child(
                    div().flex_none().font_family("Menlo").text_color(theme::blue()).child(label),
                )
                .child(div().flex_1().truncate().text_color(theme::subtext()).child(detail))
        };
        match overlay {
            Overlay::Bookmark => {
                panel = panel.child(section("SET A BOOKMARK ON THE CHOSEN REVISION".into())).child(
                    div()
                        .p_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(theme::surface1())
                                .child(Input::new(&self.bookmark_name).appearance(false)),
                        )
                        .child(
                            button("jj-bookmark-set", "Set")
                                .on_click(cx.listener(|this, _, _, cx| this.set_bookmark(cx))),
                        ),
                );
                // The bookmarks there are, to move one here.
                for bookmark in self.bookmarks.iter().filter(|bookmark| bookmark.remote.is_none()) {
                    let name = bookmark.name.clone();
                    panel = panel.child(
                        choice(format!("bm-{name}"), name.clone(), "move here".into()).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.bookmark_name.update(cx, |input, cx| {
                                    input.set_value(name.clone(), window, cx)
                                });
                                this.set_bookmark(cx);
                            }),
                        ),
                    );
                }
            }
            Overlay::Push => {
                panel = panel.child(section("PUSH".into())).child(
                    choice("push-all".into(), "All".into(), "every tracked bookmark".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.op("Pushing…", "Pushed", cx, |jj| jj.push(None, true))
                        })),
                );
                for bookmark in self.bookmarks.iter().filter(|bookmark| bookmark.remote.is_none()) {
                    let name = bookmark.name.clone();
                    panel = panel.child(
                        choice(format!("push-{name}"), name.clone(), "this bookmark".into())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let name = name.clone();
                                let done = format!("Pushed {name}");
                                this.op("Pushing…", done, cx, move |jj| {
                                    jj.push(Some(&name), false)
                                })
                            })),
                    );
                }
            }
            Overlay::Rebase => {
                panel = panel.child(section("REBASE THE CHOSEN REVISION ONTO".into()));
                let source = self.selected.clone().unwrap_or_default();
                for bookmark in &self.bookmarks {
                    let target = match &bookmark.remote {
                        Some(remote) => format!("{}@{remote}", bookmark.name),
                        None => bookmark.name.clone(),
                    };
                    let source = source.clone();
                    panel = panel.child(
                        choice(format!("onto-bm-{target}"), target.clone(), "bookmark".into())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (source, target) = (source.clone(), target.clone());
                                this.op("Rebasing…", "Rebased", cx, move |jj| {
                                    jj.rebase(&source, &target)
                                })
                            })),
                    );
                }
                for revision in self.log.revisions.iter().filter(|r| r.change_id != source) {
                    let (source, target) = (source.clone(), revision.change_id.clone());
                    panel = panel.child(
                        choice(
                            format!("onto-{target}"),
                            revision.change_id.chars().take(8).collect(),
                            revision.description.clone(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let (source, target) = (source.clone(), target.clone());
                            this.op("Rebasing…", "Rebased", cx, move |jj| {
                                jj.rebase(&source, &target)
                            })
                        })),
                    );
                }
            }
            Overlay::Restore(file) => {
                panel = panel.child(section(format!("RESTORE {file} FROM")));
                let target = self.selected.clone().unwrap_or_default();
                for revision in self.log.revisions.iter().filter(|r| r.change_id != target) {
                    let (file, source) = (file.clone(), revision.clone());
                    panel = panel.child(
                        choice(
                            format!("from-{}", revision.change_id),
                            revision.change_id.chars().take(8).collect(),
                            revision.description.clone(),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.confirm_restore(file.clone(), source.clone(), window, cx)
                            },
                        )),
                    );
                }
            }
        }
        Some(panel.into_any_element())
    }
}

impl Render for JjView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_light = theme::is_light();
        if self.theme_light != is_light {
            self.theme_light = is_light;
            if self.diff.is_some() {
                self.load_diff(cx);
            }
        }
        let left = div()
            .w(px(self.left_width))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0())
            .child(self.render_log(cx))
            .children(self.render_detail(cx))
            .child(self.render_files(cx));
        // The edge between the lists and the diff, to drag.
        let dragging = self.width_drag.is_some();
        let edge = div()
            .id("lists-edge")
            .w(px(4.))
            .h_full()
            .flex_none()
            .mx(px(-2.))
            .cursor(gpui_kit::CursorStyle::ResizeLeftRight)
            .hover(|style| style.bg(theme::blue().opacity(0.5)))
            .when(dragging, |edge| edge.bg(theme::blue().opacity(0.5)))
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.width_drag = Some(event.position.x);
                    cx.stop_propagation();
                }),
            );
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .on_mouse_move(cx.listener(|this, event: &gpui_kit::MouseMoveEvent, _, cx| {
                let Some(last) = this.width_drag else {
                    return;
                };
                if event.pressed_button != Some(gpui_kit::MouseButton::Left) {
                    this.width_drag = None;
                    return;
                }
                let moved = f32::from(event.position.x - last);
                this.left_width = (this.left_width + moved).clamp(200., 900.);
                this.width_drag = Some(event.position.x);
                cx.notify();
            }))
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.width_drag.take().is_some() {
                        cx.emit(JjViewEvent::ListWidth(this.left_width));
                        cx.notify();
                    }
                }),
            )
            .child(self.render_toolbar(cx))
            .child(
                // The diff and, when agents did anything to this file,
                // what they did under it.
                div().flex_1().flex().overflow_hidden().child(left).child(edge).child(
                    ai_context_view::column(
                        render_diff(self.diff.as_ref(), self.side_by_side),
                        &self.ai,
                        cx,
                        |view| &mut view.ai,
                        |_, ratio, cx| cx.emit(JjViewEvent::AiPanelRatio(ratio)),
                    ),
                ),
            )
            .children(self.render_overlay(cx))
            .children(self.render_menu(cx))
            .children(self.toast.clone().map(|(text, is_error)| {
                div()
                    .id("jj-toast")
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .max_w(px(480.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(if is_error { theme::red() } else { theme::surface1() })
                    .bg(theme::surface0())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toast = None;
                        cx.notify();
                    }))
                    .child(text)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui_kit::test]
    fn revisions_are_browsed_described_and_abandoned(cx: &mut gpui_kit::TestAppContext) {
        let resolver = tempest_core::config::PathResolver::default();
        if resolver.resolve("jj", None).is_err() {
            eprintln!("skipped: jj is not installed");
            return;
        }
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let jj = |args: &[&str]| {
            let done = std::process::Command::new("jj")
                .args(args)
                .current_dir(&root)
                .env("JJ_USER", "Tester")
                .env("JJ_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).into_owned()
        };
        jj(&["git", "init", "--colocate"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        jj(&["describe", "-m", "First change\n\nWith a body."]);
        jj(&["new"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();

        let tool = Tool::new("jj", None, resolver);
        let (view, cx) =
            cx.add_window_view(|window, cx| JjView::new(root.clone(), tool, None, window, cx));
        cx.run_until_parked();

        // There is no trunk here, so the default range is the whole history.
        view.update(cx, |view, cx| view.set_custom_revset("all()".into(), cx));
        cx.run_until_parked();
        let (first, current) = view.read_with(cx, |view, _| {
            assert_eq!(view.log.revisions.len(), 3, "two changes and the root");
            assert!(!view.range_mode);
            // The working copy is chosen to start with, and its files are listed.
            let current = view.selected_revision().unwrap().clone();
            assert!(current.is_working_copy);
            assert_eq!(view.files.len(), 1);
            let first = view.log.revisions.iter().find(|r| r.description == "First change");
            (first.unwrap().change_id.clone(), current.change_id)
        });

        // Choosing a file shows what the revision did to it.
        view.update(cx, |view, cx| {
            view.selected_file = Some("a.txt".into());
            view.load_diff(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap();
            assert_eq!((shown.path.as_str(), shown.added, shown.removed), ("a.txt", 1, 0));
        });

        // Choosing a revision loads its whole description, which can be saved.
        view.update(cx, |view, cx| view.select_revision(first.clone(), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.description.read(cx).value().as_ref(), "First change\n\nWith a body.");
            assert_eq!(view.selected_file, None);
        });
        view.update_in(cx, |view, window, cx| {
            view.description.update(cx, |input, cx| input.set_value("Reworded", window, cx));
            view.save_description(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.revision(&first).unwrap().description, "Reworded");
            assert_eq!(view.toast, Some(("Description saved".into(), false)));
        });

        // A bookmark, set from the name that was typed.
        view.update_in(cx, |view, window, cx| {
            view.bookmark_name.update(cx, |input, cx| input.set_value("feature", window, cx));
            view.set_bookmark(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.revision(&first).unwrap().bookmarks, ["feature"]);
            assert_eq!(view.bookmarks.len(), 1);
        });

        // A range revset shows everything it changed until a revision is chosen.
        view.update(cx, |view, cx| view.set_custom_revset(format!("{first}..@"), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.range_mode);
            assert_eq!(view.selected, None);
            assert_eq!(view.files.len(), 1);
            assert_eq!(view.log.revisions.len(), 1);
        });
        view.update(cx, |view, cx| view.select_revision(current.clone(), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(!view.range_mode));
        view.update(cx, |view, cx| view.show_range(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.range_mode && view.files.len() == 1));

        // A revset jj rejects leaves the log as it was, with the error shown.
        view.update(cx, |view, cx| view.set_custom_revset("not a revset(".into(), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.revset_error.is_some());
            assert_eq!(view.log.revisions.len(), 1);
        });

        // Undo takes back the last thing done: the bookmark.
        view.update(cx, |view, cx| view.set_custom_revset("all()".into(), cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.op("Undoing…", "Undone", cx, |jj| jj.undo()));
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.bookmarks.is_empty()));
    }
}
