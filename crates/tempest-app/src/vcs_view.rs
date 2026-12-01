//! The Git view: what has changed in a workspace, with the diff of the
//! file that is chosen, staging and committing on the left, and the
//! branch operations across the top.
//!
//! Every git command runs on a background executor; the view only shows
//! what came back.

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, Hsla, MouseButton, PromptLevel, SharedString,
    Window, div, px, uniform_list,
};
use tempest_core::diff::{self, Row, RowKind};
use tempest_core::pane::DiffScope;
use tempest_core::vcs::Tool;
use tempest_core::vcs::git_changes::{
    BranchList, ChangeType, CommitEntry, FileDiff, GitChanges, ScopedFile, Status,
};

use crate::ai_context_view::{self, AiContext, History};
use crate::theme;

const LEFT_WIDTH: f32 = 300.;
const ROW_HEIGHT: f32 = 18.;
const TOAST_TIME: Duration = Duration::from_secs(4);

pub enum GitViewEvent {
    /// Open this file (an absolute path) in the editor.
    OpenFile(String),
    /// The lists were dragged to this width, to be remembered.
    ListWidth(f32),
    /// The AI Context panel was dragged to this share of the height.
    AiPanelRatio(f32),
}

/// A branch operation that needs a branch chosen first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchOp {
    Merge,
    Rebase,
}

pub(crate) struct ShownDiff {
    pub path: String,
    rows: Rc<Vec<Row>>,
    pairs: Rc<Vec<(Option<Row>, Option<Row>)>>,
    pub added: usize,
    pub removed: usize,
    /// Neither side could be read as text, or both are empty.
    empty: bool,
    colours: Rc<Colours>,
}

/// A diff laid out off the main thread, ready to be shown.
pub(crate) struct DiffParts {
    path: String,
    rows: Vec<Row>,
    pairs: Vec<(Option<Row>, Option<Row>)>,
    empty: bool,
    colours: Colours,
}

/// The syntax colours of one line: stretches of its shown text.
type LineColours = Vec<(Range<usize>, Hsla)>;

/// The syntax colours of both sides of a diff, line by line.
#[derive(Default)]
pub(crate) struct Colours {
    old: Vec<LineColours>,
    new: Vec<LineColours>,
}

impl Colours {
    /// The colours of a row's text: a removed line is the old side's.
    fn of(&self, row: &Row) -> Option<&LineColours> {
        let (side, line) = match row.kind {
            RowKind::Removed => (&self.old, row.old_line?),
            _ => (&self.new, row.new_line?),
        };
        side.get(line.checked_sub(1)?)
    }
}

/// Files longer than this are shown without syntax colours.
const MAX_COLOURED_BYTES: usize = 400_000;

/// Colour a file's text by its syntax, line by line. The offsets are into
/// each line as it is shown, with tabs widened.
pub(crate) fn colour_lines(path: &str, text: &str) -> Vec<LineColours> {
    use gpui_kit::component::highlighter::{HighlightTheme, SyntaxHighlighter};
    let language = crate::editor_view::highlighter_language(path);
    if language == "text" || text.is_empty() || text.len() > MAX_COLOURED_BYTES {
        return Vec::new();
    }
    let text = shown_text(text);
    let rope = gpui_kit::component::Rope::from_str(&text);
    let mut highlighter = SyntaxHighlighter::new(language);
    highlighter.update(None, &rope, None);
    let theme = HighlightTheme::default_dark();
    let mut styles = highlighter
        .styles(&(0..text.len()), &*theme)
        .into_iter()
        .filter_map(|(range, style)| Some((range, style.color?)))
        .peekable();
    let mut lines = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        let end = start + line.len();
        let mut colours = LineColours::new();
        while let Some((range, colour)) = styles.peek().cloned() {
            if range.start >= end {
                break;
            }
            let (from, to) = (range.start.max(start) - start, range.end.min(end) - start);
            if from < to && line.is_char_boundary(from) && line.is_char_boundary(to) {
                colours.push((from..to, colour));
            }
            // A stretch that runs past this line goes on colouring the next.
            if range.end > end {
                break;
            }
            styles.next();
        }
        lines.push(colours);
        start = end + 1;
    }
    lines
}

/// Lay out the two sides of a file. This is the slow part; run it in the background.
pub(crate) fn lay_out(sides: FileDiff) -> DiffParts {
    let rows = diff::unified(&sides.original_content, &sides.modified_content, diff::CONTEXT);
    let pairs = diff::side_by_side(&rows);
    let empty = sides.original_content.is_empty() && sides.modified_content.is_empty();
    let colours = Colours {
        old: colour_lines(&sides.file_path, &sides.original_content),
        new: colour_lines(&sides.file_path, &sides.modified_content),
    };
    DiffParts { path: sides.file_path, rows, pairs, empty, colours }
}

impl From<DiffParts> for ShownDiff {
    fn from(parts: DiffParts) -> Self {
        let (added, removed) = diff::totals(&parts.rows);
        Self {
            path: parts.path,
            rows: Rc::new(parts.rows),
            pairs: Rc::new(parts.pairs),
            added,
            removed,
            empty: parts.empty,
            colours: Rc::new(parts.colours),
        }
    }
}

