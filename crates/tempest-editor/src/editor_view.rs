//! The built-in editor: one file in a tab, for looking at code and making
//! small changes. Reading and writing the file happen off the main thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use gpui_kit::component::input::{
    DefinitionProvider, Editor, EditorState, GutterColumn, GutterDecorationCollection, InputEdit,
    InputEditsEvent, InputEvent, InputHit, InputHitArea, LineDecorationCollection,
    OverviewRulerDecorationCollection, Position, Rope, RopeExt, default_context_menu,
    spelling_context_menu,
};
use gpui_kit::component::input::{GoToDefinition, Redo, Search, Undo};
use gpui_kit::component::native_menu::NativeMenu;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Render, ScrollDelta,
    ScrollEvent, Subscription, Task, Window, div, point, prelude::*, px,
};
use tempest_core::config::{AppConfig, PathResolver, RepoSettings};
use tempest_core::editorconfig;
use tempest_core::files::{infer_language, is_text};
use tempest_core::formatters::{self, FormatContext, FormatResult, Formatters};
use tempest_core::import_links;
use tempest_core::layout::EditorViewState;
use tempest_core::line_changes::LineChange;
use tempest_core::vim;

use serde_json::Value;
use tempest_lsp::edits::{EditHunk, diff_hunks, map_offset};

use tempest_host_fs::{HostFs, RemoteReadError, RemoteStamp, RemoteWriteError};
use tempest_ui::lsp::{DocumentSync, LspContext, LspFormat, Provider, file_uri, uri_path};
use tempest_ui::theme;

mod blame;
mod changes;
mod language;

pub use changes::SessionBaselineContext;

/// Files larger than this are not opened: the editor holds the whole text.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// What the editor needs to know to format a file as its project wants.
#[derive(Clone)]
pub struct FormatSettings {
    pub config: AppConfig,
    /// The repository's own settings, which go over the global ones.
    pub repo: Option<RepoSettings>,
    pub worktree_path: String,
}

/// How long a format asked for outright may take.
const FORMAT_TIMEOUT: Duration = Duration::from_secs(5);

pub enum EditorViewEvent {
    /// The file gained or lost unsaved changes.
    DirtyChanged,
    /// The file was written successfully.
    Saved,
    /// Cursor, selection or scroll position moved.
    ViewStateChanged,
    /// Go to Definition or an import link led to another file.
    OpenFile { path: String, line: Option<u32> },
}

/// Inspect only the single line covering `offset` so hover/click never
/// materializes the entire buffer on the UI thread.
fn import_at_rope_offset(text: &Rope, offset: usize) -> Option<import_links::DocumentImport> {
    let point = text.offset_to_point(offset);
    let line_text = text.slice_line(point.row).to_string();
    let line_start = text.line_start_offset(point.row);
    import_links::import_in_line_at_byte(&line_text, point.row as u32, line_start, point.column)
}

/// Resolves TypeScript/JavaScript import specifiers on Cmd+hover and
/// Go to Definition, falling back to the language server when not on an
/// import or when the specifier cannot be resolved on disk.
struct ImportDefinitionProvider {
    file_path: PathBuf,
    inner: Option<Rc<Provider>>,
    edit_revision: Arc<AtomicU64>,
    last_import_uri: Rc<RefCell<Option<String>>>,
}

impl DefinitionProvider for ImportDefinitionProvider {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<lsp_types::LocationLink>>> {
        if let Some(hit) = import_at_rope_offset(text, offset) {
            let file_path = self.file_path.clone();
            let inner = self.inner.clone();
            let rope = text.clone();
            let edit_revision = self.edit_revision.clone();
            let start_revision = edit_revision.load(Ordering::Acquire);
            let last_import_uri = self.last_import_uri.clone();
            return window.spawn(cx, async move |cx| {
                let resolved =
                    cx.background_executor()
                        .spawn(async move {
                            import_links::resolve_module_path(&hit.specifier, &file_path)
                        })
                        .await;
                if let Some(resolved) = resolved {
                    let uri_str = file_uri(&resolved.to_string_lossy());
                    if let Ok(target_uri) = uri_str.parse() {
                        *last_import_uri.borrow_mut() = Some(uri_str);
                        let origin = lsp_types::Range::new(
                            lsp_types::Position::new(hit.line, hit.start_char),
                            lsp_types::Position::new(hit.line, hit.end_char),
                        );
                        let start = lsp_types::Range::default();
                        return Ok(vec![lsp_types::LocationLink {
                            origin_selection_range: Some(origin),
                            target_uri,
                            target_range: start,
                            target_selection_range: start,
                        }]);
                    }
                }
                // Do not flush a stale Rope to LSP if the buffer changed during resolution.
                if edit_revision.load(Ordering::Acquire) != start_revision {
                    return Ok(Vec::new());
                }
                *last_import_uri.borrow_mut() = None;
                let Some(inner) = inner else {
                    return Ok(Vec::new());
                };
                let task = cx.update(|window, cx| inner.definitions(&rope, offset, window, cx))?;
                task.await
            });
        }
        *self.last_import_uri.borrow_mut() = None;
        match &self.inner {
            Some(inner) => inner.definitions(text, offset, window, cx),
            None => Task::ready(Ok(Vec::new())),
        }
    }
}

fn capture_view_state(state: &EditorState) -> EditorViewState {
    let text = state.text();
    let range = state.selected_range();
    let reversed = state.is_selection_reversed();
    let (anchor_offset, head_offset) =
        if reversed { (range.end, range.start) } else { (range.start, range.end) };
    let cursor = text.offset_to_position(head_offset);
    let (anchor_line, anchor_column) = if anchor_offset != head_offset {
        let anchor = text.offset_to_position(anchor_offset);
        (Some(anchor.line), Some(anchor.character))
    } else {
        (None, None)
    };
    let scroll = state.scroll_offset();
    let scroll_left = -f64::from(f32::from(scroll.x));
    let scroll_top = -state.scroll_y_f64();
    EditorViewState {
        cursor_line: cursor.line,
        cursor_column: cursor.character,
        anchor_line,
        anchor_column,
        scroll_left,
        scroll_top,
    }
    .sanitized()
}

fn apply_view_state(
    state: &mut EditorState,
    view_state: &EditorViewState,
    cx: &mut Context<EditorState>,
) {
    let view_state = view_state.clone().sanitized();
    let text = state.text().clone();
    let head =
        text.position_to_offset(&Position::new(view_state.cursor_line, view_state.cursor_column));
    if let Some((anchor_line, anchor_col)) = view_state.anchor() {
        let anchor = text.position_to_offset(&Position::new(anchor_line, anchor_col));
        let range = anchor.min(head)..anchor.max(head);
        state.set_selected_range_with_direction(range, head < anchor, cx);
    } else {
        state.set_selected_range(head..head, cx);
    }
    state.set_scroll_offset(
        point(px(-(view_state.scroll_left as f32)), px(-(view_state.scroll_top as f32))),
        cx,
    );
    state.set_scroll_y_f64(-view_state.scroll_top, cx);
}

#[derive(Clone)]
pub(super) enum FileStore {
    Local(PathBuf),
    Remote { host: HostFs, remote_path: String },
}

#[derive(Clone, PartialEq, Eq)]
enum FileStamp {
    Local(SystemTime),
    /// Confirmed absent on disk (e.g. after discarding an untracked file).
    /// Saving uses exclusive creation (`create_new(true)`) so a file recreated
    /// externally before Save is never silently overwritten.
    LocalMissing,
    Remote(RemoteStamp),
    /// Confirmed absent on the remote host; saving passes `"MISSING"` so an
    /// externally recreated file triggers `ChangedOnDisk`.
    RemoteMissing,
}

enum ReloadRead {
    Ok(String, Option<FileStamp>),
    /// Confirmed absent (`NotFound`) on disk or remote host.
    Missing,
    /// Transient transport error, permission failure, binary/oversized file, etc.
    Error(String),
}

#[derive(Clone, PartialEq, Eq)]
enum PollStamp {
    Local(SystemTime),
    RemoteStat(String),
}

impl FileStore {
    fn read_with_stamp(&self) -> (Result<String, String>, Option<FileStamp>) {
        match self {
            FileStore::Local(path) => (read(path), modified(path).map(FileStamp::Local)),
            FileStore::Remote { host, remote_path } => match host.read_file(remote_path) {
                Ok((text, stamp)) => (Ok(text), Some(FileStamp::Remote(stamp))),
                Err(error) => (Err(error), None),
            },
        }
    }

    fn read_for_reload(&self) -> ReloadRead {
        match self {
            FileStore::Local(path) => match read(path) {
                Ok(text) => ReloadRead::Ok(text, modified(path).map(FileStamp::Local)),
                Err(error) => match std::fs::symlink_metadata(path) {
                    Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                        ReloadRead::Missing
                    }
                    _ => ReloadRead::Error(error),
                },
            },
            FileStore::Remote { host, remote_path } => match host.read_file_checked(remote_path) {
                Ok((text, stamp)) => ReloadRead::Ok(text, Some(FileStamp::Remote(stamp))),
                Err(RemoteReadError::Missing) => ReloadRead::Missing,
                Err(RemoteReadError::Other(error)) => ReloadRead::Error(error),
            },
        }
    }

    fn poll_stamp(&self) -> Option<PollStamp> {
        match self {
            FileStore::Local(path) => modified(path).map(PollStamp::Local),
            FileStore::Remote { host, remote_path } => {
                host.file_stat(remote_path).map(PollStamp::RemoteStat)
            }
        }
    }

    fn save_bytes(
        &self,
        bytes: &[u8],
        known: Option<&FileStamp>,
    ) -> Result<Option<FileStamp>, SaveError> {
        match self {
            FileStore::Local(path) => {
                if matches!(known, Some(FileStamp::LocalMissing)) {
                    // Write and sync a private sibling temp file first, then
                    // publish atomically without replacement so a write error
                    // leaves no partial file and a competing creation returns
                    // `ChangedOnDisk`.
                    return write_exclusive_atomic(path, bytes);
                }
                let now = modified(path).map(FileStamp::Local);
                if now.is_some() && known.is_some() && now.as_ref() != known {
                    return Err(SaveError::ChangedOnDisk(now));
                }
                write_in_place(path, bytes)
                    .map(|()| modified(path).map(FileStamp::Local))
                    .map_err(|error| SaveError::Write(error.to_string()))
            }
            FileStore::Remote { host, remote_path } => {
                let expected = match known {
                    Some(FileStamp::Remote(stamp)) => Some(stamp.cksum.as_str()),
                    Some(FileStamp::RemoteMissing) => Some("MISSING"),
                    _ => None,
                };
                match host.write_file_checked(remote_path, bytes, expected) {
                    Ok(stamp) => Ok(Some(FileStamp::Remote(stamp))),
                    Err(RemoteWriteError::ChangedOnDisk) => Err(SaveError::ChangedOnDisk(None)),
                    Err(RemoteWriteError::MissingOnDisk) => Err(SaveError::MissingOnDisk),
                    Err(RemoteWriteError::PermissionDenied) => {
                        Err(SaveError::Write("Permission denied".to_owned()))
                    }
                    Err(RemoteWriteError::Other(error)) => Err(SaveError::Write(error)),
                }
            }
        }
    }

    fn canonical(&self) -> Option<PathBuf> {
        match self {
            FileStore::Local(path) => canonicalize_or_ancestor(path),
            FileStore::Remote { host, remote_path } => {
                host.canonicalize_path(remote_path).map(PathBuf::from)
            }
        }
    }

    fn poll_interval(&self) -> Duration {
        match self {
            FileStore::Local(_) => DISK_CHECK,
            FileStore::Remote { .. } => REMOTE_DISK_CHECK,
        }
    }

    fn is_remote(&self) -> bool {
        matches!(self, FileStore::Remote { .. })
    }

    fn remote_machine(&self) -> Option<&str> {
        match self {
            FileStore::Local(_) => None,
            FileStore::Remote { host, .. } => Some(host.machine()),
        }
    }

    fn rebind_client(&self, client: tempest_hc::HcClient) {
        if let FileStore::Remote { host, .. } = self {
            host.rebind_client(client);
        }
    }
}

/// Canonicalize `path` on a background thread, falling back to canonicalizing
/// the nearest existing ancestor and re-attaching remaining components (for
/// new/unsaved files under symlinked paths like `/var` vs `/private/var`).
/// Never call this on the main UI thread.
pub fn canonicalize_or_ancestor(path: &Path) -> Option<PathBuf> {
    if let Ok(c) = std::fs::canonicalize(path) {
        return Some(c);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for comp in tail.into_iter().rev() {
                canon.push(comp);
            }
            return Some(canon);
        }
        cur = parent;
    }
    None
}

pub type WorktreeGuard = (Arc<AtomicU64>, (tempest_core::config::Paths, String));

/// Shared registry mapping local worktree paths to monotonic edit/save epochs
/// and off-thread-cached canonical roots. All UI-thread lookups are pure
/// in-memory prefix checks; filesystem canonicalization happens strictly on
/// background executors.
#[derive(Debug)]
pub struct WorktreeGuardRegistry {
    paths: tempest_core::config::Paths,
    epochs: HashMap<String, Arc<AtomicU64>>,
    canon_roots: HashMap<String, PathBuf>,
    deleting_worktrees: HashSet<String>,
    /// Live `(raw_path, canonical_path, dirty)` state of open local editors.
    editor_states: HashMap<u64, (PathBuf, Option<PathBuf>, bool)>,
    next_editor_reg_id: u64,
}

impl WorktreeGuardRegistry {
    pub fn new(paths: tempest_core::config::Paths) -> Self {
        Self {
            paths,
            epochs: HashMap::new(),
            canon_roots: HashMap::new(),
            deleting_worktrees: HashSet::new(),
            editor_states: HashMap::new(),
            next_editor_reg_id: 0,
        }
    }

    pub(crate) fn upsert_editor(
        &mut self,
        id: Option<u64>,
        raw: PathBuf,
        canon: Option<PathBuf>,
        dirty: bool,
    ) -> u64 {
        let id = id.unwrap_or_else(|| {
            self.next_editor_reg_id = self.next_editor_reg_id.wrapping_add(1).max(1);
            self.next_editor_reg_id
        });
        self.editor_states.insert(id, (raw, canon, dirty));
        id
    }

    pub(crate) fn unregister_editor(&mut self, id: u64) {
        self.editor_states.remove(&id);
    }

    /// Background-thread check: returns true if any open local editor for
    /// `canon_target` (including newly opened editors and symlink aliases) is dirty.
    pub fn is_file_dirty(registry: &Arc<Mutex<Self>>, canon_target: &Path) -> bool {
        let unresolved: Vec<PathBuf> = {
            let guard = registry.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for (raw, canon, dirty) in guard.editor_states.values() {
                if !*dirty {
                    continue;
                }
                if canon.as_deref() == Some(canon_target) || raw == canon_target {
                    return true;
                }
                out.push(raw.clone());
            }
            out
        };
        unresolved.into_iter().any(|p| std::fs::canonicalize(&p).is_ok_and(|c| c == canon_target))
    }

    pub fn ensure_epoch(&mut self, wt_path: &str) -> Arc<AtomicU64> {
        self.epochs.entry(wt_path.to_owned()).or_insert_with(|| Arc::new(AtomicU64::new(0))).clone()
    }

    pub fn register_local_worktree(&mut self, wt_path: &str) {
        if !tempest_core::hosts::is_host_path(wt_path) {
            self.epochs.entry(wt_path.to_owned()).or_insert_with(|| Arc::new(AtomicU64::new(0)));
        }
    }

    pub fn insert_canon_root(&mut self, wt_path: String, canon: PathBuf) {
        self.canon_roots.insert(wt_path, canon);
    }

    pub fn remove_canon_root(&mut self, wt_path: &str) {
        self.canon_roots.remove(wt_path);
    }

    pub fn mark_deleting(&mut self, wt_path: String) {
        self.register_local_worktree(&wt_path);
        self.deleting_worktrees.insert(wt_path);
    }

    pub fn unmark_deleting(&mut self, wt_path: &str) {
        self.deleting_worktrees.remove(wt_path);
    }

    /// Pure in-memory match against known local worktrees and cached canonical
    /// roots. Safe to call on the main UI thread (zero filesystem I/O).
    pub fn guards_in_memory(
        &mut self,
        owner_worktree: Option<&str>,
        target_path: &Path,
        canon_target: Option<&Path>,
    ) -> Vec<WorktreeGuard> {
        let mut targets: Vec<String> = Vec::new();
        if let Some(wt) = owner_worktree
            && !tempest_core::hosts::is_host_path(wt)
        {
            targets.push(wt.to_owned());
        }
        let matching: Vec<String> = self
            .epochs
            .keys()
            .filter(|wt| {
                if tempest_core::hosts::is_host_path(wt) {
                    return false;
                }
                if target_path.starts_with(Path::new(wt.as_str())) {
                    return true;
                }
                if let Some(canon_file) = canon_target
                    && let Some(canon_wt) = self.canon_roots.get(wt.as_str())
                {
                    return canon_file.starts_with(canon_wt);
                }
                false
            })
            .cloned()
            .collect();
        targets.extend(matching);
        targets.sort();
        targets.dedup();
        let paths = self.paths.clone();
        targets
            .into_iter()
            .map(|wt| {
                let epoch = self.ensure_epoch(&wt);
                (epoch, (paths.clone(), wt))
            })
            .collect()
    }

    /// Background-thread guard resolution: canonicalizes `target_path` (the
    /// file itself) and any actively-deleting local worktrees missing from the
    /// cache, without touching unrelated worktree volumes.
    pub fn resolve_guards_on_background(
        registry: &Arc<Mutex<Self>>,
        owner_worktree: Option<&str>,
        target_path: &Path,
    ) -> (Option<PathBuf>, Vec<WorktreeGuard>) {
        let canon_target = canonicalize_or_ancestor(target_path);
        let uncached_deleting: Vec<String> = {
            let guard = registry.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .deleting_worktrees
                .iter()
                .filter(|wt| {
                    !tempest_core::hosts::is_host_path(wt)
                        && !guard.canon_roots.contains_key(wt.as_str())
                })
                .cloned()
                .collect()
        };
        let resolved_deleting: Vec<(String, PathBuf)> = uncached_deleting
            .into_iter()
            .filter_map(|wt| std::fs::canonicalize(&wt).ok().map(|c| (wt, c)))
            .collect();
        let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
        for (wt, canon) in resolved_deleting {
            guard.canon_roots.insert(wt, canon);
        }
        let guards = guard.guards_in_memory(owner_worktree, target_path, canon_target.as_deref());
        (canon_target, guards)
    }
}

enum Content {
    Loading,
    Failed(String),
    Ready(Entity<EditorState>),
}

