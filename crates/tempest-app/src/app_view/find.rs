//! Find and Replace in Files: searches the current worktree off the main
//! thread, previews every replacement before writing, supports per-match /
//! per-file / Replace All with confirmation, atomic disk writes, live
//! dirty-editor buffer updates, app-scoped multi-window synchronization, and Undo.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, FontWeight, HighlightStyle, KeyDownEvent, SharedString,
    StyledText, WeakEntity, Window, anchored, deferred, div, point, px,
};
use tempest_core::config::PathResolver;
use tempest_core::find_in_files::{
    self, CompiledQuery, FileReplaceTarget, FileSearchGroup, LineReplaceTarget,
    MAX_MATCHES_PER_LINE, MAX_PREVIEW_LINE_BYTES, MAX_REPLACE_FILE_BYTES, Query, ReplaceOptions,
    ReplaceProgress, SearchWithSnapshots, SkipReason, SkippedFile, apply_replace_in_memory,
    apply_replace_with_progress, list_replace_backups, replace_backup_retention_rule,
    undo_replace_batch,
};

use super::AppView;
use super::core::AppCore;
use crate::editor_view::EditorView;
use crate::theme;

const DEBOUNCE: Duration = Duration::from_millis(200);
const WIDTH: f32 = 780.;
const MAX_RENDERED_MATCHES: usize = 120;