pub struct GitView {
    workspace: PathBuf,
    tool: Tool,
    scope: DiffScope,
    status: Option<Status>,
    error: Option<String>,
    loading: bool,
    /// The chosen working change: its path, and whether it is the staged one.
    selected: Option<(String, bool)>,
    commits: Vec<CommitEntry>,
    commit: Option<String>,
    scoped: Vec<ScopedFile>,
    summary: String,
    scoped_selected: Option<String>,
    diff: Option<ShownDiff>,
    side_by_side: bool,
    message: Entity<TextareaState>,
    amend: bool,
    /// What is running, for the toolbar to say so.
    busy: Option<&'static str>,
    toast: Option<(String, bool)>,
    toast_count: u64,
    picker: Option<(BranchOp, BranchList)>,
    /// Counts diff requests, so an answer to an older one is ignored.
    diff_request: u64,
    /// How wide the lists are, and where a drag of their edge last was.
    left_width: f32,
    width_drag: Option<gpui_kit::Pixels>,
    status_request: u64,
    /// The menu of a changed file: where, which file, and whether staged.
    file_menu: Option<(gpui_kit::Point<gpui_kit::Pixels>, String, bool)>,
    ai: AiContext,
}

impl EventEmitter<GitViewEvent> for GitView {}

fn change_mark(change: ChangeType) -> (&'static str, Hsla) {
    match change {
        ChangeType::Added => ("A", theme::green()),
        ChangeType::Deleted => ("D", theme::red()),
        ChangeType::Modified => ("M", theme::blue()),
        ChangeType::Renamed => ("R", theme::blue()),
        ChangeType::Copied => ("C", theme::blue()),
        ChangeType::Untracked => ("?", theme::green()),
    }
}

/// A path as a file name and the directory it is in.
fn split_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, name)) => (name, dir),
        None => (path, ""),
    }
}

/// Tabs take no fixed width in a text run; show them as spaces.
fn shown_text(text: &str) -> String {
    text.replace('\t', "    ")
}

impl GitView {
    pub fn new(
        workspace: PathBuf,
        tool: Tool,
        history: Option<History>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let message = cx.new(|cx| TextareaState::new(window, cx).placeholder("Commit message"));
        let mut view = Self {
            workspace,
            tool,
            scope: DiffScope::CurrentChange,
            status: None,
            error: None,
            loading: false,
            selected: None,
            commits: Vec::new(),
            commit: None,
            scoped: Vec::new(),
            summary: String::new(),
            scoped_selected: None,
            diff: None,
            side_by_side: false,
            message,
            amend: false,
            busy: None,
            toast: None,
            toast_count: 0,
            picker: None,
            diff_request: 0,
            left_width: LEFT_WIDTH,
            width_drag: None,
            status_request: 0,
            file_menu: None,
            ai: AiContext::new(history),
        };
        // Development aids, for screenshots: TEMPEST_VCS_SELECT=path chooses
        // a changed file, TEMPEST_VCS_SPLIT=1 shows the diff in two columns,
        // TEMPEST_VCS_SCOPE=commit|trunk starts in another scope.
        if let Ok(path) = std::env::var("TEMPEST_VCS_SELECT") {
            view.selected = Some((path.clone(), false));
            view.scoped_selected = Some(path);
        }
        // TEMPEST_VCS_COMMIT=hash chooses the commit the Commit scope shows.
        view.commit = std::env::var("TEMPEST_VCS_COMMIT").ok();
        view.side_by_side = std::env::var_os("TEMPEST_VCS_SPLIT").is_some();
        view.scope = match std::env::var("TEMPEST_VCS_SCOPE").as_deref() {
            Ok("commit") => DiffScope::SingleCommit,
            Ok("trunk") => DiffScope::SinceTrunk,
            _ => DiffScope::CurrentChange,
        };
        view.refresh(cx);
        view
    }