pub struct EditorView {
    path: PathBuf,
    store: FileStore,
    content: Content,
    dirty: bool,
    /// Cross-thread mirror of `dirty` so background Keep Phase-2 checks can
    /// detect edits made in another window before committing worktree removal.
    dirty_atom: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic cross-thread counter bumped on every buffer change and save so
    /// Keep Phase-2 and teardown detect an edit+save sequence that cleared `dirty`.
    change_epoch: Arc<AtomicU64>,
    /// Shared registry of local worktree epochs and cached canonical roots.
    worktree_guard_registry: Option<Arc<Mutex<WorktreeGuardRegistry>>>,
    /// Unique registration ID inside `worktree_guard_registry` for live
    /// per-file dirty/edit tracking across background Replace/Undo.
    editor_reg_id: Option<u64>,
    /// Local worktree owning the tab hosting this editor (if any).
    worktree_guard_owner: Option<String>,
    /// Worktree-level `(epoch, (paths, worktree_path))` guards for BOTH the
    /// tab's owning worktree and any known local worktree containing this file,
    /// sorted by worktree path. Every edit bumps every guard's epoch, and
    /// `save()` resolves guards off-thread and holds the shared per-worktree
    /// locks around the local disk write + epoch bump, strictly interlocking
    /// with Keep Phase 2's exclusive lock.
    worktree_guards: Vec<WorktreeGuard>,
    /// Why the last save or format failed, shown until the next one works.
    notice: Option<String>,
    /// The settings that decide how the file is formatted.
    format: Option<FormatSettings>,
    /// When the file was last written, as of our last read or save of it.
    disk: Option<FileStamp>,
    /// Most recent stamp observed by background polling, kept separate from
    /// `disk` so a failed reload never advances the loaded-content stamp.
    observed_poll: Option<PollStamp>,
    /// The file changed on disk while there were unsaved changes here.
    changed_on_disk: bool,
    /// Held by the save that is running; the next waits for it.
    saving: std::sync::Arc<futures::lock::Mutex<()>>,
    /// How many times a save has found the file changed on disk.
    conflicts: u64,
    /// How to reach the file's language server, if servers are in use.
    lsp: Option<LspContext>,
    /// The link to that server, once the file is open and has one.
    sync: Option<Rc<DocumentSync>>,
    /// A change is waiting to be sent to the server.
    sync_scheduled: bool,
    /// Session-insights context when opened to mark a coding-agent session's changes.
    session_baseline: Option<SessionBaselineContext>,
    /// The file's baseline (before this session, or its last commit).
    baseline: changes::BaselineState,
    /// Counts baseline fetches so a late answer is ignored.
    baseline_request: u64,
    /// Counts line-change diffs so a late answer is ignored.
    changes_request: u64,
    /// Counts baseline-vs-buffer diff overlay layouts so a late answer is ignored.
    diff_request: u64,
    /// Counts background syntax-colour jobs for the gutter hover card.
    hover_request: u64,
    /// Incremented whenever the editor text changes, for O(1) stale-diff checks.
    text_revision: u64,
    /// Changed line ranges against the baseline, in current 1-based line numbers.
    line_changes: Vec<LineChange>,
    /// Lines added and removed since the baseline.
    changes: (usize, usize),
    /// The marks for changed lines, in the gutter, on the scrollbar, and line tint.
    gutter: GutterDecorationCollection,
    ruler: OverviewRulerDecorationCollection,
    line_tint: Option<LineDecorationCollection>,
    /// Scroll to the first change once session markers arrive (skipped if opened at a line).
    reveal_first: bool,
    revealed_first: bool,
    /// Hover card over a gutter change mark showing the baseline lines.
    gutter_hover: Option<changes::GutterHover>,
    /// Read-only baseline-vs-buffer diff shown over the editor.
    diff_view: Option<changes::DiffOverlay>,
    /// The marks are due to be recomputed.
    marks_scheduled: bool,
    /// Active left-side Git Annotate (`git blame`) state.
    blame: Option<blame::BlameState>,
    /// Counts background `git blame` runs so stale results are dropped.
    blame_request: u64,
    /// A debounced `git blame` refresh is pending after buffer edits.
    blame_refresh_scheduled: bool,
    /// Generation counter cancelling obsolete edit debounce timers on refresh or close.
    blame_timer_gen: u64,
    /// Lightweight hover card for the row under the pointer in the blame gutter.
    blame_hover: Option<blame::BlameHover>,
    /// Pinned interactive commit detail card opened by clicking a blame row.
    blame_pinned: Option<blame::BlamePinned>,
    /// Counts background `git show` fetches for the pinned commit card.
    blame_detail_request: u64,
    /// User toggled Git Annotate while the file was still loading.
    pending_blame_on_load: bool,
    /// Vim keys, when the settings ask for them.
    vim: Option<vim::Vim>,
    /// Where the file really is, links followed: what it is known by
    /// when a change to several files looks for the editors open on them.
    canonical: Option<PathBuf>,
    /// A list over the text to pick from: references, or symbols.
    picker: Option<language::Picker>,
    /// The new name being asked for.
    rename: Option<language::RenameAsk>,
    /// The signature of the call whose arguments are being typed.
    signature: Option<tempest_lsp::features::Signature>,
    /// Counts the requests for one, so that a late answer is not shown.
    signature_asked: u64,
    /// Where the cursor was, and how long the text, when it was last asked for.
    signature_at: (usize, usize),
    /// The characters after which the server is asked for one; `None`
    /// until the server has said.
    signature_triggers: Option<Vec<char>>,
    /// The characters after which the server formats as the user types;
    /// `None` until the server has said.
    on_type_triggers: Option<Vec<char>>,
    /// Set by `on_paste` right before the editor inserts clipboard text so
    /// `after_edits` knows the incoming edit is a paste.
    pending_paste: bool,
    /// Set by `capture_action` on Undo/Redo right before the editor replays
    /// history so `after_edits` does not treat reinserted characters as typing.
    pending_history_replay: bool,
    /// Set right before a programmatic `replace_all` (formatting or rename)
    /// so its resulting `InputEditsEvent` does not re-trigger auto-formatting.
    ignore_next_edit: bool,
    /// Monotonic edit counter shared with in-flight formatting workers and
    /// delayed import fallbacks so stale requests skip `didChange` and stale
    /// results are never applied even if the user edits and undoes back to
    /// the same bytes.
    edit_revision: Arc<AtomicU64>,
    /// Something to tell the user that is not a failure, until the next change.
    said: Option<String>,
    /// Last known cursor, selection and scroll position; also holds the
    /// initial restored state until the editor has painted once.
    last_view_state: Option<EditorViewState>,
    /// Monotonic counter for Cmd+click import resolutions, so an older
    /// slow resolution never overrides a newer click.
    import_click_gen: u64,
    focus: FocusHandle,
    attached_window: Option<gpui_kit::AnyWindowHandle>,
    /// Result of initial file load if the original window closed before it landed.
    pending_initial_load: Option<PendingInitialLoad>,
    /// Formatted text saved while windowless, waiting to sync into the buffer on rebind.
    pending_saved_text: Option<(u64, String)>,
    /// Line jump requested while the editor was still loading.
    pending_go_to_line: Option<u32>,
    _changes: Option<Subscription>,
    _edits: Option<Subscription>,
    _moves: Option<Subscription>,
}

impl EventEmitter<EditorViewEvent> for EditorView {}

/// The name the highlighter knows a language by, from Tempest's name for it.
pub use tempest_ui::widgets::highlighter_language;

fn modified(path: &PathBuf) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok()
}

/// How many lines `ctrl-d` and its kin take a page to be.
const VIM_PAGE_LINES: usize = 40;

/// How long after a change the changed-line marks are recomputed.
const MARKS_DELAY: Duration = Duration::from_millis(250);

/// How long after a change the language server is told of it.
const SYNC_DELAY: Duration = Duration::from_millis(150);

/// How often an open file is checked for changes made elsewhere: an agent
/// in the next pane, usually.
const DISK_CHECK: Duration = Duration::from_secs(1);
/// How often an open file on an SSH host is checked for remote changes.
const REMOTE_DISK_CHECK: Duration = Duration::from_secs(3);

/// Why a save did not happen.
#[derive(Clone)]
struct PendingInitialLoad {
    text: Result<String, String>,
    written: Option<FileStamp>,
    canonical: Option<PathBuf>,
    line: Option<u32>,
    restored: Option<EditorViewState>,
}

#[derive(Clone)]
enum SaveError {
    /// The file is not as we last saw it; it was changed at this stamp.
    ChangedOnDisk(Option<FileStamp>),
    /// The remote file was deleted on the host since we last read or saved it.
    MissingOnDisk,
    Write(String),
}

/// Write `bytes` to a private sibling temp file, `sync_all`, and publish at
/// `path` atomically without replacing any existing file (`hard_link` on Unix),
/// cleaning up the temp file on every exit path.
fn write_exclusive_atomic(path: &PathBuf, bytes: &[u8]) -> Result<Option<FileStamp>, SaveError> {
    use std::io::Write as _;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp = parent.join(format!(".tempest-new-{}.tmp", uuid::Uuid::new_v4().simple()));

    #[cfg(unix)]
    let open_res = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)
    };
    #[cfg(not(unix))]
    let open_res = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp);

    let mut file = open_res.map_err(|error| SaveError::Write(error.to_string()))?;
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(SaveError::Write(error.to_string()));
    }

    let publish = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match publish {
        Ok(()) => Ok(modified(path).map(FileStamp::Local)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(SaveError::ChangedOnDisk(modified(path).map(FileStamp::Local)))
        }
        Err(error) => Err(SaveError::Write(error.to_string())),
    }
}

pub use tempest_core::files::{replace_file, write_in_place};

pub fn read(path: &PathBuf) -> Result<String, String> {
    use std::io::Read as _;
    // A pipe or a device would never finish being read.
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("This is not a file that can be opened here.".to_owned());
    }
    let too_large =
        |size: u64| format!("This file is too large to open here ({} MB).", size / (1024 * 1024));
    if metadata.len() > MAX_BYTES {
        return Err(too_large(metadata.len()));
    }
    // The limit holds for what is read, whatever the file has grown to since.
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    if !is_text(&bytes) {
        return Err("This file is not text.".to_owned());
    }
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

