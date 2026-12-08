//! The Jujutsu view: the revision log with its graph on the left, the
//! chosen revision's description and files beneath it, and the diff of
//! the chosen file on the right.
//!
//! Every jj command runs on a background executor.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, Context, CursorStyle, Entity, EventEmitter, FocusHandle,
    KeyDownEvent, MouseButton, Pixels, Point, PromptLevel, SharedString, Subscription, Window,
    deferred, div, px, relative,
};
use tempest_core::diff_comments::DiffComment;
use tempest_core::pr::review::DiffSide;
use tempest_core::types::PaneTabKind;
use tempest_core::vcs::Tool;
use tempest_core::vcs::jj_changes::{
    self, Bookmark, ChangedFile, JjChanges, Log, Revision, parse_revset_bounds,
};
use tempest_history::insights::service::Request as InsightsRequest;

use crate::vcs_view::{
    RenderedMarkdown, ShownDiff, button, file_row_marked, lay_out, render_diff, section,
};
use tempest_ui::ai_context_view::{self, AiContext, History};
use tempest_ui::diff_comments_ui::{
    DiffCommentAction, LocalDiffComments, SessionScopeSource, load_session_file_diff,
    load_session_files, parse_session_scope_key, precompute_diff_comments, session_scope_key,
};
use tempest_ui::theme;
use tempest_ui::widgets::PickAgent;

const LEFT_WIDTH: f32 = 430.;
const TOAST_TIME: Duration = Duration::from_secs(4);
const RESTORE_DEFAULT_WIDTH: f32 = 900.;
const RESTORE_DEFAULT_HEIGHT: f32 = 600.;
const RESTORE_MIN_WIDTH: f32 = 600.;
const RESTORE_MIN_HEIGHT: f32 = 400.;
const RESTORE_LIST_WIDTH: f32 = 300.;

pub enum JjViewEvent {
    /// Open this file (an absolute path) in the editor.
    OpenFile(String),
    /// Open a web URL (`open_externally` on ⌘-click) or file link/path
    /// (`builtin_only` on ⌥-click) clicked in the AI Context chat panel.
    OpenChatLink {
        link: tempest_core::file_links::ChatLink,
        open_externally: bool,
        builtin_only: bool,
    },
    /// The lists were dragged to this width, to be remembered.
    ListWidth(f32),
    /// The AI Context panel was dragged to this share of the height.
    AiPanelRatio(f32),
    /// A local diff comment action for `AppView` to persist or send.
    Comment(DiffCommentAction),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preset {
    SinceBranch,
    Recent,
    Custom,
    SessionChanges,
}

/// Something that needs one more choice before it runs.
#[derive(Clone, PartialEq, Eq)]
enum Overlay {
    /// Name a bookmark for the chosen revision.
    Bookmark,
    /// Choose where the chosen revision is rebased to.
    Rebase,
    /// Choose a bookmark to push.
    Push,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResizeEdge {
    Right,
    Bottom,
    Corner,
}

/// A restore preview tied to the exact revisions and file that were read.
struct LoadedRestorePreview {
    target: String,
    target_commit_id: String,
    source: String,
    source_commit_id: String,
    file: String,
    diff: ShownDiff,
}

/// Modal dialog for restoring a file into the selected revision from another
/// revision, with a live diff preview of what will change.
struct RestoreDialog {
    target: String,
    file: String,
    source: Option<String>,
    filter: Entity<InputState>,
    _filter_sub: Subscription,
    focus: FocusHandle,
    preview: Option<LoadedRestorePreview>,
    preview_error: Option<String>,
    loading: bool,
    side_by_side: bool,
    width: f32,
    height: f32,
    resize: Option<(ResizeEdge, Point<Pixels>, f32, f32)>,
}

/// Revisions that can be restored from: everything in the log except the
/// target itself, filtered case-insensitively by id, description, author,
/// or bookmark name.
fn filter_restore_candidates<'a>(
    revisions: &'a [Revision],
    target: &str,
    query: &str,
) -> Vec<&'a Revision> {
    let query = query.trim().to_lowercase();
    revisions
        .iter()
        .filter(|revision| revision.change_id != target)
        .filter(|revision| {
            if query.is_empty() {
                return true;
            }
            revision.change_id.to_lowercase().contains(&query)
                || revision.description.to_lowercase().contains(&query)
                || revision.author.to_lowercase().contains(&query)
                || revision
                    .bookmarks
                    .iter()
                    .any(|bookmark| bookmark.to_lowercase().contains(&query))
        })
        .collect()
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
    /// The revision that produced `files` (None in range mode or before files load).
    files_revision: Option<String>,
    selected_file: Option<String>,
    diff: Option<ShownDiff>,
    diff_error: Option<String>,
    baseline_note: Option<String>,
    side_by_side: bool,
    /// Markdown files are shown rendered, their changes marked.
    rendered_markdown: RenderedMarkdown,
    description: Entity<TextareaState>,
    /// The revision change_id whose description is currently loaded in `description`.
    description_revision: Option<String>,
    /// What the description was when it was loaded, to tell if it was edited.
    loaded_description: String,
    custom: Entity<InputState>,
    bookmark_name: Entity<InputState>,
    overlay: Option<Overlay>,
    restore: Option<RestoreDialog>,
    busy: Option<&'static str>,
    /// Counts the logs asked for.
    log_request: u64,
    /// Where the chosen revision's menu is open, if it is.
    menu: Option<Point<Pixels>>,
    toast: Option<(String, bool)>,
    toast_count: u64,
    /// Count requests, so an answer to an older one is ignored.
    files_request: u64,
    diff_request: u64,
    restore_request: u64,
    /// How wide the lists are, and where a drag of their edge last was.
    left_width: f32,
    width_drag: Option<Pixels>,
    ai: AiContext,
    /// Local diff comments, inline cards, range selection and pending-comments tray.
    comments: LocalDiffComments,
    /// Handles for the "This Session" scope.
    session_source: Option<SessionScopeSource>,
    active_session_request: Option<InsightsRequest>,
    pinned_session_request: Option<InsightsRequest>,
    session_summary: String,
    placement_request: u64,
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
            files_revision: None,
            selected_file: None,
            diff: None,
            diff_error: None,
            baseline_note: None,
            side_by_side: std::env::var_os("TEMPEST_VCS_SPLIT").is_some(),
            rendered_markdown: RenderedMarkdown::starting(
                std::env::var_os("TEMPEST_VCS_MARKDOWN").is_some(),
            ),
            description,
            description_revision: None,
            loaded_description: String::new(),
            custom,
            bookmark_name,
            overlay: None,
            restore: None,
            busy: None,
            log_request: 0,
            menu: None,
            toast: None,
            toast_count: 0,
            files_request: 0,
            diff_request: 0,
            restore_request: 0,
            left_width: LEFT_WIDTH,
            width_drag: None,
            ai: AiContext::new(history),
            comments: LocalDiffComments::new(window, cx),
            session_source: None,
            active_session_request: None,
            pinned_session_request: None,
            session_summary: String::new(),
            placement_request: 0,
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

    pub fn set_session_source(&mut self, source: SessionScopeSource) {
        self.session_source = Some(source);
    }

    fn effective_session_request(&self) -> Option<&InsightsRequest> {
        self.pinned_session_request.as_ref().or(self.active_session_request.as_ref())
    }

    pub fn set_session_request(
        &mut self,
        request: Option<InsightsRequest>,
        cx: &mut Context<Self>,
    ) {
        if self.active_session_request == request {
            return;
        }
        self.active_session_request = request;
        if self.preset == Preset::SessionChanges && self.pinned_session_request.is_none() {
            self.files_request += 1;
            self.diff_request += 1;
            self.selected_file = None;
            self.diff = None;
            self.diff_error = None;
            self.baseline_note = None;
            self.load_files(cx);
        }
        cx.notify();
    }

    pub fn set_comments(&mut self, comments: Vec<DiffComment>, cx: &mut Context<Self>) {
        self.comments.set_comments(comments);
        if let Some(shown) = &self.diff
            && !self.comments.has_fresh_placement(shown, &shown.scope)
        {
            self.recompute_comments_async(cx);
        }
        cx.notify();
    }