    /// Run git off the main thread and come back with what it said.
    fn run<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&GitChanges) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let (tool, workspace) = (self.tool.clone(), self.workspace.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { work(&GitChanges::new(&tool, &workspace)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Take up a width for the lists remembered from before.
    pub fn set_list_width(&mut self, width: f32) {
        self.left_width = width.clamp(200., 900.);
    }

    /// Take up the AI Context panel's share of the height from before.
    pub fn set_ai_panel_ratio(&mut self, ratio: f32) {
        self.ai.set_ratio(ratio);
    }

    /// Whether an agent changed a listed file, for its marker.
    fn agent_changed(&self, path: &str) -> bool {
        self.ai.is_marked(&self.workspace.join(path).to_string_lossy())
    }

    /// Find out which of the listed files agents changed.
    fn mark_files(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<&String> = match self.scope {
            DiffScope::CurrentChange => {
                self.status.iter().flat_map(|status| &status.files).map(|f| &f.path).collect()
            }
            _ => self.scoped.iter().map(|file| &file.path).collect(),
        };
        let files = paths
            .into_iter()
            .map(|path| self.workspace.join(path).to_string_lossy().into_owned())
            .collect();
        let workspace = self.workspace.to_string_lossy().into_owned();
        ai_context_view::mark(self, cx, |view| &mut view.ai, files, workspace);
    }

    /// Read everything the current scope shows again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.ai.stale();
        // Several may be on their way at once, and need not come back in
        // the order they left: only the last asked for is shown.
        self.status_request += 1;
        let request = self.status_request;
        self.run(
            cx,
            |git| git.status(),
            move |this, status, cx| {
                if this.status_request != request {
                    return;
                }
                this.loading = false;
                match status {
                    Ok(status) => {
                        // A change that is gone cannot stay chosen.
                        let still = this.selected.as_ref().is_some_and(|(path, staged)| {
                            status.files.iter().any(|f| &f.path == path && f.staged == *staged)
                        });
                        if !still && this.scope == DiffScope::CurrentChange {
                            this.selected = None;
                            this.diff = None;
                        }
                        this.status = Some(status);
                        this.error = None;
                    }
                    Err(error) => this.error = Some(error.0),
                }
                if this.scope == DiffScope::CurrentChange {
                    this.mark_files(cx);
                    this.load_diff(cx);
                }
            },
        );
        match self.scope {
            DiffScope::CurrentChange => {}
            DiffScope::SinceTrunk => self.load_scoped(cx),
            DiffScope::SingleCommit => self.load_commits(cx),
        }
        cx.notify();
    }

    fn set_scope(&mut self, scope: DiffScope, cx: &mut Context<Self>) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        self.selected = None;
        self.scoped_selected = None;
        self.scoped.clear();
        self.summary.clear();
        self.diff = None;
        self.diff_request += 1;
        if scope != DiffScope::SingleCommit {
            self.commit = None;
        }
        self.refresh(cx);
    }

    fn load_commits(&mut self, cx: &mut Context<Self>) {
        self.run(
            cx,
            |git| git.recent_commits(50),
            |this, commits, cx| {
                // The view has been turned to something else meanwhile.
                if this.scope != DiffScope::SingleCommit {
                    return;
                }
                this.commits = commits.map(|(commits, _)| commits).unwrap_or_default();
                // Start on the newest commit.
                let known = this
                    .commit
                    .as_ref()
                    .is_some_and(|hash| this.commits.iter().any(|commit| &commit.hash == hash));
                if !known {
                    this.commit = this.commits.first().map(|commit| commit.hash.clone());
                }
                this.load_scoped(cx);
            },
        );
    }

    fn load_scoped(&mut self, cx: &mut Context<Self>) {
        let (scope, commit) = (self.scope, self.commit.clone());
        if scope == DiffScope::SingleCommit && commit.is_none() {
            return;
        }
        self.run(
            cx,
            move |git| (git.scoped_files(scope, commit.as_deref()), commit),
            move |this, (files, commit), cx| {
                // The scope or commit moved on while git ran.
                if this.scope != scope
                    || (scope == DiffScope::SingleCommit && this.commit != commit)
                {
                    return;
                }
                match files {
                    Ok((files, summary)) => {
                        let still = this
                            .scoped_selected
                            .as_ref()
                            .is_some_and(|path| files.iter().any(|file| &file.path == path));
                        if !still {
                            this.scoped_selected = None;
                            this.diff = None;
                        }
                        this.scoped = files;
                        this.summary = summary;
                    }
                    Err(_) => {
                        this.scoped.clear();
                        this.summary = "Error loading files".into();
                    }
                }
                this.mark_files(cx);
                this.load_diff(cx);
            },
        );
    }

    /// Fetch the two sides of the chosen file and lay the diff out.
    fn load_diff(&mut self, cx: &mut Context<Self>) {
        self.diff_request += 1;
        let request = self.diff_request;
        let (scope, commit) = (self.scope, self.commit.clone());
        let target = match scope {
            DiffScope::CurrentChange => self.selected.clone(),
            _ => self.scoped_selected.clone().map(|path| (path, false)),
        };
        // What agents did to the file is shown under its diff.
        let file = target
            .as_ref()
            .map(|(path, _)| self.workspace.join(path).to_string_lossy().into_owned());
        let workspace = self.workspace.to_string_lossy().into_owned();
        ai_context_view::load(self, cx, |view| &mut view.ai, file, workspace);
        let Some((path, staged)) = target else {
            self.diff = None;
            return;
        };
        self.run(
            cx,
            move |git| {
                lay_out(match scope {
                    DiffScope::CurrentChange => git.file_diff(&path, staged),
                    _ => git.scoped_file_diff(scope, &path, commit.as_deref()),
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

    /// Change the index, then show the result.
    fn index_op(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&GitChanges) -> Result<(), tempest_core::vcs::VcsError> + Send + 'static,
    ) {
        self.run(cx, work, |this, result, cx| {
            if let Err(error) = result {
                this.show_toast(error.0, true, cx);
            }
            this.refresh(cx);
        });
    }

    fn toggle_staged(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        // Follow the file to the other list.
        if self.selected.as_ref() == Some(&(path.clone(), staged)) {
            self.selected = Some((path.clone(), !staged));
        }
        self.index_op(
            cx,
            move |git| {
                if staged { git.unstage(&[path]) } else { git.stage(&[path]) }
            },
        );
    }

    /// The menu of a changed file, where it was right-clicked.
    fn render_file_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (position, path, staged) = self.file_menu.clone()?;
        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let (open, toggle, copy, revert) = (path.clone(), path.clone(), path.clone(), path);
        let list = div()
            .min_w(px(180.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.file_menu = None;
                cx.notify();
            }))
            .child(item("git-menu-open", "Open File", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.file_menu = None;
                    let full = this.workspace.join(&open);
                    cx.emit(GitViewEvent::OpenFile(full.to_string_lossy().into_owned()));
                    cx.notify();
                },
            )))
            .child(
                item("git-menu-stage", if staged { "Unstage" } else { "Stage" }, false).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.file_menu = None;
                        this.toggle_staged(toggle.clone(), staged, cx);
                    }),
                ),
            )
            .child(item("git-menu-copy", "Copy Path", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.file_menu = None;
                    let full = this.workspace.join(&copy);
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                        full.to_string_lossy().into_owned(),
                    ));
                    cx.notify();
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("git-menu-revert", "Revert…", true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.file_menu = None;
                    this.confirm_revert(revert.clone(), window, cx);
                },
            )));
        Some(
            gpui_kit::deferred(gpui_kit::anchored().position(position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    fn confirm_revert(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Revert “{path}”?"),
            Some("Its changes will be discarded. This cannot be undone."),
            &["Revert", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let reverted = path.clone();
                this.run(
                    cx,
                    move |git| git.revert(&[path]),
                    move |this, result, cx| {
                        match result {
                            Ok(()) => this.show_toast(format!("Reverted {reverted}"), false, cx),
                            Err(error) => this.show_toast(error.0, true, cx),
                        }
                        this.refresh(cx);
                    },
                );
            });
        })
        .detach();
    }

    fn commit(&mut self, push: bool, window: &mut Window, cx: &mut Context<Self>) {
        let message = self.message.read(cx).value().trim().to_owned();
        if message.is_empty() || self.busy.is_some() {
            return;
        }
        let amend = self.amend;
        self.busy = Some(if push { "Committing and pushing…" } else { "Committing…" });
        let input = self.message.clone();
        let window = window.window_handle();
        self.run(
            cx,
            move |git| {
                let hash = git.commit(&message, amend)?;
                let pushed = push.then(|| git.push());
                Ok::<_, String>((hash, pushed))
            },
            move |this, result, cx| {
                this.busy = None;
                match result {
                    Ok((hash, pushed)) => {
                        this.amend = false;
                        let _ = window.update(cx, |_, window, cx| {
                            input.update(cx, |input, cx| input.set_value("", window, cx));
                        });
                        match pushed {
                            Some(Err(error)) => this.show_toast(
                                format!("Committed but push failed: {error}"),
                                true,
                                cx,
                            ),
                            Some(Ok(_)) => this.show_toast("Committed and pushed", false, cx),
                            None => this.show_toast(
                                format!("Committed {}", hash.unwrap_or_default()),
                                false,
                                cx,
                            ),
                        }
                    }
                    Err(error) => this.show_toast(error, true, cx),
                }
                this.refresh(cx);
            },
        );
        cx.notify();
    }

    /// Run a branch operation and report what git said.
    fn branch_op(
        &mut self,
        label: &'static str,
        done: &'static str,
        cx: &mut Context<Self>,
        work: impl FnOnce(&GitChanges) -> Result<String, String> + Send + 'static,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(label);
        self.picker = None;
        self.run(cx, work, move |this, result, cx| {
            this.busy = None;
            match result {
                Ok(_) => this.show_toast(done, false, cx),
                Err(error) => this.show_toast(error, true, cx),
            }
            this.refresh(cx);
        });
        cx.notify();
    }

    fn open_picker(&mut self, op: BranchOp, cx: &mut Context<Self>) {
        if self.picker.as_ref().is_some_and(|(open, _)| *open == op) {
            self.picker = None;
            cx.notify();
            return;
        }
        self.run(
            cx,
            |git| git.branches(),
            move |this, branches, cx| match branches {
                Ok(branches) => this.picker = Some((op, branches)),
                Err(error) => this.show_toast(error.0, true, cx),
            },
        );
    }

    // --- Rendering ---

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let scope = |id: &'static str, label: &'static str, scope: DiffScope| {
            let on = self.scope == scope;
            button(id, label)
                .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                .on_click(cx.listener(move |this, _, _, cx| this.set_scope(scope, cx)))
        };
        let branch = self.status.as_ref().map(|status| {
            let mut text = status.branch.clone();
            if status.ahead > 0 {
                text.push_str(&format!("  ↑{}", status.ahead));
            }
            if status.behind > 0 {
                text.push_str(&format!("  ↓{}", status.behind));
            }
            text
        });
        div()
            .h(px(34.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(scope("scope-current", "Working Changes", DiffScope::CurrentChange))
            .child(scope("scope-trunk", "Since Trunk", DiffScope::SinceTrunk))
            .child(scope("scope-commit", "Commit", DiffScope::SingleCommit))
            .child(div().w(px(1.)).h(px(16.)).mx_1().bg(theme::surface1()))
            .children(branch.map(|branch| {
                div().px_1().text_size(px(12.)).text_color(theme::text()).child(branch)
            }))
            .child(div().flex_1())
            .children(self.busy.map(|busy| {
                div().px_2().text_size(px(12.)).text_color(theme::overlay()).child(busy)
            }))
            .child(button("git-fetch", "Fetch").on_click(cx.listener(|this, _, _, cx| {
                this.branch_op("Fetching…", "Fetched", cx, |git| git.fetch_all())
            })))
            .child(button("git-pull", "Pull").on_click(cx.listener(|this, _, _, cx| {
                this.branch_op("Pulling…", "Pulled", cx, |git| git.pull())
            })))
            .child(button("git-push", "Push").on_click(cx.listener(|this, _, _, cx| {
                this.branch_op("Pushing…", "Pushed", cx, |git| git.push())
            })))
            .child(
                button("git-merge", "Merge…")
                    .on_click(cx.listener(|this, _, _, cx| this.open_picker(BranchOp::Merge, cx))),
            )
            .child(
                button("git-rebase", "Rebase…")
                    .on_click(cx.listener(|this, _, _, cx| this.open_picker(BranchOp::Rebase, cx))),
            )
            .child(div().w(px(1.)).h(px(16.)).mx_1().bg(theme::surface1()))
            .child(
                button("diff-layout", if self.side_by_side { "Unified" } else { "Split" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.side_by_side = !this.side_by_side;
                        cx.notify();
                    })),
            )
            .child(
                button("git-refresh", "Refresh")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .into_any_element()
    }

    fn render_working_files(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().id("git-files").flex_1().overflow_y_scroll();
        let Some(status) = &self.status else {
            let text = match &self.error {
                Some(error) => error.clone(),
                None => "Loading…".to_owned(),
            };
            return list
                .child(div().p_3().text_size(px(12.)).text_color(theme::overlay()).child(text))
                .into_any_element();
        };
        if status.files.is_empty() {
            list = list.child(
                div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("No changes"),
            );
        }
        for staged in [true, false] {
            let files: Vec<_> = status.files.iter().filter(|file| file.staged == staged).collect();
            if files.is_empty() {
                continue;
            }
            let title = format!("{} ({})", if staged { "STAGED" } else { "CHANGES" }, files.len());
            let all = button(
                if staged { "unstage-all" } else { "stage-all" },
                if staged { "Unstage All" } else { "Stage All" },
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.index_op(
                    cx,
                    move |git| if staged { git.unstage_all() } else { git.stage_all() },
                )
            }));
            list = list.child(section(title).child(all));
            for file in files {
                let selected = self.selected.as_ref() == Some(&(file.path.clone(), staged));
                let id = format!("{}-{}", if staged { "staged" } else { "change" }, file.path);
                let (select, toggle, revert, open) =
                    (file.path.clone(), file.path.clone(), file.path.clone(), file.path.clone());
                list = list.child(
                    file_row_marked(
                        id.clone(),
                        &file.path,
                        file.change_type,
                        selected,
                        self.agent_changed(&file.path),
                    )
                    .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                        if event.click_count() > 1 {
                            let full = this.workspace.join(&open);
                            cx.emit(GitViewEvent::OpenFile(full.to_string_lossy().into_owned()));
                            return;
                        }
                        this.selected = Some((select.clone(), staged));
                        this.load_diff(cx);
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            this.file_menu = Some((event.position, revert.clone(), staged));
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("toggle-{id}")))
                            .w(px(18.))
                            .flex_none()
                            .text_center()
                            .rounded_sm()
                            .text_color(theme::subtext())
                            .hover(|style| style.bg(theme::surface1()).text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_staged(toggle.clone(), staged, cx)
                            }))
                            .child(if staged { "−" } else { "+" }),
                    ),
                );
            }
        }
        list.into_any_element()
    }

    fn render_commit_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let has_staged =
            self.status.as_ref().is_some_and(|status| status.files.iter().any(|file| file.staged));
        let has_message = !self.message.read(cx).value().trim().is_empty();
        let ready = has_message && (has_staged || self.amend) && self.busy.is_none();
        let action = |id: &'static str, label: &'static str, push: bool| {
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .text_size(px(12.))
                .when(ready, |button| {
                    button
                        .cursor_pointer()
                        .bg(if push { theme::surface1() } else { theme::blue() })
                        .text_color(theme::text())
                })
                .when(!ready, |button| button.bg(theme::surface0()).text_color(theme::overlay()))
                .child(label)
        };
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
                    .h(px(96.))
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .overflow_hidden()
                    .child(Textarea::new(&self.message).appearance(false).h(px(96.))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("amend")
                            .flex()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(if self.amend { theme::text() } else { theme::subtext() })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.amend = !this.amend;
                                cx.notify();
                            }))
                            .child(check_box(self.amend))
                            .child("Amend"),
                    )
                    .child(div().flex_1())
                    .child(action("commit", "Commit", false).on_click(
                        cx.listener(|this, _, window, cx| this.commit(false, window, cx)),
                    ))
                    .child(action("commit-push", "Commit & Push", true).on_click(
                        cx.listener(|this, _, window, cx| this.commit(true, window, cx)),
                    )),
            )
            .into_any_element()
    }

    fn render_scoped(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut column = div().flex_1().flex().flex_col().overflow_hidden();
        if self.scope == DiffScope::SingleCommit {
            let mut commits = div()
                .id("git-commits")
                .h(px(220.))
                .flex_none()
                .overflow_y_scroll()
                .border_b_1()
                .border_color(theme::surface0());
            if self.commits.is_empty() {
                commits = commits.child(
                    div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("No commits"),
                );
            }
            for commit in &self.commits {
                let hash = commit.hash.clone();
                let selected = self.commit.as_ref() == Some(&commit.hash);
                commits = commits.child(
                    div()
                        .id(SharedString::from(format!("commit-{}", commit.hash)))
                        .mx_1()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_size(px(12.))
                        .when(selected, |row| row.bg(theme::surface1()))
                        .hover(|style| style.bg(theme::surface0()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.commit = Some(hash.clone());
                            this.scoped_selected = None;
                            this.diff = None;
                            this.load_scoped(cx);
                            cx.notify();
                        }))
                        .child(div().truncate().child(commit.message.clone()))
                        .child(
                            div().truncate().text_size(px(11.)).text_color(theme::overlay()).child(
                                format!("{} · {} · {}", commit.hash, commit.author, commit.date),
                            ),
                        ),
                );
            }
            column = column.child(commits);
        }
        let mut files = div().id("git-scoped-files").flex_1().overflow_y_scroll();
        files = files.child(section(self.summary.clone()));
        if self.scoped.is_empty() {
            files = files.child(
                div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("No files"),
            );
        }
        for file in &self.scoped {
            let path = file.path.clone();
            let selected = self.scoped_selected.as_ref() == Some(&file.path);
            files = files.child(
                file_row_marked(
                    format!("scoped-{}", file.path),
                    &file.path,
                    file.change_type,
                    selected,
                    self.agent_changed(&file.path),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scoped_selected = Some(path.clone());
                    this.load_diff(cx);
                    cx.notify();
                })),
            );
        }
        column.child(files).into_any_element()
    }

    fn render_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (op, branches) = self.picker.as_ref()?;
        let op = *op;
        let title = match op {
            BranchOp::Merge => "Merge into the current branch",
            BranchOp::Rebase => "Rebase the current branch onto",
        };
        let mut list = div()
            .id("branch-picker")
            .absolute()
            .top(px(36.))
            .right(px(120.))
            .w(px(320.))
            .max_h(px(360.))
            .overflow_y_scroll()
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .child(section(title.to_uppercase()));
        for branch in branches.branches.iter().filter(|branch| !branch.is_current) {
            let name = branch.name.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("pick-{}", branch.name)))
                    .mx_1()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(if branch.is_remote { theme::subtext() } else { theme::text() })
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let name = name.clone();
                        match op {
                            BranchOp::Merge => {
                                this.branch_op("Merging…", "Merged", cx, move |git| {
                                    git.merge(&name)
                                })
                            }
                            BranchOp::Rebase => {
                                this.branch_op("Rebasing…", "Rebased", cx, move |git| {
                                    git.rebase_onto(&name)
                                })
                            }
                        }
                    }))
                    .child(branch.name.clone()),
            );
        }
        Some(list.into_any_element())
    }
}