impl EditorView {
    /// Open `path`, jumping to `line` (1-based) if given, else restoring
    /// `view_state` (cursor, selection and scroll position) if given.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        path: PathBuf,
        line: Option<u32>,
        view_state: Option<EditorViewState>,
        lsp: Option<LspContext>,
        format: Option<FormatSettings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::open(path, line, view_state, lsp, format, None, window, cx)
    }

    /// Open `path`, optionally restoring `view_state` or marking changes
    /// against a coding-agent session's pre-session baseline.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        path: PathBuf,
        line: Option<u32>,
        view_state: Option<EditorViewState>,
        lsp: Option<LspContext>,
        format: Option<FormatSettings>,
        session_baseline: Option<SessionBaselineContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = FileStore::Local(path.clone());
        Self::with_store(path, store, line, view_state, lsp, format, session_baseline, window, cx)
    }

    /// Open a file on an SSH host through herdr-core.
    #[allow(clippy::too_many_arguments)]
    pub fn new_remote(
        host_path: String,
        host: HostFs,
        remote_path: String,
        line: Option<u32>,
        view_state: Option<EditorViewState>,
        lsp: Option<LspContext>,
        format: Option<FormatSettings>,
        session_baseline: Option<SessionBaselineContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = FileStore::Remote { host, remote_path };
        Self::with_store(
            PathBuf::from(host_path),
            store,
            line,
            view_state,
            lsp,
            format,
            session_baseline,
            window,
            cx,
        )
    }

    /// An editor that immediately shows an error (for example, a host file
    /// opened while herdr-core is not running).
    pub fn failed(path: PathBuf, error: String, cx: &mut Context<Self>) -> Self {
        Self {
            store: FileStore::Local(path.clone()),
            path,
            content: Content::Failed(error),
            dirty: false,
            dirty_atom: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            change_epoch: Arc::new(AtomicU64::new(0)),
            worktree_guard_registry: None,
            editor_reg_id: None,
            worktree_guard_owner: None,
            worktree_guards: Vec::new(),
            notice: None,
            vim: None,
            format: None,
            disk: None,
            observed_poll: None,
            changed_on_disk: false,
            saving: Default::default(),
            conflicts: 0,
            lsp: None,
            sync: None,
            sync_scheduled: false,
            session_baseline: None,
            baseline: changes::BaselineState::None,
            baseline_request: 0,
            changes_request: 0,
            diff_request: 0,
            hover_request: 0,
            text_revision: 0,
            line_changes: Vec::new(),
            changes: (0, 0),
            gutter: GutterDecorationCollection::default(),
            ruler: OverviewRulerDecorationCollection::default(),
            line_tint: None,
            reveal_first: false,
            revealed_first: false,
            gutter_hover: None,
            diff_view: None,
            marks_scheduled: false,
            blame: None,
            blame_request: 0,
            blame_refresh_scheduled: false,
            blame_timer_gen: 0,
            blame_hover: None,
            blame_pinned: None,
            blame_detail_request: 0,
            pending_blame_on_load: false,
            canonical: None,
            picker: None,
            rename: None,
            signature: None,
            signature_asked: 0,
            signature_at: (0, 0),
            signature_triggers: None,
            on_type_triggers: None,
            pending_paste: false,
            pending_history_replay: false,
            ignore_next_edit: false,
            edit_revision: Arc::new(AtomicU64::new(0)),
            said: None,
            last_view_state: None,
            import_click_gen: 0,
            focus: cx.focus_handle(),
            attached_window: None,
            pending_initial_load: None,
            pending_saved_text: None,
            pending_go_to_line: None,
            _changes: None,
            _edits: None,
            _moves: None,
        }
    }

    /// Rebind window-scoped subscriptions and background tasks after this
    /// editor tab moves to another window, preserving buffer and dirty state.
    pub fn rebind_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        let changed = self.attached_window != Some(handle);
        self.attached_window = Some(handle);
        if let Some(pending) = self.pending_initial_load.take() {
            self.disk = pending.written;
            self.observed_poll = None;
            self.canonical = pending.canonical;
            self.refresh_worktree_guards_in_memory();
            self.loaded(pending.text, pending.line, pending.restored, window, cx);
        }
        if let Some((rev, text)) = self.pending_saved_text.take()
            && self.current_revision() == rev
        {
            self.replace_text(&text, window, cx);
        }
        if changed && let Content::Ready(state) = &self.content {
            let state = state.clone();
            self._edits = Some(cx.subscribe_in(
                &state,
                window,
                |this, _, event: &InputEditsEvent, window, cx| {
                    this.after_edits(event, window, cx);
                },
            ));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn with_store(
        path: PathBuf,
        store: FileStore,
        line: Option<u32>,
        view_state: Option<EditorViewState>,
        lsp: Option<LspContext>,
        format: Option<FormatSettings>,
        session_baseline: Option<SessionBaselineContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let reveal_first = session_baseline.is_some() && line.is_none();
        let initial_baseline = if session_baseline.is_some() {
            changes::BaselineState::Loading
        } else {
            changes::BaselineState::None
        };
        let initial_view_state =
            if reveal_first { None } else { view_state.map(EditorViewState::sanitized) };
        let restored = initial_view_state.clone();
        let backing = store.clone();
        let initial_window = window.window_handle();
        cx.spawn(async move |this, cx| {
            let reading = backing.clone();
            let ((text, written), canonical) = cx
                .background_executor()
                .spawn(async move { (reading.read_with_stamp(), reading.canonical()) })
                .await;
            let target = this
                .read_with(cx, |this, _| this.attached_window)
                .ok()
                .flatten()
                .unwrap_or(initial_window);
            let opened = target.update(cx, |_, window, cx| {
                this.update(cx, |this, cx| {
                    this.disk = written.clone();
                    this.observed_poll = None;
                    this.canonical = canonical.clone();
                    this.refresh_worktree_guards_in_memory();
                    this.loaded(text.clone(), line, restored.clone(), window, cx)
                })
            });
            match opened {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                // Original window closed while the initial read was in flight:
                // stash the result so `rebind_window` hydrates it on reopen,
                // and keep the disk watcher alive.
                Err(_) => {
                    let stored = this.update(cx, |this, cx| {
                        this.pending_initial_load =
                            Some(PendingInitialLoad { text, written, canonical, line, restored });
                        cx.notify();
                    });
                    if stored.is_err() {
                        return;
                    }
                }
            }
            let interval = backing.poll_interval();
            // Then watch for changes made elsewhere, for as long as the tab lives.
            // Keep polling even while the editor's worktree is parked (its last
            // window closed); once rebound to a new window it resumes checking.
            loop {
                cx.background_executor().timer(interval).await;
                let checking = backing.clone();
                let written =
                    cx.background_executor().spawn(async move { checking.poll_stamp() }).await;
                let Ok(target) = this.read_with(cx, |this, _| this.attached_window) else {
                    return;
                };
                let Some(target) = target else {
                    continue;
                };
                match target.update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| this.disk_checked(written, window, cx))
                }) {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return,
                    // The previous window closed while this editor is parked; stay
                    // alive until `rebind_window` attaches a new window.
                    Err(_) => {
                        if this.upgrade().is_none() {
                            return;
                        }
                    }
                }
            }
        })
        .detach();
        Self {
            path,
            store,
            content: Content::Loading,
            dirty: false,
            dirty_atom: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            change_epoch: Arc::new(AtomicU64::new(0)),
            worktree_guard_registry: None,
            editor_reg_id: None,
            worktree_guard_owner: None,
            worktree_guards: Vec::new(),
            notice: None,
            vim: format
                .as_ref()
                .is_some_and(|format| format.config.monaco_vim_mode == Some(true))
                .then(vim::Vim::new),
            format,
            disk: None,
            observed_poll: None,
            changed_on_disk: false,
            saving: Default::default(),
            conflicts: 0,
            lsp,
            sync: None,
            sync_scheduled: false,
            session_baseline,
            baseline: initial_baseline,
            baseline_request: 0,
            changes_request: 0,
            diff_request: 0,
            hover_request: 0,
            text_revision: 0,
            line_changes: Vec::new(),
            changes: (0, 0),
            gutter: GutterDecorationCollection::default(),
            ruler: OverviewRulerDecorationCollection::default(),
            line_tint: None,
            reveal_first,
            revealed_first: false,
            gutter_hover: None,
            diff_view: None,
            marks_scheduled: false,
            blame: None,
            blame_request: 0,
            blame_refresh_scheduled: false,
            blame_timer_gen: 0,
            blame_hover: None,
            blame_pinned: None,
            blame_detail_request: 0,
            pending_blame_on_load: false,
            canonical: None,
            picker: None,
            rename: None,
            signature: None,
            signature_asked: 0,
            signature_at: (0, 0),
            signature_triggers: None,
            on_type_triggers: None,
            pending_paste: false,
            pending_history_replay: false,
            ignore_next_edit: false,
            edit_revision: Arc::new(AtomicU64::new(0)),
            said: None,
            last_view_state: if line.is_some_and(|l| l > 0) { None } else { initial_view_state },
            import_click_gen: 0,
            focus: cx.focus_handle(),
            attached_window: Some(initial_window),
            pending_initial_load: None,
            pending_saved_text: None,
            pending_go_to_line: None,
            _changes: None,
            _edits: None,
            _moves: None,
        }
    }

    fn loaded(
        &mut self,
        text: Result<String, String>,
        line: Option<u32>,
        view_state: Option<EditorViewState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pending_line = self.pending_go_to_line.take();
        let view_state = if pending_line.is_some() { None } else { view_state };
        let line = pending_line.or(line);
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                self.content = Content::Failed(error);
                if std::mem::take(&mut self.pending_blame_on_load) {
                    self.said = None;
                    self.notice = Some(
                        "Git Annotate: Cannot annotate a file that failed to load.".to_owned(),
                    );
                }
                cx.notify();
                return;
            }
        };
        let path = self.path.to_string_lossy().into_owned();
        self.sync = self.lsp.as_ref().and_then(|lsp| {
            DocumentSync::open(
                lsp.registry.clone(),
                &lsp.workspace_path,
                &path,
                infer_language(&path),
                &text,
            )
        });
        let language = highlighter_language(&path);
        let had_focus = self.focus.is_focused(window);
        let state = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .line_number(true)
                .searchable(true)
                .default_value(text)
        });
        self._changes = Some(cx.subscribe(&state, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur) {
                this.hide_signature(cx);
                this.clear_gutter_hover(cx);
                this.clear_blame_hover(cx);
            }
            if !matches!(event, InputEvent::Change) {
                return;
            }
            this.text_revision = this.text_revision.wrapping_add(1);
            this.change_epoch.fetch_add(1, Ordering::AcqRel);
            this.refresh_worktree_guards_in_memory();
            for (wt_epoch, _) in &this.worktree_guards {
                wt_epoch.fetch_add(1, Ordering::AcqRel);
            }
            this.said = None;
            this.revealed_first = true;
            this.clear_gutter_hover(cx);
            this.schedule_sync(cx);
            this.signature_after_change(cx);
            this.schedule_marks(cx);
            this.schedule_blame_refresh(cx);
            if !this.dirty {
                this.dirty = true;
                this.dirty_atom.store(true, Ordering::Release);
                cx.emit(EditorViewEvent::DirtyChanged);
                cx.notify();
            }
            this.sync_file_registry();
        }));
        // Incremental edit events carry the exact byte spans needed for
        // format-on-paste and format-on-type.
        self._edits = Some(cx.subscribe_in(
            &state,
            window,
            |this, _, event: &InputEditsEvent, window, cx| {
                this.after_edits(event, window, cx);
            },
        ));
        // The cursor moving or viewport scrolling notifies the editor state.
        self._moves = Some(cx.observe(&state, |this, state, cx| {
            this.signature_after_move(cx);
            if this.blame.is_some() {
                cx.notify();
            }
            if state.read(cx).line_height().is_some() {
                let current = capture_view_state(state.read(cx));
                if this.last_view_state.as_ref() != Some(&current) {
                    this.last_view_state = Some(current);
                    cx.emit(EditorViewEvent::ViewStateChanged);
                }
            }
        }));
        if let Some(sync) = &self.sync {
            // A code action refused is said under the text, as a rename is.
            let view = cx.weak_entity();
            sync.on_refused(Box::new(move |why, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.said = None;
                    this.notice = Some(why);
                    cx.notify();
                });
            }));
        }
        let lsp_provider = self.sync.as_ref().map(|sync| Rc::new(Provider(sync.clone())));
        let has_imports = !self.store.is_remote() && import_links::supports_import_links(&path);
        if lsp_provider.is_some() || has_imports {
            let own_uri =
                self.sync.as_ref().map(|sync| sync.uri.clone()).unwrap_or_else(|| file_uri(&path));
            let view = cx.weak_entity();
            let file_path = self.path.clone();
            let edit_revision = self.edit_revision.clone();
            let last_import_uri: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
            let show_import_uri = last_import_uri.clone();
            state.update(cx, |state, _| {
                let lsp = state.lsp_mut();
                if let Some(provider) = &lsp_provider {
                    lsp.hover_provider = Some(provider.clone());
                    // ⌘. offers what the server can change at the cursor.
                    lsp.code_action_providers = vec![provider.clone()];
                    lsp.completion_provider = Some(provider.clone());
                }
                if has_imports {
                    lsp.definition_provider = Some(Rc::new(ImportDefinitionProvider {
                        file_path,
                        inner: lsp_provider,
                        edit_revision,
                        last_import_uri,
                    }));
                } else if let Some(provider) = lsp_provider {
                    lsp.definition_provider = Some(provider);
                }
                // A definition or import link in another file opens that file;
                // one in this file is left to the editor, which jumps to it.
                let remote_machine = self.store.remote_machine().map(str::to_owned);
                lsp.show_document = Some(Rc::new(move |params, _, cx| {
                    let uri = params.uri.as_str();
                    if uri == own_uri {
                        return false;
                    }
                    let Some(raw_path) = uri_path(uri) else {
                        return false;
                    };
                    let path = match &remote_machine {
                        Some(machine) => {
                            let Some(host_path) =
                                tempest_core::hosts::host_path(machine, &raw_path)
                            else {
                                return false;
                            };
                            host_path
                        }
                        None => raw_path,
                    };
                    let is_import = params.selection == Some(lsp_types::Range::default())
                        && show_import_uri.borrow().as_deref() == Some(uri);
                    let line = if is_import {
                        None
                    } else {
                        Some(params.selection.map_or(1, |range| range.start.line + 1))
                    };
                    view.update(cx, |_, cx| cx.emit(EditorViewEvent::OpenFile { path, line }))
                        .is_ok()
                }));
            });
        }
        state.update(cx, |state, cx| {
            if let Some(line) = line.filter(|line| *line > 0) {
                state.set_cursor_position(Position::new(line - 1, 0), window, cx);
            } else if let Some(saved) = &view_state {
                apply_view_state(state, saved, cx);
                if had_focus {
                    state.focus(window, cx);
                }
            } else if had_focus {
                state.focus(window, cx);
            }
        });
        self.gutter = state
            .update(cx, |state, cx| state.create_gutter_decorations_collection(Vec::new(), cx));
        self.ruler = state.update(cx, |state, cx| {
            state.create_overview_ruler_decorations_collection(Vec::new(), cx)
        });
        self.content = Content::Ready(state);
        language::register(cx.weak_entity(), cx);
        self.show_for_smoke_run(window, cx);
        self.refresh_baseline(cx);
        if std::mem::take(&mut self.pending_blame_on_load) {
            self.toggle_git_annotate(cx);
        }
        cx.notify();
    }

    /// Mark the changed lines shortly, so typing does not diff on every key.
    fn schedule_marks(&mut self, cx: &mut Context<Self>) {
        if self.baseline.content().is_none() || std::mem::replace(&mut self.marks_scheduled, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MARKS_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.marks_scheduled = false;
                this.mark_changes(cx);
            });
        })
        .detach();
    }

    /// Lines added and removed since the baseline.
    pub fn change_summary(&self) -> (usize, usize) {
        self.changes
    }

    /// Refresh this editor after a VCS operation (such as staging, unstaging,
    /// discarding a hunk, reverting, or committing) touched its file or index.
    ///
    /// When `working_tree_modified` is true, clean buffers reload from disk
    /// (which also refreshes the baseline and line-change markers), while dirty
    /// buffers raise the changed-on-disk banner without clobbering unsaved
    /// edits. Otherwise only the baseline and line-change markers are refreshed.
    pub fn refresh_after_vcs_change(
        &mut self,
        working_tree_modified: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.content, Content::Ready(_)) {
            return;
        }
        if working_tree_modified {
            self.conflicts += 1;
            if self.dirty {
                self.changed_on_disk = true;
                self.refresh_baseline(cx);
                cx.notify();
            } else {
                self.reload(window, cx);
            }
        } else {
            self.refresh_baseline(cx);
        }
    }

    /// Tell the language server about the change shortly, so a burst of
    /// typing sends the text once rather than on every key.
    fn schedule_sync(&mut self, cx: &mut Context<Self>) {
        let Some(sync) = &self.sync else {
            return;
        };
        sync.mark_changed();
        if std::mem::replace(&mut self.sync_scheduled, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SYNC_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.sync_scheduled = false;
                if let (Some(sync), Content::Ready(state)) = (&this.sync, &this.content) {
                    sync.flush(&state.read(cx).value());
                }
            });
        })
        .detach();
    }

    /// The `file://` URI the language server knows this file by.
    pub fn uri(&self) -> Option<&str> {
        self.sync.as_ref().map(|sync| sync.uri.as_str())
    }

    /// The id of the language server currently attached to this file.
    pub fn server_id(&self) -> Option<&str> {
        self.sync.as_ref().and_then(|sync| sync.stable_server_id())
    }

    /// Language servers were turned off: stop telling one about this file,
    /// uninstall LSP providers (keeping local import links), dismiss any open
    /// code-action menu, and take down what it had said of it.
    pub fn detach_lsp(&mut self, cx: &mut Context<Self>) {
        self.lsp = None;
        self.signature_triggers = None;
        self.on_type_triggers = None;
        if let Some(sync) = self.sync.take() {
            sync.detach();
            if let Content::Ready(state) = &self.content {
                let path = self.path.clone();
                let has_imports = !self.store.is_remote()
                    && import_links::supports_import_links(&path.to_string_lossy());
                let edit_revision = self.edit_revision.clone();
                state.update(cx, |state, cx| {
                    state.dismiss_code_action_overlay(cx);
                    let lsp = state.lsp_mut();
                    lsp.hover_provider = None;
                    lsp.code_action_providers.clear();
                    lsp.completion_provider = None;
                    lsp.definition_provider = has_imports.then(|| {
                        Rc::new(ImportDefinitionProvider {
                            file_path: path,
                            inner: None,
                            edit_revision,
                            last_import_uri: Rc::new(RefCell::new(None)),
                        }) as Rc<dyn DefinitionProvider>
                    });
                });
            }
            self.set_diagnostics(None, &Value::Array(Vec::new()), cx);
        }
    }

    /// Show what the language server found wrong with the file.
    pub fn set_diagnostics(
        &mut self,
        version: Option<i64>,
        diagnostics: &Value,
        cx: &mut Context<Self>,
    ) {
        if let Some(sync) = &self.sync
            && !sync.set_diagnostics(version, diagnostics)
        {
            return;
        }
        let Content::Ready(state) = &self.content else {
            return;
        };
        state.update(cx, |state, cx| {
            let text = state.text().clone();
            // A server counts columns in UTF-16 units; the editor, in characters.
            let wide =
                Some(text.to_string()).filter(|text| tempest_ui::lsp::has_wide_characters(text));
            if let Some(set) = state.diagnostics_mut() {
                set.reset(&text);
                for diagnostic in diagnostics.as_array().into_iter().flatten() {
                    if let Ok(mut diagnostic) =
                        serde_json::from_value::<lsp_types::Diagnostic>(diagnostic.clone())
                    {
                        if let Some(wide) = &wide {
                            diagnostic.range =
                                tempest_ui::lsp::range_in_characters(wide, diagnostic.range);
                        }
                        set.push(diagnostic);
                    }
                }
            }
            cx.notify();
        });
    }

    /// Swap in a new herdr-core client after reconnect while preserving any
    /// unsaved buffer contents.
    pub fn rebind_host(&self, client: tempest_hc::HcClient) {
        self.store.rebind_client(client);
    }

    /// Retry loading a remote editor whose initial read failed (for example
    /// while the SSH host was still connecting).
    pub fn retry_if_failed_on(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.store.remote_machine() == Some(machine)
            && matches!(self.content, Content::Failed(_))
        {
            self.retry_load(window, cx);
        }
    }

    /// Retry loading a failed editor.
    pub fn retry_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.content, Content::Failed(_)) {
            return;
        }
        self.content = Content::Loading;
        self.notice = None;
        cx.notify();
        let store = self.store.clone();
        let view_state = self.last_view_state.clone();
        cx.spawn_in(window, async move |this, cx| {
            let ((text, written), canonical) = cx
                .background_executor()
                .spawn(async move { (store.read_with_stamp(), store.canonical()) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.disk = written;
                this.canonical = canonical;
                this.loaded(text, None, view_state, window, cx);
            });
        })
        .detach();
    }

    /// The file's write time was looked up. If it moved, show the new
    /// contents, unless that would throw away unsaved changes: then say so
    /// and let the user choose.
    fn disk_checked(
        &mut self,
        polled: Option<PollStamp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(polled) = polled else {
            return;
        };
        if !matches!(self.content, Content::Ready(_)) {
            return;
        }
        if self.observed_poll.as_ref() == Some(&polled) {
            return;
        }
        let changed = match (&polled, &self.disk) {
            (PollStamp::Local(now), Some(FileStamp::Local(known))) => now != known,
            (PollStamp::Local(_), Some(FileStamp::LocalMissing)) => true,
            (PollStamp::Local(_), None) => true,
            (PollStamp::RemoteStat(now), Some(FileStamp::Remote(known))) => {
                known.stat.as_deref() != Some(now.as_str())
            }
            (PollStamp::RemoteStat(now), Some(FileStamp::RemoteMissing)) => now != "missing",
            (PollStamp::RemoteStat(_), None) => false,
            _ => false,
        };
        // Record what polling observed without touching `self.disk`, which
        // strictly tracks the content loaded into (or acknowledged by) the buffer.
        self.observed_poll = Some(polled.clone());
        if !changed {
            return;
        }
        // A save asked for before this was seen must not go ahead on the
        // strength of the new time: it has not seen the new contents.
        self.conflicts += 1;
        let removed_remotely = matches!(&polled, PollStamp::RemoteStat(stat) if stat == "missing");
        if self.dirty || removed_remotely {
            self.changed_on_disk = true;
            cx.notify();
        } else {
            self.reload(window, cx);
        }
    }

    /// Acknowledge the observed external change ("Keep My Changes") without
    /// disabling conflict detection for newer concurrent writes that arrive
    /// before the user saves.
    fn acknowledge_external_change(&mut self, cx: &mut Context<Self>) {
        self.changed_on_disk = false;
        match (&self.disk, &self.observed_poll) {
            (Some(FileStamp::LocalMissing), Some(PollStamp::Local(observed))) => {
                self.disk = Some(FileStamp::Local(*observed));
            }
            (Some(FileStamp::LocalMissing), _) => {}
            (Some(FileStamp::RemoteMissing), Some(PollStamp::RemoteStat(stat)))
                if stat != "missing" =>
            {
                self.disk = None;
            }
            (Some(FileStamp::RemoteMissing), _) => {}
            (_, Some(PollStamp::Local(observed))) => {
                self.disk = Some(FileStamp::Local(*observed));
            }
            _ if self.store.is_remote() => {
                self.disk = None;
            }
            _ => {}
        }
        cx.notify();
    }

    /// Replace the text with the file's, keeping the cursor where it was.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Asked for over unsaved changes (the banner's button), it gives
        // them up; started for a clean file, it gives way to what is typed
        // while the file is read.
        // Either way it replaces the text as it stood when it was asked
        // for, and nothing typed since.
        let over_changes = self.dirty;
        let asked_over = match &self.content {
            Content::Ready(state) => state.read(cx).value().to_string(),
            _ => String::new(),
        };
        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let loaded =
                cx.background_executor().spawn(async move { store.read_for_reload() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Typed in while the file was being read: what was typed
                // stays, and the user is asked, as for any unsaved change.
                let typed_since = match &this.content {
                    Content::Ready(state) => state.read(cx).value().as_ref() != asked_over,
                    _ => false,
                };
                if typed_since || (this.dirty && !over_changes) {
                    this.changed_on_disk = true;
                    cx.notify();
                    return;
                }
                let Content::Ready(state) = &this.content else {
                    return;
                };
                let (text, stamp) = match loaded {
                    ReloadRead::Ok(text, stamp) => (text, stamp),
                    ReloadRead::Missing => {
                        // Confirmed absent on disk (for instance, after
                        // discarding an untracked file). Keep the buffer visible
                        // so no text is silently lost, record an explicit
                        // missing stamp so Save refuses to overwrite any file
                        // recreated externally in the meantime, and mark dirty.
                        this.changed_on_disk = true;
                        this.disk = Some(if this.store.is_remote() {
                            FileStamp::RemoteMissing
                        } else {
                            FileStamp::LocalMissing
                        });
                        this.observed_poll = None;
                        this.notice =
                            Some("This file was removed on disk. Save to recreate it.".to_owned());
                        if !this.dirty {
                            this.dirty = true;
                            this.dirty_atom.store(true, Ordering::Release);
                            this.change_epoch.fetch_add(1, Ordering::AcqRel);
                            cx.emit(EditorViewEvent::DirtyChanged);
                        }
                        this.sync_file_registry();
                        this.refresh_baseline(cx);
                        cx.notify();
                        return;
                    }
                    ReloadRead::Error(err) => {
                        // Transient read/transport/permission/binary error:
                        // preserve `this.disk` and `this.dirty` so a later Save
                        // still checks conflict against the last known stamp.
                        this.changed_on_disk = true;
                        this.notice = Some(format!("Could not reload from disk: {err}"));
                        cx.notify();
                        return;
                    }
                };
                if stamp.is_some() {
                    this.disk = stamp;
                    this.observed_poll = None;
                }
                let changed = state.read(cx).value().as_ref() != text;
                if changed {
                    this.bump_revision();
                }
                state.update(cx, |state, cx| {
                    if !changed {
                        return;
                    }
                    let saved = capture_view_state(state);
                    let focused = gpui_kit::Focusable::focus_handle(state, cx).is_focused(window);
                    if let Some(sync) = &this.sync {
                        sync.replaced(&text);
                    }
                    state.set_value(text, window, cx);
                    apply_view_state(state, &saved, cx);
                    if focused {
                        state.focus(window, cx);
                    }
                });
                if changed {
                    this.text_revision = this.text_revision.wrapping_add(1);
                }
                this.changed_on_disk = false;
                if std::mem::take(&mut this.dirty) {
                    this.dirty_atom.store(false, Ordering::Release);
                    this.change_epoch.fetch_add(1, Ordering::AcqRel);
                    cx.emit(EditorViewEvent::DirtyChanged);
                }
                this.sync_file_registry();
                this.refresh_baseline(cx);
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_ready(&self) -> bool {
        matches!(self.content, Content::Ready(_))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_failed(&self) -> bool {
        matches!(self.content, Content::Failed(_))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn apply_test_view_state(&self, view_state: &EditorViewState, cx: &mut App) {
        if let Content::Ready(state) = &self.content {
            state.update(cx, |state, cx| apply_view_state(state, view_state, cx));
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn point_for_offset(
        &self,
        offset: usize,
        cx: &App,
    ) -> Option<gpui_kit::Point<gpui_kit::Pixels>> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let state = state.read(cx);
        let bounds = state.range_to_bounds(&(offset..offset + 1))?;
        Some(bounds.center())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn state_entity(&self) -> Option<Entity<EditorState>> {
        match &self.content {
            Content::Ready(state) => Some(state.clone()),
            _ => None,
        }
    }

    /// Put the cursor at the start of a line (from 1), and the keyboard
    /// in the text.
    pub fn go_to_line(&mut self, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        if let (Content::Ready(state), Some(row)) = (&self.content, line.checked_sub(1)) {
            self.pending_go_to_line = None;
            state.update(cx, |state, cx| {
                state.set_cursor_position(Position::new(row, 0), window, cx)
            });
        } else if matches!(self.content, Content::Loading) {
            self.pending_go_to_line = Some(line);
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Cross-thread handle reflecting whether this editor currently has
    /// unsaved changes or has been edited/saved since the snapshot epoch.
    pub fn change_watch(&self) -> (Arc<std::sync::atomic::AtomicBool>, Arc<AtomicU64>, u64) {
        let epoch = self.change_epoch.load(Ordering::Acquire);
        (self.dirty_atom.clone(), self.change_epoch.clone(), epoch)
    }

    /// Attach the shared worktree guard registry, owning local worktree, and
    /// initial in-memory guards (computed with zero filesystem I/O on the main
    /// thread). Canonical resolution completes off-thread in `open()` and
    /// `save()`, ensuring edits and saves interlock strictly with Keep Phase 2.
    pub fn set_worktree_guard_context(
        &mut self,
        registry: Arc<Mutex<WorktreeGuardRegistry>>,
        owner_worktree: Option<String>,
        initial_guards: Vec<WorktreeGuard>,
    ) {
        if !self.store.is_remote() {
            let mut reuse = self.editor_reg_id;
            if let Some(old_id) = reuse
                && let Some(old_reg) = &self.worktree_guard_registry
                && !Arc::ptr_eq(old_reg, &registry)
            {
                old_reg.lock().unwrap_or_else(|e| e.into_inner()).unregister_editor(old_id);
                reuse = None;
            }
            let id = registry.lock().unwrap_or_else(|e| e.into_inner()).upsert_editor(
                reuse,
                self.path.clone(),
                self.canonical.clone(),
                self.dirty,
            );
            self.editor_reg_id = Some(id);
        }
        self.worktree_guard_registry = Some(registry);
        self.worktree_guard_owner = owner_worktree;
        self.worktree_guards = initial_guards;
        self.refresh_worktree_guards_in_memory();
    }

    fn sync_file_registry(&self) {
        if !self.store.is_remote()
            && let (Some(reg), Some(id)) = (&self.worktree_guard_registry, self.editor_reg_id)
        {
            reg.lock().unwrap_or_else(|e| e.into_inner()).upsert_editor(
                Some(id),
                self.path.clone(),
                self.canonical.clone(),
                self.dirty,
            );
        }
    }

    /// Pure in-memory refresh of `self.worktree_guards` from the shared
    /// registry using `self.path` and the already-resolved off-thread
    /// `self.canonical`. If the editor was already modified before a newly
    /// matched guard was added, bumps that new guard's epoch immediately.
    fn refresh_worktree_guards_in_memory(&mut self) {
        self.sync_file_registry();
        let Some(registry) = &self.worktree_guard_registry else {
            return;
        };
        if self.store.is_remote() {
            return;
        }
        let resolved = {
            let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
            guard.guards_in_memory(
                self.worktree_guard_owner.as_deref(),
                &self.path,
                self.canonical.as_deref(),
            )
        };
        let already_edited = self.change_epoch.load(Ordering::Acquire) > 0;
        let existing: HashSet<String> =
            self.worktree_guards.iter().map(|(_, (_, wt))| wt.clone()).collect();
        for (wt_epoch, (paths, wt)) in resolved {
            if !existing.contains(&wt) {
                if already_edited {
                    wt_epoch.fetch_add(1, Ordering::AcqRel);
                }
                self.worktree_guards.push((wt_epoch, (paths, wt)));
            }
        }
        self.worktree_guards.sort_by(|a, b| a.1.1.cmp(&b.1.1));
    }

    /// Off-thread canonicalized path for this local file, once resolved.
    pub fn canonical_path(&self) -> Option<&Path> {
        self.canonical.as_deref()
    }

    /// True if this editor edits a file on an SSH host rather than locally.
    pub fn is_remote(&self) -> bool {
        self.store.is_remote()
    }

    /// Current monotonic change/save epoch for this editor.
    pub fn change_epoch(&self) -> u64 {
        self.change_epoch.load(Ordering::Acquire)
    }

    /// Current edit revision if the editor has unsaved changes (used to detect
    /// edits made while an async close/quit confirmation sheet is open).
    pub fn dirty_revision(&self) -> Option<u64> {
        self.dirty.then(|| self.current_revision())
    }

    /// The path of the file shown in this editor.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Current cursor, selection and scroll position, for saving across tab
    /// reopens and app restarts. While still loading or before the first
    /// paint, returns the restored state passed at construction so a quick
    /// switch or quit does not overwrite it with `(0, 0)`.
    pub fn view_state(&self, cx: &App) -> Option<EditorViewState> {
        if let Content::Ready(state) = &self.content {
            let state = state.read(cx);
            if state.line_height().is_some() {
                return Some(capture_view_state(state));
            }
        }
        self.last_view_state.clone()
    }

    /// Current document text if the editor has finished loading.
    pub fn ready_text(&self, cx: &gpui_kit::App) -> Option<String> {
        match &self.content {
            Content::Ready(state) => Some(state.read(cx).value().to_string()),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn text_for_test(&self, cx: &gpui_kit::App) -> Option<String> {
        self.ready_text(cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_text_for_test(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Content::Ready(state) = &self.content {
            state.update(cx, |state, cx| state.set_value(text.to_owned(), window, cx));
            self.dirty = true;
            self.dirty_atom.store(true, Ordering::Release);
            self.change_epoch.fetch_add(1, Ordering::AcqRel);
            self.sync_file_registry();
            self.refresh_worktree_guards_in_memory();
            for (wt_epoch, _) in &self.worktree_guards {
                wt_epoch.fetch_add(1, Ordering::AcqRel);
            }
            cx.notify();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn reload_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload(window, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_conflict_for_test(&self) -> bool {
        self.changed_on_disk
    }

    /// Where keyboard focus goes for this tab.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.content {
            Content::Ready(state) => state.update(cx, |state, cx| state.focus(window, cx)),
            _ => self.focus.focus(window, cx),
        }
    }

    /// Whether this editor (or one of its inputs) currently holds focus.
    #[allow(dead_code)]
    pub fn has_focus(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    /// Whether keyboard focus is directly inside the document's text input
    /// (not in Find/Replace or an inline picker/rename popup).
    /// Whether Vim is on and the text has the keyboard: Ctrl with a
    /// letter is then a Vim command, not a shortcut.
    pub fn vim_has_keyboard(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.vim.is_some() && self.is_text_focused(window, cx)
    }

    pub fn is_text_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        if self.has_open_popup() {
            return false;
        }
        matches!(
            &self.content,
            Content::Ready(state)
                if gpui_kit::Focusable::focus_handle(state.read(cx), cx).is_focused(window)
        )
    }

    /// Whether an inline editor popup (references/symbols picker or rename box)
    /// is currently open and taking the keyboard.
    pub fn has_open_popup(&self) -> bool {
        self.picker.is_some() || self.rename.is_some()
    }

    fn current_revision(&self) -> u64 {
        self.edit_revision.load(Ordering::Acquire)
    }

    fn bump_revision(&self) -> u64 {
        self.edit_revision.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Run one of the editor's registry commands. Returns whether it matched.
    pub fn run_command(
        &mut self,
        command_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match command_id {
            "editor.find-references" => self.find_references(window, cx),
            "editor.rename" => self.start_rename(window, cx),
            "editor.go-to-symbol" => self.show_symbols(window, cx),
            "editor.signature-help" => self.trigger_signature_help(cx),
            "editor.format-document" => self.format_document(window, cx),
            "editor.format-selection" => self.format_selection(window, cx),
            "editor.git-annotate" => self.toggle_git_annotate(cx),
            _ => return false,
        }
        true
    }

    fn resolved_formatting(&self) -> formatters::ResolvedFormatting {
        let Some(settings) = &self.format else {
            return formatters::ResolvedFormatting::default();
        };
        let file = self.path.to_string_lossy();
        formatters::resolve_formatting(
            &settings.config,
            settings.repo.as_ref(),
            infer_language(&file),
        )
    }

    /// Tidy and format `text` as the settings ask, off the main thread.
    /// Returns the text to keep, minimal edit hunks from the input, and, if a
    /// formatter failed, why.
    fn prepared(
        text: String,
        path: &Path,
        store: &FileStore,
        settings: Option<&FormatSettings>,
        lsp: Option<&LspFormat>,
        on_save: bool,
    ) -> (String, Vec<EditHunk>, Option<String>) {
        let Some(settings) = settings else {
            return (text, Vec::new(), None);
        };
        let file = path.to_string_lossy();
        let language = infer_language(&file);
        let remote_env = match store {
            FileStore::Remote { host, remote_path } => {
                let remote_worktree = tempest_core::hosts::parse_host_path(&settings.worktree_path)
                    .map(|(_, wt)| wt)
                    .unwrap_or_else(|| {
                        Path::new(remote_path).parent().and_then(Path::to_str).unwrap_or("/")
                    });
                match host.probe_format_env(remote_path, remote_worktree, language, None) {
                    Ok(env) => Some((remote_path.as_str(), remote_worktree, env)),
                    Err(error) => {
                        if on_save {
                            let resolved = formatters::resolve_formatting(
                                &settings.config,
                                settings.repo.as_ref(),
                                language,
                            );
                            let tidied = formatters::tidy_whitespace(
                                &text,
                                resolved.trim_trailing_whitespace,
                                resolved.insert_final_newline,
                            );
                            let hunks = if tidied != text {
                                diff_hunks(&text, &tidied)
                            } else {
                                Vec::new()
                            };
                            let note = resolved.format_on_save.then_some(error);
                            return (tidied, hunks, note);
                        }
                        return (text, Vec::new(), Some(error));
                    }
                }
            }
            FileStore::Local(_) => None,
        };
        let (resolved, style) = match &remote_env {
            Some((remote_path, remote_worktree, env)) => {
                let style = env.editorconfig(remote_path, remote_worktree);
                let resolved = formatters::resolve_with_editorconfig(
                    &settings.config,
                    settings.repo.as_ref(),
                    language,
                    style,
                );
                (resolved, style)
            }
            None => {
                let worktree = Path::new(&settings.worktree_path);
                let style = editorconfig::resolve(path, Some(worktree));
                let resolved = formatters::resolve_with_editorconfig(
                    &settings.config,
                    settings.repo.as_ref(),
                    language,
                    style,
                );
                (resolved, style)
            }
        };
        let before = text.clone();
        let mut text = text;
        if on_save {
            text = formatters::tidy_whitespace(
                &text,
                resolved.trim_trailing_whitespace,
                resolved.insert_final_newline,
            );
            if !resolved.format_on_save {
                let hunks = if text != before { diff_hunks(&before, &text) } else { Vec::new() };
                return (text, hunks, None);
            }
        }
        let (ctx_file, ctx_worktree) = match &remote_env {
            Some((remote_path, remote_worktree, _)) => (*remote_path, Some(*remote_worktree)),
            None => (file.as_ref(), Some(settings.worktree_path.as_str())),
        };
        let context = FormatContext {
            file_path: ctx_file,
            worktree_path: ctx_worktree,
            language_id: language,
            content: &text,
            tab_size: style.indent_size.or(style.tab_width).unwrap_or(4),
            insert_spaces: style.indent_style != Some(editorconfig::IndentStyle::Tab),
        };
        // A save is held up only as long as the settings allow; asking for
        // a format outright takes at least `FORMAT_TIMEOUT` (or more if the
        // user explicitly configured a longer formatter timeout).
        let timeout = if on_save { resolved.timeout } else { resolved.timeout.max(FORMAT_TIMEOUT) };
        // The language server is the last resort, or the first if asked for.
        let by_server = |text: String| match lsp {
            Some(lsp) => {
                match lsp.format(&text, context.tab_size, context.insert_spaces, timeout) {
                    Ok(Some((formatted, hunks))) => {
                        let hunks = if on_save && text != before {
                            diff_hunks(&before, &formatted)
                        } else {
                            hunks
                        };
                        (formatted, hunks, None)
                    }
                    Ok(None) => {
                        let hunks = if on_save && text != before {
                            diff_hunks(&before, &text)
                        } else {
                            Vec::new()
                        };
                        (text, hunks, None)
                    }
                    Err(message) => {
                        let hunks = if on_save && text != before {
                            diff_hunks(&before, &text)
                        } else {
                            Vec::new()
                        };
                        (text, hunks, Some(message))
                    }
                }
            }
            None => (text, Vec::new(), Some("LSP formatting is not available".to_owned())),
        };
        if resolved.forced_provider.as_deref() == Some("lsp") {
            if !lsp.is_some_and(LspFormat::available) {
                let hunks =
                    if on_save && text != before { diff_hunks(&before, &text) } else { Vec::new() };
                return (text, hunks, Some(format!("LSP doesn't apply to this {language} file")));
            }
            return by_server(text.clone());
        }
        let outcome = match &remote_env {
            Some((_, _, env)) => formatters::format_with_host(
                env,
                &context,
                resolved.forced_provider.as_deref(),
                timeout,
            ),
            None => {
                let search_path = PathResolver::default().search_path().to_owned();
                Formatters::new(search_path).format(
                    &context,
                    resolved.forced_provider.as_deref(),
                    timeout,
                )
            }
        };
        let fallback_hunks =
            |out: &str| if out != before { diff_hunks(&before, out) } else { Vec::new() };
        match outcome.result {
            FormatResult::FullText(formatted) => {
                let hunks = fallback_hunks(&formatted);
                (formatted, hunks, None)
            }
            FormatResult::Noop => {
                let hunks = fallback_hunks(&text);
                (text, hunks, None)
            }
            // No external formatter is this file's: try its language server.
            FormatResult::Error(_)
                if outcome.formatter.is_none()
                    && resolved.forced_provider.is_none()
                    && lsp.is_some_and(LspFormat::available) =>
            {
                by_server(text.clone())
            }
            // On save, having no formatter for a language is not worth a message.
            FormatResult::Error(_) if on_save && outcome.formatter.is_none() => {
                let hunks = fallback_hunks(&text);
                (text, hunks, None)
            }
            FormatResult::Error(message) => {
                let hunks = fallback_hunks(&text);
                (text, hunks, Some(message))
            }
        }
    }

    /// Put `text` in the editor if it differs, keeping the cursor's place.
    fn replace_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let changed = state.read(cx).value().as_ref() != text;
        if changed {
            self.bump_revision();
        }
        if let Some(sync) = &self.sync {
            sync.replaced(text);
        }
        if !changed {
            return;
        }
        // Offsets Vim remembers mean nothing in the new text.
        if let Some(vim) = &mut self.vim {
            vim.interrupt();
        }
        state.update(cx, |state, cx| {
            let saved = capture_view_state(state);
            let focused = gpui_kit::Focusable::focus_handle(state, cx).is_focused(window);
            state.set_value(text.to_owned(), window, cx);
            apply_view_state(state, &saved, cx);
            if focused {
                state.focus(window, cx);
            }
        });
        self.text_revision = self.text_revision.wrapping_add(1);
    }

    /// Write the text back to its file, tidied and formatted first if the
    /// settings say so. Resolves to whether it was written.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let Content::Ready(state) = &self.content else {
            return Task::ready(false);
        };
        let original = state.read(cx).value().to_string();
        let revision = self.current_revision();
        let path = self.path.clone();
        let store = self.store.clone();
        let settings = self.format.clone();
        let lsp = self.sync.as_ref().map(|sync| sync.format_handle(None));
        let saving = self.saving.clone();
        let conflicts = self.conflicts;
        let initial_window = window.window_handle();
        let worktree_guard_registry = self.worktree_guard_registry.clone();
        let worktree_guard_owner = self.worktree_guard_owner.clone();
        let initial_worktree_guards = self.worktree_guards.clone();
        cx.spawn(async move |this, cx| {
            // One save of a file at a time, in the order they were asked
            // for: a slow one must not land on top of a later one.
            let _turn = saving.lock().await;
            // A save asked for before a change on disk was found must not
            // go ahead once it has been: only one asked for after, by
            // someone who has been told, writes over it.
            let Ok((known, seen)) = this.update(cx, |this, _| (this.disk.clone(), this.conflicts))
            else {
                return false;
            };
            if seen != conflicts {
                return false;
            }
            let (text, note, written) = cx
                .background_executor()
                .spawn(async move {
                    let (text, _, note) = Self::prepared(
                        original,
                        &path,
                        &store,
                        settings.as_ref(),
                        lsp.as_ref(),
                        true,
                    );
                    // Resolve local worktree guards off-thread (canonicalizing
                    // `path` and any actively-deleting local worktree roots)
                    // so saves always wait for full guard resolution and hold
                    // every matching shared lock in canonical order across the
                    // disk write + epoch increment.
                    let mut worktree_guards = initial_worktree_guards;
                    if !store.is_remote()
                        && let Some(registry) = &worktree_guard_registry
                    {
                        let (_, resolved) = WorktreeGuardRegistry::resolve_guards_on_background(
                            registry,
                            worktree_guard_owner.as_deref(),
                            &path,
                        );
                        let mut seen: HashSet<String> =
                            worktree_guards.iter().map(|(_, (_, wt))| wt.clone()).collect();
                        for guard in resolved {
                            if seen.insert(guard.1.1.clone()) {
                                worktree_guards.push(guard);
                            }
                        }
                        worktree_guards.sort_by(|a, b| a.1.1.cmp(&b.1.1));
                    }
                    let mut _save_locks = Vec::with_capacity(worktree_guards.len());
                    for (_, (paths, wt)) in &worktree_guards {
                        match tempest_core::fan_out::try_acquire_worktree_launch_lock(paths, wt) {
                            Ok(guard) => _save_locks.push(guard),
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                return (
                                    text,
                                    note,
                                    Err(SaveError::Write(
                                        "Cannot save: this worktree is currently being deleted."
                                            .to_owned(),
                                    )),
                                );
                            }
                            Err(err) => {
                                return (
                                    text,
                                    note,
                                    Err(SaveError::Write(format!(
                                        "Could not verify worktree archive lock: {err}"
                                    ))),
                                );
                            }
                        }
                    }
                    let written = store.save_bytes(text.as_bytes(), known.as_ref());
                    if written.is_ok() {
                        for (wt_epoch, _) in &worktree_guards {
                            wt_epoch.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    (text, note, written)
                })
                .await;
            // Complete against the editor's current attached window (which may have
            // changed if the tab moved mid-save), falling back to a windowless
            // update so a completed disk write never leaves the editor stuck dirty.
            let target = this
                .read_with(cx, |this, _| this.attached_window)
                .ok()
                .flatten()
                .unwrap_or(initial_window);
            let apply_result =
                |this: &mut Self, window: Option<&mut Window>, cx: &mut Context<Self>| {
                    let saved = match written.clone() {
                        Ok(written) => {
                            this.notice = note.clone();
                            // The write is ours, not a change made elsewhere.
                            this.disk = written;
                            this.observed_poll = None;
                            this.changed_on_disk = false;
                            // What was typed while the save ran stays, and stays unsaved.
                            if this.current_revision() == revision {
                                if let Some(window) = window {
                                    this.replace_text(&text, window, cx);
                                    this.pending_saved_text = None;
                                } else {
                                    // Window closed mid-save (editor parked): defer syncing
                                    // formatted text into the buffer until `rebind_window`.
                                    this.pending_saved_text = Some((revision, text.clone()));
                                }
                                this.dirty = false;
                                this.dirty_atom.store(false, Ordering::Release);
                                this.change_epoch.fetch_add(1, Ordering::AcqRel);
                                this.sync_file_registry();
                            } else {
                                // Save-time formatting may have sent a temporary snapshot
                                // to the server; restore the authoritative live buffer.
                                this.schedule_sync(cx);
                            }
                            this.refresh_baseline(cx);
                            cx.emit(EditorViewEvent::DirtyChanged);
                            cx.emit(EditorViewEvent::Saved);
                            true
                        }
                        Err(SaveError::ChangedOnDisk(now)) => {
                            this.conflicts += 1;
                            this.disk = now;
                            this.observed_poll = None;
                            this.changed_on_disk = true;
                            this.notice = Some(
                            "Not saved: the file was changed on disk. Save again to keep yours."
                                .to_owned(),
                        );
                            this.schedule_sync(cx);
                            false
                        }
                        Err(SaveError::MissingOnDisk) => {
                            this.conflicts += 1;
                            this.disk = Some(if this.store.is_remote() {
                                FileStamp::RemoteMissing
                            } else {
                                FileStamp::LocalMissing
                            });
                            this.observed_poll = None;
                            this.changed_on_disk = true;
                            this.notice = Some(
                            "Not saved: the file was removed on disk. Save again to recreate it."
                                .to_owned(),
                        );
                            false
                        }
                        Err(SaveError::Write(error)) => {
                            this.notice = Some(format!("Could not save: {error}"));
                            this.schedule_sync(cx);
                            false
                        }
                    };
                    cx.notify();
                    saved
                };
            match target.update(cx, |_, window, cx| {
                this.update(cx, |this, cx| apply_result(this, Some(window), cx))
            }) {
                Ok(Ok(saved)) => saved,
                Err(_) => this.update(cx, |this, cx| apply_result(this, None, cx)).unwrap_or(false),
                Ok(Err(_)) => false,
            }
        })
    }

    /// Format the text with the project's formatter, without saving.
    /// Applied as one undoable step, preserving the live cursor/selection.
    pub fn format_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let original = state.read(cx).value().to_string();
        let revision = self.current_revision();
        let path = self.path.clone();
        let store = self.store.clone();
        let settings = self.format.clone();
        let lsp = self
            .sync
            .as_ref()
            .map(|sync| sync.format_handle(Some((self.edit_revision.clone(), revision))));
        cx.spawn_in(window, async move |this, cx| {
            let before = original.clone();
            let (text, hunks, note) = cx
                .background_executor()
                .spawn(async move {
                    Self::prepared(original, &path, &store, settings.as_ref(), lsp.as_ref(), false)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.current_revision() != revision {
                    this.schedule_sync(cx);
                    return;
                }
                this.notice = note;
                if text != before {
                    this.apply_formatted_text(&text, &[hunks], None, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Format one or more disjoint byte `ranges` (sorted ascending) off the
    /// main thread. Range formatting only uses a provider that supports ranges
    /// (the language server); it never falls back to whole-document external
    /// formatters, matching tempest2's `FormatterRegistry::pickRange`.
    fn prepared_ranges(
        text: String,
        ranges: &[Range<usize>],
        path: &Path,
        store: &FileStore,
        settings: Option<&FormatSettings>,
        lsp: Option<&LspFormat>,
        quiet: bool,
    ) -> (String, Vec<Vec<EditHunk>>, Option<String>) {
        let file = path.to_string_lossy();
        let language = infer_language(&file);
        let remote_env = match store {
            FileStore::Remote { host, remote_path } => {
                let remote_worktree = settings
                    .and_then(|s| tempest_core::hosts::parse_host_path(&s.worktree_path))
                    .map(|(_, wt)| wt)
                    .unwrap_or_else(|| {
                        Path::new(remote_path).parent().and_then(Path::to_str).unwrap_or("/")
                    });
                match host.probe_format_env(remote_path, remote_worktree, language, None) {
                    Ok(env) => Some((remote_path.as_str(), remote_worktree, env)),
                    Err(err) => {
                        return (text, Vec::new(), (!quiet).then_some(err));
                    }
                }
            }
            FileStore::Local(_) => None,
        };
        let style = match &remote_env {
            Some((remote_path, remote_worktree, env)) => {
                env.editorconfig(remote_path, remote_worktree)
            }
            None => {
                let worktree = settings.map(|s| Path::new(&s.worktree_path));
                editorconfig::resolve(path, worktree)
            }
        };
        let resolved = match settings {
            Some(s) => {
                formatters::resolve_with_editorconfig(&s.config, s.repo.as_ref(), language, style)
            }
            None => formatters::ResolvedFormatting::default(),
        };
        let tab_size = style.indent_size.or(style.tab_width).unwrap_or(4);
        let insert_spaces = style.indent_style != Some(editorconfig::IndentStyle::Tab);
        let timeout = if quiet { resolved.timeout } else { FORMAT_TIMEOUT };
        let error = |message: String| (text.clone(), Vec::new(), (!quiet).then_some(message));

        let by_server = |lsp: &LspFormat| {
            let mut current = text.clone();
            let mut passes: Vec<Vec<EditHunk>> = Vec::new();
            let mut remaining = ranges.to_vec();
            // Format from the end backwards so earlier ranges keep their offsets
            // (and map any earlier range if a server touched earlier text).
            while let Some(range) = remaining.pop() {
                if !lsp.is_current() {
                    return (text.clone(), Vec::new(), None);
                }
                let start = floor_char_boundary(&current, range.start.min(current.len()));
                let end = floor_char_boundary(&current, range.end.min(current.len()));
                match lsp.format_range(&current, start..end, tab_size, insert_spaces, timeout) {
                    Ok(Some((formatted, hunks))) => {
                        for earlier in &mut remaining {
                            earlier.start = map_offset(earlier.start, &hunks);
                            earlier.end = map_offset(earlier.end, &hunks);
                        }
                        current = formatted;
                        passes.push(hunks);
                    }
                    Ok(None) => {}
                    Err(message) => {
                        return (text.clone(), Vec::new(), (!quiet).then_some(message));
                    }
                }
            }
            (current, passes, None)
        };

        match resolved.forced_provider.as_deref() {
            Some("lsp") => match lsp {
                Some(lsp) if lsp.available_range() => by_server(lsp),
                Some(lsp) if lsp.available() => {
                    error("LSP range formatting is not available".to_owned())
                }
                _ => error(format!("LSP doesn't apply to this {language} file")),
            },
            Some(id) => {
                let Some(provider) =
                    formatters::PROVIDERS.iter().find(|provider| provider.id == id)
                else {
                    return error(format!("Configured formatter '{id}' is not registered."));
                };
                let (ctx_file, ctx_worktree) = match &remote_env {
                    Some((remote_path, remote_worktree, _)) => {
                        (*remote_path, Some(*remote_worktree))
                    }
                    None => (file.as_ref(), settings.map(|s| s.worktree_path.as_str())),
                };
                let context = FormatContext {
                    file_path: ctx_file,
                    worktree_path: ctx_worktree,
                    language_id: language,
                    content: &text,
                    tab_size,
                    insert_spaces,
                };
                let applies = match &remote_env {
                    Some((_, _, env)) => formatters::applies_with_host(env, provider, &context),
                    None => {
                        let search_path = PathResolver::default().search_path().to_owned();
                        Formatters::new(search_path).applies(provider, &context)
                    }
                };
                if !applies {
                    return error(format!(
                        "{} doesn't apply to this {language} file. {}",
                        provider.display_name, provider.install_hint
                    ));
                }
                error(format!("{} does not support range formatting.", provider.display_name))
            }
            None => match lsp {
                Some(lsp) if lsp.available_range() => by_server(lsp),
                _ => error(format!("No range formatter available for {language}.")),
            },
        }
    }

    /// Format the selected text (or the current line when nothing is selected)
    /// through a range-capable formatter (the language server).
    pub fn format_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let (text, selected) = {
            let state = state.read(cx);
            (state.value().to_string(), state.selected_range())
        };
        let range = if selected.is_empty() { line_range(&text, selected.start) } else { selected };
        self.format_ranges(vec![range], None, false, window, cx);
    }

    /// Format one or more disjoint byte ranges off the main thread. When `quiet`
    /// is true (format on paste), unavailability or errors are ignored silently.
    fn format_ranges(
        &mut self,
        ranges: Vec<Range<usize>>,
        paste_carets: Option<Vec<usize>>,
        quiet: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        if ranges.is_empty() {
            return;
        }
        let multi_range = ranges.len() > 1;
        let original = state.read(cx).value().to_string();
        let revision = self.current_revision();
        let path = self.path.clone();
        let store = self.store.clone();
        let settings = self.format.clone();
        let lsp = self
            .sync
            .as_ref()
            .map(|sync| sync.format_handle(Some((self.edit_revision.clone(), revision))));
        cx.spawn_in(window, async move |this, cx| {
            let before = original.clone();
            let (text, passes, note) = cx
                .background_executor()
                .spawn(async move {
                    Self::prepared_ranges(
                        original,
                        &ranges,
                        &path,
                        &store,
                        settings.as_ref(),
                        lsp.as_ref(),
                        quiet,
                    )
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.current_revision() != revision {
                    this.schedule_sync(cx);
                    return;
                }
                if !quiet {
                    this.notice = note;
                }
                if text != before {
                    this.apply_formatted_text(&text, &passes, paste_carets.as_deref(), window, cx);
                } else if multi_range {
                    // An aborted multi-range pass may have sent an intermediate
                    // snapshot to the server; restore the live buffer.
                    this.schedule_sync(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask the language server to format after a trigger character was typed.
    fn format_on_type(
        &mut self,
        offset: usize,
        ch: char,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let original = state.read(cx).value().to_string();
        let revision = self.current_revision();
        let Some(lsp) = self
            .sync
            .as_ref()
            .map(|sync| sync.format_handle(Some((self.edit_revision.clone(), revision))))
        else {
            return;
        };
        let path = self.path.clone();
        let store = self.store.clone();
        let settings = self.format.clone();
        cx.spawn_in(window, async move |this, cx| {
            let before = original.clone();
            let formatted = cx
                .background_executor()
                .spawn(async move {
                    let style = match &store {
                        FileStore::Remote { host, remote_path } => {
                            let remote_worktree = settings
                                .as_ref()
                                .and_then(|s| {
                                    tempest_core::hosts::parse_host_path(&s.worktree_path)
                                })
                                .map(|(_, wt)| wt)
                                .unwrap_or_else(|| {
                                    Path::new(remote_path)
                                        .parent()
                                        .and_then(Path::to_str)
                                        .unwrap_or("/")
                                });
                            host.probe_format_env(
                                remote_path,
                                remote_worktree,
                                infer_language(&path.to_string_lossy()),
                                None,
                            )
                            .map(|env| env.editorconfig(remote_path, remote_worktree))
                            .unwrap_or_default()
                        }
                        FileStore::Local(_) => {
                            let worktree = settings.as_ref().map(|s| Path::new(&s.worktree_path));
                            editorconfig::resolve(&path, worktree)
                        }
                    };
                    let tab_size = style.indent_size.or(style.tab_width).unwrap_or(4);
                    let insert_spaces = style.indent_style != Some(editorconfig::IndentStyle::Tab);
                    let timeout = settings
                        .as_ref()
                        .map(|s| {
                            formatters::resolve_formatting(
                                &s.config,
                                s.repo.as_ref(),
                                infer_language(&path.to_string_lossy()),
                            )
                            .timeout
                        })
                        .unwrap_or_else(|| formatters::ResolvedFormatting::default().timeout);
                    lsp.format_on_type(&original, offset, ch, tab_size, insert_spaces, timeout)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.current_revision() != revision {
                    this.schedule_sync(cx);
                    return;
                }
                if let Ok(Some((text, hunks))) = formatted
                    && text != before
                {
                    this.apply_formatted_text(&text, &[hunks], None, window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// React to incremental edits for format on paste and format on type.
    fn after_edits(
        &mut self,
        event: &InputEditsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pasted = std::mem::take(&mut self.pending_paste);
        let history_replay = std::mem::take(&mut self.pending_history_replay);
        if std::mem::take(&mut self.ignore_next_edit) {
            return;
        }
        let edits = event.edits();
        if edits.is_empty() {
            return;
        }
        self.bump_revision();
        if history_replay {
            return;
        }
        let resolved = self.resolved_formatting();
        if pasted {
            if resolved.format_on_paste {
                let ranges = pasted_ranges(edits);
                if !ranges.is_empty() {
                    let carets = (ranges.len() > 1)
                        .then(|| ranges.iter().map(|range| range.end).collect::<Vec<_>>());
                    self.format_ranges(ranges, carets, true, window, cx);
                }
            }
            return;
        }
        if !resolved.format_on_type {
            return;
        }
        // In Vim mode, only format on type while actively inserting text.
        if self.vim.as_ref().is_some_and(|vim| vim.mode() != vim::Mode::Insert) {
            return;
        }
        if !matches!(resolved.forced_provider.as_deref(), None | Some("lsp")) {
            return;
        }
        let Content::Ready(state) = &self.content else {
            return;
        };
        let cursor = state.read(cx).cursor();
        if let Some((ch, offset)) = typed_trigger_char(edits, cursor)
            && self.on_type_triggers().contains(&ch)
        {
            self.format_on_type(offset, ch, window, cx);
        }
    }

    /// Put formatted text in the editor as one undoable step, mapping live
    /// cursor/selection (or multi-cursor paste carets) through `hunk_passes`
    /// without leaving Vim Insert mode or re-triggering auto-formatting.
    fn apply_formatted_text(
        &mut self,
        text: &str,
        hunk_passes: &[Vec<EditHunk>],
        paste_carets: Option<&[usize]>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        if state.read(cx).value().as_ref() == text {
            return;
        }
        if let Some(vim) = &mut self.vim
            && vim.mode() != vim::Mode::Insert
        {
            vim.interrupt();
        }
        self.bump_revision();
        self.ignore_next_edit = true;
        state.update(cx, |state, cx| {
            let live_range = state.selected_range();
            let live_reversed = state.is_selection_reversed();
            state.replace_all(text.to_owned(), window, cx);
            let map = |offset: usize| {
                let mapped = map_offset_passes(offset, hunk_passes);
                floor_char_boundary(text, mapped.min(text.len()))
            };
            // For multi-cursor paste, restore every mapped caret so secondary
            // cursors survive formatting, unless the user moved away meanwhile.
            if let Some(carets) = paste_carets.filter(|c| c.len() > 1)
                && live_range.is_empty()
                && carets.contains(&live_range.start)
            {
                let active = map(live_range.start);
                state.set_selected_range(active..active, cx);
                for &caret in carets {
                    let mapped = map(caret);
                    if mapped != active {
                        state.add_selection(mapped..mapped, cx);
                    }
                }
                return;
            }
            let new_start = map(live_range.start);
            let new_end = map(live_range.end);
            let (start, end) = (new_start.min(new_end), new_start.max(new_end));
            state.set_selected_range_with_direction(start..end, live_reversed && start < end, cx);
        });
    }

    /// Apply a Find & Replace edit directly to this editor's buffer as one
    /// undoable step, leaving the file unsaved and never touching disk.
    pub fn apply_replaced_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_server_text(text, window, cx);
    }

    /// Put in the editor a text a language server's change has made of
    /// its own: a step that can be undone, and leaves the file unsaved.
    fn apply_server_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        if state.read(cx).value().as_ref() == text {
            return;
        }
        // Offsets Vim remembers mean nothing in the new text.
        if let Some(vim) = &mut self.vim {
            vim.interrupt();
        }
        self.bump_revision();
        self.ignore_next_edit = true;
        state.update(cx, |state, cx| {
            let cursor = state.cursor_position();
            let focused = gpui_kit::Focusable::focus_handle(state, cx).is_focused(window);
            state.replace_all(text.to_owned(), window, cx);
            if focused {
                state.set_cursor_position(cursor, window, cx);
            } else {
                // Restoring the cursor that way would take the keyboard.
                let at = state.text().position_to_offset(&cursor);
                state.set_selected_range(at..at, cx);
            }
        });
    }

    /// The file's name, for messages about it.
    pub fn file_name(&self) -> String {
        self.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Cmd+click on a TypeScript/JavaScript import specifier resolves the
    /// module off the main thread and opens the target file in a tab.
    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left
            || !tempest_ui::keys::command_held(&event.modifiers)
            || event.modifiers.alt
        {
            return;
        }
        if self.store.is_remote()
            || !import_links::supports_import_links(&self.path.to_string_lossy())
        {
            return;
        }
        let Content::Ready(state) = &self.content else {
            return;
        };
        let state_ref = state.read(cx);
        let Some(InputHit { area: InputHitArea::Text { offset, .. }, .. }) =
            state_ref.hit_test(event.position)
        else {
            return;
        };
        let Some(hit) = import_at_rope_offset(state_ref.text(), offset) else {
            return;
        };
        cx.stop_propagation();
        self.import_click_gen = self.import_click_gen.wrapping_add(1);
        let click_gen = self.import_click_gen;
        let start_revision = self.current_revision();
        let file_path = self.path.clone();
        let fallback_sync = self.sync.clone();
        cx.spawn_in(window, async move |this, cx| {
            let resolved = cx
                .background_executor()
                .spawn(async move { import_links::resolve_module_path(&hit.specifier, &file_path) })
                .await;
            if let Some(resolved) = resolved {
                let path = resolved.to_string_lossy().into_owned();
                let _ = this.update(cx, |this, cx| {
                    if this.import_click_gen == click_gen {
                        cx.emit(EditorViewEvent::OpenFile { path, line: None });
                    }
                });
                return;
            }
            let Some(sync) = fallback_sync else {
                return;
            };
            let sync_for_path = sync.clone();
            let Ok(Some(task)) = this.update_in(cx, |this, window, cx| {
                // Revalidate both click recency and document revision before
                // asking LSP, so we never flush a stale buffer or jump on an old click.
                if this.import_click_gen != click_gen || this.current_revision() != start_revision {
                    return None;
                }
                let Content::Ready(state) = &this.content else {
                    return None;
                };
                let rope = state.read(cx).text().clone();
                Some(Provider(sync).definitions(&rope, offset, window, cx))
            }) else {
                return;
            };
            if let Ok(links) = task.await
                && let Some(link) = links.first()
                && let Some(path) = sync_for_path.to_app_path(link.target_uri.as_str())
            {
                let line = link.target_selection_range.start.line + 1;
                let _ = this.update(cx, |this, cx| {
                    if this.import_click_gen == click_gen {
                        cx.emit(EditorViewEvent::OpenFile { path, line: Some(line) });
                    }
                });
            }
        })
        .detach();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if self.diff_view.is_some() && keystroke.key == "escape" {
            self.close_diff_view(cx);
            cx.stop_propagation();
            return;
        }
        if self.blame_pinned.is_some() && keystroke.key == "escape" {
            self.clear_blame_pinned(cx);
            cx.stop_propagation();
            return;
        }
        if self.language_key(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        // Alt+F5 / Shift+Alt+F5 step to the next / previous changed hunk.
        if keystroke.key == "f5"
            && modifiers.alt
            && !modifiers.platform
            && !modifiers.control
            && self.go_to_change(!modifiers.shift, window, cx)
        {
            cx.stop_propagation();
            return;
        }
        if keystroke.key == "s"
            && tempest_ui::keys::command_held(&modifiers)
            && !modifiers.shift
            && !modifiers.alt
        {
            self.save(window, cx).detach();
            cx.stop_propagation();
        }
        if !modifiers.platform && !modifiers.alt && self.vim_key(event, window, cx) {
            cx.stop_propagation();
        }
    }

    /// Give a key to the Vim layer, if it is on and the text has the
    /// keyboard. Returns whether Vim took the key.
    fn vim_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(vim), Content::Ready(state)) = (&mut self.vim, &self.content) else {
            return false;
        };
        // The search field, when open, takes its own keys.
        if !gpui_kit::Focusable::focus_handle(state.read(cx), cx).is_focused(window) {
            return false;
        }
        let keystroke = &event.keystroke;
        let typed = keystroke.key_char.as_deref().and_then(|text| {
            let mut chars = text.chars();
            chars.next().filter(|_| chars.next().is_none())
        });
        let inserting = vim.mode() == vim::Mode::Insert;
        let key = if keystroke.modifiers.control {
            // Control with a letter: the letter names the command.
            let mut letters = keystroke.key.chars();
            match (letters.next(), letters.next()) {
                (Some(letter), None) => vim::Key::ctrl(letter),
                _ => return false,
            }
        } else {
            match keystroke.key.as_str() {
                "escape" => vim::Key::named("escape"),
                // Outside insert mode these move rather than edit.
                "enter" if !inserting => vim::Key::char('j'),
                "backspace" if !inserting => vim::Key::char('h'),
                "delete" if !inserting => vim::Key::char('x'),
                "tab" if !inserting => return true,
                name => match typed {
                    Some(c) => vim::Key::char(c),
                    None => vim::Key::named(name),
                },
            }
        };
        let (text, cursor) = {
            let state = state.read(cx);
            (state.value().to_string(), state.cursor())
        };
        let outcome = vim.key(key, &text, cursor, VIM_PAGE_LINES);
        let state = state.clone();
        for effect in outcome.effects {
            match effect {
                vim::Effect::Edit { range, text } => state.update(cx, |state, cx| {
                    state.set_selected_range(range, cx);
                    state.replace(text, window, cx);
                }),
                vim::Effect::Cursor(at) => {
                    state.update(cx, |state, cx| state.set_selected_range(at..at, cx))
                }
                vim::Effect::Select { anchor, head } => state.update(cx, |state, cx| {
                    let range = anchor.min(head)..anchor.max(head);
                    state.set_selected_range_with_direction(range, head < anchor, cx);
                }),
                vim::Effect::Undo => window.dispatch_action(Box::new(Undo), cx),
                vim::Effect::Redo => window.dispatch_action(Box::new(Redo), cx),
                vim::Effect::Search => window.dispatch_action(Box::new(Search), cx),
                vim::Effect::GoToDefinition => window.dispatch_action(Box::new(GoToDefinition), cx),
                // The editor follows the cursor, which moves with the page.
                vim::Effect::Scroll(_) => {}
            }
        }
        if outcome.handled {
            cx.notify();
        }
        outcome.handled
    }

    /// Whether Git Annotate is currently enabled for this editor.
    pub fn is_blame_open(&self) -> bool {
        self.blame.is_some()
    }

    /// Toggle the left-side Git Annotate gutter on or off.
    pub fn toggle_git_annotate(&mut self, cx: &mut Context<Self>) {
        if self.blame.is_some() {
            self.close_git_annotate(cx);
            return;
        }
        match &self.content {
            Content::Loading => {
                self.pending_blame_on_load = !self.pending_blame_on_load;
                self.notice = None;
                self.said = self
                    .pending_blame_on_load
                    .then(|| "Git Annotate will open once the file finishes loading.".to_owned());
                cx.notify();
                return;
            }
            Content::Failed(_) => {
                self.pending_blame_on_load = false;
                self.said = None;
                self.notice =
                    Some("Git Annotate: Cannot annotate a file that failed to load.".to_owned());
                cx.notify();
                return;
            }
            Content::Ready(_) => {}
        }
        self.close_diff_view(cx);
        self.clear_gutter_hover(cx);
        self.said = None;
        self.notice = None;
        self.blame = Some(blame::BlameState {
            loading: true,
            in_flight: false,
            dirty: true,
            refresh_immediately: false,
            data: None,
        });
        self.refresh_blame(cx);
        cx.notify();
    }

    /// Close Git Annotate and clear any hover/pinned commit cards.
    pub fn close_git_annotate(&mut self, cx: &mut Context<Self>) {
        self.blame_request = self.blame_request.wrapping_add(1);
        self.blame_detail_request = self.blame_detail_request.wrapping_add(1);
        self.blame_timer_gen = self.blame_timer_gen.wrapping_add(1);
        self.blame_refresh_scheduled = false;
        self.pending_blame_on_load = false;
        let changed = self.blame.take().is_some()
            | self.blame_hover.take().is_some()
            | self.blame_pinned.take().is_some();
        if changed {
            cx.notify();
        }
    }

    /// Hide the blame hover card without affecting a pinned commit card.
    pub(super) fn clear_blame_hover(&mut self, cx: &mut Context<Self>) {
        if self.blame_hover.take().is_some() {
            cx.notify();
        }
    }

    /// Dismiss the pinned commit detail card and cancel any pending `git show`.
    pub(super) fn clear_blame_pinned(&mut self, cx: &mut Context<Self>) {
        self.blame_detail_request = self.blame_detail_request.wrapping_add(1);
        if self.blame_pinned.take().is_some() {
            cx.notify();
        }
    }

    /// Copy `hash` to the system clipboard and acknowledge it, updating the
    /// pinned card's button only when the copied hash matches the pinned commit.
    fn copy_blame_hash(&mut self, hash: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(hash.to_owned()));
        let short: String = hash.chars().take(8).collect();
        self.said = Some(format!("Copied commit {short}."));
        if let Some(pinned) = &mut self.blame_pinned
            && pinned.commit_hash == hash
        {
            pinned.copied = true;
        }
        cx.notify();
    }

    /// Schedule a debounced blame refresh after buffer edits without spawning
    /// overlapping `git blame` processes while one is already in flight.
    fn schedule_blame_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(blame_state) = &mut self.blame else {
            return;
        };
        blame_state.dirty = true;
        if blame_state.in_flight || std::mem::replace(&mut self.blame_refresh_scheduled, true) {
            return;
        }
        self.blame_timer_gen = self.blame_timer_gen.wrapping_add(1);
        let timer_gen = self.blame_timer_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(blame::BLAME_REFRESH_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if this.blame_timer_gen != timer_gen {
                    return;
                }
                this.blame_refresh_scheduled = false;
                if this.blame.is_some() {
                    this.start_blame_request(cx);
                }
            });
        })
        .detach();
    }

    /// Request an immediate `git blame` refresh (or coalesce onto the single
    /// in-flight run so it re-runs immediately upon completion).
    pub(super) fn refresh_blame(&mut self, cx: &mut Context<Self>) {
        let Some(blame_state) = &mut self.blame else {
            return;
        };
        blame_state.dirty = true;
        // Cancel any pending edit timer so it cannot launch a redundant run afterward.
        self.blame_timer_gen = self.blame_timer_gen.wrapping_add(1);
        self.blame_refresh_scheduled = false;
        if blame_state.in_flight {
            blame_state.refresh_immediately = true;
            return;
        }
        self.start_blame_request(cx);
    }

    /// Start a single background `git blame --porcelain --contents -` run for
    /// the current editor buffer.
    fn start_blame_request(&mut self, cx: &mut Context<Self>) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let Some(blame_state) = &mut self.blame else {
            return;
        };
        if blame_state.in_flight {
            blame_state.dirty = true;
            return;
        }
        self.blame_timer_gen = self.blame_timer_gen.wrapping_add(1);
        self.blame_refresh_scheduled = false;
        blame_state.loading = true;
        blame_state.in_flight = true;
        blame_state.dirty = false;
        blame_state.refresh_immediately = false;
        self.blame_request = self.blame_request.wrapping_add(1);
        let request_id = self.blame_request;
        let revision = self.text_revision;
        let store = self.store.clone();
        let config = self.format.as_ref().map(|f| f.config.clone()).unwrap_or_default();
        // O(1) rope snapshot; materialize bytes on the background executor.
        let rope = state.read(cx).text().clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let text = rope.to_string();
                    let bytes = text.as_bytes();
                    match &store {
                        FileStore::Local(path) => blame::run_local_blame(path, bytes, &config),
                        FileStore::Remote { host, remote_path } => {
                            host.git_blame(remote_path, Some(bytes))
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.blame_request != request_id {
                    return;
                }
                let Some(blame_state) = &mut this.blame else {
                    return;
                };
                blame_state.in_flight = false;
                match result {
                    Ok(file) => {
                        let needs_immediate = std::mem::take(&mut blame_state.refresh_immediately);
                        let dirty = blame_state.dirty;
                        // Reject results computed against an older buffer revision so edited
                        // or inserted lines are never attributed to stale commits.
                        if this.text_revision != revision {
                            if needs_immediate {
                                this.start_blame_request(cx);
                            } else {
                                this.schedule_blame_refresh(cx);
                            }
                            cx.notify();
                            return;
                        }
                        let data = Arc::new(file);
                        // Validate hover and pinned cards by commit hash (not parse-order index).
                        if let Some(hover) = &mut this.blame_hover {
                            match data
                                .line_info(hover.row)
                                .filter(|(_, c)| c.hash == hover.commit_hash)
                            {
                                Some((l, _)) => hover.commit_idx = l.commit,
                                None => this.blame_hover = None,
                            }
                        }
                        if let Some(pinned) = &mut this.blame_pinned {
                            match data
                                .line_info(pinned.row)
                                .filter(|(_, c)| c.hash == pinned.commit_hash)
                            {
                                Some((l, _)) => pinned.commit_idx = l.commit,
                                None => {
                                    this.blame_pinned = None;
                                    this.blame_detail_request =
                                        this.blame_detail_request.wrapping_add(1);
                                }
                            }
                        }
                        blame_state.data = Some(data);
                        blame_state.loading = false;
                        if needs_immediate {
                            this.start_blame_request(cx);
                        } else if dirty {
                            this.schedule_blame_refresh(cx);
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        let needs_immediate = std::mem::take(&mut blame_state.refresh_immediately);
                        let dirty = blame_state.dirty;
                        // Never keep obsolete attribution attached to edited lines on error.
                        this.blame_hover = None;
                        this.blame_pinned = None;
                        this.blame_detail_request = this.blame_detail_request.wrapping_add(1);
                        if needs_immediate || dirty || this.text_revision != revision {
                            // A newer edit, save, or explicit refresh is already queued:
                            // clear stale data and retry for the newer buffer state.
                            blame_state.data = None;
                            blame_state.loading = true;
                            if needs_immediate {
                                this.start_blame_request(cx);
                            } else {
                                this.schedule_blame_refresh(cx);
                            }
                        } else {
                            this.blame = None;
                            this.blame_refresh_scheduled = false;
                            this.said = None;
                            this.notice = Some(format!("Git Annotate: {error}"));
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn blame_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Content::Ready(state) = &self.content else {
            return;
        };
        let line_height = state.read(cx).line_height().unwrap_or(px(20.));
        let delta_y = match event.delta {
            ScrollDelta::Pixels(p) => f64::from(f32::from(p.y)),
            ScrollDelta::Lines(l) => f64::from(l.y) * f64::from(f32::from(line_height)),
        };
        if delta_y != 0.0 {
            state.update(cx, |s, cx| s.scroll_by_y_f64(delta_y, cx));
            self.clear_blame_hover(cx);
            cx.notify();
        }
    }

    fn blame_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Content::Ready(state), Some(data)) =
            (&self.content, self.blame.as_ref().and_then(|b| b.data.clone()))
        else {
            self.clear_blame_hover(cx);
            return;
        };
        let Some((row, _)) = blame::blame_row_at_y(state.read(cx), event.position.y) else {
            self.clear_blame_hover(cx);
            return;
        };
        let Some((line, commit)) = data.line_info(row) else {
            self.clear_blame_hover(cx);
            return;
        };
        self.clear_gutter_hover(cx);
        if self.blame_hover.as_ref().is_some_and(|h| h.row == row && h.commit_hash == commit.hash) {
            return;
        }
        self.blame_hover = Some(blame::BlameHover {
            row,
            commit_idx: line.commit,
            commit_hash: commit.hash.clone(),
        });
        cx.notify();
    }

    fn blame_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        // Focus this editor so Escape dismisses the pinned card even when focus was in another pane.
        self.focus(window, cx);
        let (Content::Ready(state), Some(data)) =
            (&self.content, self.blame.as_ref().and_then(|b| b.data.clone()))
        else {
            return;
        };
        let Some((row, _)) = blame::blame_row_at_y(state.read(cx), event.position.y) else {
            self.clear_blame_pinned(cx);
            return;
        };
        let Some((line, commit)) = data.line_info(row) else {
            self.clear_blame_pinned(cx);
            return;
        };
        // Clicking the already-pinned row toggles the commit card closed.
        if self.blame_pinned.as_ref().is_some_and(|p| p.row == row && p.commit_hash == commit.hash)
        {
            self.clear_blame_pinned(cx);
            return;
        }
        self.blame_hover = None;
        self.blame_detail_request = self.blame_detail_request.wrapping_add(1);
        let request_id = self.blame_detail_request;

        if commit.is_uncommitted {
            self.blame_pinned = Some(blame::BlamePinned {
                row,
                commit_idx: line.commit,
                commit_hash: commit.hash.clone(),
                full_message: Some(Ok("Modified in working tree or unsaved buffer.".to_owned())),
                copied: false,
            });
            cx.notify();
            return;
        }

        let hash = commit.hash.clone();
        self.blame_pinned = Some(blame::BlamePinned {
            row,
            commit_idx: line.commit,
            commit_hash: hash.clone(),
            full_message: None,
            copied: false,
        });
        cx.notify();

        let store = self.store.clone();
        let config = self.format.as_ref().map(|f| f.config.clone()).unwrap_or_default();
        let expected_hash = hash.clone();
        cx.spawn(async move |this, cx| {
            let message = cx
                .background_executor()
                .spawn(async move {
                    match &store {
                        FileStore::Local(path) => {
                            blame::run_local_commit_message(path, &hash, &config)
                        }
                        FileStore::Remote { host, remote_path } => {
                            host.git_commit_message(remote_path, &hash)
                        }
                    }
                    .map_err(|err| err.to_string())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.blame_detail_request == request_id
                    && let Some(pinned) = &mut this.blame_pinned
                    && pinned.commit_hash == expected_hash
                {
                    pinned.full_message = Some(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn blame_context_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        // Focus this editor so NativeMenu actions dispatch to the clicked pane, not another pane.
        self.focus(window, cx);
        let mut menu = NativeMenu::new();
        if let (Content::Ready(state), Some(data)) =
            (&self.content, self.blame.as_ref().and_then(|b| b.data.as_ref()))
            && let Some((row, _)) = blame::blame_row_at_y(state.read(cx), event.position.y)
            && let Some((_, commit)) = data.line_info(row)
            && !commit.is_uncommitted
        {
            menu = menu
                .menu(
                    format!("Copy Commit Hash ({})", commit.short_hash),
                    Box::new(blame::CopyBlameHash(commit.hash.clone())),
                )
                .separator();
        }
        menu = menu.menu("Close Git Annotate", Box::new(blame::ToggleGitAnnotate));
        menu.show(event.position, window, cx);
    }

    fn render_blame_header(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.session_baseline.is_some() || self.diff_view.is_some() {
            return None;
        }
        let blame_state = self.blame.as_ref()?;
        let refresh = blame::blame_header_button("editor-blame-refresh", "Refresh")
            .on_click(cx.listener(|this, _, _, cx| this.refresh_blame(cx)))
            .into_any_element();
        let close = blame::blame_header_button("editor-blame-close", "Close")
            .on_click(cx.listener(|this, _, _, cx| this.close_git_annotate(cx)))
            .into_any_element();
        Some(blame::build_blame_header(blame_state, refresh, close))
    }

    fn render_blame_gutter(
        &self,
        state: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let blame_state = self.blame.as_ref()?;
        let painter = blame::paint_blame_gutter_canvas(
            state.clone(),
            blame_state.data.clone(),
            blame_state.loading,
            self.blame_hover.as_ref().map(|h| h.commit_idx),
            self.blame_pinned.as_ref().map(|p| p.commit_idx),
        );
        Some(
            div()
                .id("editor-blame-gutter")
                .debug_selector(|| "editor-blame-gutter".to_owned())
                .flex_none()
                .w(px(blame::BLAME_GUTTER_WIDTH))
                .h_full()
                .overflow_hidden()
                .bg(theme::crust())
                .border_r_1()
                .border_color(theme::surface0())
                .cursor_pointer()
                .on_scroll(cx.listener(Self::blame_scroll_wheel))
                .on_mouse_move(cx.listener(Self::blame_mouse_move))
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    if !hovered {
                        this.clear_blame_hover(cx);
                    }
                }))
                .on_mouse_down(MouseButton::Left, cx.listener(Self::blame_mouse_down))
                .on_mouse_down(MouseButton::Right, cx.listener(Self::blame_context_menu))
                .child(painter)
                .into_any_element(),
        )
    }

    fn render_blame_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let data = self.blame.as_ref()?.data.as_ref()?;
        let state_ref = state.read(cx);

        if let Some(pinned) = &self.blame_pinned
            && let Some((line, commit)) = data.line_info(pinned.row)
            && commit.hash == pinned.commit_hash
            && let Some(row_bounds) = state_ref.row_bounds(pinned.row)
        {
            // Compute anchor live from the row's current bounds so scrolling,
            // split resizing, or moving the tab never leaves a floating card stranded.
            // If the pinned row is off-screen, fall through so visible rows still get hover cards.
            let anchor = point(row_bounds.origin.x + px(4.), row_bounds.origin.y);
            let copy_button = (!commit.is_uncommitted).then(|| {
                let hash_for_copy = commit.hash.clone();
                let copy_label = if pinned.copied { "Copied" } else { "Copy hash" };
                blame::blame_header_button("blame-copy-hash", copy_label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy_blame_hash(&hash_for_copy, cx);
                    }))
                    .into_any_element()
            });
            let close_button = blame::blame_header_button("blame-pinned-close", "Close")
                .on_click(cx.listener(|this, _, _, cx| this.clear_blame_pinned(cx)))
                .into_any_element();
            return Some(blame::build_blame_pinned_card(
                line,
                commit,
                pinned,
                anchor,
                copy_button,
                close_button,
            ));
        }

        let hover = self.blame_hover.as_ref()?;
        let (line, commit) = data.line_info(hover.row)?;
        if commit.hash != hover.commit_hash {
            return None;
        }
        let row_bounds = state_ref.row_bounds(hover.row)?;
        let anchor = point(row_bounds.origin.x + px(4.), row_bounds.origin.y);
        Some(blame::build_blame_hover_card(line, commit, anchor))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn blame_file(&self) -> Option<&blame::BlameFile> {
        self.blame.as_ref().and_then(|b| b.data.as_deref())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn blame_hovered_row(&self) -> Option<usize> {
        self.blame_hover.as_ref().map(|h| h.row)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn blame_pinned_row(&self) -> Option<usize> {
        self.blame_pinned.as_ref().map(|p| p.row)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn blame_pinned_message(&self) -> Option<&str> {
        self.blame_pinned
            .as_ref()
            .and_then(|p| p.full_message.as_ref())
            .and_then(|res| res.as_deref().ok())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn blame_row_point(&self, row: usize, cx: &App) -> Option<Point<Pixels>> {
        let Content::Ready(state) = &self.content else {
            return None;
        };
        let bounds = state.read(cx).row_bounds(row)?;
        Some(point(bounds.origin.x - px(40.), bounds.center().y))
    }
}

impl Drop for EditorView {
    fn drop(&mut self) {
        if let (Some(reg), Some(id)) = (&self.worktree_guard_registry, self.editor_reg_id) {
            reg.lock().unwrap_or_else(|e| e.into_inner()).unregister_editor(id);
        }
    }
}

impl Render for EditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.attached_window != Some(window.window_handle()) {
            self.rebind_window(window, cx);
        }
        let message = |text: String| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::overlay())
                .child(text)
                .into_any_element()
        };
        let session_header = self.render_session_header(cx);
        let blame_header = self.render_blame_header(cx);
        let diff_overlay = self.render_diff_overlay(cx);
        let body = match diff_overlay {
            Some(diff) => diff,
            None => match &self.content {
                Content::Loading => message("Opening…".to_owned()),
                Content::Failed(error) => {
                    let text = error.clone();
                    if self.store.is_remote() {
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .text_color(theme::overlay())
                            .child(text)
                            .child(
                                div()
                                    .id("editor-retry")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(theme::surface0())
                                    .text_color(theme::text())
                                    .text_size(px(12.))
                                    .hover(|style| style.bg(theme::surface1()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.retry_load(window, cx);
                                    }))
                                    .child("Retry"),
                            )
                            .into_any_element()
                    } else {
                        message(text)
                    }
                }
                Content::Ready(state) => {
                    let view = cx.weak_entity();
                    let blame_gutter = self.render_blame_gutter(state, cx);
                    // Weak handle avoids a strong reference cycle: Input stores this
                    // closure inside EditorState's context_menu_handler.
                    let state_for_menu = state.downgrade();
                    let blame_open = self.is_blame_open();
                    div()
                        .id("editor-body")
                        .size_full()
                        .flex()
                        .flex_row()
                        .children(blame_gutter)
                        .child(
                            div()
                                .id("editor-text-pane")
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                                    this.clear_blame_pinned(cx);
                                }))
                                .on_mouse_move(cx.listener(Self::editor_mouse_move))
                                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                    if !hovered {
                                        this.clear_gutter_hover(cx);
                                    }
                                }))
                                .child(
                                    Editor::new(state)
                                        .h_full()
                                        .appearance(false)
                                        .context_menu(move |menu, _, cx| {
                                            let Some(state) = state_for_menu.upgrade() else {
                                                return menu;
                                            };
                                            let state_ref = state.read(cx);
                                            let on_gutter = matches!(
                                                state_ref.context_menu_hit(),
                                                Some(InputHit {
                                                    area: InputHitArea::Gutter {
                                                        column: Some(
                                                            GutterColumn::LineNumbers
                                                                | GutterColumn::Decorations
                                                        ),
                                                        ..
                                                    },
                                                    ..
                                                })
                                            );
                                            let label = if blame_open {
                                                "Close Git Annotate"
                                            } else {
                                                "Annotate with Git Blame"
                                            };
                                            if on_gutter {
                                                let menu = menu
                                                    .menu(label, Box::new(blame::ToggleGitAnnotate))
                                                    .separator();
                                                default_context_menu(
                                                    menu,
                                                    state_ref.context_menu_capabilities(),
                                                )
                                            } else {
                                                let misspelling =
                                                    state_ref.context_menu_misspelling(cx);
                                                let menu = spelling_context_menu(
                                                    menu,
                                                    misspelling.as_ref(),
                                                );
                                                default_context_menu(
                                                    menu,
                                                    state_ref.context_menu_capabilities(),
                                                )
                                                .separator()
                                                .menu(label, Box::new(blame::ToggleGitAnnotate))
                                            }
                                        })
                                        .on_paste(move |clipboard, _, cx| {
                                            if clipboard.text().is_some_and(|text| !text.is_empty())
                                            {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.pending_paste = true;
                                                    let weak = cx.weak_entity();
                                                    // Clear after the current effect cycle in case paste is a no-op.
                                                    cx.defer(move |cx| {
                                                        cx.defer(move |cx| {
                                                            let _ = weak.update(cx, |this, _| {
                                                                this.pending_paste = false;
                                                            });
                                                        });
                                                    });
                                                });
                                            }
                                            false
                                        }),
                                ),
                        )
                        .into_any_element()
                }
            },
        };
        let picker = self.render_picker(cx);
        let rename = self.render_rename(cx);
        let signature = self.render_signature(cx);
        let gutter_hover = self.render_gutter_hover();
        let blame_card = self.render_blame_card(cx);
        let mark_history_replay = |this: &mut Self, cx: &mut Context<Self>| {
            this.pending_history_replay = true;
            let weak = cx.weak_entity();
            // Two-stage defer outlives `InputEditsEvent` emitted by the action,
            // while still resetting the flag when the undo/redo stack is empty.
            cx.defer(move |cx| {
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, _| this.pending_history_replay = false);
                });
            });
        };
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .capture_any_mouse_down(cx.listener(Self::mouse_down))
            .capture_action(cx.listener(move |this, _: &Undo, _, cx| mark_history_replay(this, cx)))
            .capture_action(cx.listener(move |this, _: &Redo, _, cx| mark_history_replay(this, cx)))
            .on_action(cx.listener(|this, _: &blame::ToggleGitAnnotate, _, cx| {
                this.toggle_git_annotate(cx);
            }))
            .on_action(cx.listener(|this, action: &blame::CopyBlameHash, _, cx| {
                this.copy_blame_hash(&action.0, cx);
            }))
            .capture_key_down(cx.listener(Self::key_down))
            .bg(theme::pane_background(false))
            .children(session_header)
            .children(blame_header)
            .children(self.changed_on_disk.then(|| {
                let choice = |id: &'static str, label: &'static str| {
                    div()
                        .id(id)
                        .px_2()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(theme::surface1())
                        .hover(|style| style.bg(theme::overlay()))
                        .child(label)
                };
                div()
                    .px_3()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .bg(theme::surface0())
                    .child(
                        div().flex_1().child(
                            "This file changed on disk, and there are unsaved changes here.",
                        ),
                    )
                    .child(
                        choice("editor-reload", "Reload from Disk")
                            .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                    )
                    .child(choice("editor-keep", "Keep My Changes").on_click(
                        cx.listener(|this, _, _, cx| this.acknowledge_external_change(cx)),
                    ))
            }))
            .child(div().flex_1().overflow_hidden().child(body))
            .children(self.vim.as_ref().map(|vim| {
                let (word, color) = match vim.mode() {
                    vim::Mode::Normal => ("NORMAL", theme::subtext()),
                    vim::Mode::Insert => ("INSERT", theme::green()),
                    vim::Mode::Visual => ("VISUAL", theme::blue()),
                    vim::Mode::VisualLine => ("V-LINE", theme::blue()),
                };
                div()
                    .flex_none()
                    .px_3()
                    .py_0p5()
                    .flex()
                    .gap_3()
                    .text_size(px(10.))
                    .bg(theme::crust())
                    .child(div().text_color(color).child(word))
                    .child(div().text_color(theme::overlay()).child(vim.pending_keys()))
            }))
            .children(self.said.clone().map(|said| {
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .bg(theme::surface0())
                    .child(said)
            }))
            .children(self.notice.clone().map(|error| {
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .bg(theme::surface0())
                    .child(error)
            }))
            .children(picker)
            .children(rename)
            .children(signature)
            .children(gutter_hover)
            .children(blame_card)
    }
}

/// Largest valid UTF-8 character boundary at or before `index`.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// The byte range of the line containing byte `offset`, without its trailing
/// newline. Used by Format Selection when there is no selection.
fn line_range(text: &str, offset: usize) -> Range<usize> {
    let at = floor_char_boundary(text, offset);
    let start = text[..at].rfind('\n').map_or(0, |nl| nl + 1);
    let end = text[at..].find('\n').map_or(text.len(), |nl| at + nl);
    let end = if text[start..end].ends_with('\r') { end - 1 } else { end };
    start..end
}

/// Map a byte offset through one or more sequential formatting passes.
fn map_offset_passes(mut offset: usize, passes: &[Vec<EditHunk>]) -> usize {
    for hunks in passes {
        offset = map_offset(offset, hunks);
    }
    offset
}

/// The disjoint byte ranges in the final document of the text inserted by a
/// paste's incremental edits, sorted ascending by start offset.
fn pasted_ranges(edits: &[(InputEdit, Rope)]) -> Vec<Range<usize>> {
    let mut spans: Vec<Range<usize>> = Vec::with_capacity(edits.len());
    for (edit, _) in edits {
        let delta = edit.new_end_byte as isize - edit.old_end_byte as isize;
        for span in &mut spans {
            if edit.old_end_byte <= span.start {
                span.start = (span.start as isize + delta).max(0) as usize;
                span.end = (span.end as isize + delta).max(0) as usize;
            } else if edit.start_byte < span.end {
                span.start = span.start.min(edit.start_byte);
                let old_end = span.end.max(edit.old_end_byte);
                span.end = ((old_end as isize + delta).max(span.start as isize)) as usize;
            }
        }
        if edit.new_end_byte > edit.start_byte {
            spans.push(edit.start_byte..edit.new_end_byte);
        }
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
        } else {
            merged.push(span);
        }
    }
    merged
}

/// When an edit batch is a single typed character (or Enter plus auto-indent,
/// including splitting matched braces across two newlines), returns that
/// character and the cursor byte offset right after the edit.
fn typed_trigger_char(edits: &[(InputEdit, Rope)], cursor: usize) -> Option<(char, usize)> {
    if edits.len() != 1 {
        return None;
    }
    let (edit, rope) = &edits[0];
    if edit.new_end_byte <= edit.start_byte {
        return None;
    }
    let inserted = rope.slice(edit.start_byte..edit.new_end_byte).to_string();
    let mut chars = inserted.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    if rest.is_empty() {
        return Some((first, edit.new_end_byte));
    }
    // Pressing Enter inserts `\n` plus indentation, or `\n{inner}\n{indent}`
    // when splitting matched braces (where the post-edit caret sits on the
    // middle line inside `edit.start_byte..=edit.new_end_byte`).
    if first == '\n'
        && rest.matches('\n').count() <= 1
        && rest.chars().all(|c| matches!(c, ' ' | '\t' | '\n'))
    {
        let at = if cursor > edit.start_byte && cursor <= edit.new_end_byte {
            cursor
        } else if !rest.contains('\n') {
            edit.new_end_byte
        } else {
            return None;
        };
        return Some(('\n', at));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_goes_through_a_link_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (script, link) = (dir.path().join("run.sh"), dir.path().join("link.sh"));
        std::fs::write(&script, "old\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&script, &link).unwrap();

        write_in_place(&link, b"new\n").unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "new\n");
        assert_eq!(script.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        // A private file stays private, and nothing is left beside it.
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "old").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_in_place(&secret, b"new").unwrap();
        assert_eq!(secret.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
        // What is not a file is not read.
        assert!(read(&dir.path().to_path_buf()).is_err());
    }

    #[test]
    fn a_file_the_user_may_not_write_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (locked, link) = (dir.path().join("locked.txt"), dir.path().join("link.txt"));
        std::fs::write(&locked, "old\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink(&locked, &link).unwrap();
        // Its folder can be written, so a new file could be moved over
        // it; a save fails all the same, as writing the file itself would.
        for path in [&locked, &link] {
            let error = write_in_place(path, b"new\n").unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        }
        let error = replace_file(&locked, b"new\n").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "old\n");
        assert_eq!(locked.metadata().unwrap().permissions().mode() & 0o777, 0o444);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "nothing left beside it");
        // Made writable, it is saved, and is the same kind of file after.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_in_place(&link, b"new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "new\n");
        assert_eq!(locked.metadata().unwrap().permissions().mode() & 0o777, 0o644);
        // At exactly a path, a link is not written through.
        assert!(replace_file(&link, b"newer\n").is_err());
        assert!(replace_file(&dir.path().join("missing.txt"), b"x").is_err());
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "new\n");
    }

    #[test]
    fn languages_are_named_as_the_highlighter_knows_them() {
        assert_eq!(highlighter_language("a/b.rs"), "rust");
        assert_eq!(highlighter_language("App.tsx"), "tsx");
        assert_eq!(highlighter_language("app.ts"), "typescript");
        assert_eq!(highlighter_language("run.sh"), "bash");
        assert_eq!(highlighter_language("Makefile"), "make");
        assert_eq!(highlighter_language("Cargo.toml"), "toml");
        assert_eq!(highlighter_language("setup.ini"), "ini");
        assert_eq!(highlighter_language("LICENSE"), "text");
    }

    #[test]
    fn saving_tidies_and_formats_as_the_settings_ask() {
        use tempest_core::config::{EditorSaveActionsConfig, FormattingConfig};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rs");
        let untidy = "fn  a( ){ }   \n\n\n".to_owned();
        let settings = |format_on_save: bool| FormatSettings {
            config: AppConfig {
                editor_save_actions: Some(EditorSaveActionsConfig {
                    trim_trailing_whitespace: Some(true),
                    insert_final_newline: Some(true),
                }),
                formatting: Some(FormattingConfig {
                    format_on_save: Some(format_on_save),
                    timeout_ms: Some(30_000.0),
                    ..Default::default()
                }),
                ..Default::default()
            },
            repo: None,
            worktree_path: dir.path().to_string_lossy().into_owned(),
        };

        let local_file = FileStore::Local(file.clone());
        // No settings: the text is written as it is.
        let (text, _, note) =
            EditorView::prepared(untidy.clone(), &file, &local_file, None, None, true);
        assert_eq!((text, note), (untidy.clone(), None));
        // Whitespace only.
        let (text, _, note) = EditorView::prepared(
            untidy.clone(),
            &file,
            &local_file,
            Some(&settings(false)),
            None,
            true,
        );
        assert_eq!((text.as_str(), note), ("fn  a( ){ }\n", None));
        // Formatting too, where rustfmt is installed.
        let has_rustfmt = PathResolver::default().resolve("rustfmt", None).is_ok();
        if has_rustfmt {
            let (text, _, note) = EditorView::prepared(
                untidy.clone(),
                &file,
                &local_file,
                Some(&settings(true)),
                None,
                true,
            );
            assert_eq!((text.as_str(), note), ("fn a() {}\n", None));
            // Asked for outright, a format ignores the save actions.
            let (text, _, _) = EditorView::prepared(
                "fn  b( ){ }".into(),
                &file,
                &local_file,
                Some(&settings(false)),
                None,
                false,
            );
            assert_eq!(text, "fn b() {}\n");
            // Code that does not parse is left alone, and the reason given.
            let (text, _, note) = EditorView::prepared(
                "fn {".into(),
                &file,
                &local_file,
                Some(&settings(true)),
                None,
                true,
            );
            assert_eq!(text, "fn {\n");
            assert!(note.unwrap().starts_with("rustfmt failed: "));
        }
        // A language with no formatter saves quietly, but says so when asked.
        let plain = dir.path().join("notes.txt");
        let local_plain = FileStore::Local(plain.clone());
        let (text, _, note) = EditorView::prepared(
            "x".into(),
            &plain,
            &local_plain,
            Some(&settings(true)),
            None,
            true,
        );
        assert_eq!((text, note), ("x\n".into(), None));
        let (_, _, note) = EditorView::prepared(
            "x".into(),
            &plain,
            &local_plain,
            Some(&settings(true)),
            None,
            false,
        );
        assert_eq!(note.as_deref(), Some("No formatter available for plaintext."));
    }

    /// Open `contents` in an editor with Vim keys, in a test window, and
    /// wait for it to load.
    fn vim_editor<'a>(
        cx: &'a mut gpui_kit::TestAppContext,
        name: &str,
        contents: &str,
    ) -> (PathBuf, Entity<EditorView>, &'a mut gpui_kit::VisualTestContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("tempest-vim-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, contents).unwrap();
        let settings = FormatSettings {
            config: AppConfig { monaco_vim_mode: Some(true), ..Default::default() },
            repo: None,
            worktree_path: dir.to_string_lossy().into_owned(),
        };
        let path = file.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(path, None, None, None, Some(settings), window, cx)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| matches!(view.content, Content::Ready(_))) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the file did not load");
            std::thread::sleep(Duration::from_millis(10));
        }
        view.update_in(cx, |view, window, cx| view.focus(window, cx));
        cx.run_until_parked();
        (file, view, cx)
    }

    fn text_of(view: &Entity<EditorView>, cx: &mut gpui_kit::VisualTestContext) -> String {
        view.read_with(cx, |view, cx| match &view.content {
            Content::Ready(state) => state.read(cx).value().to_string(),
            _ => String::new(),
        })
    }

    #[gpui_kit::test]
    fn vim_keys_edit_the_text_in_the_editor(cx: &mut gpui_kit::TestAppContext) {
        let (file, view, cx) = vim_editor(cx, "edit", "foo bar baz\nsecond line\n");
        let mode = |view: &Entity<EditorView>, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |view, _| view.vim.as_ref().unwrap().mode())
        };
        assert_eq!(mode(&view, cx), vim::Mode::Normal);

        // Normal mode: keys are commands, not text.
        cx.simulate_keystrokes("w d w");
        assert_eq!(text_of(&view, cx), "foo baz\nsecond line\n");
        assert!(view.read_with(cx, |view, _| view.is_dirty()));
        cx.simulate_keystrokes("j d d");
        assert_eq!(text_of(&view, cx), "foo baz\n");

        // Insert mode: keys are typed by the editor, and escape leaves it.
        cx.simulate_keystrokes("shift-a");
        assert_eq!(mode(&view, cx), vim::Mode::Insert);
        cx.simulate_input("!");
        cx.simulate_keystrokes("escape");
        assert_eq!(mode(&view, cx), vim::Mode::Normal);
        assert_eq!(text_of(&view, cx), "foo baz!\n");

        // Visual mode selects in the editor, and an operator acts on it.
        cx.simulate_keystrokes("0 v e");
        let selected = view.read_with(cx, |view, cx| match &view.content {
            Content::Ready(state) => state.read(cx).selected_text().to_string(),
            _ => String::new(),
        });
        assert_eq!(selected, "foo");
        cx.simulate_keystrokes("d");
        assert_eq!(text_of(&view, cx), " baz!\n");

        // Undo goes through the editor's own history.
        cx.simulate_keystrokes("u");
        assert_eq!(text_of(&view, cx), "foo baz!\n");
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(file.parent().unwrap());
    }

    #[test]
    fn only_text_of_a_sane_size_is_opened() {
        let dir = std::env::temp_dir().join(format!("tempest-editor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("a.txt");
        std::fs::write(&text, "hello\n").unwrap();
        assert_eq!(read(&text).unwrap(), "hello\n");
        let binary = dir.join("b.bin");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        assert_eq!(read(&binary).unwrap_err(), "This file is not text.");
        assert!(read(&dir.join("missing")).is_err());
        let _ = std::fs::remove_file(&text);
        let _ = std::fs::remove_file(&binary);
        let _ = std::fs::remove_dir(&dir);
    }

    fn wait_ready(view: &Entity<EditorView>, cx: &mut gpui_kit::VisualTestContext) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| view.is_ready()) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the file did not load");
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn editor_restores_view_state_and_preserves_scroll_on_replace(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tall.ts");
        let lines: String =
            (0..200).map(|i| format!("export const line_{i:03} = {i};\n")).collect();
        std::fs::write(&file, &lines).unwrap();

        let saved = EditorViewState {
            cursor_line: 120,
            cursor_column: 18,
            anchor_line: Some(120),
            anchor_column: Some(13),
            scroll_left: 0.0,
            scroll_top: 900.0,
        };
        let path = file.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(path, None, Some(saved.clone()), None, None, window, cx)
        });
        wait_ready(&view, cx);

        let restored = view.read_with(cx, |view, cx| view.view_state(cx)).unwrap();
        assert_eq!(restored.cursor_line, 120);
        assert_eq!(restored.cursor_column, 18);
        assert_eq!(restored.anchor(), Some((120, 13)));
        assert!(
            (restored.scroll_top - 900.0).abs() < 2.0,
            "expected scroll_top ~900, got {}",
            restored.scroll_top
        );

        // Replacing the text (as format-on-save or disk reload does) keeps cursor and scroll.
        let updated = format!("{lines}// trailing\n");
        view.update_in(cx, |view, window, cx| view.replace_text(&updated, window, cx));
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        let after_replace = view.read_with(cx, |view, cx| view.view_state(cx)).unwrap();
        assert_eq!(after_replace.cursor_line, 120);
        assert_eq!(after_replace.cursor_column, 18);
        assert!(
            (after_replace.scroll_top - 900.0).abs() < 2.0,
            "replace_text should preserve scroll_top, got {}",
            after_replace.scroll_top
        );

        // Restoring into a shorter file clamps cleanly without panicking.
        let short_file = dir.path().join("short.ts");
        std::fs::write(&short_file, "one\ntwo\n").unwrap();
        let (short_view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(short_file, None, Some(saved), None, None, window, cx)
        });
        wait_ready(&short_view, cx);
        let clamped = short_view.read_with(cx, |view, cx| view.view_state(cx)).unwrap();
        assert!(clamped.cursor_line <= 2);
        assert_eq!(clamped.scroll_top, 0.0);
    }

    #[gpui_kit::test]
    fn import_links_resolve_on_cmd_click_and_definition_without_lsp(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use futures::FutureExt as _;

        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper.ts");
        let main = dir.path().join("main.ts");
        std::fs::write(&helper, "export const answer = 42;\n").unwrap();
        let source = "import { answer } from \"./helper\";\nconsole.log(answer);\n";
        std::fs::write(&main, source).unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(main.clone(), None, None, None, None, window, cx)
        });
        wait_ready(&view, cx);

        let opened = Rc::new(RefCell::new(Vec::<(String, Option<u32>)>::new()));
        let seen = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &EditorViewEvent, _| {
                if let EditorViewEvent::OpenFile { path, line } = event {
                    seen.borrow_mut().push((path.clone(), *line));
                }
            })
            .detach();
        });

        let spec_offset = source.find("./helper").unwrap() + 3;
        let click_point =
            view.read_with(cx, |view, cx| view.point_for_offset(spec_offset, cx)).unwrap();

        // Cmd+click opens the resolved file without forcing line 1.
        cx.simulate_mouse_down(
            click_point,
            MouseButton::Left,
            gpui_kit::Modifiers { platform: true, ..Default::default() },
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if !opened.borrow().is_empty() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "import link did not open");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*opened.borrow(), vec![(helper.to_string_lossy().into_owned(), None)]);

        // Definition provider (used by Cmd+hover underline & `gd`) also resolves the import.
        let state = view.read_with(cx, |view, _| view.state_entity().unwrap());
        let provider =
            state.read_with(cx, |state, _| state.lsp().definition_provider.clone()).unwrap();
        let rope = state.read_with(cx, |state, _| state.text().clone());
        let links = cx.update(|window, cx| provider.definitions(&rope, spec_offset, window, cx));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let resolved = loop {
            cx.run_until_parked();
            if links.is_ready() {
                break links.now_or_never().unwrap().unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "definition task did not finish");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            uri_path(resolved[0].target_uri.as_str()).as_deref(),
            Some(helper.to_str().unwrap())
        );
        let origin = resolved[0].origin_selection_range.unwrap();
        assert_eq!(origin.start, Position::new(0, 24));
        assert_eq!(origin.end, Position::new(0, 32));
    }

    #[test]
    fn range_formatting_never_falls_back_to_whole_document_external_formatters() {
        use std::os::unix::fs::PermissionsExt as _;
        use tempest_core::config::FormattingConfig;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ts-range-prettier");
        let bin = ws.join("node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(ws.join(".prettierrc"), "{}").unwrap();
        let shim = bin.join("prettier");
        std::fs::write(&shim, "#!/bin/sh\nprintf 'WHOLE DOCUMENT\\n'\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = ws.join("src/foo.ts");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "const x=1;\n").unwrap();

        let make_settings = |forced: Option<&str>| FormatSettings {
            config: AppConfig {
                formatting: Some(FormattingConfig {
                    default_formatter: forced.map(str::to_owned),
                    ..Default::default()
                }),
                ..Default::default()
            },
            repo: None,
            worktree_path: ws.to_string_lossy().into_owned(),
        };

        let span = 0..10;
        let spans = std::slice::from_ref(&span);
        let local_file = FileStore::Local(file.clone());

        // Even with Prettier configured and installed, range formatting does
        // not fall back to whole-document Prettier.
        let (text, passes, note) = EditorView::prepared_ranges(
            "const x=1;\n".into(),
            spans,
            &file,
            &local_file,
            Some(&make_settings(None)),
            None,
            false,
        );
        assert_eq!(text.as_str(), "const x=1;\n");
        assert!(passes.is_empty());
        assert_eq!(note.as_deref(), Some("No range formatter available for typescript."));

        // Quiet mode (format on paste) leaves text untouched and reports no error banner.
        let (text, passes, note) = EditorView::prepared_ranges(
            "const x=1;\n".into(),
            spans,
            &file,
            &local_file,
            Some(&make_settings(None)),
            None,
            true,
        );
        assert_eq!((text.as_str(), note), ("const x=1;\n", None));
        assert!(passes.is_empty());

        // Forcing an external formatter that applies explains it cannot format ranges.
        let (_, _, note) = EditorView::prepared_ranges(
            "const x=1;\n".into(),
            spans,
            &file,
            &local_file,
            Some(&make_settings(Some("prettier"))),
            None,
            false,
        );
        assert_eq!(note.as_deref(), Some("Prettier does not support range formatting."));

        // Forcing LSP without a server explains LSP doesn't apply.
        let (_, _, note) = EditorView::prepared_ranges(
            "const x=1;\n".into(),
            spans,
            &file,
            &local_file,
            Some(&make_settings(Some("lsp"))),
            None,
            false,
        );
        assert_eq!(note.as_deref(), Some("LSP doesn't apply to this typescript file"));

        // Forcing an unknown formatter reports it is not registered.
        let (_, _, note) = EditorView::prepared_ranges(
            "const x=1;\n".into(),
            spans,
            &file,
            &local_file,
            Some(&make_settings(Some("no-such-formatter"))),
            None,
            false,
        );
        assert_eq!(
            note.as_deref(),
            Some("Configured formatter 'no-such-formatter' is not registered.")
        );
    }

    #[test]
    fn range_and_trigger_helpers() {
        assert_eq!(line_range("first\nsecond\r\nthird", 0), 0..5);
        assert_eq!(line_range("first\nsecond\r\nthird", 8), 6..12);
        assert_eq!(line_range("first\nsecond\r\nthird", 16), 14..19);

        let edit = |start, old_end, new_end| InputEdit {
            start_byte: start,
            old_end_byte: old_end,
            new_end_byte: new_end,
            start_position: gpui_kit::component::input::Point::new(0, 0),
            old_end_position: gpui_kit::component::input::Point::new(0, 0),
            new_end_position: gpui_kit::component::input::Point::new(0, 0),
        };
        let rope = Rope::from("let x=1;");
        assert_eq!(typed_trigger_char(&[(edit(7, 7, 8), rope.clone())], 8), Some((';', 8)));
        let indented = Rope::from("{\n    ");
        assert_eq!(typed_trigger_char(&[(edit(1, 1, 6), indented)], 6), Some(('\n', 6)));
        // Enter between matched braces inserts `\n    \n` with caret on the middle line.
        let split_braces = Rope::from("{\n    \n}");
        assert_eq!(typed_trigger_char(&[(edit(1, 1, 7), split_braces)], 6), Some(('\n', 6)));
        let multi = Rope::from("hello");
        assert_eq!(typed_trigger_char(&[(edit(0, 0, 5), multi)], 5), None);
        assert_eq!(typed_trigger_char(&[(edit(0, 1, 0), Rope::from(""))], 0), None);

        // Multi-cursor paste tracks each inserted span independently (applied high-to-low).
        let after1 = Rope::from("a\nmiddle\nYYb\n");
        let after2 = Rope::from("XXa\nmiddle\nYYb\n");
        assert_eq!(
            pasted_ranges(&[(edit(9, 9, 11), after1), (edit(0, 0, 2), after2)]),
            vec![0..2, 11..13]
        );
    }

    #[test]
    fn reload_distinguishes_read_error_from_deletion_and_guards_recreation_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.txt");
        std::fs::write(&file, "initial\n").unwrap();
        let store = FileStore::Local(file.clone());

        let (initial, stamp0) = store.read_with_stamp();
        assert_eq!(initial.unwrap(), "initial\n");
        assert!(stamp0.is_some());

        // Replacing the file with binary content yields `ReloadRead::Error`, NOT `Missing`.
        std::fs::write(&file, [0u8, 1, 2, 3]).unwrap();
        assert!(matches!(store.read_for_reload(), ReloadRead::Error(_)));

        // Removing the file yields `ReloadRead::Missing`.
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(store.read_for_reload(), ReloadRead::Missing));

        // If another process recreates the file before Save, saving with
        // `FileStamp::LocalMissing` refuses to overwrite it (`ChangedOnDisk`).
        std::fs::write(&file, "created externally\n").unwrap();
        let conflict = store.save_bytes(b"my buffer\n", Some(&FileStamp::LocalMissing));
        assert!(matches!(conflict, Err(SaveError::ChangedOnDisk(_))));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "created externally\n");

        // When the file is genuinely absent, saving with `LocalMissing` recreates it.
        std::fs::remove_file(&file).unwrap();
        let saved = store.save_bytes(b"my buffer\n", Some(&FileStamp::LocalMissing));
        assert!(saved.is_ok());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "my buffer\n");
    }

    #[gpui_kit::test]
    fn poll_failed_reload_preserves_loaded_stamp_so_save_does_not_clobber_binary_file(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.txt");
        std::fs::write(&file, "hello text\n").unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::open(file.clone(), None, None, None, None, None, window, cx)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !view.read_with(cx, |ed, _| ed.is_ready()) {
            assert!(std::time::Instant::now() < deadline, "editor never became ready");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }

        // Replace the text file with binary bytes with a strictly newer mtime.
        let binary = [0u8, 1, 2, 3, 255, 0, 99];
        let old_mtime = modified(&file).unwrap();
        let future_mtime = old_mtime + Duration::from_secs(10);
        std::fs::write(&file, binary).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(future_mtime)
            .unwrap();
        let new_mtime = modified(&file).unwrap();
        assert_ne!(new_mtime, old_mtime);

        // Simulate polling observing the new mtime -> triggers reload -> ReloadRead::Error.
        view.update_in(cx, |ed, window, cx| {
            ed.disk_checked(Some(PollStamp::Local(new_mtime)), window, cx);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !view.read_with(cx, |ed, _| ed.has_conflict_for_test()) {
            assert!(std::time::Instant::now() < deadline, "failed reload never flagged conflict");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }

        // Edit the stale buffer and press Save: must refuse with ChangedOnDisk
        // because `self.disk` kept `old_mtime`, preserving the binary file.
        view.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("edited stale text\n", window, cx);
        });
        let save_task = view.update_in(cx, |ed, window, cx| ed.save(window, cx));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            cx.run_until_parked();
            if view.read_with(cx, |ed, _| {
                ed.notice.as_deref().is_some_and(|n| n.contains("changed on disk"))
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(save_task);
        assert_eq!(std::fs::read(&file).unwrap(), binary);
    }

    #[gpui_kit::test]
    fn acknowledge_revision_b_still_refuses_overwriting_newer_revision_c_before_poll(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.txt");
        std::fs::write(&file, "rev A\n").unwrap();

        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::open(file.clone(), None, None, None, None, None, window, cx)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !view.read_with(cx, |ed, _| ed.is_ready()) {
            assert!(std::time::Instant::now() < deadline, "editor never became ready");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }

        // Make local buffer dirty, then external writer produces rev B.
        view.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("my local edit\n", window, cx);
        });
        let mtime_a = modified(&file).unwrap();
        let mtime_b = mtime_a + Duration::from_secs(10);
        std::fs::write(&file, "rev B\n").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(mtime_b).unwrap();
        let mtime_b = modified(&file).unwrap();

        // Poll observes rev B and shows conflict banner.
        view.update_in(cx, |ed, window, cx| {
            ed.disk_checked(Some(PollStamp::Local(mtime_b)), window, cx);
        });
        assert!(view.read_with(cx, |ed, _| ed.has_conflict_for_test()));

        // User clicks "Keep My Changes" — acknowledges rev B ONLY.
        view.update_in(cx, |ed, _, cx| {
            ed.acknowledge_external_change(cx);
        });
        assert!(!view.read_with(cx, |ed, _| ed.has_conflict_for_test()));

        // Before the next poll, another writer produces rev C on disk.
        let mtime_c = mtime_b + Duration::from_secs(10);
        std::fs::write(&file, "rev C\n").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(mtime_c).unwrap();

        // Saving now MUST detect ChangedOnDisk against acknowledged rev B and preserve rev C!
        let save_task = view.update_in(cx, |ed, window, cx| ed.save(window, cx));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            cx.run_until_parked();
            if view.read_with(cx, |ed, _| {
                ed.notice.as_deref().is_some_and(|n| n.contains("changed on disk"))
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(save_task);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "rev C\n");
    }

    fn init_blame_repo(dir: &Path) -> PathBuf {
        let run = |args: &[&str], author: &str, email: &str, date: &str| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", author)
                .env("GIT_AUTHOR_EMAIL", email)
                .env("GIT_COMMITTER_NAME", author)
                .env("GIT_COMMITTER_EMAIL", email)
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init"], "Alice Dev", "alice@example.com", "1700000000 +0000");
        let file = dir.join("sample.rs");
        std::fs::write(&file, "fn one() {}\n").unwrap();
        run(&["add", "sample.rs"], "Alice Dev", "alice@example.com", "1700000000 +0000");
        run(
            &["commit", "-m", "Add first function\n\nBody explaining commit one."],
            "Alice Dev",
            "alice@example.com",
            "1700000000 +0000",
        );
        std::fs::write(&file, "fn one() {}\nfn two() {}\n").unwrap();
        run(
            &["commit", "-am", "Add second function\n\nBody explaining commit two."],
            "Bob Ops",
            "bob@example.com",
            "1700086400 +0000",
        );
        std::fs::write(&file, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
        run(
            &["commit", "-am", "Add third function"],
            "Carol QA",
            "carol@example.com",
            "1700172800 +0000",
        );
        file
    }

    #[gpui_kit::test]
    fn git_annotate_loads_pins_focuses_tracks_hashes_and_live_edits(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = init_blame_repo(dir.path());
        cx.update(gpui_kit::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(file, None, None, None, None, window, cx)
        });
        let wait =
            |cx: &mut gpui_kit::VisualTestContext,
             what: &str,
             mut ready: Box<dyn FnMut(&mut gpui_kit::VisualTestContext) -> bool>| {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !ready(cx) {
                    assert!(std::time::Instant::now() < deadline, "timed out waiting for: {what}");
                    cx.run_until_parked();
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
        wait(
            cx,
            "editor ready",
            Box::new(|cx| view.read_with(cx, |v, cx| v.ready_text(cx).is_some())),
        );

        view.update_in(cx, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        wait(
            cx,
            "blame data loaded",
            Box::new(|cx| view.read_with(cx, |v, _| v.is_blame_open() && v.blame_file().is_some())),
        );
        let hash_b = view.read_with(cx, |v, _| {
            let blame = v.blame_file().expect("blame loaded");
            assert_eq!(blame.lines.len(), 3);
            assert_eq!(blame.line_info(0).unwrap().1.author, "Alice Dev");
            assert_eq!(blame.line_info(1).unwrap().1.author, "Bob Ops");
            assert_eq!(blame.line_info(2).unwrap().1.author, "Carol QA");
            blame.line_info(1).unwrap().1.hash.clone()
        });

        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });

        // Hover row 0 in the blame gutter.
        let pt0 = view.read_with(cx, |v, cx| v.blame_row_point(0, cx)).expect("row 0 point");
        cx.simulate_mouse_move(pt0, None, Default::default());
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert_eq!(v.blame_hovered_row(), Some(0)));

        // Click row 0 to pin commit detail card (and focus the editor so Escape works without extra focus).
        cx.simulate_mouse_down(pt0, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(pt0, MouseButton::Left, Default::default());
        wait(
            cx,
            "pinned commit message loaded",
            Box::new(|cx| {
                view.read_with(cx, |v, _| {
                    v.blame_pinned_row() == Some(0)
                        && v.blame_pinned_message()
                            .is_some_and(|m| m.contains("Body explaining commit one."))
                })
            }),
        );

        // Copying a DIFFERENT commit's hash must not mark the pinned commit as copied.
        view.update(cx, |v, cx| v.copy_blame_hash(&hash_b, cx));
        view.read_with(cx, |v, _| {
            assert!(!v.blame_pinned.as_ref().unwrap().copied);
        });

        // Escape dismisses the pinned card (because clicking the blame row focused the editor).
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.is_blame_open());
            assert_eq!(v.blame_pinned_row(), None);
        });

        // Pin row 1 (commit B, parse index 1), then delete row 1 so commit C moves into row 1
        // and also gets parse index 1: refresh MUST drop the stale pin for commit B.
        let pt1 = view.read_with(cx, |v, cx| v.blame_row_point(1, cx)).expect("row 1 point");
        cx.simulate_mouse_down(pt1, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(pt1, MouseButton::Left, Default::default());
        wait(
            cx,
            "row 1 pinned",
            Box::new(|cx| {
                view.read_with(cx, |v, _| {
                    v.blame_pinned_row() == Some(1)
                        && v.blame_pinned_message()
                            .is_some_and(|m| m.contains("Body explaining commit two."))
                })
            }),
        );
        view.update_in(cx, |v, window, cx| {
            v.set_text_for_test("fn one() {}\nfn three() {}\n", window, cx);
            v.refresh_blame(cx);
        });
        wait(
            cx,
            "deleted pinned row clears pin when commit hash changes",
            Box::new(|cx| {
                view.read_with(cx, |v, _| {
                    v.blame_file().is_some_and(|b| b.lines.len() == 2)
                        && v.blame_pinned_row().is_none()
                })
            }),
        );

        // Live edit marks the modified line as uncommitted.
        view.update_in(cx, |v, window, cx| {
            v.set_text_for_test("fn one() {}\nfn edited() {}\n", window, cx);
            v.refresh_blame(cx);
        });
        wait(
            cx,
            "live edit reflected in blame",
            Box::new(|cx| {
                view.read_with(cx, |v, _| {
                    v.blame_file()
                        .and_then(|b| b.line_info(1))
                        .is_some_and(|(_, c)| c.is_uncommitted)
                })
            }),
        );

        // Toggle off clears blame state cleanly.
        view.update_in(cx, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        view.read_with(cx, |v, _| {
            assert!(!v.is_blame_open());
            assert!(v.blame_file().is_none());
        });
    }

    #[gpui_kit::test]
    fn git_annotate_reports_notice_for_untracked_and_failed_files(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _ = init_blame_repo(dir.path());
        let untracked = dir.path().join("untracked.rs");
        std::fs::write(&untracked, "fn brand_new() {}\n").unwrap();
        cx.update(gpui_kit::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            EditorView::new(untracked, None, None, None, None, window, cx)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !view.read_with(cx, |v, cx| v.ready_text(cx).is_some()) {
            assert!(std::time::Instant::now() < deadline);
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }

        view.update_in(cx, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !view.read_with(cx, |v, _| {
            !v.is_blame_open()
                && v.notice.as_deref().is_some_and(|n| n.contains("not tracked by Git"))
        }) {
            assert!(std::time::Instant::now() < deadline);
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }

        // A missing/failed file also reports a notice instead of silently doing nothing.
        let missing = dir.path().join("does-not-exist.rs");
        let (failed_view, cx2) = cx.add_window_view(|window, cx| {
            EditorView::new(missing, None, None, None, None, window, cx)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !failed_view.read_with(cx2, |v, _| matches!(v.content, Content::Failed(_))) {
            assert!(std::time::Instant::now() < deadline);
            cx2.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        failed_view.update_in(cx2, |v, window, cx| {
            assert!(v.run_command("editor.git-annotate", window, cx));
        });
        failed_view.read_with(cx2, |v, _| {
            assert!(!v.is_blame_open());
            assert!(
                v.notice.as_deref().is_some_and(|n| n.contains("failed to load")),
                "expected failure notice, got {:?}",
                v.notice
            );
        });
    }
}