    fn recompute_comments_async(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = self.diff.clone() else {
            return;
        };
        self.placement_request += 1;
        let req = self.placement_request;
        let diff_req = self.diff_request;
        let (comments_snap, comments_gen) = self.comments.snapshot_for_bg();
        let path = shown.path.clone();
        let scope = shown.scope.clone();
        let raw_rows = Arc::clone(&shown.raw_rows);
        let pair_lines = Arc::clone(&shown.pair_lines);
        let draft_probe = self.comments.active_draft_probe(&path, &scope);
        cx.spawn(async move |this, cx| {
            let pre = cx
                .background_executor()
                .spawn(async move {
                    precompute_diff_comments(
                        &comments_snap,
                        comments_gen,
                        &path,
                        &raw_rows,
                        &pair_lines,
                        &scope,
                        draft_probe.as_ref().map(|(g, p)| (*g, p)),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.placement_request != req || this.diff_request != diff_req {
                    return;
                }
                if let Some(current) = this.diff.clone() {
                    let (updates, draft_notice) = this.comments.install_precomputed(&current, pre);
                    if let Some(notice) = draft_notice {
                        this.show_toast(notice, false, cx);
                    }
                    if !updates.is_empty() {
                        cx.emit(JjViewEvent::Comment(DiffCommentAction::Reconciled(updates)));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn set_in_flight(&mut self, ids: HashSet<String>, cx: &mut Context<Self>) {
        self.comments.set_in_flight(ids);
        cx.notify();
    }

    pub fn set_agents(
        &mut self,
        agents: Vec<PickAgent>,
        default_id: Option<String>,
        default_new_agent: PaneTabKind,
        cx: &mut Context<Self>,
    ) {
        self.comments.set_agents(agents, default_id, default_new_agent);
        cx.notify();
    }

    pub fn set_sending(&mut self, sending: bool, error: Option<String>, cx: &mut Context<Self>) {
        self.comments.set_sending(sending, error);
        cx.notify();
    }

    pub fn set_unconfirmed_launch(
        &mut self,
        launch: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.comments.set_unconfirmed_launch(launch);
        cx.notify();
    }

    pub fn toggle_comments_tray(&mut self, cx: &mut Context<Self>) {
        if self.comments.toggle_tray() {
            cx.emit(JjViewEvent::Comment(DiffCommentAction::RequestAgents));
        }
        cx.notify();
    }

    pub fn add_comment_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.diff.clone() else {
            self.show_toast("Select a file first to add a comment.", false, cx);
            return;
        };
        if !self.comments.open_composer_for_command(
            &shown,
            &shown.scope,
            self.side_by_side,
            window,
            cx,
        ) {
            self.show_toast("No diff lines to comment on in this file.", false, cx);
        }
        cx.notify();
    }

    pub fn send_comments_command(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        if self.comments.pending_count() == 0 {
            let msg = "No pending comments to send.";
            self.show_toast(msg, false, cx);
            return Err(msg);
        }
        let Some(recipient) = self.comments.effective_recipient() else {
            let msg =
                "Selected agent is no longer running. Choose another agent in the comments tray.";
            self.show_toast(msg, true, cx);
            return Err(msg);
        };
        cx.emit(JjViewEvent::Comment(DiffCommentAction::SendPending { recipient }));
        cx.notify();
        Ok(())
    }

    fn scope_key(&self) -> String {
        if self.preset == Preset::SessionChanges {
            return session_scope_key(self.effective_session_request());
        }
        match (&self.selected, &self.bounds) {
            (Some(change_id), _) if !self.range_mode => format!("jj:{change_id}"),
            (_, Some((from, to))) => format!("jj-range:{from}..{to}"),
            _ => "jj".to_owned(),
        }
    }

    fn jump_to_comment(
        &mut self,
        file_path: String,
        side: DiffSide,
        line: usize,
        saved_scope: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let current_scope =
            self.diff.as_ref().map_or_else(|| self.scope_key(), |d| d.scope.clone());
        let scope_matches = saved_scope.as_deref().is_none_or(|s| {
            s == current_scope || (s == "session" && current_scope.starts_with("session:"))
        });
        if scope_matches && self.diff.as_ref().is_some_and(|shown| shown.path == file_path) {
            if let Some(shown) = self.diff.clone() {
                self.comments.scroll_to_line(&shown, self.side_by_side, side, line);
            }
            cx.notify();
            return;
        }
        // Invalidate any in-flight diff immediately so an older load cannot land.
        self.diff_request += 1;
        self.files_request += 1;
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.comments.request_jump(file_path.clone(), side, line, saved_scope.clone());
        match saved_scope.as_deref() {
            Some(s) if s == "session" || s.starts_with("session:") => {
                self.pinned_session_request =
                    parse_session_scope_key(&self.worktree.to_string_lossy(), s);
                self.preset = Preset::SessionChanges;
                self.log_request += 1;
                self.selected = None;
                self.description_revision = None;
                self.selected_file = Some(file_path);
                self.close_restore_dialog(cx);
                self.load_files(cx);
            }
            Some(s) if s.starts_with("jj:") => {
                let rev = s.trim_start_matches("jj:").to_owned();
                self.pinned_session_request = None;
                if self.preset == Preset::SessionChanges {
                    self.preset = Preset::Recent;
                    self.revset = jj_changes::RECENT_REVSET.to_owned();
                    self.bounds = None;
                }
                if !rev.is_empty() {
                    // Route through select_revision so description, restore dialog,
                    // and revision state stay bound to the target change_id.
                    self.select_revision(rev, cx);
                    self.selected_file = Some(file_path);
                } else {
                    self.selected_file = Some(file_path);
                    self.load_diff(cx);
                }
            }
            Some(s) if s.starts_with("jj-range:") => {
                let range = s.trim_start_matches("jj-range:");
                self.pinned_session_request = None;
                if let Some((from, to)) = range.split_once("..") {
                    self.preset = Preset::SinceBranch;
                    self.revset = format!("{from}..{to}");
                    self.bounds = Some((from.to_owned(), to.to_owned()));
                    self.range_mode = true;
                    self.selected = None;
                    self.description_revision = None;
                    self.close_restore_dialog(cx);
                    self.selected_file = Some(file_path);
                    self.load_files(cx);
                } else {
                    self.selected_file = Some(file_path);
                    self.load_diff(cx);
                }
            }
            _ => {
                self.selected_file = Some(file_path);
                self.load_diff(cx);
            }
        }
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn comments_for_test(&self) -> &LocalDiffComments {
        &self.comments
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn comments_mut_for_test(&mut self) -> &mut LocalDiffComments {
        &mut self.comments
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn select_file_for_test(&mut self, path: &str, cx: &mut Context<Self>) {
        self.selected_file = Some(path.to_owned());
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.load_diff(cx);
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn diff_loaded_path_for_test(&self) -> Option<&str> {
        self.diff.as_ref().map(|d| d.path.as_str())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn diff_scope_key_for_test(&self) -> String {
        self.scope_key()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_preset_session_for_test(&mut self, cx: &mut Context<Self>) {
        self.set_preset(Preset::SessionChanges, cx);
    }

    /// Read the log again, and everything that hangs off it.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.preset == Preset::SessionChanges {
            self.load_files(cx);
            cx.notify();
            return;
        }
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
                    this.files.clear();
                    this.files_revision = None;
                    // Nor can a panel go on offering to do things to it.
                    if matches!(this.overlay, Some(Overlay::Rebase)) {
                        this.overlay = None;
                    }
                    this.close_restore_dialog(cx);
                } else if let Some(action) = this.restore.as_ref().and_then(|dialog| {
                    let target_rev = this.revision(&dialog.target);
                    let Some(target_rev) = target_rev else {
                        return Some(None);
                    };
                    let source_id = dialog.source.as_ref()?;
                    let Some(source_rev) = this.revision(source_id) else {
                        return Some(Some(None));
                    };
                    let stale = dialog.preview.as_ref().is_some_and(|preview| {
                        !preview.target_commit_id.starts_with(&target_rev.commit_id)
                            || !preview.source_commit_id.starts_with(&source_rev.commit_id)
                    });
                    stale.then(|| Some(Some(source_id.clone())))
                }) {
                    match action {
                        // Target disappeared from the log.
                        None => this.close_restore_dialog(cx),
                        // Chosen source disappeared from the log.
                        Some(None) => {
                            if let Some(dialog) = &mut this.restore {
                                dialog.source = None;
                                dialog.preview = None;
                                dialog.preview_error = None;
                                dialog.loading = false;
                                this.restore_request += 1;
                            }
                        }
                        // Target or source was rewritten; reload the preview.
                        Some(Some(source_id)) => this.load_restore_preview(source_id, true, cx),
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
                        None => {
                            this.files.clear();
                            this.files_revision = None;
                        }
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
            Preset::SessionChanges => {
                // Invalidate any in-flight log, file-list or diff requests so a
                // late revision response can never hijack session mode.
                self.pinned_session_request = None;
                self.log_request += 1;
                self.files_request += 1;
                self.diff_request += 1;
                self.selected = None;
                self.description_revision = None;
                self.selected_file = None;
                self.diff = None;
                self.diff_error = None;
                self.baseline_note = None;
                self.files.clear();
                self.files_revision = None;
                self.overlay = None;
                self.menu = None;
                self.close_restore_dialog(cx);
                self.load_files(cx);
                return cx.notify();
            }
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
        self.files_request += 1;
        self.diff_request += 1;
        self.bounds = if is_range { parse_revset_bounds(&revset) } else { None };
        self.range_mode = self.bounds.is_some();
        self.revset = revset;
        self.selected = None;
        self.selected_file = None;
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.close_restore_dialog(cx);
        self.files.clear();
        self.files_revision = None;
        self.refresh(cx);
    }

    /// Go back from one revision to everything the range changed.
    fn show_range(&mut self, cx: &mut Context<Self>) {
        if self.bounds.is_none() {
            return;
        }
        self.diff_request += 1;
        self.range_mode = true;
        self.selected = None;
        self.selected_file = None;
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.files.clear();
        self.files_revision = None;
        self.close_restore_dialog(cx);
        self.load_files(cx);
        cx.notify();
    }

    fn select_revision(&mut self, change_id: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() != Some(&change_id) || self.range_mode {
            self.diff_request += 1;
            self.selected_file = None;
            self.diff = None;
            self.diff_error = None;
            self.baseline_note = None;
            self.files.clear();
            self.files_revision = None;
            self.description_revision = None;
            self.loaded_description.clear();
            let input = self.description.clone();
            let _ = self.window.update(cx, |_, window, cx| {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            });
            self.close_restore_dialog(cx);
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
                this.description_revision = Some(change_id);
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
        if self.preset == Preset::SessionChanges {
            let scope_key = self.scope_key();
            let Some(source) = self.session_source.clone() else {
                self.files.clear();
                self.files_revision = None;
                self.session_summary = "Session changes are unavailable here".into();
                self.diff = None;
                self.diff_error = None;
                self.baseline_note = None;
                self.comments.on_diff_loaded(None, &scope_key, self.side_by_side, None);
                cx.notify();
                return;
            };
            let expected_session = self.effective_session_request().cloned();
            let req = expected_session.clone().unwrap_or(InsightsRequest {
                workspace_path: self.worktree.to_string_lossy().into_owned(),
                agent_kind: None,
                session_id: None,
            });
            let worktree = self.worktree.to_string_lossy().into_owned();
            cx.spawn(async move |this, cx| {
                let (scoped, summary) = cx
                    .background_executor()
                    .spawn(async move { load_session_files(&source, &req, &worktree) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.files_request != request
                        || this.preset != Preset::SessionChanges
                        || this.effective_session_request() != expected_session.as_ref()
                    {
                        return;
                    }
                    this.files = scoped
                        .into_iter()
                        .map(|f| ChangedFile { path: f.path, change_type: f.change_type })
                        .collect();
                    this.files_revision = None;
                    this.session_summary = summary;
                    let still = this
                        .selected_file
                        .as_ref()
                        .is_some_and(|path| this.files.iter().any(|file| &file.path == path));
                    if !still {
                        this.selected_file = this.files.first().map(|f| f.path.clone());
                        this.diff = None;
                        this.diff_error = None;
                        this.baseline_note = None;
                    }
                    this.load_diff(cx);
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let target = match (&self.selected, &self.bounds) {
            (Some(change_id), _) if !self.range_mode => Ok(change_id.clone()),
            (_, Some(bounds)) if self.range_mode => Err(bounds.clone()),
            _ => {
                self.files.clear();
                self.files_revision = None;
                return;
            }
        };
        let loaded_for = target.as_ref().ok().cloned();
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
                this.files_revision = loaded_for;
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
        let scope_key = self.scope_key();
        let (comments_snap, comments_gen) = self.comments.snapshot_for_bg();
        self.diff_error = None;
        self.baseline_note = None;
        let file = self
            .selected_file
            .as_ref()
            .map(|path| self.worktree.join(path).to_string_lossy().into_owned());
        let worktree = self.worktree.to_string_lossy().into_owned();
        ai_context_view::load(self, cx, |view| &mut view.ai, file, worktree);
        let Some(path) = self.selected_file.clone() else {
            self.diff = None;
            self.comments.on_diff_loaded(None, &scope_key, self.side_by_side, None);
            return;
        };
        let draft_probe = self.comments.active_draft_probe(&path, &scope_key);
        if self.preset == Preset::SessionChanges {
            let Some(source) = self.session_source.clone() else {
                self.diff = None;
                self.comments.on_diff_loaded(None, &scope_key, self.side_by_side, None);
                return;
            };
            let req = self.effective_session_request().cloned().unwrap_or(InsightsRequest {
                workspace_path: self.worktree.to_string_lossy().into_owned(),
                agent_kind: None,
                session_id: None,
            });
            let worktree = self.worktree.to_string_lossy().into_owned();
            cx.spawn(async move |this, cx| {
                let loaded = cx
                    .background_executor()
                    .spawn(async move {
                        let sfd = load_session_file_diff(&source, &req, &worktree, &path)?;
                        let parts = lay_out(sfd.diff);
                        let pre = parts.precompute_comments(
                            &comments_snap,
                            comments_gen,
                            &scope_key,
                            draft_probe.as_ref().map(|(g, p)| (*g, p)),
                        );
                        Ok::<_, String>((parts, pre, sfd.baseline_note, scope_key))
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.diff_request != request {
                        return;
                    }
                    match loaded {
                        Ok((parts, pre, baseline_note, captured_scope)) => {
                            let shown = ShownDiff::from_parts(parts, captured_scope.clone());
                            let outcome = this.comments.on_diff_loaded(
                                Some(&shown),
                                &captured_scope,
                                this.side_by_side,
                                Some(pre),
                            );
                            this.diff = Some(shown);
                            this.diff_error = None;
                            this.baseline_note = baseline_note;
                            if let Some(notice) = outcome.draft_notice {
                                this.show_toast(notice, false, cx);
                            }
                            if !outcome.updates.is_empty() {
                                cx.emit(JjViewEvent::Comment(DiffCommentAction::Reconciled(
                                    outcome.updates,
                                )));
                            }
                            if outcome.needs_async_recompute {
                                this.recompute_comments_async(cx);
                            }
                        }
                        Err(err) => {
                            let active_scope = this.scope_key();
                            this.diff = None;
                            this.diff_error = Some(err);
                            this.baseline_note = None;
                            this.comments.on_diff_loaded(
                                None,
                                &active_scope,
                                this.side_by_side,
                                None,
                            );
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let target = match (&self.selected, &self.bounds) {
            (Some(change_id), _) if !self.range_mode => Ok(change_id.clone()),
            (_, Some(bounds)) => Err(bounds.clone()),
            _ => return,
        };
        self.run(
            cx,
            move |jj| {
                let parts = lay_out(match target {
                    Ok(change_id) => jj.file_diff(&change_id, &path),
                    Err((from, to)) => jj.range_file_diff(&from, &to, &path),
                });
                let pre = parts.precompute_comments(
                    &comments_snap,
                    comments_gen,
                    &scope_key,
                    draft_probe.as_ref().map(|(g, p)| (*g, p)),
                );
                (parts, pre, scope_key)
            },
            move |this, (parts, pre, captured_scope), cx| {
                if this.diff_request == request {
                    let shown = ShownDiff::from_parts(parts, captured_scope.clone());
                    let outcome = this.comments.on_diff_loaded(
                        Some(&shown),
                        &captured_scope,
                        this.side_by_side,
                        Some(pre),
                    );
                    this.diff = Some(shown);
                    this.diff_error = None;
                    this.baseline_note = None;
                    if let Some(notice) = outcome.draft_notice {
                        this.show_toast(notice, false, cx);
                    }
                    if !outcome.updates.is_empty() {
                        cx.emit(JjViewEvent::Comment(DiffCommentAction::Reconciled(
                            outcome.updates,
                        )));
                    }
                    if outcome.needs_async_recompute {
                        this.recompute_comments_async(cx);
                    }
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
        self.close_restore_dialog(cx);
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
        // Never describe a revision with text loaded for a different revision.
        if self.description_revision.as_deref() != Some(change_id.as_str()) {
            return;
        }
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
        self.close_restore_dialog(cx);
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

    fn open_restore_dialog(
        &mut self,
        target: String,
        file: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.range_mode
            || self.busy.is_some()
            || self.selected.as_deref() != Some(target.as_str())
            || self.files_revision.as_deref() != Some(target.as_str())
        {
            return;
        }
        self.overlay = None;
        self.menu = None;
        self.restore_request += 1;
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter revisions…"));
        let filter_sub = cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        filter.update(cx, |input, cx| input.focus(window, cx));
        self.restore = Some(RestoreDialog {
            target,
            file,
            source: None,
            filter,
            _filter_sub: filter_sub,
            focus: cx.focus_handle(),
            preview: None,
            preview_error: None,
            loading: false,
            side_by_side: true,
            width: RESTORE_DEFAULT_WIDTH,
            height: RESTORE_DEFAULT_HEIGHT,
            resize: None,
        });
        cx.notify();
    }

    fn close_restore_dialog(&mut self, cx: &mut Context<Self>) {
        if self.restore.take().is_some() {
            self.restore_request += 1;
            cx.notify();
        }
    }

    /// Pick a source revision in the restore dialog and load its diff preview
    /// off the main thread.
    fn select_restore_source(&mut self, source: String, cx: &mut Context<Self>) {
        self.load_restore_preview(source, false, cx);
    }

    fn load_restore_preview(&mut self, source: String, force: bool, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.restore else {
            return;
        };
        if !force
            && dialog.source.as_deref() == Some(source.as_str())
            && (dialog.preview.is_some() || dialog.loading)
        {
            return;
        }
        dialog.source = Some(source.clone());
        dialog.preview = None;
        dialog.preview_error = None;
        dialog.loading = true;
        let (target, file) = (dialog.target.clone(), dialog.file.clone());
        self.restore_request += 1;
        let request = self.restore_request;
        self.run(
            cx,
            {
                let (target, source, file) = (target.clone(), source.clone(), file.clone());
                move |jj| {
                    jj.restore_preview_checked(&target, &source, &file).map(|preview| {
                        (preview.target_commit_id, preview.source_commit_id, lay_out(preview.diff))
                    })
                }
            },
            move |this, result, _| {
                if this.restore_request != request {
                    return;
                }
                if let Some(dialog) = &mut this.restore
                    && dialog.target == target
                    && dialog.source.as_deref() == Some(source.as_str())
                    && dialog.file == file
                {
                    dialog.loading = false;
                    match result {
                        Ok((target_commit_id, source_commit_id, parts)) => {
                            dialog.preview = Some(LoadedRestorePreview {
                                target,
                                target_commit_id,
                                source,
                                source_commit_id,
                                file,
                                diff: parts.into(),
                            });
                            dialog.preview_error = None;
                        }
                        Err(error) => {
                            dialog.preview = None;
                            dialog.preview_error = Some(error);
                        }
                    }
                }
            },
        );
        cx.notify();
    }

    /// Move the restore dialog's source selection by `delta` (-1 or +1) among
    /// the currently visible candidates and load its preview.
    fn step_restore_source(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = {
            let Some(dialog) = &self.restore else {
                return;
            };
            let query = dialog.filter.read(cx).value().to_string();
            let candidates = filter_restore_candidates(&self.log.revisions, &dialog.target, &query);
            if candidates.is_empty() {
                return;
            }
            let index = match dialog.source.as_deref() {
                Some(current) => match candidates.iter().position(|r| r.change_id == current) {
                    Some(pos) => {
                        let len = candidates.len() as isize;
                        (pos as isize + delta).clamp(0, len - 1) as usize
                    }
                    None => 0,
                },
                None => {
                    if delta < 0 {
                        candidates.len() - 1
                    } else {
                        0
                    }
                }
            };
            candidates[index].change_id.clone()
        };
        self.select_restore_source(next, cx);
    }

    fn confirm_restore(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some((target, target_commit_id, source, source_commit_id, file)) =
            self.restore.as_ref().and_then(|dialog| {
                if dialog.loading || dialog.preview_error.is_some() {
                    return None;
                }
                let preview = dialog.preview.as_ref()?;
                if dialog.source.as_deref() != Some(preview.source.as_str())
                    || dialog.target != preview.target
                    || dialog.file != preview.file
                {
                    return None;
                }
                Some((
                    preview.target.clone(),
                    preview.target_commit_id.clone(),
                    preview.source.clone(),
                    preview.source_commit_id.clone(),
                    preview.file.clone(),
                ))
            })
        else {
            return;
        };
        let done = format!("Restored {file} from {source}");
        self.op("Restoring…", done, cx, move |jj| {
            jj.restore_checked(&target, &target_commit_id, &source_commit_id, &file)
        });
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
            .when(self.session_source.is_some(), |bar| {
                bar.child(preset("jj-session", "This Session", Preset::SessionChanges))
            })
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
            .child(self.comments.render_tray_button("jj-comments-tray", cx, |this, cx| {
                this.toggle_comments_tray(cx);
            }))
            .children(self.rendered_markdown.toggle(
                "jj-diff-markdown",
                self.diff.as_ref(),
                cx,
                |view| &mut view.rendered_markdown,
            ))
            .child(
                button("jj-layout", if self.side_by_side { "Unified" } else { "Split" }).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.side_by_side = !this.side_by_side;
                        let shown = this.diff.clone();
                        let scope =
                            shown.as_ref().map_or_else(|| this.scope_key(), |d| d.scope.clone());
                        this.comments.on_layout_toggled(shown.as_ref(), &scope, this.side_by_side);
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
        let mut list = div()
            .id("jj-log")
            .debug_selector(|| "jj-log".to_owned())
            .flex_1()
            .overflow_y_scroll()
            .py_1();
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
                .font_family(tempest_ui::theme::mono_font())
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
                        .font_family(tempest_ui::theme::mono_font())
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
        let description_ready =
            self.description_revision.as_deref() == Some(revision.change_id.as_str());
        let dirty = description_ready
            && self.description.read(cx).value().trim_end() != self.loaded_description;
        let locked = revision.is_immutable || !description_ready;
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
                                .font_family(tempest_ui::theme::mono_font())
                                .text_color(theme::blue())
                                .child(revision.change_id.clone()),
                        )
                        .child(div().truncate().child(revision.author.clone()))
                        .child(div().flex_1())
                        .child(
                            div()
                                .font_family(tempest_ui::theme::mono_font())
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
        let title = if self.preset == Preset::SessionChanges {
            if self.session_summary.is_empty() {
                format!("THIS SESSION ({})", self.files.len())
            } else {
                self.session_summary.clone()
            }
        } else {
            match (&self.bounds, self.range_mode) {
                (Some((from, to)), true) => format!("CHANGED IN {from}..{to}"),
                _ => format!("FILES ({})", self.files.len()),
            }
        };
        let mut header = section(title);
        if self.preset != Preset::SessionChanges && self.bounds.is_some() && !self.range_mode {
            header = header.child(
                button("jj-range", "Show Whole Range")
                    .on_click(cx.listener(|this, _, _, cx| this.show_range(cx))),
            );
        }
        let mut list = if self.preset == Preset::SessionChanges {
            div().id("jj-files").flex_1().overflow_y_scroll().child(header)
        } else {
            div()
                .id("jj-files")
                .h(px(220.))
                .flex_none()
                .overflow_y_scroll()
                .border_t_1()
                .border_color(theme::surface0())
                .child(header)
        };
        if self.files.is_empty() {
            list = list.child(
                div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("No files"),
            );
        }
        for file in &self.files {
            let (select, open, restore, debug_path) =
                (file.path.clone(), file.path.clone(), file.path.clone(), file.path.clone());
            let selected = self.selected_file.as_ref() == Some(&file.path);
            let target_rev = (!self.range_mode).then(|| self.files_revision.clone()).flatten();
            let comment_count = self.comments.file_pending_count(&file.path);
            list = list.child(
                file_row_marked(
                    format!("jj-file-{}", file.path),
                    &file.path,
                    file.change_type,
                    selected,
                    self.ai.is_marked(&self.worktree.join(&file.path).to_string_lossy()),
                )
                .when(comment_count > 0, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(10.))
                            .text_color(theme::blue())
                            .child(comment_count.to_string()),
                    )
                })
                .debug_selector(move || format!("jj-file-{debug_path}"))
                .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                    if event.click_count() > 1 {
                        let full = this.worktree.join(&open);
                        cx.emit(JjViewEvent::OpenFile(full.to_string_lossy().into_owned()));
                        return;
                    }
                    this.selected_file = Some(select.clone());
                    this.diff = None;
                    this.diff_error = None;
                    this.baseline_note = None;
                    this.load_diff(cx);
                    cx.notify();
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _, window, cx| {
                        if let Some(target) = target_rev.clone() {
                            this.open_restore_dialog(target, restore.clone(), window, cx)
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
                    div()
                        .flex_none()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_color(theme::blue())
                        .child(label),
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
        }
        Some(panel.into_any_element())
    }

    /// Two-panel modal dialog for restoring a file from another revision,
    /// showing a diff preview of what will change before confirming.
    fn render_restore_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.restore.as_ref()?;
        let query = dialog.filter.read(cx).value().to_string();
        let candidates = filter_restore_candidates(&self.log.revisions, &dialog.target, &query);
        let file_name = dialog.file.rsplit('/').next().unwrap_or(&dialog.file).to_owned();
        let on_accent: gpui_kit::Hsla =
            if theme::is_light() { gpui_kit::rgb(0xffffff).into() } else { theme::crust() };

        let mut revision_list =
            div().id("jj-restore-revisions").flex_1().min_h_0().overflow_y_scroll();
        if candidates.is_empty() {
            revision_list = revision_list.child(
                div()
                    .px_3()
                    .py_4()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .text_center()
                    .child("No matching revisions"),
            );
        } else {
            for revision in candidates {
                let change_id = revision.change_id.clone();
                let selected = dialog.source.as_deref() == Some(revision.change_id.as_str());
                let mut top = div().flex().items_center().gap_1p5().child(
                    div()
                        .flex_none()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .text_color(theme::mauve())
                        .child(revision.change_id.clone()),
                );
                for bookmark in &revision.bookmarks {
                    top = top.child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::green())
                            .text_size(px(10.))
                            .text_color(on_accent)
                            .child(bookmark.clone()),
                    );
                }
                let has_description = !revision.description.is_empty();
                let description = if has_description {
                    revision.description.clone()
                } else {
                    "(no description)".to_owned()
                };
                let row_id = format!("restore-from-{}", revision.change_id);
                revision_list = revision_list.child(
                    div()
                        .id(SharedString::from(row_id.clone()))
                        .debug_selector(move || row_id.clone())
                        .w_full()
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .border_b_1()
                        .border_color(theme::surface0())
                        .cursor_pointer()
                        .when(selected, |row| row.bg(theme::surface1()))
                        .hover(|style| style.bg(theme::surface0()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(dialog) = &this.restore {
                                dialog.focus.focus(window, cx);
                            }
                            this.select_restore_source(change_id.clone(), cx);
                        }))
                        .child(top)
                        .child(
                            div()
                                .text_size(px(11.))
                                .truncate()
                                .text_color(if has_description {
                                    theme::text()
                                } else {
                                    theme::overlay()
                                })
                                .child(description),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .truncate()
                                .text_color(theme::overlay())
                                .child(format!("{} · {}", revision.author, revision.timestamp)),
                        ),
                );
            }
        }

        let left_panel = div()
            .w(px(RESTORE_LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0())
            .child(
                div().px_3().py_2().flex_none().border_b_1().border_color(theme::surface0()).child(
                    div()
                        .rounded_sm()
                        .border_1()
                        .border_color(theme::surface1())
                        .bg(theme::mantle())
                        .child(Input::new(&dialog.filter).appearance(false)),
                ),
            )
            .child(revision_list);

        let right_panel: AnyElement =
            match (&dialog.source, &dialog.preview, &dialog.preview_error, dialog.loading) {
                (Some(source), Some(preview), None, false) => {
                    let mode_button = |id: &'static str, label: &'static str, split: bool| {
                        let active = dialog.side_by_side == split;
                        div()
                            .id(id)
                            .debug_selector(move || id.to_owned())
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_size(px(11.))
                            .text_color(if active { theme::text() } else { theme::subtext() })
                            .when(active, |button| button.bg(theme::surface1()))
                            .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(dialog) = &mut this.restore {
                                    dialog.side_by_side = split;
                                    cx.notify();
                                }
                            }))
                            .child(label)
                    };
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .px_3()
                                .py_1()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .bg(theme::mantle())
                                .border_b_1()
                                .border_color(theme::surface0())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(tempest_ui::theme::mono_font())
                                        .text_size(px(11.))
                                        .text_color(theme::subtext())
                                        .child(format!("{} → {}", dialog.target, source)),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(mode_button("jj-restore-unified", "Unified", false))
                                        .child(mode_button(
                                            "jj-restore-split",
                                            "Side-by-Side",
                                            true,
                                        )),
                                ),
                        )
                        // Scope the reused diff viewer's element ids so they stay
                        // separate from the main diff viewer behind the modal.
                        .child(
                            div()
                                .id("jj-restore-diff")
                                .debug_selector(|| "jj-restore-diff".to_owned())
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .child(render_diff(Some(&preview.diff), dialog.side_by_side)),
                        )
                        .into_any_element()
                }
                (_, _, _, true) => div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .child("Loading preview…")
                    .into_any_element(),
                (_, _, Some(error), false) => div()
                    .flex_1()
                    .h_full()
                    .p_4()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(theme::red())
                            .child("Failed to load preview"),
                    )
                    .child(
                        div().text_size(px(11.)).text_color(theme::subtext()).child(error.clone()),
                    )
                    .into_any_element(),
                _ => div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(theme::subtext())
                            .child("Select a Revision"),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("Click a revision on the left to preview the changes."),
                    )
                    .into_any_element(),
            };

        let can_restore = !dialog.loading
            && dialog.preview_error.is_none()
            && dialog.preview.as_ref().is_some_and(|preview| {
                dialog.source.as_deref() == Some(preview.source.as_str())
                    && dialog.target == preview.target
                    && dialog.file == preview.file
            })
            && self.busy.is_none();
        let start_resize = |edge: ResizeEdge| {
            cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                if let Some(dialog) = &mut this.restore {
                    dialog.resize = Some((edge, event.position, dialog.width, dialog.height));
                    cx.stop_propagation();
                    cx.notify();
                }
            })
        };

        let card = div()
            .id("jj-restore-dialog")
            .debug_selector(|| "jj-restore-dialog".to_owned())
            .relative()
            .w(px(dialog.width))
            .h(px(dialog.height))
            .max_w(relative(0.95))
            .max_h(relative(0.9))
            .rounded_xl()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::base())
            .shadow_xl()
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme::text())
                            .child("Restore From…"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("Restore")
                            .child(
                                div()
                                    .font_family(tempest_ui::theme::mono_font())
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(theme::blue())
                                    .child(file_name),
                            )
                            .child("in revision")
                            .child(
                                div()
                                    .font_family(tempest_ui::theme::mono_font())
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(theme::mauve())
                                    .child(dialog.target.clone()),
                            )
                            .child("from another revision"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(left_panel)
                    .child(right_panel),
            )
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_2p5()
                    .border_t_1()
                    .border_color(theme::surface0())
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("jj-restore-cancel")
                            .debug_selector(|| "jj-restore-cancel".to_owned())
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(theme::surface0())
                            .text_size(px(12.))
                            .text_color(theme::text())
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::surface1()))
                            .on_click(cx.listener(|this, _, _, cx| this.close_restore_dialog(cx)))
                            .child("Cancel"),
                    )
                    .child(
                        div()
                            .id("jj-restore-confirm")
                            .debug_selector(|| "jj-restore-confirm".to_owned())
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .when(can_restore, |button| {
                                button
                                    .cursor_pointer()
                                    .bg(theme::mauve())
                                    .text_color(on_accent)
                                    .hover(|style| style.opacity(0.9))
                            })
                            .when(!can_restore, |button| {
                                button.bg(theme::surface1()).text_color(theme::overlay())
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if can_restore {
                                    this.confirm_restore(cx);
                                }
                            }))
                            .child("Restore"),
                    ),
            )
            .child(
                div()
                    .id("jj-restore-resize-right")
                    .debug_selector(|| "jj-restore-resize-right".to_owned())
                    .absolute()
                    .top_0()
                    .right_0()
                    .w(px(6.))
                    .h_full()
                    .cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_down(MouseButton::Left, start_resize(ResizeEdge::Right)),
            )
            .child(
                div()
                    .id("jj-restore-resize-bottom")
                    .debug_selector(|| "jj-restore-resize-bottom".to_owned())
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .h(px(6.))
                    .w_full()
                    .cursor(CursorStyle::ResizeUpDown)
                    .on_mouse_down(MouseButton::Left, start_resize(ResizeEdge::Bottom)),
            )
            .child(
                div()
                    .id("jj-restore-resize-corner")
                    .debug_selector(|| "jj-restore-resize-corner".to_owned())
                    .absolute()
                    .bottom_0()
                    .right_0()
                    .size(px(14.))
                    .cursor(CursorStyle::ResizeUpLeftDownRight)
                    .on_mouse_down(MouseButton::Left, start_resize(ResizeEdge::Corner)),
            );

        let backdrop = div()
            .id("jj-restore-backdrop")
            .debug_selector(|| "jj-restore-backdrop".to_owned())
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui_kit::black().opacity(0.5))
            .occlude()
            .track_focus(&dialog.focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => {
                        this.close_restore_dialog(cx);
                        cx.stop_propagation();
                    }
                    "down" => {
                        this.step_restore_source(1, cx);
                        cx.stop_propagation();
                    }
                    "up" => {
                        this.step_restore_source(-1, cx);
                        cx.stop_propagation();
                    }
                    "enter" => {
                        let ready = this.restore.as_ref().is_some_and(|dialog| {
                            !dialog.loading
                                && dialog.preview_error.is_none()
                                && dialog.preview.is_some()
                        });
                        if ready {
                            this.confirm_restore(cx);
                            cx.stop_propagation();
                        }
                    }
                    _ => {}
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_restore_dialog(cx)),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui_kit::MouseMoveEvent, _, cx| {
                let Some(dialog) = &mut this.restore else {
                    return;
                };
                let Some((edge, start, start_w, start_h)) = dialog.resize else {
                    return;
                };
                if event.pressed_button != Some(MouseButton::Left) {
                    dialog.resize = None;
                    return;
                }
                let dx = f32::from(event.position.x - start.x);
                let dy = f32::from(event.position.y - start.y);
                match edge {
                    ResizeEdge::Right => {
                        dialog.width = (start_w + dx * 2.).max(RESTORE_MIN_WIDTH);
                    }
                    ResizeEdge::Bottom => {
                        dialog.height = (start_h + dy * 2.).max(RESTORE_MIN_HEIGHT);
                    }
                    ResizeEdge::Corner => {
                        dialog.width = (start_w + dx * 2.).max(RESTORE_MIN_WIDTH);
                        dialog.height = (start_h + dy * 2.).max(RESTORE_MIN_HEIGHT);
                    }
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(dialog) = &mut this.restore
                        && dialog.resize.take().is_some()
                    {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
            )
            .child(card);

        Some(deferred(backdrop).with_priority(3).into_any_element())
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
            if let Some(source) = self.restore.as_ref().and_then(|dialog| dialog.source.clone()) {
                self.load_restore_preview(source, true, cx);
            }
        }
        let left = {
            let col = div()
                .w(px(self.left_width))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .border_r_1()
                .border_color(theme::surface0());
            if self.preset == Preset::SessionChanges {
                // In This Session mode, hide the revision graph and detail pane
                // so revision operations cannot conflict with the session diff.
                col.child(self.render_files(cx))
            } else {
                col.child(self.render_log(cx))
                    .children(self.render_detail(cx))
                    .child(self.render_files(cx))
            }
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
        let shown = self.diff.clone();
        let scope_key = shown.as_ref().map_or_else(|| self.scope_key(), |d| d.scope.clone());
        let diff_error = self.diff_error.clone();
        let baseline_note = self.baseline_note.clone();
        let rendered = self.rendered_markdown.render("jj-markdown", shown.as_ref());
        let diff_el = match rendered {
            Some(rendered) => rendered,
            None => self.comments.render_commented_diff(
                shown.as_ref(),
                diff_error.as_deref(),
                baseline_note.as_deref(),
                scope_key,
                self.side_by_side,
                cx,
                |view| &mut view.comments,
                |view| view.diff.as_ref(),
                |view| view.side_by_side,
                |_, action, cx| cx.emit(JjViewEvent::Comment(action)),
            ),
        };
        let tray = self.comments.render_tray(
            cx,
            |view| &mut view.comments,
            |view| view.side_by_side,
            |_, action, cx| cx.emit(JjViewEvent::Comment(action)),
            |view, path, side, line, scope, cx| view.jump_to_comment(path, side, line, scope, cx),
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
                // what they did under it, plus the optional comments tray on the right.
                div()
                    .flex_1()
                    .flex()
                    .overflow_hidden()
                    .child(left)
                    .child(edge)
                    .child(ai_context_view::column(
                        diff_el,
                        &self.ai,
                        cx,
                        |view| &mut view.ai,
                        |_, ratio, cx| cx.emit(JjViewEvent::AiPanelRatio(ratio)),
                        |_, link, modifiers, cx| {
                            cx.emit(JjViewEvent::OpenChatLink {
                                link,
                                open_externally: tempest_ui::keys::command_held(&modifiers),
                                builtin_only: modifiers.alt,
                            })
                        },
                    ))
                    .children(tray),
            )
            .children(self.render_overlay(cx))
            .children(self.render_menu(cx))
            .children(self.render_restore_dialog(cx))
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

    #[test]
    fn restore_candidates_exclude_target_and_filter_fields() {
        let rev = |id: &str, desc: &str, author: &str, bookmarks: &[&str]| Revision {
            change_id: id.into(),
            commit_id: format!("c-{id}"),
            description: desc.into(),
            author: author.into(),
            email: format!("{author}@example.com"),
            timestamp: "1 hour ago".into(),
            bookmarks: bookmarks.iter().map(|b| (*b).to_owned()).collect(),
            working_copies: Vec::new(),
            is_working_copy: false,
            is_empty: false,
            is_immutable: false,
            node_graph_prefix: "○  ".into(),
            trailing_graph_lines: Vec::new(),
        };
        let revisions = vec![
            rev("cur11111", "Current work", "Alice", &[]),
            rev("aaa22222", "Add login form", "Alice", &["feature-auth"]),
            rev("bbb33333", "Initial commit", "Bob", &["main"]),
        ];
        let ids = |query: &str| -> Vec<&str> {
            filter_restore_candidates(&revisions, "cur11111", query)
                .into_iter()
                .map(|r| r.change_id.as_str())
                .collect()
        };
        assert_eq!(ids(""), ["aaa22222", "bbb33333"]);
        assert_eq!(ids("   "), ["aaa22222", "bbb33333"]);
        assert_eq!(ids("AAA2"), ["aaa22222"]);
        assert_eq!(ids("LOGIN"), ["aaa22222"]);
        assert_eq!(ids("bob"), ["bbb33333"]);
        assert_eq!(ids("MAIN"), ["bbb33333"]);
        assert_eq!(ids("auth"), ["aaa22222"]);
        assert!(ids("cur11111").is_empty(), "the target revision is excluded");
        assert!(ids("does-not-exist").is_empty());
    }

    #[gpui_kit::test]
    fn restore_dialog_previews_changes_before_restoring(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{Modifiers, point};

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
        jj(&["describe", "-m", "First version"]);
        jj(&["bookmark", "set", "v1", "-r", "@"]);
        jj(&["new", "-m", "Second version"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        jj(&["new", "-m", "Third version"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let tool = Tool::new("jj", None, resolver);
        let (view, cx) =
            cx.add_window_view(|window, cx| JjView::new(root.clone(), tool, None, window, cx));
        cx.run_until_parked();

        view.update(cx, |view, cx| view.set_custom_revset("all()".into(), cx));
        cx.run_until_parked();
        let (first, second, current) = view.read_with(cx, |view, _| {
            let first =
                view.log.revisions.iter().find(|r| r.description == "First version").unwrap();
            let second =
                view.log.revisions.iter().find(|r| r.description == "Second version").unwrap();
            let current = view.selected_revision().unwrap();
            (first.change_id.clone(), second.change_id.clone(), current.change_id.clone())
        });

        // Show the main diff behind the dialog so both diff viewers paint together.
        view.update(cx, |view, cx| {
            view.selected_file = Some("a.txt".into());
            view.load_diff(cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.diff.is_some()));

        // A stale file row from another revision cannot open a restore into the selected one.
        view.update_in(cx, |view, window, cx| {
            view.open_restore_dialog(first.clone(), "a.txt".into(), window, cx)
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.is_none()));

        // Right-clicking the changed file opens the restore preview dialog.
        let file_row = cx.debug_bounds("jj-file-a.txt").expect("changed file is drawn").center();
        cx.simulate_mouse_down(file_row, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let dialog = view.restore.as_ref().expect("restore dialog opened");
            assert_eq!(dialog.file, "a.txt");
            assert_eq!(dialog.source, None);
            assert!(dialog.preview.is_none());
            assert!(dialog.side_by_side);
        });
        assert!(cx.debug_bounds("jj-restore-dialog").is_some());

        let first_sel: &'static str = Box::leak(format!("restore-from-{first}").into_boxed_str());
        let second_sel: &'static str = Box::leak(format!("restore-from-{second}").into_boxed_str());

        // Filtering narrows the revision list by bookmark, description, author, or id.
        view.update_in(cx, |view, window, cx| {
            let filter = view.restore.as_ref().unwrap().filter.clone();
            filter.update(cx, |input, cx| input.set_value("V1", window, cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds(first_sel).is_some());
        assert!(cx.debug_bounds(second_sel).is_none());

        // Clicking a revision loads the preview diff (what restoring would change).
        let pick_first = cx.debug_bounds(first_sel).expect("matching revision is drawn").center();
        cx.simulate_click(pick_first, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let dialog = view.restore.as_ref().unwrap();
            assert_eq!(dialog.source.as_deref(), Some(first.as_str()));
            assert!(!dialog.loading);
            let preview = dialog.preview.as_ref().expect("preview diff loaded");
            assert_eq!(
                (preview.diff.path.as_str(), preview.diff.added, preview.diff.removed),
                ("a.txt", 0, 2)
            );
        });

        // Confirming while a new preview is still loading is ignored (cannot restore unseen diff).
        view.update(cx, |view, cx| {
            view.select_restore_source(second.clone(), cx);
            assert!(view.restore.as_ref().unwrap().loading);
            view.confirm_restore(cx);
        });
        assert!(view.read_with(cx, |view, _| view.restore.is_some()));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\ntwo\nthree\n");
        cx.run_until_parked();
        // Now the preview for `second` has loaded (removing only line 3).
        view.read_with(cx, |view, _| {
            let preview = view.restore.as_ref().unwrap().preview.as_ref().unwrap();
            assert_eq!(preview.source, second);
            assert_eq!((preview.diff.added, preview.diff.removed), (0, 1));
        });

        // Editing the working copy externally and refreshing reloads the stale preview.
        let before_commit = view.read_with(cx, |view, _| {
            view.restore.as_ref().unwrap().preview.as_ref().unwrap().target_commit_id.clone()
        });
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let preview = view.restore.as_ref().unwrap().preview.as_ref().unwrap();
            assert_ne!(preview.target_commit_id, before_commit);
            assert_eq!((preview.diff.added, preview.diff.removed), (0, 2));
        });
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();

        // Toggling between Unified and Side-by-Side updates the preview viewer.
        let unified = cx.debug_bounds("jj-restore-unified").expect("unified toggle drawn").center();
        cx.simulate_click(unified, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| !view.restore.as_ref().unwrap().side_by_side));
        let split = cx.debug_bounds("jj-restore-split").expect("split toggle drawn").center();
        cx.simulate_click(split, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.as_ref().unwrap().side_by_side));

        // Horizontal scroll over a long line in the restore preview pans the
        // preview itself without the occluded background diff stealing it.
        let long_pad = "x".repeat(220);
        std::fs::write(root.join("a.txt"), format!("one\ntwo\nthree {long_pad}\n")).unwrap();
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();
        let preview_center =
            cx.debug_bounds("jj-restore-diff").expect("restore diff drawn").center();
        cx.simulate_event(gpui_kit::ScrollEvent {
            position: preview_center,
            delta: gpui_kit::ScrollDelta::Pixels(point(px(-120.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        view.read_with(cx, |view, _| {
            let preview_offset =
                view.restore.as_ref().unwrap().preview.as_ref().unwrap().diff.scroll_offset();
            let bg_offset = view.diff.as_ref().unwrap().scroll_offset();
            assert!(
                preview_offset > 50.,
                "restore preview should scroll horizontally: {preview_offset}"
            );
            assert_eq!(bg_offset, 0., "background diff behind modal must not steal scroll");
        });
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();

        // Dragging the corner resizes the dialog without dismissing it.
        let corner =
            cx.debug_bounds("jj-restore-resize-corner").expect("corner handle drawn").center();
        let (before_w, before_h) = view.read_with(cx, |view, _| {
            let d = view.restore.as_ref().unwrap();
            (d.width, d.height)
        });
        let moved = point(corner.x - px(40.), corner.y - px(30.));
        cx.simulate_mouse_down(corner, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(moved, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let d = view.restore.as_ref().expect("resizing keeps the dialog open");
            assert!(d.width < before_w && d.width >= RESTORE_MIN_WIDTH);
            assert!(d.height < before_h && d.height >= RESTORE_MIN_HEIGHT);
        });

        // Escape dismisses without changing the file.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.is_none()));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\ntwo\nthree\n");

        // Re-open, check Escape while the filter input is focused, then Cancel, then keyboard navigation.
        view.update_in(cx, |view, window, cx| {
            view.open_restore_dialog(current.clone(), "a.txt".into(), window, cx)
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.is_some()));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.is_none()));

        view.update_in(cx, |view, window, cx| {
            view.open_restore_dialog(current.clone(), "a.txt".into(), window, cx)
        });
        cx.run_until_parked();
        let cancel = cx.debug_bounds("jj-restore-cancel").expect("cancel button drawn").center();
        cx.simulate_click(cancel, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.is_none()));

        // Open once more, use keyboard Down to step to `first` (second candidate after `second`), then Enter to confirm.
        view.update_in(cx, |view, window, cx| {
            view.open_restore_dialog(current.clone(), "a.txt".into(), window, cx)
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.restore.as_ref().unwrap().source.clone()),
            Some(second.clone())
        );
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.restore.as_ref().unwrap().source.clone()),
            Some(first.clone())
        );
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert!(view.read_with(cx, |view, _| view.restore.is_none()));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\n");
        view.read_with(cx, |view, _| {
            assert_eq!(view.toast, Some((format!("Restored a.txt from {first}"), false)));
        });

        // Undo brings back the pre-restore file contents.
        view.update(cx, |view, cx| view.op("Undoing…", "Undone", cx, |jj| jj.undo()));
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one\ntwo\nthree\n");

        // In range mode, restore dialog does not open because there is no single target revision.
        view.update(cx, |view, cx| view.set_custom_revset(format!("{first}..@"), cx));
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.open_restore_dialog(current.clone(), "a.txt".into(), window, cx)
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.restore.is_none()));
    }

    #[gpui_kit::test]
    fn jj_diff_lines_can_be_commented_in_revision_and_range_modes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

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
        };
        jj(&["git", "init"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        jj(&["describe", "-m", "first"]);
        jj(&["new", "-m", "second"]);
        std::fs::write(root.join("a.txt"), "one\nTWO\nthree\n").unwrap();

        let tool = Tool::new("jj", None, resolver);
        let emitted: Rc<RefCell<Vec<DiffCommentAction>>> = Rc::default();
        let emitted_sub = emitted.clone();
        let (view, cx) =
            cx.add_window_view(|window, cx| JjView::new(root.clone(), tool, None, window, cx));
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &JjViewEvent, _| {
                if let JjViewEvent::Comment(action) = event {
                    emitted_sub.borrow_mut().push(action.clone());
                }
            })
            .detach();
        });
        cx.run_until_parked();

        // Select a.txt in range mode (default SinceBranch, where a.txt is newly added:
        // row 0 = line 1 "one", row 1 = line 2 "TWO", row 2 = line 3 "three").
        view.update(cx, |v, cx| v.select_file_for_test("a.txt", cx));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.diff_loaded_path_for_test().map(str::to_owned)),
            Some("a.txt".into())
        );
        let add = cx.debug_bounds("local-add-1-RIGHT").expect("add gutter button").center();
        cx.simulate_click(add, gpui_kit::Modifiers::none());
        cx.run_until_parked();
        view.update_in(cx, |v, window, cx| {
            v.comments_mut_for_test().set_composer_text_for_test("Check jj range", window, cx);
        });
        let submit = cx.debug_bounds("local-composer-1-RIGHT-submit").expect("submit").center();
        cx.simulate_click(submit, gpui_kit::Modifiers::none());
        cx.run_until_parked();

        assert!(emitted.borrow().iter().any(|a| matches!(
            a,
            DiffCommentAction::Add(new)
                if new.file_path == "a.txt"
                    && new.side == DiffSide::Right
                    && new.start_line == 2
                    && new.body == "Check jj range"
                    && new.scope.as_deref().is_some_and(|s| s.starts_with("jj-range:"))
        )));

        // Switch to single-revision mode (the working copy revision `second`, where
        // row 0 = context "one", row 1 = removed "two", row 2 = added "TWO").
        let current = view.read_with(cx, |v, _| {
            v.log.revisions.iter().find(|r| r.is_working_copy).unwrap().change_id.clone()
        });
        view.update(cx, |v, cx| v.select_revision(current.clone(), cx));
        cx.run_until_parked();
        view.update(cx, |v, cx| v.select_file_for_test("a.txt", cx));
        cx.run_until_parked();
        let add_old = cx.debug_bounds("local-add-1-LEFT").expect("old-line gutter button").center();
        cx.simulate_click(add_old, gpui_kit::Modifiers::none());
        cx.run_until_parked();
        view.update_in(cx, |v, window, cx| {
            v.comments_mut_for_test().set_composer_text_for_test("Check jj rev", window, cx);
        });
        let submit_old = cx.debug_bounds("local-composer-1-LEFT-submit").expect("submit").center();
        cx.simulate_click(submit_old, gpui_kit::Modifiers::none());
        cx.run_until_parked();

        assert!(emitted.borrow().iter().any(|a| matches!(
            a,
            DiffCommentAction::Add(new)
                if new.file_path == "a.txt"
                    && new.side == DiffSide::Left
                    && new.start_line == 2
                    && new.body == "Check jj rev"
                    && new.scope.as_deref() == Some(&format!("jj:{current}"))
        )));
        assert_eq!(view.read_with(cx, |v, _| v.comments_for_test().pending_count()), 0);

        // Switching to This Session hides the revision log/detail pane and uses
        // session-scoped identity in scope_key.
        assert!(
            cx.debug_bounds("jj-log").is_some(),
            "revision log should be visible before session mode"
        );
        view.update(cx, |v, cx| {
            v.set_session_request(
                Some(InsightsRequest {
                    workspace_path: root.to_string_lossy().into_owned(),
                    agent_kind: Some(tempest_history::insights::service::AgentKind::Claude),
                    session_id: Some("sess-jj-1".to_owned()),
                }),
                cx,
            );
            v.set_preset_session_for_test(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.diff_scope_key_for_test(), "session:claude:sess-jj-1");
            assert!(v.selected.is_none());
        });
        assert!(
            cx.debug_bounds("jj-log").is_none(),
            "revision log must be hidden in This Session mode"
        );
    }

    #[gpui_kit::test]
    fn jj_tray_jump_routes_through_select_revision_and_never_overwrites_target_description(
        cx: &mut gpui_kit::TestAppContext,
    ) {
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
        jj(&["git", "init"]);
        std::fs::write(root.join("a.txt"), "rev A\n").unwrap();
        jj(&["describe", "-m", "Description A"]);
        jj(&["new", "-m", "Description B"]);
        std::fs::write(root.join("b.txt"), "rev B\n").unwrap();

        let tool = Tool::new("jj", None, resolver);
        let (view, cx) =
            cx.add_window_view(|window, cx| JjView::new(root.clone(), tool, None, window, cx));
        cx.run_until_parked();

        let (rev_a, rev_b) = view.read_with(cx, |v, _| {
            let b = v
                .log
                .revisions
                .iter()
                .find(|r| r.description.contains("Description B"))
                .unwrap()
                .change_id
                .clone();
            let a = v
                .log
                .revisions
                .iter()
                .find(|r| r.description.contains("Description A"))
                .unwrap()
                .change_id
                .clone();
            (a, b)
        });

        // Select revision A, wait for its description to load, then type an unsaved draft.
        view.update(cx, |v, cx| v.select_revision(rev_a.clone(), cx));
        cx.run_until_parked();
        view.update_in(cx, |v, window, cx| {
            assert_eq!(v.description_revision.as_deref(), Some(rev_a.as_str()));
            v.description.update(cx, |input, cx| {
                input.set_value("Unsaved draft for A", window, cx);
            });
        });

        // Jump directly to a comment on revision B: must clear A's draft binding
        // immediately so save_description cannot write A's text onto B, then load B's
        // real description and target file.
        let scope_b = format!("jj:{rev_b}");
        view.update(cx, |v, cx| {
            v.jump_to_comment("b.txt".to_owned(), DiffSide::Right, 1, Some(scope_b), cx);
            assert_eq!(v.selected.as_deref(), Some(rev_b.as_str()));
            assert!(v.description_revision.is_none());
            assert!(v.diff.is_none());
            // Attempting to save before B's description loads must be a no-op.
            v.save_description(cx);
        });
        cx.run_until_parked();

        view.read_with(cx, |v, cx| {
            assert_eq!(v.selected.as_deref(), Some(rev_b.as_str()));
            assert_eq!(v.description_revision.as_deref(), Some(rev_b.as_str()));
            assert_eq!(v.description.read(cx).value(), "Description B");
            assert_eq!(v.diff_loaded_path_for_test(), Some("b.txt"));
        });
        let actual_b = jj(&["log", "--no-graph", "-r", &rev_b, "-T", "description"]);
        assert_eq!(actual_b.trim(), "Description B");
    }
}