pub(crate) fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    // Shaped as the small outlined buttons of the workspace toolbar are.
    div()
        .id(id.into())
        .h(px(22.))
        .px_2()
        .flex_none()
        .flex()
        .items_center()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(theme::subtext1())
        .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
        .active(|style| style.bg(theme::surface1()))
        .child(label.into())
}

/// A check box as drawn beside an on-or-off choice: filled and ticked when on.
pub(crate) fn check_box(on: bool) -> gpui_kit::Div {
    use gpui_kit::component::Sizable as _;
    div()
        .size(px(14.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(if on { theme::blue() } else { theme::overlay() })
        .when(on, |square| {
            square.bg(theme::blue()).text_color(theme::crust()).child(
                gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Check)
                    .with_size(px(11.)),
            )
        })
}

pub(crate) fn section(title: String) -> gpui_kit::Div {
    div()
        .px_3()
        .pt_2()
        .pb_1()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.))
        .text_color(theme::overlay())
        .child(title)
}

/// One file in a list: its change, its name, and the directory it is in.
pub(crate) fn file_row(
    id: String,
    path: &str,
    change: ChangeType,
    selected: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    file_row_marked(id, path, change, selected, false)
}

/// The same, with the marker of a file an agent changed.
pub(crate) fn file_row_marked(
    id: String,
    path: &str,
    change: ChangeType,
    selected: bool,
    ai: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (name, dir) = split_path(path);
    let (mark, color) = change_mark(change);
    div()
        .id(SharedString::from(id))
        .mx_1()
        .px_2()
        .h(px(24.))
        .flex()
        .items_center()
        .gap_2()
        .rounded_sm()
        .cursor_pointer()
        .text_size(px(12.))
        .when(selected, |row| row.bg(theme::surface1()))
        .hover(|style| style.bg(theme::surface0()))
        .child(div().w(px(10.)).flex_none().text_color(color).child(mark))
        .child(div().flex_none().max_w(px(180.)).truncate().child(name.to_owned()))
        .when(ai, |row| row.child(ai_context_view::marker()))
        .child(
            div()
                .flex_1()
                .truncate()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(dir.to_owned()),
        )
}