static NEXT_FIND_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_find_generation() -> u64 {
    NEXT_FIND_GENERATION.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
pub(super) struct ReplaceTestGate {
    pub entered: futures::channel::oneshot::Sender<()>,
    pub release: futures::channel::oneshot::Receiver<()>,
}

/// Process-wide lock held on [`AppCore`] while a replace or undo runs so no
/// second window (or nested worktree) can overlap on the same worktree or files.
#[derive(Clone, Debug)]
pub(super) struct ActiveReplaceLock {
    pub worktree: String,
    pub canon_worktree: Option<PathBuf>,
    pub paths: HashSet<PathBuf>,
}

/// Undo state for one open dirty editor updated in memory during a replace.
#[derive(Clone, Debug)]
pub(super) struct BufferUndoEntry {
    pub tab_id: String,
    pub file_path: PathBuf,
    pub canonical_path: PathBuf,
    pub relative_path: String,
    pub before_text: String,
    pub after_text: String,
}

/// Process-wide immutable undo handle stored in `Arc` on [`AppCore`] so rendering
/// never clones dirty-buffer bodies on repaint.
#[derive(Clone, Debug)]
pub(super) struct ReplaceUndoRecord {
    pub backup_id: Option<String>,
    pub query_text: String,
    pub replacement: String,
    pub total_matches: usize,
    pub disk_files_count: usize,
    pub canonical_paths: HashSet<PathBuf>,
    pub buffer_undos: Vec<BufferUndoEntry>,
}

impl ReplaceUndoRecord {
    fn file_count(&self) -> usize {
        self.disk_files_count + self.buffer_undos.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FlatMatch {
    file_idx: usize,
    line_idx: usize,
    submatch_idx: usize,
}

#[derive(Clone, Debug)]
struct OperationReport {
    summary: String,
    skipped: Vec<SkippedFile>,
    is_error: bool,
}

#[derive(Clone, Debug)]
struct RunningReplace {
    op_id: u64,
    worktree: String,
    label: String,
    progress: ReplaceProgress,
    cancel: Arc<AtomicBool>,
}

/// Search snapshot strictly bound to the generation, worktree, and query that produced it.
struct BoundSearch {
    generation: u64,
    worktree: String,
    query: Query,
    data: SearchWithSnapshots,
}

/// Replace All confirmation bound to the exact snapshot, query, replacement, and counts reviewed.
struct ConfirmReplaceAll {
    generation: u64,
    worktree: String,
    query: Query,
    replacement: String,
    selected_matches: usize,
    selected_files: usize,
    selected_unsaved: usize,
    truncated: bool,
}

pub(super) struct FindPanel {
    input: Entity<InputState>,
    replace_input: Entity<InputState>,
    replace_open: bool,
    is_regex: bool,
    case_sensitive: bool,
    search: Option<BoundSearch>,
    compiled: Option<CompiledQuery>,
    flat_matches: Vec<FlatMatch>,
    excluded: HashSet<(usize, usize, usize)>,
    searching: bool,
    search_cancel: Option<Arc<AtomicBool>>,
    selected: usize,
    /// Globally unique monotonic search generation; invalidates stale responses and confirmations.
    generation: u64,
    confirming: Option<ConfirmReplaceAll>,
    running: Option<RunningReplace>,
    last_report: Option<OperationReport>,
    show_skipped_details: bool,
}

fn shown_path(worktree: &str, file_path: &str) -> String {
    file_path
        .strip_prefix(worktree)
        .map(|below| below.trim_start_matches('/'))
        .unwrap_or(file_path)
        .to_owned()
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn crop_and_trim(text: &str, range: (usize, usize)) -> (String, Option<Range<usize>>) {
    let trimmed = text.trim_start();
    let offset = text.len().saturating_sub(trimmed.len());
    let start = range.0.saturating_sub(offset).min(trimmed.len());
    let end = range.1.saturating_sub(offset).min(trimmed.len());
    let (snippet, s, e) = if trimmed.len() <= MAX_PREVIEW_LINE_BYTES {
        (trimmed.to_owned(), start, end)
    } else {
        let context = MAX_PREVIEW_LINE_BYTES.saturating_sub(end.saturating_sub(start)) / 2;
        let mut ws = start.saturating_sub(context);
        while ws > 0 && !trimmed.is_char_boundary(ws) {
            ws -= 1;
        }
        let mut we = (ws + MAX_PREVIEW_LINE_BYTES).min(trimmed.len()).max(end);
        while we < trimmed.len() && !trimmed.is_char_boundary(we) {
            we += 1;
        }
        let mut out = String::with_capacity(we - ws + 6);
        let pfx = if ws > 0 {
            out.push('…');
            '…'.len_utf8()
        } else {
            0
        };
        out.push_str(&trimmed[ws..we]);
        if we < trimmed.len() {
            out.push('…');
        }
        (out, pfx + start.saturating_sub(ws), pfx + end.saturating_sub(ws))
    };
    let hl = (s < e && snippet.is_char_boundary(s) && snippet.is_char_boundary(e)).then_some(s..e);
    (snippet, hl)
}

fn highlighted_line(text: String, hl: Option<Range<usize>>, style: HighlightStyle) -> StyledText {
    match hl {
        Some(range) => StyledText::new(text).with_highlights(vec![(range, style)]),
        None => StyledText::new(text),
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

impl AppCore {
    pub(super) fn is_replace_active(&self, worktree: &str, paths: &HashSet<PathBuf>) -> bool {
        let wt_path = Path::new(worktree);
        let canon_wt = self.worktree_canon_cache.get(worktree);
        self.active_replaces.values().any(|lock| {
            let lock_wt = Path::new(&lock.worktree);
            if paths_overlap(wt_path, lock_wt) {
                return true;
            }
            if let (Some(a), Some(b)) = (canon_wt, lock.canon_worktree.as_ref())
                && paths_overlap(a, b)
            {
                return true;
            }
            if !paths.is_empty() {
                if lock.paths.iter().any(|p| paths.contains(p)) {
                    return true;
                }
                if paths.iter().any(|p| {
                    p.starts_with(lock_wt)
                        || lock.canon_worktree.as_ref().is_some_and(|c| p.starts_with(c))
                }) {
                    return true;
                }
            }
            lock.paths
                .iter()
                .any(|p| p.starts_with(wt_path) || canon_wt.is_some_and(|c| p.starts_with(c)))
        })
    }

    pub(super) fn try_acquire_replace_lock(
        &mut self,
        worktree: String,
        paths: HashSet<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        if self.is_replace_active(&worktree, &paths) {
            return None;
        }
        let canon_worktree = self.worktree_canon_cache.get(&worktree).cloned();
        self.next_replace_lock_id = self.next_replace_lock_id.wrapping_add(1).max(1);
        let id = self.next_replace_lock_id;
        self.active_replaces.insert(id, ActiveReplaceLock { worktree, canon_worktree, paths });
        cx.notify();
        Some(id)
    }

    pub(super) fn release_replace_lock(&mut self, lock_id: u64, cx: &mut Context<Self>) {
        if self.active_replaces.remove(&lock_id).is_some() {
            cx.notify();
        }
    }

    /// Snapshot live buffer text of open dirty local editors; worktree
    /// containment is verified off-thread against the canonical worktree root.
    pub(super) fn dirty_buffers_in_worktree(&self, cx: &App) -> HashMap<PathBuf, String> {
        let mut buffers = HashMap::new();
        for editor in self.editors.values() {
            let view = editor.read(cx);
            if !view.is_remote()
                && view.is_dirty()
                && let Some(text) = view.ready_text(cx)
            {
                let key = view.canonical_path().unwrap_or_else(|| view.path()).to_path_buf();
                buffers.insert(key, text);
            }
        }
        buffers
    }

    pub(super) fn find_editors_for_path(
        &self,
        target: &Path,
        cx: &App,
    ) -> Vec<(String, Entity<EditorView>)> {
        self.editors
            .iter()
            .filter_map(|(tab_id, editor)| {
                let view = editor.read(cx);
                let hit = !view.is_remote()
                    && (view.path() == target
                        || view.canonical_path().is_some_and(|c| c == target));
                hit.then(|| (tab_id.clone(), editor.clone()))
            })
            .collect()
    }

    pub(super) fn dirty_editor_paths(&self, cx: &App) -> HashSet<PathBuf> {
        let mut paths = HashSet::new();
        for editor in self.editors.values() {
            let view = editor.read(cx);
            if !view.is_remote() && view.is_dirty() {
                if let Some(canon) = view.canonical_path() {
                    paths.insert(canon.to_path_buf());
                }
                paths.insert(view.path().to_path_buf());
            }
        }
        paths
    }

    /// Build a live background-safe checker backed by `worktree_guard_registry`
    /// that detects both already-dirty editors AND any editor opened/edited/saved
    /// after `dispatch_seq` (covering symlink aliases and multiple editors).
    pub(super) fn live_editor_abort_checker(&self) -> Arc<dyn Fn(&Path) -> bool + Send + Sync> {
        let registry = self.worktree_guard_registry.clone();
        let dispatch_seq =
            registry.lock().unwrap_or_else(|e| e.into_inner()).current_file_event_seq();
        Arc::new(move |canon_target: &Path| {
            crate::editor_view::WorktreeGuardRegistry::is_file_dirty_or_modified_since(
                &registry,
                canon_target,
                dispatch_seq,
            )
        })
    }

    /// Reload clean open editors across ALL windows (primary and detached)
    /// without re-entrant `AppCore -> AppView` updates.
    pub(super) fn reload_editors_for_replaced_files(
        &self,
        changed_paths: HashSet<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if changed_paths.is_empty() {
            return;
        }
        let fallback = self.windows.first().map(|w| w.handle);
        let to_reload: Vec<_> = self
            .editors
            .iter()
            .filter_map(|(tab_id, editor)| {
                let view = editor.read(cx);
                let hit = !view.is_remote()
                    && (changed_paths.contains(view.path())
                        || view.canonical_path().is_some_and(|c| changed_paths.contains(c)));
                if !hit {
                    return None;
                }
                let handle = self.window_owning_tab(tab_id).map(|w| w.handle).or(fallback)?;
                Some((handle, editor.clone()))
            })
            .collect();
        if to_reload.is_empty() {
            return;
        }
        cx.defer(move |cx| {
            for (handle, editor) in to_reload {
                let _ = handle.update(cx, |_, window, cx| {
                    editor.update(cx, |ed, cx| ed.refresh_after_vcs_change(true, window, cx));
                });
            }
        });
    }

    pub(super) fn refresh_file_tree_after_replace(
        &mut self,
        worktree: &str,
        cx: &mut Context<Self>,
    ) {
        if self.file_trees.contains_key(worktree) {
            self.read_file_badges(worktree, cx);
        }
    }
}

impl FindPanel {
    fn rebuild_flat_matches(&mut self) {
        self.flat_matches.clear();
        if let Some(bound) = &self.search {
            for (file_idx, file) in bound.data.files.iter().enumerate() {
                // In plain Find mode, include skipped files (e.g. >20 MiB) so navigation works!
                if self.replace_open && file.skip_reason.is_some() {
                    continue;
                }
                for (line_idx, line) in file.lines.iter().enumerate() {
                    let count =
                        line.submatches.len().max(if file.skip_reason.is_some() { 1 } else { 0 });
                    for submatch_idx in 0..count {
                        self.flat_matches.push(FlatMatch { file_idx, line_idx, submatch_idx });
                    }
                }
            }
        }
        self.selected = if self.flat_matches.is_empty() {
            0
        } else {
            self.selected.min(self.flat_matches.len() - 1)
        };
    }

    fn is_included(&self, f: usize, l: usize, s: usize) -> bool {
        !self.excluded.contains(&(f, l, s))
    }

    fn selected_counts(&self) -> (usize, usize, usize) {
        let Some(bound) = &self.search else { return (0, 0, 0) };
        let (mut matches, mut files, mut unsaved) = (0, 0, 0);
        for (fi, file) in bound.data.files.iter().enumerate() {
            if file.skip_reason.is_some() {
                continue;
            }
            let sel = self.file_selection_counts(fi).0;
            if sel > 0 {
                matches += sel;
                files += 1;
                if file.is_unsaved_buffer {
                    unsaved += 1;
                }
            }
        }
        (matches, files, unsaved)
    }

    fn file_selection_counts(&self, file_idx: usize) -> (usize, usize) {
        let Some(file) = self.search.as_ref().and_then(|b| b.data.files.get(file_idx)) else {
            return (0, 0);
        };
        if file.skip_reason.is_some() {
            return (0, 0);
        }
        let (mut sel, mut total) = (0, 0);
        for (li, line) in file.lines.iter().enumerate() {
            for si in 0..line.submatches.len() {
                total += 1;
                if self.is_included(file_idx, li, si) {
                    sel += 1;
                }
            }
        }
        (sel, total)
    }

    fn toggle_match(&mut self, f: usize, l: usize, s: usize) {
        if !self.excluded.remove(&(f, l, s)) {
            self.excluded.insert((f, l, s));
        }
        self.confirming = None;
    }

    fn toggle_file(&mut self, file_idx: usize) {
        let (sel, total) = self.file_selection_counts(file_idx);
        let Some(file) = self.search.as_ref().and_then(|b| b.data.files.get(file_idx)) else {
            return;
        };
        let exclude_all = sel == total && total > 0;
        for (li, line) in file.lines.iter().enumerate() {
            for si in 0..line.submatches.len() {
                if exclude_all {
                    self.excluded.insert((file_idx, li, si));
                } else {
                    self.excluded.remove(&(file_idx, li, si));
                }
            }
        }
        self.confirming = None;
    }

    fn select_all(&mut self) {
        self.excluded.clear();
        self.confirming = None;
    }

    fn deselect_all(&mut self) {
        self.excluded =
            self.flat_matches.iter().map(|m| (m.file_idx, m.line_idx, m.submatch_idx)).collect();
        self.confirming = None;
    }

    fn current_query(&self, cx: &App) -> Query {
        Query {
            text: self.input.read(cx).value().to_string(),
            is_regex: self.is_regex,
            case_sensitive: self.case_sensitive,
        }
    }

    fn bound_matches_live(&self, worktree: &str, cx: &App) -> Option<&BoundSearch> {
        let bound = self.search.as_ref()?;
        if bound.generation != self.generation
            || bound.worktree != worktree
            || bound.query != self.current_query(cx)
        {
            return None;
        }
        Some(bound)
    }

    fn build_targets_for_selected(
        &self,
        worktree: &str,
        cx: &App,
    ) -> Vec<(FileSearchGroup, FileReplaceTarget)> {
        let Some(bound) = self.bound_matches_live(worktree, cx) else { return Vec::new() };
        bound
            .data
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| f.skip_reason.is_none())
            .filter_map(|(fi, f)| self.build_file_target(fi, f, None).map(|t| (f.clone(), t)))
            .collect()
    }

    fn build_file_target(
        &self,
        file_idx: usize,
        file: &FileSearchGroup,
        only_match: Option<(usize, usize)>,
    ) -> Option<FileReplaceTarget> {
        let lines: Vec<LineReplaceTarget> = file
            .lines
            .iter()
            .enumerate()
            .filter_map(|(li, line)| {
                let submatches: Vec<_> = line
                    .submatches
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(|&(si, _)| match only_match {
                        Some((wl, ws)) => li == wl && si == ws,
                        None => self.is_included(file_idx, li, si),
                    })
                    .collect();
                (!submatches.is_empty()).then(|| LineReplaceTarget {
                    line_number: line.line_number,
                    expected_line_text: (!line.line_truncated).then(|| line.line_text.clone()),
                    submatches,
                })
            })
            .collect();
        (!lines.is_empty()).then(|| FileReplaceTarget {
            file_path: PathBuf::from(&file.file_path),
            expected_relative_path: Some(PathBuf::from(&file.relative_path)),
            expected_identity: file.file_identity,
            expected_sha256: file.sha256.clone(),
            lines,
        })
    }
}

struct BufferWork {
    tab_ids: Vec<String>,
    file_path: PathBuf,
    canonical_path: PathBuf,
    relative_path: String,
    before_text: String,
    expected_sha256: Option<String>,
    lines: Vec<LineReplaceTarget>,
}

struct PreparedBufferEdit {
    tab_ids: Vec<String>,
    file_path: PathBuf,
    canonical_path: PathBuf,
    relative_path: String,
    before_text: String,
    after_text: String,
    matches_replaced: usize,
}

impl AppView {
    pub(super) fn close_find_panel(&mut self) {
        if let Some(mut panel) = self.find.take()
            && let Some(cancel) = panel.search_cancel.take()
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn toggle_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_some() {
            self.close_find_panel();
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.open_find_panel(false, window, cx);
    }

    pub(super) fn toggle_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.find {
            if !panel.replace_open {
                panel.replace_open = true;
                panel.rebuild_flat_matches();
                let replace_input = panel.replace_input.clone();
                replace_input.update(cx, |input, cx| input.focus(window, cx));
                self.load_latest_replace_undo(cx);
                cx.notify();
                return;
            }
            self.close_find_panel();
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.open_find_panel(true, window, cx);
    }

    fn open_find_panel(&mut self, replace_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        let placeholder =
            if self.selected.is_some() { "Find in files…" } else { "Select a worktree first" };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let replace_input = cx.new(|cx| InputState::new(window, cx).placeholder("Replace with…"));
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.find_changed(cx),
            InputEvent::PressEnter { .. } => this.open_selected_match(window, cx),
            _ => {}
        })
        .detach();
        cx.subscribe_in(&replace_input, window, |this, _, event: &InputEvent, window, cx| {
            match event {
                InputEvent::Change => {
                    if let Some(panel) = &mut this.find {
                        panel.confirming = None;
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.handle_replace_enter(window, cx),
                _ => {}
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.find = Some(FindPanel {
            input,
            replace_input,
            replace_open,
            is_regex: false,
            case_sensitive: false,
            search: None,
            compiled: None,
            flat_matches: Vec::new(),
            excluded: HashSet::new(),
            searching: false,
            search_cancel: None,
            selected: 0,
            generation: next_find_generation(),
            confirming: None,
            running: None,
            last_report: None,
            show_skipped_details: false,
        });
        if replace_open {
            self.load_latest_replace_undo(cx);
        }
        cx.notify();
    }

    fn load_latest_replace_undo(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p))
        else {
            return;
        };
        if self.core.read(cx).replace_undos.contains_key(&worktree) {
            return;
        }
        let backup_dir = self.core.read(cx).paths.replace_backups_dir();
        let wt_bg = worktree.clone();
        cx.spawn(async move |this, cx| {
            let latest = cx
                .background_executor()
                .spawn(async move {
                    list_replace_backups(&backup_dir, Path::new(&wt_bg)).into_iter().find(|m| {
                        m.restored_at_ms.is_none()
                            && m.files.iter().any(|f| !m.restored_paths.contains(&f.relative_path))
                    })
                })
                .await;
            if let Some(m) = latest {
                let canon_wt = PathBuf::from(&m.worktree);
                let remaining_files: Vec<_> = m
                    .files
                    .iter()
                    .filter(|f| !m.restored_paths.contains(&f.relative_path))
                    .collect();
                let canonical_paths: HashSet<PathBuf> =
                    remaining_files.iter().map(|f| canon_wt.join(&f.relative_path)).collect();
                let record = Arc::new(ReplaceUndoRecord {
                    backup_id: Some(m.id),
                    query_text: m.query_text,
                    replacement: m.replacement,
                    total_matches: m.total_matches,
                    disk_files_count: remaining_files.len(),
                    canonical_paths,
                    buffer_undos: Vec::new(),
                });
                let _ = this.update(cx, |this, cx| {
                    this.core.update(cx, |core, cx| {
                        core.replace_undos.entry(worktree).or_insert(record);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    pub(super) fn find_for_testing(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.find.is_none() {
            self.toggle_find(window, cx);
        }
        if let Some(panel) = &self.find {
            panel.input.update(cx, |input, cx| input.set_value(query.to_owned(), window, cx));
        }
        self.find_changed(cx);
    }

    fn find_changed(&mut self, cx: &mut Context<Self>) {
        self.find_changed_with_delay(DEBOUNCE, cx);
    }

    fn find_changed_with_delay(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let worktree = self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p));
        let Some(panel) = &mut self.find else { return };
        if let Some(prev) = panel.search_cancel.take() {
            prev.store(true, Ordering::Relaxed);
        }
        // Invalidate previous snapshot & confirmation immediately so stale targets are never actionable.
        panel.generation = next_find_generation();
        panel.search = None;
        panel.flat_matches.clear();
        panel.excluded.clear();
        panel.confirming = None;
        let generation = panel.generation;
        let query = panel.current_query(cx);
        let Some(worktree) = worktree.filter(|_| !query.text.trim().is_empty()) else {
            panel.compiled = None;
            panel.searching = false;
            cx.notify();
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        panel.search_cancel = Some(cancel.clone());
        panel.searching = true;
        panel.compiled = CompiledQuery::compile(&query).ok();
        let dirty_buffers = self.core.read(cx).dirty_buffers_in_worktree(cx);

        cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let still_current = this
                .read_with(cx, |t, _| {
                    t.selected.as_deref() == Some(worktree.as_str())
                        && t.find.as_ref().is_some_and(|p| p.generation == generation)
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let cancel_bg = cancel.clone();
            let wt_bg = PathBuf::from(&worktree);
            let q_bg = query.clone();
            let found = cx
                .background_executor()
                .spawn(async move {
                    find_in_files::search_with_snapshots(
                        &wt_bg,
                        &q_bg,
                        &PathResolver::default(),
                        &dirty_buffers,
                        &cancel_bg,
                    )
                })
                .await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_deref() != Some(worktree.as_str()) {
                    return;
                }
                if let Some(panel) = this.find.as_mut().filter(|p| p.generation == generation) {
                    panel.search = Some(BoundSearch { generation, worktree, query, data: found });
                    panel.excluded.clear();
                    panel.confirming = None;
                    panel.searching = false;
                    panel.search_cancel = None;
                    panel.selected = 0;
                    panel.rebuild_flat_matches();
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn open_selected_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.find.take() else { return };
        let chosen = panel.flat_matches.get(panel.selected).and_then(|item| {
            let file = panel.search.as_ref()?.data.files.get(item.file_idx)?;
            let line = file.lines.get(item.line_idx)?;
            Some((file.file_path.clone(), line.line_number))
        });
        match chosen {
            Some((path, line)) => self.open_file(&path, Some(line), None, window, cx),
            None => self.focus_current_tab(window, cx),
        }
        cx.notify();
    }

    fn handle_replace_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_confirming = self.find.as_ref().is_some_and(|p| p.confirming.is_some());
        if is_confirming {
            self.confirm_replace_all(window, cx);
        } else {
            self.request_replace_all_confirm(cx);
        }
    }

    fn request_replace_all_confirm(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p))
        else {
            return;
        };
        let Some(panel) = &mut self.find else { return };
        if panel.running.is_some() {
            return;
        }
        let Some(bound) = panel.bound_matches_live(&worktree, cx) else { return };
        let truncated = bound.data.result.truncated;
        let query = bound.query.clone();
        let generation = bound.generation;
        let (selected_matches, selected_files, selected_unsaved) = panel.selected_counts();
        if selected_matches == 0 {
            return;
        }
        let replacement = panel.replace_input.read(cx).value().to_string();
        panel.confirming = Some(ConfirmReplaceAll {
            generation,
            worktree,
            query,
            replacement,
            selected_matches,
            selected_files,
            selected_unsaved,
            truncated,
        });
        cx.notify();
    }

    fn confirm_replace_all(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p))
        else {
            return;
        };
        let targets = match &mut self.find {
            Some(panel) => {
                let Some(confirm) = panel.confirming.take() else { return };
                let live_replacement = panel.replace_input.read(cx).value().to_string();
                let live_query = panel.current_query(cx);
                let (sel_m, sel_f, sel_u) = panel.selected_counts();
                if confirm.generation != panel.generation
                    || confirm.worktree != worktree
                    || confirm.query != live_query
                    || confirm.replacement != live_replacement
                    || confirm.selected_matches != sel_m
                    || confirm.selected_files != sel_f
                    || confirm.selected_unsaved != sel_u
                {
                    panel.last_report = Some(OperationReport {
                        summary: "Search results or replacement changed; please confirm again."
                            .into(),
                        skipped: Vec::new(),
                        is_error: true,
                    });
                    cx.notify();
                    return;
                }
                panel.build_targets_for_selected(&worktree, cx)
            }
            None => return,
        };
        if !targets.is_empty() {
            self.execute_replace(targets, cx);
        } else {
            cx.notify();
        }
    }

    fn replace_single(
        &mut self,
        file_idx: usize,
        only_match: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p))
        else {
            return;
        };
        let target = match &mut self.find {
            Some(panel) => {
                panel.confirming = None;
                let Some(bound) = panel.bound_matches_live(&worktree, cx) else { return };
                let Some(file) = bound.data.files.get(file_idx).cloned() else { return };
                if file.skip_reason.is_some() {
                    return;
                }
                panel.build_file_target(file_idx, &file, only_match).map(|t| (file, t))
            }
            None => return,
        };
        if let Some(item) = target {
            self.execute_replace(vec![item], cx);
        }
    }

    fn spawn_progress_pump(
        &self,
        op_id: u64,
        worktree: String,
        mut rx: futures::channel::mpsc::UnboundedReceiver<ReplaceProgress>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let mut last = Instant::now() - Duration::from_secs(1);
            while let Some(progress) = rx.next().await {
                let now = Instant::now();
                if progress.done_files >= progress.total_files
                    || now.duration_since(last) >= Duration::from_millis(40)
                {
                    last = now;
                    let _ = this.update(cx, |this, cx| {
                        if this.selected.as_deref() == Some(worktree.as_str())
                            && let Some(r) = this
                                .find
                                .as_mut()
                                .and_then(|p| p.running.as_mut())
                                .filter(|r| r.op_id == op_id && r.worktree == worktree)
                        {
                            r.progress = progress;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn execute_replace(
        &mut self,
        targets: Vec<(FileSearchGroup, FileReplaceTarget)>,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p))
        else {
            return;
        };
        let (query, replacement) = {
            let Some(panel) = &self.find else { return };
            if panel.running.is_some() {
                return;
            }
            let query = panel.current_query(cx);
            if query.text.trim().is_empty() {
                return;
            }
            (query, panel.replace_input.read(cx).value().to_string())
        };

        let lock_paths: HashSet<PathBuf> = targets
            .iter()
            .map(|(g, t)| g.canonical_path.clone().unwrap_or_else(|| t.file_path.clone()))
            .collect();
        let Some(lock_id) = self
            .core
            .update(cx, |c, cx| c.try_acquire_replace_lock(worktree.clone(), lock_paths, cx))
        else {
            if let Some(panel) = &mut self.find {
                panel.last_report = Some(OperationReport {
                    summary: "Another replace is already running in this worktree.".into(),
                    skipped: Vec::new(),
                    is_error: true,
                });
            }
            cx.notify();
            return;
        };

        // Partition into open dirty editor buffers (never written to disk) vs disk files.
        let (mut buffer_work, mut disk_targets, mut early_skipped) =
            (Vec::new(), Vec::new(), Vec::new());
        let (abort_checker, backup_dir) = {
            let core = self.core.read(cx);
            for (group, target) in targets {
                let lookup = group.canonical_path.as_deref().unwrap_or(target.file_path.as_path());
                let dirty_editors: Vec<_> = core
                    .find_editors_for_path(lookup, cx)
                    .into_iter()
                    .filter(|(_, ed)| ed.read(cx).is_dirty())
                    .collect();
                if group.is_unsaved_buffer || !dirty_editors.is_empty() {
                    let Some(first_text) =
                        dirty_editors.first().and_then(|(_, ed)| ed.read(cx).ready_text(cx))
                    else {
                        let reason = if dirty_editors.is_empty() {
                            SkipReason::FileChangedSinceSearch
                        } else {
                            SkipReason::OpenEditorUnsaved
                        };
                        early_skipped.push(SkippedFile {
                            file_path: target.file_path,
                            relative_path: group.relative_path,
                            reason,
                        });
                        continue;
                    };
                    if dirty_editors
                        .iter()
                        .skip(1)
                        .any(|(_, ed)| ed.read(cx).ready_text(cx).as_deref() != Some(&first_text))
                    {
                        early_skipped.push(SkippedFile {
                            file_path: target.file_path,
                            relative_path: group.relative_path,
                            reason: SkipReason::OpenEditorUnsaved,
                        });
                        continue;
                    }
                    buffer_work.push(BufferWork {
                        tab_ids: dirty_editors.into_iter().map(|(id, _)| id).collect(),
                        file_path: target.file_path.clone(),
                        canonical_path: group
                            .canonical_path
                            .unwrap_or_else(|| target.file_path.clone()),
                        relative_path: group.relative_path,
                        before_text: first_text,
                        expected_sha256: target.expected_sha256,
                        lines: target.lines,
                    });
                } else {
                    disk_targets.push(target);
                }
            }
            (core.live_editor_abort_checker(), core.paths.replace_backups_dir())
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let total_files = disk_targets.len() + buffer_work.len();
        if let Some(panel) = &mut self.find {
            panel.running = Some(RunningReplace {
                op_id: lock_id,
                worktree: worktree.clone(),
                label: "Replacing".into(),
                progress: ReplaceProgress {
                    done_files: 0,
                    total_files,
                    current_file: String::new(),
                },
                cancel: cancel.clone(),
            });
            panel.last_report = None;
            panel.show_skipped_details = false;
        }
        cx.notify();

        let (tx, rx) = futures::channel::mpsc::unbounded();
        self.spawn_progress_pump(lock_id, worktree.clone(), rx, cx);

        // Run the entire replace + finalization in an APP-SCOPED task on AppCore so
        // closing the initiating window mid-I/O can NEVER strand the lock or skip reloads!
        let initiator: WeakEntity<AppView> = cx.entity().downgrade();
        #[cfg(test)]
        let test_gate = self.core.update(cx, |c, _| c.replace_test_gate.take());

        self.core.update(cx, |_, cx| {
            cx.spawn(async move |core_weak, cx| {
                let wt_bg = PathBuf::from(&worktree);
                let query_bg = query.clone();
                let repl_bg = replacement.clone();
                let cancel_bg = cancel.clone();

                let (disk_summary, buffer_prepared, mut buffer_skipped) = cx
                    .background_executor()
                    .spawn(async move {
                        let (mut prepared, mut skipped) = (Vec::new(), early_skipped);
                        for item in buffer_work {
                            if cancel_bg.load(Ordering::Relaxed) {
                                break;
                            }
                            match apply_replace_in_memory(
                                &item.before_text,
                                &query_bg,
                                &repl_bg,
                                &item.lines,
                                item.expected_sha256.as_deref(),
                            ) {
                                Ok((after_text, matches_replaced)) if matches_replaced > 0 => {
                                    prepared.push(PreparedBufferEdit {
                                        tab_ids: item.tab_ids,
                                        file_path: item.file_path,
                                        canonical_path: item.canonical_path,
                                        relative_path: item.relative_path,
                                        before_text: item.before_text,
                                        after_text,
                                        matches_replaced,
                                    });
                                }
                                Ok(_) => {}
                                Err(reason) => skipped.push(SkippedFile {
                                    file_path: item.file_path,
                                    relative_path: item.relative_path,
                                    reason,
                                }),
                            }
                        }
                        #[cfg(test)]
                        if let Some(gate) = test_gate {
                            let _ = gate.entered.send(());
                            let _ = gate.release.await;
                        }
                        let opts = ReplaceOptions {
                            worktree: &wt_bg,
                            query: &query_bg,
                            replacement: &repl_bg,
                            backup_dir: Some(&backup_dir),
                            cancel: Some(&cancel_bg),
                            should_abort_for_editor: Some(abort_checker.as_ref()),
                            max_file_bytes: MAX_REPLACE_FILE_BYTES,
                        };
                        let summary = apply_replace_with_progress(&disk_targets, &opts, &mut |p| {
                            let _ = tx.unbounded_send(p);
                        });
                        drop(tx);
                        (summary, prepared, skipped)
                    })
                    .await;

                // Apply buffer edits directly against each editor's CURRENT owning window
                // (revalidating inside the window callback) and record ONLY verified outcomes (P2 #12).
                let (mut buffer_undos, mut buffer_matches) = (Vec::new(), 0usize);
                for edit in buffer_prepared {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let resolved = core_weak
                        .read_with(cx, |core, cx| {
                            let fallback_win = core.windows.first().map(|w| w.handle);
                            let editors: Vec<_> = edit
                                .tab_ids
                                .iter()
                                .filter_map(|id| {
                                    let ed = core.editors.get(id)?.clone();
                                    let win = core
                                        .window_owning_tab(id)
                                        .map(|w| w.handle)
                                        .or(fallback_win)?;
                                    Some((id.clone(), win, ed))
                                })
                                .collect();
                            let all_match = editors.len() == edit.tab_ids.len()
                                && editors.iter().all(|(_, _, e)| {
                                    e.read(cx).ready_text(cx).as_deref() == Some(&edit.before_text)
                                });
                            all_match.then_some(editors)
                        })
                        .ok()
                        .flatten();
                    let Some(editors) = resolved else {
                        buffer_skipped.push(SkippedFile {
                            file_path: edit.file_path,
                            relative_path: edit.relative_path,
                            reason: SkipReason::FileChangedSinceSearch,
                        });
                        continue;
                    };
                    let mut applied_for_file = Vec::new();
                    for (tab_id, win_handle, ed) in editors {
                        let before_expected = edit.before_text.clone();
                        let after_text = edit.after_text.clone();
                        let ok = win_handle
                            .update(cx, |_, window, cx| {
                                ed.update(cx, |ed, cx| {
                                    if ed.ready_text(cx).as_deref()
                                        == Some(before_expected.as_str())
                                    {
                                        ed.apply_replaced_text(&after_text, window, cx);
                                        true
                                    } else {
                                        false
                                    }
                                })
                            })
                            .unwrap_or(false);
                        if ok {
                            applied_for_file.push(BufferUndoEntry {
                                tab_id,
                                file_path: edit.file_path.clone(),
                                canonical_path: edit.canonical_path.clone(),
                                relative_path: edit.relative_path.clone(),
                                before_text: edit.before_text.clone(),
                                after_text: edit.after_text.clone(),
                            });
                        }
                    }
                    if applied_for_file.is_empty() {
                        buffer_skipped.push(SkippedFile {
                            file_path: edit.file_path,
                            relative_path: edit.relative_path,
                            reason: SkipReason::FileChangedSinceSearch,
                        });
                    } else {
                        buffer_matches += edit.matches_replaced;
                        buffer_undos.extend(applied_for_file);
                    }
                }

                let _ = core_weak.update(cx, |core, cx| {
                    let changed: HashSet<PathBuf> = disk_summary
                        .replaced_files
                        .iter()
                        .flat_map(|f| [f.canonical_path.clone(), f.file_path.clone()])
                        .collect();
                    core.reload_editors_for_replaced_files(changed, cx);
                    core.refresh_file_tree_after_replace(&worktree, cx);

                    if disk_summary.backup_id.is_some() || !buffer_undos.is_empty() {
                        let mut canonical_paths: HashSet<PathBuf> = disk_summary
                            .replaced_files
                            .iter()
                            .map(|f| f.canonical_path.clone())
                            .collect();
                        canonical_paths
                            .extend(buffer_undos.iter().map(|b| b.canonical_path.clone()));
                        core.replace_undos.insert(
                            worktree.clone(),
                            Arc::new(ReplaceUndoRecord {
                                backup_id: disk_summary.backup_id.clone(),
                                query_text: query.text.clone(),
                                replacement: replacement.clone(),
                                total_matches: disk_summary.total_matches_replaced + buffer_matches,
                                disk_files_count: disk_summary.replaced_files.len(),
                                canonical_paths,
                                buffer_undos: buffer_undos.clone(),
                            }),
                        );
                    }
                    core.release_replace_lock(lock_id, cx);
                });

                let mut skipped = disk_summary.skipped_files;
                skipped.extend(buffer_skipped);
                let total_matches = disk_summary.total_matches_replaced + buffer_matches;
                let report = build_replace_report(
                    disk_summary.error,
                    total_matches,
                    disk_summary.replaced_files.len(),
                    buffer_undos.len(),
                    skipped,
                    disk_summary.cancelled,
                );
                let _ = initiator.update(cx, |this, cx| {
                    if this.selected.as_deref() == Some(worktree.as_str())
                        && let Some(panel) = &mut this.find
                        && panel.running.as_ref().is_none_or(|r| r.op_id == lock_id)
                    {
                        panel.running = None;
                        panel.last_report = Some(report);
                        this.find_changed_with_delay(Duration::ZERO, cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        });
    }

    fn undo_last_replace(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) =
            self.selected.clone().filter(|p| !tempest_core::hosts::is_host_path(p))
        else {
            return;
        };
        if self.find.as_ref().is_some_and(|p| p.running.is_some()) {
            return;
        }
        let Some(record) = self.core.read(cx).replace_undos.get(&worktree).cloned() else { return };
        // Lock ALL canonical disk and buffer file paths for nested worktree safety (P1 #11).
        let lock_paths = record.canonical_paths.clone();
        let Some(lock_id) = self
            .core
            .update(cx, |c, cx| c.try_acquire_replace_lock(worktree.clone(), lock_paths, cx))
        else {
            if let Some(panel) = &mut self.find {
                panel.last_report = Some(OperationReport {
                    summary: "Another replace is already running in this worktree.".into(),
                    skipped: Vec::new(),
                    is_error: true,
                });
            }
            cx.notify();
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(panel) = &mut self.find {
            panel.confirming = None;
            panel.running = Some(RunningReplace {
                op_id: lock_id,
                worktree: worktree.clone(),
                label: "Undoing".into(),
                progress: ReplaceProgress {
                    done_files: 0,
                    total_files: record.file_count(),
                    current_file: String::new(),
                },
                cancel: cancel.clone(),
            });
            panel.last_report = None;
            panel.show_skipped_details = false;
        }
        cx.notify();

        let (tx, rx) = futures::channel::mpsc::unbounded();
        self.spawn_progress_pump(lock_id, worktree.clone(), rx, cx);

        let (backup_dir, dirty_paths, abort_checker) = {
            let core = self.core.read(cx);
            (
                core.paths.replace_backups_dir(),
                core.dirty_editor_paths(cx),
                core.live_editor_abort_checker(),
            )
        };
        #[cfg(test)]
        let test_gate = self.core.update(cx, |c, _| c.replace_test_gate.take());
        let initiator: WeakEntity<AppView> = cx.entity().downgrade();

        self.core.update(cx, |_, cx| {
            cx.spawn(async move |core_weak, cx| {
                let wt_bg = PathBuf::from(&worktree);
                let cancel_bg = cancel.clone();
                let batch_id = record.backup_id.clone();

                let disk_undo = if let Some(batch_id) = batch_id {
                    cx.background_executor()
                        .spawn(async move {
                            #[cfg(test)]
                            if let Some(gate) = test_gate {
                                let _ = gate.entered.send(());
                                let _ = gate.release.await;
                            }
                            let res = undo_replace_batch(
                                &backup_dir,
                                &batch_id,
                                &wt_bg,
                                &dirty_paths,
                                Some(abort_checker.as_ref()),
                                Some(&cancel_bg),
                                &mut |p| {
                                    let _ = tx.unbounded_send(p);
                                },
                            );
                            drop(tx);
                            res
                        })
                        .await
                } else {
                    drop(tx);
                    Default::default()
                };

                // Revalidate and mutate each buffer editor directly on its owning window
                // before updating undo records or releasing the lock (P2 #12).
                let (mut restored_buffers, mut buf_skipped, mut remaining_buffers) =
                    (0usize, Vec::new(), Vec::new());
                for entry in &record.buffer_undos {
                    if cancel.load(Ordering::Relaxed) {
                        remaining_buffers.push(entry.clone());
                        continue;
                    }
                    let target = core_weak
                        .read_with(cx, |core, _| {
                            let fallback_win = core.windows.first().map(|w| w.handle);
                            let ed = core.editors.get(&entry.tab_id)?.clone();
                            let win = core
                                .window_owning_tab(&entry.tab_id)
                                .map(|w| w.handle)
                                .or(fallback_win)?;
                            Some((win, ed))
                        })
                        .ok()
                        .flatten();
                    let ok = if let Some((win_handle, ed)) = target {
                        let expected_after = entry.after_text.clone();
                        let before_text = entry.before_text.clone();
                        win_handle
                            .update(cx, |_, window, cx| {
                                ed.update(cx, |ed, cx| {
                                    if ed.ready_text(cx).as_deref() == Some(expected_after.as_str())
                                    {
                                        ed.apply_replaced_text(&before_text, window, cx);
                                        true
                                    } else {
                                        false
                                    }
                                })
                            })
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    if ok {
                        restored_buffers += 1;
                    } else {
                        buf_skipped.push(SkippedFile {
                            file_path: entry.file_path.clone(),
                            relative_path: entry.relative_path.clone(),
                            reason: SkipReason::ChangedSinceReplace,
                        });
                        remaining_buffers.push(entry.clone());
                    }
                }

                let _ = core_weak.update(cx, |core, cx| {
                    // Consume already-canonical paths returned from undo_replace_batch (zero main-thread I/O).
                    let restored: HashSet<PathBuf> =
                        disk_undo.restored_files.iter().cloned().collect();
                    core.reload_editors_for_replaced_files(restored, cx);
                    core.refresh_file_tree_after_replace(&worktree, cx);

                    // Retain retry state when disk or buffer files remain un-restored (P2 #12).
                    if disk_undo.error.is_none() {
                        if disk_undo.remaining_disk_files == 0 && remaining_buffers.is_empty() {
                            core.replace_undos.remove(&worktree);
                        } else {
                            let mut remaining_paths = record.canonical_paths.clone();
                            for p in &disk_undo.restored_files {
                                remaining_paths.remove(p);
                            }
                            core.replace_undos.insert(
                                worktree.clone(),
                                Arc::new(ReplaceUndoRecord {
                                    backup_id: (disk_undo.remaining_disk_files > 0)
                                        .then(|| record.backup_id.clone())
                                        .flatten(),
                                    query_text: record.query_text.clone(),
                                    replacement: record.replacement.clone(),
                                    total_matches: record.total_matches,
                                    disk_files_count: disk_undo.remaining_disk_files,
                                    canonical_paths: remaining_paths,
                                    buffer_undos: remaining_buffers,
                                }),
                            );
                        }
                    }
                    core.release_replace_lock(lock_id, cx);
                });

                let mut skipped = disk_undo.skipped_files;
                skipped.extend(buf_skipped);
                let total = disk_undo.restored_files.len() + restored_buffers;
                let report =
                    build_undo_report(disk_undo.error, total, skipped, disk_undo.cancelled);
                let _ = initiator.update(cx, |this, cx| {
                    if this.selected.as_deref() == Some(worktree.as_str())
                        && let Some(panel) = &mut this.find
                        && panel.running.as_ref().is_none_or(|r| r.op_id == lock_id)
                    {
                        panel.running = None;
                        panel.last_report = Some(report);
                        this.load_latest_replace_undo(cx);
                        this.find_changed_with_delay(Duration::ZERO, cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        });
    }

    pub(super) fn find_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = &mut self.find else { return false };
        let count = panel.flat_matches.len();
        match event.keystroke.key.as_str() {
            "escape" => {
                if panel.confirming.is_some() {
                    panel.confirming = None;
                } else if let Some(running) = &panel.running {
                    running.cancel.store(true, Ordering::Relaxed);
                } else {
                    self.toggle_find(window, cx);
                    return true;
                }
            }
            "tab"
                if panel.replace_open
                    && !event.keystroke.modifiers.platform
                    && !event.keystroke.modifiers.control =>
            {
                let in_find =
                    gpui_kit::Focusable::focus_handle(panel.input.read(cx), cx).is_focused(window);
                let target =
                    if in_find { panel.replace_input.clone() } else { panel.input.clone() };
                target.update(cx, |input, cx| input.focus(window, cx));
            }
            "down" => panel.selected = (panel.selected + 1).min(count.saturating_sub(1)),
            "up" => panel.selected = panel.selected.saturating_sub(1),
            "enter" => {
                let in_replace = panel.replace_open
                    && gpui_kit::Focusable::focus_handle(panel.replace_input.read(cx), cx)
                        .is_focused(window);
                if in_replace {
                    self.handle_replace_enter(window, cx);
                } else {
                    self.open_selected_match(window, cx);
                }
                return true;
            }
            _ => return false,
        }
        cx.notify();
        true
    }
}

fn bar_strip() -> gpui_kit::Div {
    div().px_3().py_1p5().bg(theme::mantle()).border_t_1().border_color(theme::surface1())
}

fn preview_code_row(
    sign: &'static str,
    sign_color: gpui_kit::Hsla,
    text_color: gpui_kit::Hsla,
    content: StyledText,
) -> gpui_kit::Div {
    let row = div().flex().items_center().gap_1().font_family("Menlo").text_size(px(11.5));
    row.text_color(text_color)
        .child(div().flex_none().text_color(sign_color).child(sign))
        .child(div().flex_1().truncate().child(content))
}

impl AppView {
    pub(super) fn render_find(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = self.find.as_ref()?;
        let worktree = self.selected.clone().unwrap_or_default();
        let replacement = panel.replace_input.read(cx).value().to_string();
        let (sel_matches, sel_files, _) = panel.selected_counts();
        let (worktree_busy, undo_record) = {
            let core = self.core.read(cx);
            (
                !worktree.is_empty() && core.is_replace_active(&worktree, &HashSet::new()),
                core.replace_undos.get(&worktree).cloned(),
            )
        };
        let toggle_btn = |id: &'static str, label: &'static str, tip: &'static str, on: bool| {
            let btn = Button::new(id).xsmall().label(label).tooltip(tip);
            if on { btn.primary() } else { btn.ghost() }
        };

        let toggle_icon =
            if panel.replace_open { IconName::ChevronDown } else { IconName::ChevronRight };
        let toggle_tip = if panel.replace_open { "Hide Replace" } else { "Show Replace" };
        let toggle_replace = Button::new("find-toggle-replace")
            .ghost()
            .xsmall()
            .icon(toggle_icon)
            .tooltip(toggle_tip)
            .on_click(cx.listener(|this, _, window, cx| {
                let opened = this.find.as_mut().is_some_and(|p| {
                    p.replace_open = !p.replace_open;
                    p.confirming = None;
                    p.rebuild_flat_matches();
                    if p.replace_open {
                        let ri = p.replace_input.clone();
                        ri.update(cx, |i, cx| i.focus(window, cx));
                    }
                    p.replace_open
                });
                if opened {
                    this.load_latest_replace_undo(cx);
                }
                cx.notify();
            }));
        let case_btn = toggle_btn("find-case", "Aa", "Match Case", panel.case_sensitive).on_click(
            cx.listener(|this, _, _, cx| {
                if let Some(p) = &mut this.find {
                    p.case_sensitive = !p.case_sensitive;
                }
                this.find_changed(cx);
            }),
        );
        let regex_btn = toggle_btn("find-regex", ".*", "Use Regular Expression", panel.is_regex)
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(p) = &mut this.find {
                    p.is_regex = !p.is_regex;
                }
                this.find_changed(cx);
            }));
        let close_btn = Button::new("find-close")
            .ghost()
            .xsmall()
            .icon(IconName::X)
            .tooltip("Close (Esc)")
            .on_click(cx.listener(|this, _, window, cx| this.toggle_find(window, cx)));
        let search_row = div()
            .px_2()
            .py_1p5()
            .flex()
            .items_center()
            .gap_1()
            .child(toggle_replace)
            .child(div().flex_1().child(Input::new(&panel.input).appearance(false)))
            .child(case_btn)
            .child(regex_btn)
            .child(close_btn);

        let replace_row = panel.replace_open.then(|| {
            let can_replace = sel_matches > 0
                && panel.running.is_none()
                && !worktree_busy
                && panel.bound_matches_live(&worktree, cx).is_some();
            let tip = if worktree_busy && panel.running.is_none() {
                "Another replace is already running in this worktree"
            } else if panel.is_regex {
                "Replace selected matches (supports $1, ${name}, $$)"
            } else {
                "Replace selected matches literally"
            };
            let btn = Button::new("find-replace-all")
                .primary()
                .xsmall()
                .label("Replace All")
                .tooltip(tip)
                .disabled(!can_replace)
                .on_click(cx.listener(|this, _, _, cx| this.request_replace_all_confirm(cx)));
            let row = div().px_2().pb_1p5().pl(px(30.)).flex().items_center().gap_1p5();
            row.child(div().flex_1().child(Input::new(&panel.replace_input).appearance(false)))
                .when(panel.is_regex, |r| {
                    r.child(
                        div().text_size(px(11.)).text_color(theme::overlay()).child("$1 / ${name}"),
                    )
                })
                .child(btn)
        });

        let confirm_bar =
            panel.replace_open.then_some(()).and(panel.confirming.as_ref()).map(|c| {
                let mut prompt = format!(
                    "Replace {} in {}?",
                    plural(c.selected_matches, "match", "matches"),
                    plural(c.selected_files, "file", "files"),
                );
                if c.truncated {
                    prompt.push_str(
                        " (Results are truncated; only shown selected matches will be replaced.)",
                    );
                }
                if c.selected_unsaved > 0 {
                    prompt.push_str(&format!(
                        " {} open with unsaved changes will update in the editor only.",
                        plural(c.selected_unsaved, "file", "files")
                    ));
                }
                let cancel_btn =
                    Button::new("find-cancel-confirm").ghost().xsmall().label("Cancel").on_click(
                        cx.listener(|this, _, _, cx| {
                            if let Some(p) = &mut this.find {
                                p.confirming = None;
                            }
                            cx.notify();
                        }),
                    );
                let ok_btn = Button::new("find-confirm-replace")
                    .primary()
                    .xsmall()
                    .label(format!("Replace {}", plural(c.selected_matches, "match", "matches")))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.confirm_replace_all(window, cx)),
                    );
                bar_strip()
                    .py_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div().flex_1().text_size(px(12.)).text_color(theme::text()).child(prompt),
                    )
                    .child(div().flex().items_center().gap_1().child(cancel_btn).child(ok_btn))
            });

        let progress_bar = panel.running.as_ref().map(|running| {
            let cancel_flag = running.cancel.clone();
            let text = if running.progress.current_file.is_empty() {
                format!(
                    "{} {}/{} files…",
                    running.label, running.progress.done_files, running.progress.total_files
                )
            } else {
                format!(
                    "{} {}/{} — {}",
                    running.label,
                    running.progress.done_files,
                    running.progress.total_files,
                    running.progress.current_file
                )
            };
            let cancel_btn =
                Button::new("find-cancel-running").ghost().xsmall().label("Cancel").on_click(
                    cx.listener(move |_, _, _, cx| {
                        cancel_flag.store(true, Ordering::Relaxed);
                        cx.notify();
                    }),
                );
            bar_strip()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(theme::subtext())
                        .child(text),
                )
                .child(cancel_btn)
        });

        let status_bar =
            self.render_status_bar_for_find(panel, undo_record.as_deref(), worktree_busy, cx);
        let list = self.render_find_results(panel, &worktree, &replacement, worktree_busy, cx);
        let footer = (panel.replace_open && !panel.flat_matches.is_empty()).then(|| {
            let sel_all =
                Button::new("find-select-all").ghost().xsmall().label("Select All").on_click(
                    cx.listener(|this, _, _, cx| {
                        if let Some(p) = &mut this.find {
                            p.select_all();
                        }
                        cx.notify();
                    }),
                );
            let desel_all =
                Button::new("find-deselect-all").ghost().xsmall().label("Deselect All").on_click(
                    cx.listener(|this, _, _, cx| {
                        if let Some(p) = &mut this.find {
                            p.deselect_all();
                        }
                        cx.notify();
                    }),
                );
            let row = div().px_3().py_1p5().border_t_1().border_color(theme::surface1());
            row.flex()
                .items_center()
                .justify_between()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(format!(
                    "Selected: {} in {}",
                    plural(sel_matches, "match", "matches"),
                    plural(sel_files, "file", "files"),
                ))
                .child(div().flex().items_center().gap_1().child(sel_all).child(desel_all))
        });

        let frame = div().w(px(WIDTH)).flex().flex_col().rounded_lg().border_1();
        let body = frame
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .child(search_row)
            .children(replace_row)
            .children(confirm_bar)
            .children(progress_bar)
            .children(status_bar)
            .child(div().h(px(1.)).bg(theme::surface1()))
            .child(list)
            .children(footer);

        let left = (window.viewport_size().width - px(WIDTH)) / 2.;
        Some(
            deferred(anchored().position(point(left, px(90.))).child(body))
                .with_priority(1)
                .into_any_element(),
        )
    }

    fn render_status_bar_for_find(
        &self,
        panel: &FindPanel,
        undo_record: Option<&ReplaceUndoRecord>,
        worktree_busy: bool,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Div> {
        if panel.last_report.is_none() && !(panel.replace_open && undo_record.is_some()) {
            return None;
        }
        let mut bar = bar_strip().flex().flex_col().gap_1();
        let mut top = div().flex().items_center().justify_between().gap_2();
        if let Some(report) = &panel.last_report {
            let color = if report.is_error { theme::red() } else { theme::text() };
            let mut left =
                div().flex_1().flex().items_center().gap_2().child(
                    div().text_size(px(12.)).text_color(color).child(report.summary.clone()),
                );
            if !report.skipped.is_empty() {
                let lbl = if panel.show_skipped_details { "Hide skipped" } else { "Show skipped" };
                left = left.child(
                    Button::new("find-toggle-skipped").ghost().xsmall().label(lbl).on_click(
                        cx.listener(|this, _, _, cx| {
                            if let Some(p) = &mut this.find {
                                p.show_skipped_details = !p.show_skipped_details;
                            }
                            cx.notify();
                        }),
                    ),
                );
            }
            top = top.child(left);
        } else if let Some(rec) = undo_record {
            let msg = format!(
                "Last replace: {} in {}. {}",
                plural(rec.total_matches, "match", "matches"),
                plural(rec.file_count(), "file", "files"),
                replace_backup_retention_rule()
            );
            top = top
                .child(div().flex_1().text_size(px(11.)).text_color(theme::overlay()).child(msg));
        }
        if let Some(rec) = undo_record {
            let tip = format!(
                "Restore {} from replacing \"{}\" with \"{}\". {}",
                plural(rec.file_count(), "file", "files"),
                rec.query_text,
                rec.replacement,
                replace_backup_retention_rule()
            );
            let undo_btn = Button::new("find-undo-replace")
                .outline()
                .xsmall()
                .icon(IconName::Undo2)
                .label("Undo")
                .tooltip(tip)
                .disabled(panel.running.is_some() || worktree_busy)
                .on_click(cx.listener(|this, _, window, cx| this.undo_last_replace(window, cx)));
            top = top.child(undo_btn);
        }
        bar = bar.child(top);
        if panel.last_report.is_some() && undo_record.is_some() {
            bar = bar.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(replace_backup_retention_rule()),
            );
        }
        if panel.show_skipped_details
            && let Some(report) = &panel.last_report
            && !report.skipped.is_empty()
        {
            let mut skipped_list = div()
                .id("find-skipped-list")
                .max_h(px(100.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_0p5()
                .pt_1();
            for s in &report.skipped {
                skipped_list = skipped_list.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::yellow())
                        .child(format!("{} — {}", s.relative_path, s.reason)),
                );
            }
            bar = bar.child(skipped_list);
        }
        Some(bar)
    }

    fn render_find_results(
        &self,
        panel: &FindPanel,
        worktree: &str,
        replacement: &str,
        worktree_busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let mut list = div().id("find-results").max_h(px(420.)).overflow_y_scroll().py_1();
        let status_line = |text: String| {
            div().px_3().py_2().text_size(px(12.)).text_color(theme::overlay()).child(text)
        };
        let found = match &panel.search {
            None if panel.searching => return list.child(status_line("Searching…".into())),
            None => return list,
            Some(b) if b.data.result.error.is_some() => {
                let err = b.data.result.error.clone().unwrap_or_default();
                return list.child(
                    div().px_3().py_2().text_size(px(12.)).text_color(theme::red()).child(err),
                );
            }
            Some(b) if b.data.files.is_empty() => {
                return list.child(status_line("No results".into()));
            }
            Some(b) => &b.data,
        };

        let first = panel.selected.saturating_sub(40);
        let mut visible: BTreeMap<usize, Vec<(usize, FlatMatch)>> = BTreeMap::new();
        for (idx, &item) in
            panel.flat_matches.iter().enumerate().skip(first).take(MAX_RENDERED_MATCHES)
        {
            visible.entry(item.file_idx).or_default().push((idx, item));
        }

        // Parse replacement template ONCE per render in linear time and compute each
        // distinct visible line's preview ONCE (P1 #5, P1 #9).
        let parsed_repl = panel
            .replace_open
            .then(|| panel.compiled.as_ref().map(|c| c.parse_replacement(replacement)))
            .flatten();
        let mut line_previews = HashMap::new();
        if let (Some(compiled), Some(parsed)) = (&panel.compiled, &parsed_repl) {
            for (&file_idx, items) in &visible {
                let file = &found.files[file_idx];
                if file.skip_reason.is_some() {
                    continue;
                }
                for &(_, item) in items {
                    let line = &file.lines[item.line_idx];
                    if line.line_truncated {
                        continue;
                    }
                    line_previews.entry((file_idx, item.line_idx)).or_insert_with(|| {
                        let selected: Vec<usize> = (0..line.submatches.len())
                            .filter(|&s| panel.is_included(file_idx, item.line_idx, s))
                            .collect();
                        compiled.preview_line_all_parsed(
                            &line.line_text,
                            &selected,
                            parsed,
                            MAX_MATCHES_PER_LINE,
                        )
                    });
                }
            }
        }

        for (file_idx, file) in found.files.iter().enumerate() {
            if let Some(reason) = &file.skip_reason
                && panel.replace_open
            {
                let row = div().mx_1().px_3().py_1().flex().items_center().justify_between();
                list = list.child(
                    row.text_size(px(12.))
                        .text_color(theme::overlay())
                        .child(file.relative_path.clone())
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::yellow())
                                .child(format!("Skipped: {reason}")),
                        ),
                );
                continue;
            }
            let Some(items) = visible.get(&file_idx) else { continue };
            if panel.replace_open {
                list =
                    list.child(self.render_file_header(panel, file_idx, file, worktree_busy, cx));
            }
            for &(flat_idx, item) in items {
                let cached = line_previews.get(&(file_idx, item.line_idx));
                list = list.child(self.render_match_row(
                    panel,
                    file,
                    flat_idx,
                    item,
                    worktree,
                    parsed_repl.as_ref(),
                    cached,
                    worktree_busy,
                    cx,
                ));
            }
        }
        if found.result.truncated {
            list =
                list.child(status_line("More matches than are shown; narrow the search.".into()));
        }
        list
    }

    fn render_file_header(
        &self,
        panel: &FindPanel,
        file_idx: usize,
        file: &FileSearchGroup,
        worktree_busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let (sel, total) = panel.file_selection_counts(file_idx);
        let can_replace = sel > 0 && panel.running.is_none() && !worktree_busy;
        let check = Checkbox::new(SharedString::from(format!("find-file-check-{file_idx}")))
            .small()
            .checked(sel == total && total > 0)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(p) = &mut this.find {
                    p.toggle_file(file_idx);
                }
                cx.notify();
            }));
        let replace_btn = Button::new(SharedString::from(format!("find-replace-file-{file_idx}")))
            .ghost()
            .xsmall()
            .label("Replace File")
            .disabled(!can_replace)
            .on_click(cx.listener(move |this, _, _, cx| this.replace_single(file_idx, None, cx)));
        let count_text =
            if file.hit_file_limit { format!("{sel}/{total}+") } else { format!("{sel}/{total}") };
        let title = div()
            .truncate()
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::text())
            .child(file.relative_path.clone());
        let left = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .child(check)
            .child(title)
            .child(
                div().flex_none().text_size(px(11.)).text_color(theme::overlay()).child(count_text),
            )
            .when(file.is_unsaved_buffer, |row| {
                let badge = div().flex_none().px_1p5().py_0p5().rounded_sm().bg(theme::surface1());
                row.child(badge.text_size(px(10.)).text_color(theme::yellow()).child("unsaved"))
            });
        let row = div()
            .id(SharedString::from(format!("find-file-{file_idx}")))
            .mx_1()
            .mt_1()
            .px_2()
            .py_1();
        row.rounded_sm()
            .bg(theme::mantle())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left)
            .child(replace_btn)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_match_row(
        &self,
        panel: &FindPanel,
        file: &FileSearchGroup,
        flat_idx: usize,
        item: FlatMatch,
        worktree: &str,
        parsed_repl: Option<&tempest_core::find_in_files::ParsedReplacement>,
        cached_preview: Option<&(String, Vec<tempest_core::find_in_files::MatchRangePair>)>,
        worktree_busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let line = &file.lines[item.line_idx];
        let (path, line_no) = (file.file_path.clone(), line.line_number);
        let is_selected = flat_idx == panel.selected;

        if !panel.replace_open {
            let (src_text, range) = if line.line_truncated
                && let Some(cw) = line.cropped_windows.get(item.submatch_idx)
            {
                let r = cw.matches.get(cw.focus_pos).map(|m| m.local_range).unwrap_or((0, 0));
                (cw.window_text.as_str(), r)
            } else {
                (
                    line.line_text.as_str(),
                    line.submatches.get(item.submatch_idx).copied().unwrap_or((0, 0)),
                )
            };
            let (trimmed, hl) = crop_and_trim(src_text, range);
            let style = HighlightStyle {
                color: Some(theme::blue()),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..Default::default()
            };
            let styled = highlighted_line(trimmed, hl, style);
            let loc = format!("{}:{}", shown_path(worktree, &file.file_path), line.line_number);
            let row = div().id(SharedString::from(format!("find-{flat_idx}"))).mx_1().px_3().py_1();
            return row
                .flex()
                .items_center()
                .gap_3()
                .rounded_md()
                .cursor_pointer()
                .text_size(px(12.))
                .when(is_selected, |r| r.bg(theme::surface1()))
                .hover(|s| s.bg(theme::surface1()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.close_find_panel();
                    this.open_file(&path, Some(line_no), None, window, cx);
                    cx.notify();
                }))
                .child(
                    div()
                        .w(px(240.))
                        .flex_none()
                        .truncate()
                        .text_color(theme::subtext())
                        .child(loc),
                )
                .child(div().flex_1().truncate().font_family("Menlo").child(styled));
        }

        let included = panel.is_included(item.file_idx, item.line_idx, item.submatch_idx);
        let style = |c| HighlightStyle {
            color: Some(c),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        let (before_el, after_el) = if line.line_truncated
            && let (Some(compiled), Some(cw), Some(parsed)) =
                (&panel.compiled, line.cropped_windows.get(item.submatch_idx), parsed_repl)
        {
            let p = compiled.preview_cropped_window(
                cw,
                &line.match_groups,
                |si| panel.is_included(item.file_idx, item.line_idx, si),
                parsed,
            );
            let (bt, bh) = crop_and_trim(&p.before, p.before_range);
            let (at, ah) = crop_and_trim(&p.after, p.after_range);
            (
                highlighted_line(bt, bh, style(theme::red())),
                highlighted_line(at, included.then_some(ah).flatten(), style(theme::green())),
            )
        } else if let Some((after_str, (before_r, after_r))) = cached_preview
            .and_then(|(after_str, ranges)| ranges.get(item.submatch_idx).map(|r| (after_str, *r)))
        {
            let (bt, bh) = crop_and_trim(&line.line_text, before_r);
            let (at, ah) = crop_and_trim(after_str, after_r);
            (
                highlighted_line(bt, bh, style(theme::red())),
                highlighted_line(at, included.then_some(ah).flatten(), style(theme::green())),
            )
        } else {
            let (s, _) = crop_and_trim(&line.line_text, (0, 0));
            (StyledText::new(s.clone()), StyledText::new(s))
        };
        let can_replace = included && panel.running.is_none() && !worktree_busy;
        let (fi, li, si) = (item.file_idx, item.line_idx, item.submatch_idx);
        let check = Checkbox::new(SharedString::from(format!("find-match-check-{flat_idx}")))
            .small()
            .checked(included)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(p) = &mut this.find {
                    p.toggle_match(fi, li, si);
                }
                cx.notify();
            }));
        let replace_btn = Button::new(SharedString::from(format!("find-replace-one-{flat_idx}")))
            .ghost()
            .xsmall()
            .label("Replace")
            .disabled(!can_replace)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.replace_single(fi, Some((li, si)), cx);
            }));
        let open_col = div()
            .id(SharedString::from(format!("find-open-{flat_idx}")))
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap_0p5()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.close_find_panel();
                this.open_file(&path, Some(line_no), None, window, cx);
                cx.notify();
            }))
            .child(preview_code_row(
                "-",
                theme::red(),
                if included { theme::subtext() } else { theme::overlay() },
                before_el,
            ))
            .when(included, |col| {
                col.child(preview_code_row("+", theme::green(), theme::text(), after_el))
            });
        let line_no_col = div()
            .w(px(40.))
            .flex_none()
            .pt_0p5()
            .text_size(px(11.))
            .text_color(theme::overlay())
            .child(format!(":{}", line.line_number));
        let row = div().id(SharedString::from(format!("find-{flat_idx}"))).mx_1().px_2().py_1();
        row.flex()
            .items_start()
            .gap_2()
            .rounded_md()
            .when(is_selected, |r| r.bg(theme::surface1()))
            .hover(|s| s.bg(theme::surface1()))
            .child(div().pt_0p5().child(check))
            .child(line_no_col)
            .child(open_col)
            .child(replace_btn)
    }
}

fn build_replace_report(
    error: Option<String>,
    total_matches: usize,
    disk_count: usize,
    buf_count: usize,
    skipped: Vec<SkippedFile>,
    cancelled: bool,
) -> OperationReport {
    if let Some(err) = error {
        return OperationReport { summary: err, skipped, is_error: true };
    }
    let mut parts = Vec::new();
    if total_matches > 0 {
        let mut main = format!(
            "Replaced {} in {}",
            plural(total_matches, "match", "matches"),
            plural(disk_count + buf_count, "file", "files"),
        );
        if buf_count > 0 {
            main.push_str(&format!(
                " ({} in open unsaved editor — save to write to disk)",
                plural(buf_count, "file", "files")
            ));
        }
        parts.push(main);
    } else {
        parts.push("No files were changed".into());
    }
    if !skipped.is_empty() {
        parts.push(format!("{} skipped", plural(skipped.len(), "file", "files")));
    }
    if cancelled {
        parts.push("cancelled".into());
    }
    OperationReport {
        summary: format!("{}.", parts.join("; ")),
        skipped,
        is_error: total_matches == 0 && !cancelled,
    }
}

fn build_undo_report(
    error: Option<String>,
    total_restored: usize,
    skipped: Vec<SkippedFile>,
    cancelled: bool,
) -> OperationReport {
    if let Some(err) = error {
        return OperationReport { summary: err, skipped, is_error: true };
    }
    let mut parts = vec![if total_restored > 0 {
        format!("Undid replace in {}", plural(total_restored, "file", "files"))
    } else {
        "No files were restored".into()
    }];
    if !skipped.is_empty() {
        parts.push(format!("{} skipped", plural(skipped.len(), "file", "files")));
    }
    if cancelled {
        parts.push("cancelled".into());
    }
    OperationReport {
        summary: format!("{}.", parts.join("; ")),
        skipped,
        is_error: total_restored == 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use gpui_kit::{TestAppContext, VisualTestContext};
    use tempest_core::config::PathResolver;

    fn start_replace(
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
        find: &str,
        replace: &str,
        expected_files: usize,
    ) {
        view.update_in(cx, |app, window, cx| {
            if app.find.is_none() {
                app.run_command("replace-in-files", window, cx);
            }
            let panel = app.find.as_ref().expect("replace panel open");
            assert!(panel.replace_open);
            panel.input.update(cx, |i, cx| i.set_value(find.to_owned(), window, cx));
            panel.replace_input.update(cx, |i, cx| i.set_value(replace.to_owned(), window, cx));
            app.find_changed_with_delay(Duration::ZERO, cx);
        });
        eventually(cx, "search results arrive", |cx| {
            view.read_with(cx, |app, _| {
                app.find
                    .as_ref()
                    .and_then(|p| p.search.as_ref())
                    .is_some_and(|s| s.data.files.len() == expected_files)
            })
        });
    }

    fn open_editor_and_wait(
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
        path: &Path,
        expected_count: usize,
    ) {
        view.update_in(cx, |app, window, cx| {
            app.open_file(
                &path.to_string_lossy(),
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        eventually(cx, "editors ready", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.editors.len() == expected_count
                    && core.editors.values().all(|e| e.read(cx).is_ready())
            })
        });
    }

    #[test]
    fn result_paths_are_shown_relative_to_the_worktree() {
        assert_eq!(shown_path("/ws/app", "/ws/app/src/main.rs"), "src/main.rs");
        assert_eq!(shown_path("/ws/app/", "/ws/app/src/main.rs"), "src/main.rs");
        assert_eq!(shown_path("/ws/app", "/elsewhere/x.rs"), "/elsewhere/x.rs");
    }

    #[gpui_kit::test]
    fn replace_all_with_exclusions_confirmation_stale_rejection_and_undo(cx: &mut TestAppContext) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let (a, b, c) =
            (scratch.repo.join("a.txt"), scratch.repo.join("b.txt"), scratch.repo.join("c.txt"));
        std::fs::write(&a, "alpha + alpha\nkeep\n").unwrap();
        std::fs::write(&b, "alpha line\n").unwrap();
        std::fs::write(&c, "alpha skipped file\n").unwrap();

        start_replace(&view, cx, "alpha", "omega", 3);
        view.update(cx, |app, cx| {
            let panel = app.find.as_mut().unwrap();
            assert_eq!(panel.selected_counts(), (4, 3, 0));
            let pos = |name: &str| {
                panel
                    .search
                    .as_ref()
                    .unwrap()
                    .data
                    .files
                    .iter()
                    .position(|f| f.relative_path == name)
                    .unwrap()
            };
            let (a_idx, c_idx) = (pos("a.txt"), pos("c.txt"));
            panel.toggle_match(a_idx, 0, 1);
            panel.toggle_file(c_idx);
            assert_eq!(panel.selected_counts(), (2, 2, 0));
            app.request_replace_all_confirm(cx);
            assert!(app.find.as_ref().unwrap().confirming.is_some());
        });

        // P1 #8: Changing query during debounce immediately invalidates results & confirmation.
        view.update_in(cx, |app, window, cx| {
            let panel = app.find.as_ref().unwrap();
            panel.input.update(cx, |i, cx| i.set_value("alpha2", window, cx));
            app.find_changed(cx);
            let panel = app.find.as_ref().unwrap();
            assert!(panel.search.is_none() && panel.confirming.is_none());
        });

        // Re-search "alpha", re-apply exclusions, confirm and execute.
        start_replace(&view, cx, "alpha", "omega", 3);
        view.update_in(cx, |app, window, cx| {
            let panel = app.find.as_mut().unwrap();
            let pos = |name: &str| {
                panel
                    .search
                    .as_ref()
                    .unwrap()
                    .data
                    .files
                    .iter()
                    .position(|f| f.relative_path == name)
                    .unwrap()
            };
            let (a_idx, c_idx) = (pos("a.txt"), pos("c.txt"));
            panel.toggle_match(a_idx, 0, 1);
            panel.toggle_file(c_idx);
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(window, cx);
        });
        eventually(cx, "replace finishes", |cx| {
            view.read_with(cx, |app, _| {
                app.find.as_ref().is_some_and(|p| p.running.is_none() && p.last_report.is_some())
            })
        });
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "omega + alpha\nkeep\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "omega line\n");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "alpha skipped file\n");

        std::fs::write(&b, "manual edit\n").unwrap();
        view.update_in(cx, |app, window, cx| app.undo_last_replace(window, cx));
        eventually(cx, "undo finishes", |cx| {
            view.read_with(cx, |app, _| {
                app.find.as_ref().is_some_and(|p| {
                    p.running.is_none()
                        && p.last_report
                            .as_ref()
                            .is_some_and(|r| r.summary.contains("Undid replace"))
                })
            })
        });
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha + alpha\nkeep\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "manual edit\n");
        view.read_with(cx, |app, _| {
            let report = app.find.as_ref().unwrap().last_report.as_ref().unwrap();
            assert_eq!(report.skipped[0].reason, SkipReason::ChangedSinceReplace);
        });
    }

    #[gpui_kit::test]
    fn dirty_editor_updates_buffer_without_writing_disk_and_clean_editor_reloads(
        cx: &mut TestAppContext,
    ) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let (dirty_file, clean_file) =
            (scratch.repo.join("dirty.txt"), scratch.repo.join("clean.txt"));
        std::fs::write(&dirty_file, "disk original\n").unwrap();
        std::fs::write(&clean_file, "token clean\n").unwrap();

        open_editor_and_wait(&view, cx, &dirty_file, 1);
        open_editor_and_wait(&view, cx, &clean_file, 2);

        let (dirty_ed, clean_ed) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let by_name = |n: &str| {
                core.editors.values().find(|e| e.read(cx).path().ends_with(n)).unwrap().clone()
            };
            (by_name("dirty.txt"), by_name("clean.txt"))
        });
        dirty_ed
            .update_in(cx, |ed, window, cx| ed.set_text_for_test("token unsaved\n", window, cx));

        start_replace(&view, cx, "token", "VALUE", 2);
        view.update_in(cx, |app, window, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(window, cx);
        });
        eventually(cx, "clean reloads and dirty updates", |cx| {
            dirty_ed
                .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("VALUE unsaved\n"))
                && clean_ed
                    .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("VALUE clean\n"))
        });
        assert_eq!(std::fs::read_to_string(&dirty_file).unwrap(), "disk original\n");
        assert!(dirty_ed.read_with(cx, |e, _| e.is_dirty()));
        assert_eq!(std::fs::read_to_string(&clean_file).unwrap(), "VALUE clean\n");
        assert!(!clean_ed.read_with(cx, |e, _| e.is_dirty()));

        // Verify in-editor Undo / Redo works on the replaced dirty buffer.
        view.update_in(cx, |app, window, cx| {
            app.close_find_panel();
            app.open_file(
                &dirty_file.to_string_lossy(),
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        dirty_ed.update_in(cx, |ed, window, cx| ed.focus(window, cx));
        cx.run_until_parked();
        cx.dispatch_action(gpui_kit::component::input::Undo);
        cx.run_until_parked();
        assert_eq!(
            dirty_ed.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(),
            Some("token unsaved\n")
        );
        cx.dispatch_action(gpui_kit::component::input::Redo);
        cx.run_until_parked();
        assert_eq!(
            dirty_ed.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(),
            Some("VALUE unsaved\n")
        );

        view.update_in(cx, |app, window, cx| {
            app.run_command("replace-in-files", window, cx);
            app.undo_last_replace(window, cx);
        });
        eventually(cx, "undo restores both", |cx| {
            dirty_ed
                .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("token unsaved\n"))
                && clean_ed
                    .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("token clean\n"))
        });
        assert_eq!(std::fs::read_to_string(&dirty_file).unwrap(), "disk original\n");
        assert_eq!(std::fs::read_to_string(&clean_file).unwrap(), "token clean\n");
    }

    #[gpui_kit::test]
    fn second_window_reloads_on_initiator_close_post_dispatch_dirty_skips_and_nested_lock_blocks(
        cx: &mut TestAppContext,
    ) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, win1, cx) = app_on_repo(cx);
        let shared = scratch.repo.join("shared.txt");
        let nested_dir = scratch.repo.join("sub");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested_file = nested_dir.join("leaf.txt");
        std::fs::write(&shared, "before shared\n").unwrap();
        std::fs::write(&nested_file, "before leaf\n").unwrap();

        // Open shared.txt in Window 1 and pop it out into detached Window 2.
        open_editor_and_wait(&win1, cx, &shared, 1);
        let tab_id =
            win1.read_with(cx, |app, cx| app.core.read(cx).editors.keys().next().unwrap().clone());
        win1.update_in(cx, |app, window, cx| app.run_command("tab.move-to-new-window", window, cx));
        eventually(cx, "detached window opens", |cx| {
            win1.read_with(cx, |app, cx| app.core.read(cx).windows.len() == 2)
        });

        let core = win1.read_with(cx, |app, _| app.core.clone());
        let editor_in_win2 = core.read_with(cx, |c, _| c.editors.get(&tab_id).unwrap().clone());

        // P1 #2: Edit a newly dirty editor AFTER Replace is dispatched (held at test gate) -> skipped!
        let (entered_tx, mut entered_rx) = futures::channel::oneshot::channel::<()>();
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        core.update(cx, |c, _| {
            c.replace_test_gate =
                Some(ReplaceTestGate { entered: entered_tx, release: release_rx });
        });

        start_replace(&win1, cx, "before", "after", 2);
        win1.update_in(cx, |app, window, cx| {
            // Select only shared.txt for the post-dispatch dirty test.
            let panel = app.find.as_mut().unwrap();
            let leaf_idx = panel
                .search
                .as_ref()
                .unwrap()
                .data
                .files
                .iter()
                .position(|f| f.relative_path.ends_with("leaf.txt"))
                .unwrap();
            panel.toggle_file(leaf_idx);
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(window, cx);
        });
        eventually(cx, "replace hit background gate", |_| {
            entered_rx.try_recv().ok().flatten().is_some()
        });

        // While Replace is paused on the background thread, edit shared.txt in Window 2!
        let win2_handle =
            core.read_with(cx, |c, _| c.windows.iter().find(|w| w.detached).unwrap().handle);
        cx.update(|_, app| {
            win2_handle
                .update(app, |_, window, cx| {
                    editor_in_win2.update(cx, |ed, cx| {
                        ed.set_text_for_test("user unsaved edit mid-replace\n", window, cx);
                    });
                })
                .unwrap();
        });
        let _ = release_tx.send(());
        eventually(cx, "replace finishes and skips newly dirty editor", |cx| {
            win1.read_with(cx, |app, _| {
                app.find.as_ref().is_some_and(|p| p.running.is_none() && p.last_report.is_some())
            })
        });
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "before shared\n");
        win1.read_with(cx, |app, _| {
            let report = app.find.as_ref().unwrap().last_report.as_ref().unwrap();
            assert_eq!(report.skipped[0].reason, SkipReason::EditorBecameDirty);
        });

        // Reset editor_in_win2 clean by reloading.
        cx.update(|_, app| {
            win2_handle
                .update(app, |_, window, cx| {
                    editor_in_win2.update(cx, |ed, cx| {
                        ed.set_text_for_test("before shared\n", window, cx);
                    });
                    editor_in_win2.update(cx, |ed, cx| ed.save(window, cx)).detach();
                })
                .unwrap();
        });
        eventually(cx, "editor saved clean", |cx| {
            editor_in_win2.read_with(cx, |e, _| !e.is_dirty())
        });

        // P1 #11: Nested worktree lock overlap: holding Undo lock on parent worktree blocks
        // Replace on nested `sub/` directory!
        let canon_leaf = std::fs::canonicalize(&nested_file).unwrap();
        let nested_lock = core
            .update(cx, |c, cx| {
                c.try_acquire_replace_lock(
                    scratch.worktree.clone(),
                    HashSet::from([canon_leaf.clone()]),
                    cx,
                )
            })
            .expect("parent lock acquired");
        assert!(
            core.read_with(cx, |c, _| {
                c.is_replace_active(
                    &nested_dir.to_string_lossy(),
                    &HashSet::from([canon_leaf.clone()]),
                )
            }),
            "nested worktree sees parent file lock"
        );
        core.update(cx, |c, cx| c.release_replace_lock(nested_lock, cx));

        // P1 #7: Closing Window 1 DURING disk I/O must STILL release the lock and reload Window 2!
        let (entered2_tx, mut entered2_rx) = futures::channel::oneshot::channel::<()>();
        let (release2_tx, release2_rx) = futures::channel::oneshot::channel::<()>();
        core.update(cx, |c, _| {
            c.replace_test_gate =
                Some(ReplaceTestGate { entered: entered2_tx, release: release2_rx });
        });

        start_replace(&win1, cx, "before", "after", 2);
        win1.update_in(cx, |app, window, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(window, cx);
        });
        eventually(cx, "second replace hit gate", |_| {
            entered2_rx.try_recv().ok().flatten().is_some()
        });

        // Close Window 1 while background replace is mid-flight!
        let win1_handle =
            core.read_with(cx, |c, _| c.windows.iter().find(|w| !w.detached).unwrap().handle);
        cx.update(|_, app| {
            let _ = win1_handle.update(app, |_, window, _| window.remove_window());
        });
        cx.run_until_parked();
        let _ = release2_tx.send(());

        // Lock releases AND Window 2's clean editor reloads automatically!
        eventually(cx, "lock released and win2 editor reloaded after win1 closed", |cx| {
            let unlocked = core.read_with(cx, |c, _| c.active_replaces.is_empty());
            let reloaded = editor_in_win2
                .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("after shared\n"));
            unlocked && reloaded
        });
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "after shared\n");
    }

    #[gpui_kit::test]
    fn replace_one_match_and_replace_one_file_work_individually(cx: &mut TestAppContext) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let (one, two) = (scratch.repo.join("one.txt"), scratch.repo.join("two.txt"));
        std::fs::write(&one, "foo and foo\n").unwrap();
        std::fs::write(&two, "foo here\nfoo there\n").unwrap();

        start_replace(&view, cx, "foo", "bar", 2);
        view.update(cx, |app, cx| {
            let idx = app
                .find
                .as_ref()
                .unwrap()
                .search
                .as_ref()
                .unwrap()
                .data
                .files
                .iter()
                .position(|f| f.relative_path == "one.txt")
                .unwrap();
            app.replace_single(idx, Some((0, 0)), cx);
        });
        eventually(cx, "single match replaced", |cx| {
            std::fs::read_to_string(&one).ok().as_deref() == Some("bar and foo\n")
                && view.read_with(cx, |app, _| {
                    app.find.as_ref().is_some_and(|p| {
                        p.running.is_none() && !p.searching && p.selected_counts().0 == 3
                    })
                })
        });
        assert_eq!(std::fs::read_to_string(&two).unwrap(), "foo here\nfoo there\n");

        view.update(cx, |app, cx| {
            let idx = app
                .find
                .as_ref()
                .unwrap()
                .search
                .as_ref()
                .unwrap()
                .data
                .files
                .iter()
                .position(|f| f.relative_path == "two.txt")
                .unwrap();
            app.replace_single(idx, None, cx);
        });
        eventually(cx, "single file replaced", |cx| {
            std::fs::read_to_string(&two).ok().as_deref() == Some("bar here\nbar there\n")
                && view
                    .read_with(cx, |app, _| app.find.as_ref().is_some_and(|p| p.running.is_none()))
        });
        assert_eq!(std::fs::read_to_string(&one).unwrap(), "bar and foo\n");
    }

    #[gpui_kit::test]
    fn undo_post_dispatch_dirty_skip_retry_and_mixed_cancel(cx: &mut TestAppContext) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let (disk_f, buf_f) = (scratch.repo.join("disk.txt"), scratch.repo.join("buf.txt"));
        std::fs::write(&disk_f, "old disk\n").unwrap();
        std::fs::write(&buf_f, "old buf\n").unwrap();

        open_editor_and_wait(&view, cx, &disk_f, 1);
        open_editor_and_wait(&view, cx, &buf_f, 2);
        let (disk_ed, buf_ed) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let by_name = |n: &str| {
                core.editors.values().find(|e| e.read(cx).path().ends_with(n)).unwrap().clone()
            };
            (by_name("disk.txt"), by_name("buf.txt"))
        });
        buf_ed.update_in(cx, |ed, window, cx| ed.set_text_for_test("old dirty buf\n", window, cx));

        start_replace(&view, cx, "old", "new", 2);
        view.update_in(cx, |app, window, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(window, cx);
        });
        eventually(cx, "mixed disk + buffer replace finished", |cx| {
            std::fs::read_to_string(&disk_f).ok().as_deref() == Some("new disk\n")
                && disk_ed
                    .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("new disk\n"))
                && buf_ed.read_with(cx, |e, cx| {
                    e.text_for_test(cx).as_deref() == Some("new dirty buf\n")
                })
                && view
                    .read_with(cx, |app, _| app.find.as_ref().is_some_and(|p| p.running.is_none()))
        });

        // P2 #18: Repaint with dirty-buffer undo active (Arc<ReplaceUndoRecord>).
        cx.refresh().unwrap();

        // P2 #12: Cancelling a mixed disk/buffer Undo before disk work starts must NOT undo buffers!
        let core = view.read_with(cx, |app, _| app.core.clone());
        let (e1_tx, mut e1_rx) = futures::channel::oneshot::channel();
        let (r1_tx, r1_rx) = futures::channel::oneshot::channel();
        core.update(cx, |c, _| {
            c.replace_test_gate = Some(ReplaceTestGate { entered: e1_tx, release: r1_rx });
        });
        view.update_in(cx, |app, window, cx| app.undo_last_replace(window, cx));
        eventually(cx, "undo paused at gate for cancel", |_| {
            e1_rx.try_recv().ok().flatten().is_some()
        });
        view.update(cx, |app, _| {
            app.find
                .as_ref()
                .unwrap()
                .running
                .as_ref()
                .unwrap()
                .cancel
                .store(true, Ordering::Relaxed);
        });
        let _ = r1_tx.send(());
        eventually(cx, "cancelled undo finished", |cx| {
            view.read_with(cx, |app, _| app.find.as_ref().is_some_and(|p| p.running.is_none()))
        });
        assert_eq!(std::fs::read_to_string(&disk_f).unwrap(), "new disk\n");
        assert_eq!(
            buf_ed.read_with(cx, |e, cx| e.text_for_test(cx)),
            Some("new dirty buf\n".into()),
            "cancelled Undo must not edit buffer entries"
        );
        assert!(core.read_with(cx, |c, _| c.replace_undos.contains_key(&scratch.worktree)));

        // P1 #2 + P2 #12: Edit `disk.txt` in editor AFTER Undo is dispatched -> disk skipped,
        // buffer restored, Undo record retained for retry once `disk.txt` is clean!
        let (e2_tx, mut e2_rx) = futures::channel::oneshot::channel();
        let (r2_tx, r2_rx) = futures::channel::oneshot::channel();
        core.update(cx, |c, _| {
            c.replace_test_gate = Some(ReplaceTestGate { entered: e2_tx, release: r2_rx });
        });
        view.update_in(cx, |app, window, cx| app.undo_last_replace(window, cx));
        eventually(cx, "undo paused at gate for post-dispatch dirty edit", |_| {
            e2_rx.try_recv().ok().flatten().is_some()
        });
        view.update_in(cx, |_, window, cx| {
            disk_ed
                .update(cx, |ed, cx| ed.apply_replaced_text("unsaved during undo\n", window, cx));
        });
        let _ = r2_tx.send(());
        eventually(cx, "partial undo skips newly dirty editor and restores buffer", |cx| {
            buf_ed.read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("old dirty buf\n"))
                && view
                    .read_with(cx, |app, _| app.find.as_ref().is_some_and(|p| p.running.is_none()))
        });
        assert_eq!(std::fs::read_to_string(&disk_f).unwrap(), "new disk\n");
        assert!(core.read_with(cx, |c, _| c.replace_undos.contains_key(&scratch.worktree)));

        // Revert `disk_ed` from disk (discarding the transient unsaved edit without rewriting disk),
        // then retry Undo -> restores `disk.txt` cleanly!
        disk_ed.update_in(cx, |ed, window, cx| ed.reload_for_test(window, cx));
        eventually(cx, "disk editor clean again", |cx| disk_ed.read_with(cx, |e, _| !e.is_dirty()));
        view.update_in(cx, |app, window, cx| app.undo_last_replace(window, cx));
        eventually(cx, "retried undo restores disk file", |cx| {
            std::fs::read_to_string(&disk_f).ok().as_deref() == Some("old disk\n")
                && core.read_with(cx, |c, _| !c.replace_undos.contains_key(&scratch.worktree))
        });
    }

    #[gpui_kit::test]
    fn plain_find_preserves_and_navigates_to_non_utf8_skipped_file(cx: &mut TestAppContext) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let latin1 = scratch.repo.join("latin1.txt");
        std::fs::write(&latin1, b"findable_token\ncaf\xE9\n").unwrap();

        view.update_in(cx, |app, window, cx| {
            app.toggle_find(window, cx);
            let input = app.find.as_ref().unwrap().input.clone();
            input.update(cx, |i, cx| i.set_value("findable_token", window, cx));
            app.find_changed_with_delay(Duration::ZERO, cx);
        });
        eventually(cx, "plain Find includes skipped non-UTF8 file in flat_matches", |cx| {
            view.read_with(cx, |app, _| {
                app.find.as_ref().is_some_and(|p| {
                    !p.replace_open
                        && !p.searching
                        && p.flat_matches.len() == 1
                        && p.search.as_ref().is_some_and(|b| {
                            b.data.files.len() == 1 && b.data.files[0].skip_reason.is_some()
                        })
                })
            })
        });
        view.update_in(cx, |app, window, cx| app.open_selected_match(window, cx));
        assert!(view.read_with(cx, |app, _| app.find.is_none()));
    }
}