/// The diff viewer: a header, then the rows in one column or two.
pub(crate) fn render_diff(shown: Option<&ShownDiff>, side_by_side: bool) -> AnyElement {
    let message = |text: &'static str| {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.))
            .text_color(theme::overlay())
            .child(text)
            .into_any_element()
    };
    let Some(shown) = shown else {
        return message("Select a file to see its changes");
    };
    let header = div()
        .h(px(28.))
        .flex_none()
        .px_3()
        .flex()
        .items_center()
        .gap_3()
        .border_b_1()
        .border_color(theme::surface0())
        .text_size(px(12.))
        .child(div().truncate().child(shown.path.clone()))
        .child(div().text_color(theme::green()).child(format!("+{}", shown.added)))
        .child(div().text_color(theme::red()).child(format!("−{}", shown.removed)));
    let body: AnyElement = if shown.rows.is_empty() {
        message(if shown.empty { "Nothing to show for this file" } else { "No differences" })
    } else if side_by_side {
        let (pairs, colours) = (shown.pairs.clone(), shown.colours.clone());
        uniform_list("diff-split", pairs.len(), move |range, _, _| {
            range.map(|index| split_row(&pairs[index], &colours)).collect::<Vec<_>>()
        })
        .size_full()
        .into_any_element()
    } else {
        let (rows, colours) = (shown.rows.clone(), shown.colours.clone());
        uniform_list("diff-unified", rows.len(), move |range, _, _| {
            range.map(|index| unified_row(&rows[index], Some(&colours))).collect::<Vec<_>>()
        })
        .size_full()
        .into_any_element()
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(div().flex_1().overflow_hidden().font_family("Menlo").child(body))
        .into_any_element()
}

fn line_number(line: Option<usize>) -> gpui_kit::Div {
    div()
        .w(px(44.))
        .flex_none()
        .pr_2()
        .text_right()
        .text_color(theme::overlay())
        .child(line.map(|line| line.to_string()).unwrap_or_default())
}

fn row_colors(kind: RowKind) -> (Option<Hsla>, &'static str) {
    match kind {
        RowKind::Added => (Some(theme::green().opacity(0.16)), "+"),
        RowKind::Removed => (Some(theme::red().opacity(0.16)), "−"),
        RowKind::Context => (None, " "),
        RowKind::Gap => (Some(theme::surface0()), ""),
    }
}

/// A row's text, in its syntax colours when they are known.
fn row_text(row: &Row, colours: Option<&Colours>) -> gpui_kit::StyledText {
    let text = shown_text(&row.text);
    let runs: Vec<(Range<usize>, gpui_kit::HighlightStyle)> = colours
        .and_then(|colours| colours.of(row))
        .into_iter()
        .flatten()
        .filter(|(range, _)| range.end <= text.len() && text.is_char_boundary(range.end))
        .map(|(range, colour)| (range.clone(), gpui_kit::HighlightStyle::color(*colour)))
        .collect();
    gpui_kit::StyledText::new(text).with_highlights(runs)
}

pub(crate) fn unified_row(row: &Row, colours: Option<&Colours>) -> gpui_kit::Div {
    let (background, mark) = row_colors(row.kind);
    let line = div().w_full().h(px(ROW_HEIGHT)).flex().items_center().text_size(px(12.));
    if row.kind == RowKind::Gap {
        return line
            .bg(theme::surface0())
            .text_color(theme::overlay())
            .child(div().pl(px(100.)).child(row.text.clone()));
    }
    line.when_some(background, |line, background| line.bg(background))
        .child(line_number(row.old_line))
        .child(line_number(row.new_line))
        .child(div().w(px(14.)).flex_none().text_color(theme::subtext()).child(mark))
        .child(div().flex_1().whitespace_nowrap().overflow_hidden().child(row_text(row, colours)))
}

pub(crate) fn split_row(pair: &(Option<Row>, Option<Row>), colours: &Colours) -> gpui_kit::Div {
    let side = |row: &Option<Row>, old: bool| {
        let half = div().w_1_2().h_full().flex().items_center().overflow_hidden();
        let Some(row) = row else {
            return half.bg(theme::crust());
        };
        if row.kind == RowKind::Gap {
            return half.bg(theme::surface0()).text_color(theme::overlay()).child(
                div().pl(px(52.)).child(if old { row.text.clone() } else { String::new() }),
            );
        }
        let (background, _) = row_colors(row.kind);
        half.when_some(background, |half, background| half.bg(background))
            .child(line_number(if old { row.old_line } else { row.new_line }))
            .child(
                div()
                    .flex_1()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(row_text(row, Some(colours))),
            )
    };
    div()
        .w_full()
        .h(px(ROW_HEIGHT))
        .flex()
        .text_size(px(12.))
        .child(side(&pair.0, true))
        .child(div().w(px(1.)).h_full().flex_none().bg(theme::surface0()))
        .child(side(&pair.1, false))
}

impl Render for GitView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let left = div()
            .w(px(self.left_width))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0());
        let left = if self.scope == DiffScope::CurrentChange {
            left.child(self.render_working_files(cx)).child(self.render_commit_panel(cx))
        } else {
            left.child(self.render_scoped(cx))
        };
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
                        cx.emit(GitViewEvent::ListWidth(this.left_width));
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
                        |_, ratio, cx| cx.emit(GitViewEvent::AiPanelRatio(ratio)),
                    ),
                ),
            )
            .children(self.render_picker(cx))
            .children(self.render_file_menu(cx))
            .children(self.toast.clone().map(|(text, is_error)| {
                div()
                    .id("git-toast")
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

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let done = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8_lossy(&done.stdout).into_owned()
    }

    #[gpui_kit::test]
    fn changes_are_staged_committed_and_browsed(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&root, &["config", key, value]);
        }
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "first"]);
        std::fs::write(root.join("a.txt"), "one\nTWO\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();

        let tool = Tool::new("git", None, tempest_core::config::PathResolver::default());
        let (view, cx) =
            cx.add_window_view(|window, cx| GitView::new(root.clone(), tool, None, window, cx));
        cx.run_until_parked();
        let files = |view: &Entity<GitView>, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |view, _| {
                let status = view.status.as_ref().unwrap();
                status
                    .files
                    .iter()
                    .map(|file| format!("{}{}", if file.staged { "+" } else { " " }, file.path))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(files(&view, cx), [" a.txt", " new.txt"]);

        // Choosing a file shows its diff.
        view.update(cx, |view, cx| {
            view.selected = Some(("a.txt".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap();
            assert_eq!((shown.path.as_str(), shown.added, shown.removed), ("a.txt", 1, 1));
            assert_eq!(shown.pairs.len(), 2);
        });

        // Staging moves it to the other list, and the selection follows.
        view.update(cx, |view, cx| view.toggle_staged("a.txt".into(), false, cx));
        cx.run_until_parked();
        assert_eq!(files(&view, cx), ["+a.txt", " new.txt"]);
        view.read_with(cx, |view, _| {
            assert_eq!(view.selected, Some(("a.txt".into(), true)));
            assert_eq!(view.diff.as_ref().unwrap().added, 1);
        });

        // Committing takes the staged change and empties the message.
        view.update_in(cx, |view, window, cx| {
            view.message.update(cx, |input, cx| input.set_value("second", window, cx));
            view.commit(false, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(files(&view, cx), [" new.txt"]);
        assert!(git(&root, &["log", "--format=%s", "-n", "1"]).starts_with("second"));
        view.read_with(cx, |view, cx| {
            assert!(view.message.read(cx).value().is_empty());
            assert!(
                view.toast.as_ref().is_some_and(|(text, is_error)| {
                    text.starts_with("Committed ") && !is_error
                })
            );
            assert_eq!(view.selected, None);
        });

        // The commit scope lists commits and the files of the newest one.
        view.update(cx, |view, cx| view.set_scope(DiffScope::SingleCommit, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let messages: Vec<&str> = view.commits.iter().map(|c| c.message.as_str()).collect();
            assert_eq!(messages, ["second", "first"]);
            assert_eq!(view.commit.as_ref(), Some(&view.commits[0].hash));
            assert_eq!(view.scoped.len(), 1);
            assert!(view.summary.ends_with("second"));
        });
    }

    #[gpui_kit::test]
    fn what_agents_did_to_a_file_is_shown_under_its_diff(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{Modifiers, point};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&root, &["config", key, value]);
        }
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "first"]);
        // An agent changed a.txt and wrote new.txt; a person wrote plain.txt.
        std::fs::write(root.join("a.txt"), "ONE\nTWO\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        std::fs::write(root.join("plain.txt"), "x\n").unwrap();
        let history = crate::ai_context_view::tests::history_with_a_session(
            dir.path(),
            &root,
            "a.txt",
            "new.txt",
        );

        let tool = Tool::new("git", None, tempest_core::config::PathResolver::default());
        let (view, cx) = cx.add_window_view(|window, cx| {
            GitView::new(root.clone(), tool, Some(history), window, cx)
        });
        cx.run_until_parked();
        // The files an agent changed are marked in the list.
        view.read_with(cx, |view, _| {
            let marked: Vec<bool> =
                ["a.txt", "new.txt", "plain.txt"].map(|path| view.agent_changed(path)).into();
            assert_eq!(marked, [true, true, false]);
        });

        // Choosing one shows the whole conversation, on its latest change.
        view.update(cx, |view, cx| {
            view.selected = Some(("a.txt".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();
        let outline = |view: &Entity<GitView>, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |view, _| view.ai.outline())
        };
        assert_eq!(outline(&view, cx), ["You", "Agent", "Edit", "You", "Agent", "[Edit]", "Agent"]);
        view.update(cx, |view, cx| {
            view.ai.step(-1);
            cx.notify();
        });
        assert_eq!(outline(&view, cx), ["You", "Agent", "[Edit]", "You", "Agent", "Edit", "Agent"]);

        // The edge above the panel is dragged up to give it more room,
        // and the share it ends at is told, to be remembered.
        let told = Rc::new(std::cell::Cell::new(None));
        let seen = told.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &GitViewEvent, _| {
                if let GitViewEvent::AiPanelRatio(ratio) = event {
                    seen.set(Some(*ratio));
                }
            })
            .detach();
        });
        cx.run_until_parked();
        let before = view.read_with(cx, |view, _| view.ai.ratio());
        let edge = cx.debug_bounds("ai-context-edge").expect("the edge is drawn").center();
        let higher = point(edge.x, edge.y - px(120.));
        cx.simulate_mouse_down(edge, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(higher, MouseButton::Left, Modifiers::default());
        let dragged = view.read_with(cx, |view, _| view.ai.ratio());
        assert!(dragged > before, "{dragged} > {before}");
        assert_eq!(told.get(), None);
        cx.simulate_mouse_up(higher, MouseButton::Left, Modifiers::default());
        assert_eq!(told.get(), Some(dragged));
        // Let go, the mouse no longer moves it.
        cx.simulate_mouse_move(edge, None, Modifiers::default());
        assert_eq!(view.read_with(cx, |view, _| view.ai.ratio()), dragged);

        // A file no agent changed has no panel.
        view.update(cx, |view, cx| {
            view.selected = Some(("plain.txt".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();
        assert!(outline(&view, cx).is_empty());
        assert!(cx.debug_bounds("ai-context-edge").is_none());
    }

    #[test]
    fn paths_split_into_name_and_directory() {
        assert_eq!(split_path("src/app/main.rs"), ("main.rs", "src/app"));
        assert_eq!(split_path("README.md"), ("README.md", ""));
        assert_eq!(shown_text("\tx"), "    x");
    }

    #[test]
    fn lines_are_coloured_by_syntax() {
        let lines = colour_lines("a.rs", "fn main() {\n\tlet x = \"é\";\n}\n");
        assert_eq!(lines.len(), 4);
        // `fn` is a keyword; offsets are into the line, tabs widened.
        assert!(lines[0].iter().any(|(range, _)| *range == (0..2)));
        assert!(lines[1].iter().all(|(range, _)| range.end <= "    let x = \"é\";".len()));
        assert!(lines[1].iter().any(|(range, _)| range.start == 4));
        assert!(lines[3].is_empty());
        // Nothing to go on, nothing coloured.
        assert!(colour_lines("LICENSE", "fn main() {}").is_empty());
        assert!(colour_lines("a.rs", "").is_empty());
    }
}
