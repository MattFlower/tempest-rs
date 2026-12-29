//! Find and Replace in Files: searches the current worktree off the main
//! thread, previews replacements before writing, supports per-match / per-file
//! / Replace All with confirmation, live dirty-editor buffer updates,
//! app-scoped multi-window synchronization, and Undo. A folder on a host is
//! searched there, through herdr-core; Replace is not offered for one.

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
    MAX_MATCHES_PER_LINE, MAX_PREVIEW_LINE_BYTES, MAX_REPLACE_FILE_BYTES, MatchRangePair, Query,
    ReplaceOptions, ReplaceProgress, ReplacementTemplate, SearchWithSnapshots, SkipReason,
    SkippedFile, apply_replace_in_memory, apply_replace_with_progress, crop_snippet,
    list_replace_backups, replace_backup_retention_rule, undo_replace_batch,
};

use super::AppView;
use super::core::AppCore;
use crate::editor_view::EditorView;
use crate::theme;

const DEBOUNCE: Duration = Duration::from_millis(200);
const WIDTH: f32 = 780.;
const MAX_RENDERED_MATCHES: usize = 120;

/// Unconditionally suspend once and re-enqueue on the current executor so GPUI
/// can pump progress updates and Cancel clicks between buffer mutations.
async fn yield_to_ui_turn() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await;
}

static NEXT_FIND_GENERATION: AtomicU64 = AtomicU64::new(1);
fn next_find_generation() -> u64 {
    NEXT_FIND_GENERATION.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
pub(super) struct ReplaceTestGate {
    pub entered: futures::channel::oneshot::Sender<()>,
    pub release: futures::channel::oneshot::Receiver<()>,
}

#[derive(Clone, Debug)]
pub(super) struct ActiveReplaceLock {
    pub worktree: String,
    pub canon_worktree: Option<PathBuf>,
    pub paths: HashSet<PathBuf>,
}

#[derive(Clone, Debug)]
pub(super) struct BufferUndoEntry {
    pub tab_id: String,
    pub file_path: PathBuf,
    pub canonical_path: PathBuf,
    pub relative_path: String,
    pub before_text: String,
    pub after_text: String,
}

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

struct BoundSearch {
    generation: u64,
    worktree: String,
    query: Query,
    data: SearchWithSnapshots,
}

struct ConfirmReplaceAll {
    generation: u64,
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
    generation: u64,
    confirming: Option<ConfirmReplaceAll>,
    running: Option<RunningReplace>,
    last_report: Option<OperationReport>,
    show_skipped_details: bool,
}

/// Kept by the window across panels.
#[derive(Default)]
pub(super) struct FindSearches {
    /// Searches on a host run one at a time, so typing never fills
    /// herdr-core's slots for running programs there. Waiting for a turn
    /// holds no thread.
    host_turn: Arc<futures::lock::Mutex<()>>,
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
    let s = range.0.saturating_sub(offset).min(trimmed.len());
    let e = range.1.saturating_sub(offset).min(trimmed.len());
    let (snippet, (cs, ce)) = crop_snippet(trimmed, (s, e), MAX_PREVIEW_LINE_BYTES);
    let hl =
        (cs < ce && snippet.is_char_boundary(cs) && snippet.is_char_boundary(ce)).then_some(cs..ce);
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
            if paths_overlap(wt_path, lock_wt)
                || canon_wt
                    .zip(lock.canon_worktree.as_ref())
                    .is_some_and(|(a, b)| paths_overlap(a, b))
            {
                return true;
            }
            let in_lock = |p: &Path| {
                p.starts_with(lock_wt)
                    || lock.canon_worktree.as_ref().is_some_and(|c| p.starts_with(c))
            };
            let in_wt =
                |p: &Path| p.starts_with(wt_path) || canon_wt.is_some_and(|c| p.starts_with(c));
            (!paths.is_empty() && paths.iter().any(|p| lock.paths.contains(p) || in_lock(p)))
                || lock.paths.iter().any(|p| in_wt(p))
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

    pub(super) fn live_editor_abort_checker(&self) -> Arc<dyn Fn(&Path) -> bool + Send + Sync> {
        let registry = self.worktree_guard_registry.clone();
        Arc::new(move |canon: &Path| {
            crate::editor_view::WorktreeGuardRegistry::is_file_dirty(&registry, canon)
        })
    }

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
                hit.then(|| {
                    let handle = self.window_owning_tab(tab_id).map(|w| w.handle).or(fallback)?;
                    Some((handle, editor.clone()))
                })
                .flatten()
            })
            .collect();
        if !to_reload.is_empty() {
            cx.defer(move |cx| {
                for (handle, editor) in to_reload {
                    let _ = handle.update(cx, |_, window, cx| {
                        editor.update(cx, |ed, cx| ed.refresh_after_vcs_change(true, window, cx));
                    });
                }
            });
        }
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
                if self.replace_open && file.skip_reason.is_some() {
                    continue;
                }
                for (line_idx, line) in file.lines.iter().enumerate() {
                    let count = line.submatches.len().max(usize::from(file.skip_reason.is_some()));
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
            if file.skip_reason.is_none() {
                let sel = self.file_selection_counts(fi).0;
                if sel > 0 {
                    matches += sel;
                    files += 1;
                    unsaved += usize::from(file.is_unsaved_buffer);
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
                sel += usize::from(self.is_included(file_idx, li, si));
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
        (bound.generation == self.generation
            && bound.worktree == worktree
            && bound.query == self.current_query(cx))
        .then_some(bound)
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
            expected_sha256: file.sha256.clone(),
            lines,
        })
    }
}

struct BufferEdit {
    tab_ids: Vec<String>,
    file_path: PathBuf,
    canonical_path: PathBuf,
    relative_path: String,
    before_text: String,
    expected_sha256: Option<String>,
    lines: Vec<LineReplaceTarget>,
    after_text: String,
    matches_replaced: usize,
}

fn mutate_buffer_on_window(
    core_weak: &WeakEntity<AppCore>,
    tab_id: &str,
    expected: &str,
    new_text: &str,
    cx: &mut gpui_kit::AsyncApp,
) -> bool {
    let target = core_weak
        .read_with(cx, |core, _| {
            let fallback = core.windows.first().map(|w| w.handle);
            let ed = core.editors.get(tab_id)?.clone();
            let win = core.window_owning_tab(tab_id).map(|w| w.handle).or(fallback)?;
            Some((win, ed))
        })
        .ok()
        .flatten();
    let Some((win, ed)) = target else { return false };
    win.update(cx, |_, window, cx| {
        ed.update(cx, |ed, cx| {
            if ed.ready_text(cx).as_deref() == Some(expected) {
                ed.apply_replaced_text(new_text, window, cx);
                true
            } else {
                false
            }
        })
    })
    .unwrap_or(false)
}

impl AppView {
    fn local_worktree(&self) -> Option<String> {
        self.selected.clone().filter(|p| tempest_core::cloud_worktrees::is_local_path(p))
    }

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
        } else {
            self.open_find_panel(false, window, cx);
        }
    }

    pub(super) fn toggle_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.find {
            if !panel.replace_open {
                panel.replace_open = true;
                panel.rebuild_flat_matches();
                let ri = panel.replace_input.clone();
                ri.update(cx, |i, cx| i.focus(window, cx));
                self.load_latest_replace_undo(cx);
            } else {
                self.close_find_panel();
                self.focus_current_tab(window, cx);
            }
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
        input.update(cx, |i, cx| i.focus(window, cx));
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
        let Some(worktree) = self.local_worktree() else { return };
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
                let rem: Vec<_> = m
                    .files
                    .iter()
                    .filter(|f| !m.restored_paths.contains(&f.relative_path))
                    .collect();
                let record = Arc::new(ReplaceUndoRecord {
                    backup_id: Some(m.id),
                    query_text: m.query_text,
                    replacement: m.replacement,
                    total_matches: m.total_matches,
                    disk_files_count: rem.len(),
                    canonical_paths: rem.iter().map(|f| canon_wt.join(&f.relative_path)).collect(),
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
            panel.input.update(cx, |i, cx| i.set_value(query.to_owned(), window, cx));
        }
        self.find_changed(cx);
    }

    fn find_changed(&mut self, cx: &mut Context<Self>) {
        self.find_changed_with_delay(DEBOUNCE, cx);
    }

    fn find_changed_with_delay(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let worktree = self.selected.clone();
        let host = self.core.read(cx).host.clone();
        let host_turn = self.find_searches.host_turn.clone();
        let Some(panel) = &mut self.find else { return };
        if let Some(prev) = panel.search_cancel.take() {
            prev.store(true, Ordering::Relaxed);
        }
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
        let dirty_buffers = if tempest_core::hosts::is_host_path(&worktree) {
            HashMap::new()
        } else {
            self.core.read(cx).dirty_buffers_in_worktree(cx)
        };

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
            let (cancel_bg, wt_bg, q_bg) =
                (cancel.clone(), PathBuf::from(&worktree), query.clone());
            let found = cx
                .background_executor()
                .spawn(async move {
                    let worktree = wt_bg.to_string_lossy();
                    let Some((machine, there)) = tempest_core::hosts::parse_host_path(&worktree)
                    else {
                        return find_in_files::search_with_snapshots(
                            &wt_bg,
                            &q_bg,
                            &PathResolver::default(),
                            &dirty_buffers,
                            &cancel_bg,
                        );
                    };
                    let Some(host) = host else {
                        return SearchWithSnapshots {
                            result: find_in_files::SearchResult {
                                error: Some("herdr-core (hc) is not running.".into()),
                                ..Default::default()
                            },
                            files: Vec::new(),
                        };
                    };
                    let _turn = host_turn.lock().await;
                    // Typed past while waiting for the one before.
                    if cancel_bg.load(Ordering::Relaxed) {
                        return SearchWithSnapshots::default();
                    }
                    let found = crate::host_fs::HostFs::new(host.client().clone(), machine)
                        .search(there, &q_bg);
                    SearchWithSnapshots::from_matches(found, &worktree)
                })
                .await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_deref() == Some(worktree.as_str())
                    && let Some(panel) = this.find.as_mut().filter(|p| p.generation == generation)
                {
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
            Some((file.file_path.clone(), file.lines.get(item.line_idx)?.line_number))
        });
        match chosen {
            Some((path, line)) => self.open_file(&path, Some(line), None, window, cx),
            None => self.focus_current_tab(window, cx),
        }
        cx.notify();
    }

    fn handle_replace_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.as_ref().is_some_and(|p| p.confirming.is_some()) {
            self.confirm_replace_all(window, cx);
        } else {
            self.request_replace_all_confirm(cx);
        }
    }

    fn request_replace_all_confirm(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = self.local_worktree() else { return };
        let Some(panel) = &mut self.find else { return };
        if panel.running.is_some() {
            return;
        }
        let Some(bound) = panel.bound_matches_live(&worktree, cx) else { return };
        let (truncated, generation) = (bound.data.result.truncated, bound.generation);
        let (selected_matches, selected_files, selected_unsaved) = panel.selected_counts();
        if selected_matches == 0 {
            return;
        }
        let replacement = panel.replace_input.read(cx).value().to_string();
        panel.confirming = Some(ConfirmReplaceAll {
            generation,
            replacement,
            selected_matches,
            selected_files,
            selected_unsaved,
            truncated,
        });
        cx.notify();
    }

    fn confirm_replace_all(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.local_worktree() else { return };
        let Some(panel) = &mut self.find else { return };
        let Some(c) = panel.confirming.take() else { return };
        let live_repl = panel.replace_input.read(cx).value().to_string();
        let (sm, sf, su) = panel.selected_counts();
        let stale =
            panel.bound_matches_live(&worktree, cx).is_none_or(|b| b.generation != c.generation)
                || c.replacement != live_repl
                || (c.selected_matches, c.selected_files, c.selected_unsaved) != (sm, sf, su);
        if stale {
            panel.last_report = Some(OperationReport {
                summary: "Search results or replacement changed; please confirm again.".into(),
                skipped: Vec::new(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        let targets = panel.build_targets_for_selected(&worktree, cx);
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
        let Some(worktree) = self.local_worktree() else { return };
        let target = self.find.as_mut().and_then(|panel| {
            panel.confirming = None;
            let file = panel.bound_matches_live(&worktree, cx)?.data.files.get(file_idx)?.clone();
            file.skip_reason
                .is_none()
                .then(|| panel.build_file_target(file_idx, &file, only_match).map(|t| (file, t)))?
        });
        if let Some(item) = target {
            self.execute_replace(vec![item], cx);
        }
    }

    fn start_running_op(
        &mut self,
        worktree: &str,
        label: &str,
        total_files: usize,
        lock_paths: HashSet<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Option<(u64, Arc<AtomicBool>, futures::channel::mpsc::UnboundedSender<ReplaceProgress>)>
    {
        let Some(lock_id) = self
            .core
            .update(cx, |c, cx| c.try_acquire_replace_lock(worktree.to_owned(), lock_paths, cx))
        else {
            if let Some(panel) = &mut self.find {
                panel.last_report = Some(OperationReport {
                    summary: "Another replace is already running in this worktree.".into(),
                    skipped: Vec::new(),
                    is_error: true,
                });
            }
            cx.notify();
            return None;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(panel) = &mut self.find {
            panel.confirming = None;
            panel.running = Some(RunningReplace {
                op_id: lock_id,
                worktree: worktree.to_owned(),
                label: label.to_owned(),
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
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<ReplaceProgress>();
        let wt = worktree.to_owned();
        cx.spawn(async move |this, cx| {
            let mut last = Instant::now() - Duration::from_secs(1);
            while let Some(progress) = rx.next().await {
                let now = Instant::now();
                if progress.done_files >= progress.total_files
                    || now.duration_since(last) >= Duration::from_millis(40)
                {
                    last = now;
                    let _ = this.update(cx, |this, cx| {
                        if this.selected.as_deref() == Some(wt.as_str())
                            && let Some(r) = this
                                .find
                                .as_mut()
                                .and_then(|p| p.running.as_mut())
                                .filter(|r| r.op_id == lock_id && r.worktree == wt)
                        {
                            r.progress = progress;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
        Some((lock_id, cancel, tx))
    }

    fn execute_replace(
        &mut self,
        targets: Vec<(FileSearchGroup, FileReplaceTarget)>,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self.local_worktree() else { return };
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
        let (mut buffer_work, mut disk_targets, mut early_skipped) =
            (Vec::new(), Vec::new(), Vec::new());
        let (abort_checker, backup_dir) = {
            let core = self.core.read(cx);
            for (group, target) in targets {
                let lookup = group.canonical_path.as_deref().unwrap_or(target.file_path.as_path());
                let dirty: Vec<_> = core
                    .find_editors_for_path(lookup, cx)
                    .into_iter()
                    .filter(|(_, ed)| ed.read(cx).is_dirty())
                    .collect();
                if group.is_unsaved_buffer || !dirty.is_empty() {
                    let first = dirty.first().and_then(|(_, ed)| ed.read(cx).ready_text(cx));
                    let diverge = first.as_ref().is_some_and(|t| {
                        dirty
                            .iter()
                            .skip(1)
                            .any(|(_, e)| e.read(cx).ready_text(cx).as_deref() != Some(t))
                    });
                    let Some(before_text) = first.filter(|_| !diverge) else {
                        early_skipped.push(SkippedFile {
                            file_path: target.file_path,
                            relative_path: group.relative_path,
                            reason: if dirty.is_empty() {
                                SkipReason::FileChangedSinceSearch
                            } else {
                                SkipReason::OpenEditorUnsaved
                            },
                        });
                        continue;
                    };
                    buffer_work.push(BufferEdit {
                        tab_ids: dirty.into_iter().map(|(id, _)| id).collect(),
                        canonical_path: group
                            .canonical_path
                            .unwrap_or_else(|| target.file_path.clone()),
                        file_path: target.file_path,
                        relative_path: group.relative_path,
                        before_text,
                        expected_sha256: target.expected_sha256,
                        lines: target.lines,
                        after_text: String::new(),
                        matches_replaced: 0,
                    });
                } else {
                    disk_targets.push(target);
                }
            }
            (core.live_editor_abort_checker(), core.paths.replace_backups_dir())
        };
        let total_files = disk_targets.len() + buffer_work.len();
        let disk_count = disk_targets.len();
        let Some((lock_id, cancel, tx)) =
            self.start_running_op(&worktree, "Replacing", total_files, lock_paths, cx)
        else {
            return;
        };

        let initiator = cx.entity().downgrade();
        #[cfg(test)]
        let test_gate = self.core.update(cx, |c, _| c.replace_test_gate.take());
        self.core.update(cx, |_, cx| {
            cx.spawn(async move |core_weak, cx| {
                let (wt_bg, q_bg, r_bg, c_bg) =
                    (PathBuf::from(&worktree), query.clone(), replacement.clone(), cancel.clone());
                let tx_bg = tx.clone();
                let (disk_summary, buffer_prepared, mut buffer_skipped, mut buf_cancelled) = cx
                    .background_executor()
                    .spawn(async move {
                        let (mut prepared, mut skipped, mut cancelled) =
                            (Vec::new(), early_skipped, false);
                        for mut item in buffer_work {
                            if c_bg.load(Ordering::Relaxed) {
                                cancelled = true;
                                break;
                            }
                            match apply_replace_in_memory(
                                &item.before_text,
                                &q_bg,
                                &r_bg,
                                &item.lines,
                                item.expected_sha256.as_deref(),
                            ) {
                                Ok((after, count)) if count > 0 => {
                                    item.after_text = after;
                                    item.matches_replaced = count;
                                    prepared.push(item);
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
                        let summary = if disk_targets.is_empty() {
                            Default::default()
                        } else {
                            let opts = ReplaceOptions {
                                worktree: &wt_bg,
                                query: &q_bg,
                                replacement: &r_bg,
                                backup_dir: Some(&backup_dir),
                                cancel: Some(&c_bg),
                                should_abort_for_editor: Some(abort_checker.as_ref()),
                                max_file_bytes: MAX_REPLACE_FILE_BYTES,
                            };
                            apply_replace_with_progress(&disk_targets, &opts, &mut |p| {
                                let _ = tx_bg.unbounded_send(ReplaceProgress {
                                    done_files: p.done_files,
                                    total_files,
                                    current_file: p.current_file,
                                });
                            })
                        };
                        (summary, prepared, skipped, cancelled)
                    })
                    .await;

                let (mut buffer_undos, mut buffer_matches) = (Vec::new(), 0usize);
                let buf_len = buffer_prepared.len();
                for (idx, edit) in buffer_prepared.into_iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        buf_cancelled = true;
                        break;
                    }
                    let _ = tx.unbounded_send(ReplaceProgress {
                        done_files: disk_count + idx,
                        total_files,
                        current_file: edit.relative_path.clone(),
                    });
                    let all_match = core_weak
                        .read_with(cx, |core, cx| {
                            edit.tab_ids.iter().all(|id| {
                                core.editors
                                    .get(id)
                                    .and_then(|e| e.read(cx).ready_text(cx))
                                    .as_deref()
                                    == Some(edit.before_text.as_str())
                            })
                        })
                        .unwrap_or(false);
                    let mut applied = Vec::new();
                    if all_match {
                        for tab_id in edit.tab_ids {
                            if mutate_buffer_on_window(
                                &core_weak,
                                &tab_id,
                                &edit.before_text,
                                &edit.after_text,
                                cx,
                            ) {
                                applied.push(BufferUndoEntry {
                                    tab_id,
                                    file_path: edit.file_path.clone(),
                                    canonical_path: edit.canonical_path.clone(),
                                    relative_path: edit.relative_path.clone(),
                                    before_text: edit.before_text.clone(),
                                    after_text: edit.after_text.clone(),
                                });
                            }
                        }
                    }
                    if applied.is_empty() {
                        buffer_skipped.push(SkippedFile {
                            file_path: edit.file_path,
                            relative_path: edit.relative_path,
                            reason: SkipReason::FileChangedSinceSearch,
                        });
                    } else {
                        buffer_matches += edit.matches_replaced;
                        buffer_undos.extend(applied);
                    }
                    if idx + 1 < buf_len {
                        // Unconditionally yield a UI turn between buffers so progress
                        // updates and Cancel clicks run before the next mutation.
                        yield_to_ui_turn().await;
                    }
                }
                let was_cancelled = disk_summary.cancelled || buf_cancelled;
                if !was_cancelled {
                    let _ = tx.unbounded_send(ReplaceProgress {
                        done_files: total_files,
                        total_files,
                        current_file: String::new(),
                    });
                }
                drop(tx);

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
                let report = build_replace_report(
                    disk_summary.error,
                    disk_summary.total_matches_replaced + buffer_matches,
                    disk_summary.replaced_files.len(),
                    buffer_undos.len(),
                    skipped,
                    was_cancelled,
                );
                finish_op_on_initiator(&initiator, &worktree, lock_id, report, false, cx);
            })
            .detach();
        });
    }

    fn undo_last_replace(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.local_worktree() else { return };
        if self.find.as_ref().is_some_and(|p| p.running.is_some()) {
            return;
        }
        let Some(record) = self.core.read(cx).replace_undos.get(&worktree).cloned() else { return };
        let total_files = record.file_count();
        let disk_count = record.disk_files_count;
        let Some((lock_id, cancel, tx)) = self.start_running_op(
            &worktree,
            "Undoing",
            total_files,
            record.canonical_paths.clone(),
            cx,
        ) else {
            return;
        };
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
        let initiator = cx.entity().downgrade();

        self.core.update(cx, |_, cx| {
            cx.spawn(async move |core_weak, cx| {
                let (wt_bg, c_bg) = (PathBuf::from(&worktree), cancel.clone());
                let tx_bg = tx.clone();
                let disk_undo = if let Some(batch_id) = record.backup_id.clone() {
                    cx.background_executor()
                        .spawn(async move {
                            #[cfg(test)]
                            if let Some(gate) = test_gate {
                                let _ = gate.entered.send(());
                                let _ = gate.release.await;
                            }
                            undo_replace_batch(
                                &backup_dir,
                                &batch_id,
                                &wt_bg,
                                &dirty_paths,
                                Some(abort_checker.as_ref()),
                                Some(&c_bg),
                                &mut |p| {
                                    let _ = tx_bg.unbounded_send(ReplaceProgress {
                                        done_files: p.done_files,
                                        total_files,
                                        current_file: p.current_file,
                                    });
                                },
                            )
                        })
                        .await
                } else {
                    #[cfg(test)]
                    if let Some(gate) = test_gate {
                        let _ = gate.entered.send(());
                        let _ = gate.release.await;
                    }
                    Default::default()
                };

                let (mut restored_bufs, mut buf_skipped, mut rem_bufs, mut buf_cancelled) =
                    (0, Vec::new(), Vec::new(), false);
                let undo_buf_len = record.buffer_undos.len();
                for (idx, entry) in record.buffer_undos.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        buf_cancelled = true;
                        rem_bufs.push(entry.clone());
                    } else {
                        let _ = tx.unbounded_send(ReplaceProgress {
                            done_files: disk_count + idx,
                            total_files,
                            current_file: entry.relative_path.clone(),
                        });
                        if mutate_buffer_on_window(
                            &core_weak,
                            &entry.tab_id,
                            &entry.after_text,
                            &entry.before_text,
                            cx,
                        ) {
                            restored_bufs += 1;
                        } else {
                            buf_skipped.push(SkippedFile {
                                file_path: entry.file_path.clone(),
                                relative_path: entry.relative_path.clone(),
                                reason: SkipReason::ChangedSinceReplace,
                            });
                            rem_bufs.push(entry.clone());
                        }
                        if idx + 1 < undo_buf_len {
                            yield_to_ui_turn().await;
                        }
                    }
                }
                let was_cancelled = disk_undo.cancelled || buf_cancelled;
                if !was_cancelled {
                    let _ = tx.unbounded_send(ReplaceProgress {
                        done_files: total_files,
                        total_files,
                        current_file: String::new(),
                    });
                }
                drop(tx);

                let _ = core_weak.update(cx, |core, cx| {
                    let restored: HashSet<PathBuf> =
                        disk_undo.restored_files.iter().cloned().collect();
                    core.reload_editors_for_replaced_files(restored, cx);
                    core.refresh_file_tree_after_replace(&worktree, cx);
                    let keep_disk_retry = record.backup_id.is_some()
                        && (disk_undo.error.is_some() || disk_undo.remaining_disk_files > 0);
                    if !keep_disk_retry && rem_bufs.is_empty() {
                        core.replace_undos.remove(&worktree);
                    } else {
                        let mut rem_paths: HashSet<PathBuf> =
                            rem_bufs.iter().map(|b| b.canonical_path.clone()).collect();
                        if keep_disk_retry {
                            let orig_buf_paths: HashSet<&PathBuf> =
                                record.buffer_undos.iter().map(|b| &b.canonical_path).collect();
                            for p in &record.canonical_paths {
                                if !disk_undo.restored_files.contains(p)
                                    && !orig_buf_paths.contains(p)
                                {
                                    rem_paths.insert(p.clone());
                                }
                            }
                            for s in &disk_undo.skipped_files {
                                // `undo_replace_batch` already populates `file_path` as
                                // `canon_wt.join(relative_path)` on the background thread.
                                rem_paths.insert(s.file_path.clone());
                            }
                        }
                        let backup_id = keep_disk_retry.then(|| record.backup_id.clone()).flatten();
                        let remaining_disk = if disk_undo.error.is_some() {
                            record
                                .disk_files_count
                                .saturating_sub(disk_undo.restored_files.len())
                                .max(usize::from(backup_id.is_some()))
                        } else {
                            disk_undo.remaining_disk_files
                        };
                        core.replace_undos.insert(
                            worktree.clone(),
                            Arc::new(ReplaceUndoRecord {
                                backup_id,
                                query_text: record.query_text.clone(),
                                replacement: record.replacement.clone(),
                                total_matches: record.total_matches,
                                disk_files_count: remaining_disk,
                                canonical_paths: rem_paths,
                                buffer_undos: rem_bufs,
                            }),
                        );
                    }
                    core.release_replace_lock(lock_id, cx);
                });

                let mut skipped = disk_undo.skipped_files;
                skipped.extend(buf_skipped);
                let report = build_undo_report(
                    disk_undo.error,
                    disk_undo.restored_files.len() + restored_bufs,
                    skipped,
                    was_cancelled,
                );
                finish_op_on_initiator(&initiator, &worktree, lock_id, report, true, cx);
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
                target.update(cx, |i, cx| i.focus(window, cx));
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

fn finish_op_on_initiator(
    initiator: &WeakEntity<AppView>,
    worktree: &str,
    lock_id: u64,
    report: OperationReport,
    reload_undo: bool,
    cx: &mut gpui_kit::AsyncApp,
) {
    let _ = initiator.update(cx, |this, cx| {
        if this.selected.as_deref() == Some(worktree)
            && let Some(panel) = &mut this.find
            && panel.running.as_ref().is_none_or(|r| r.op_id == lock_id)
        {
            panel.running = None;
            panel.last_report = Some(report);
            if reload_undo {
                this.load_latest_replace_undo(cx);
            }
            this.find_changed_with_delay(Duration::ZERO, cx);
            cx.notify();
        }
    });
}

fn hbox() -> gpui_kit::Div {
    div().flex().items_center()
}

fn bar_strip() -> gpui_kit::Div {
    div().px_3().py_1p5().bg(theme::mantle()).border_t_1().border_color(theme::surface1())
}

fn text_el(size: f32, color: gpui_kit::Hsla, text: impl Into<SharedString>) -> gpui_kit::Div {
    div().text_size(px(size)).text_color(color).child(text.into())
}

fn ghost_btn(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Button {
    Button::new(id.into()).ghost().xsmall().label(label.into())
}

fn preview_code_row(
    sign: &'static str,
    sign_color: gpui_kit::Hsla,
    text_color: gpui_kit::Hsla,
    content: StyledText,
) -> gpui_kit::Div {
    hbox()
        .gap_1()
        .font_family(tempest_ui::theme::mono_font())
        .text_size(px(11.5))
        .text_color(text_color)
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
        let toggle_btn = |id, label, tip, on| {
            let b = Button::new(id).xsmall().label(label).tooltip(tip);
            if on { b.primary() } else { b.ghost() }
        };
        let icon = if panel.replace_open { IconName::ChevronDown } else { IconName::ChevronRight };
        let tip = if panel.replace_open { "Hide Replace" } else { "Show Replace" };
        let toggle_replace =
            Button::new("find-toggle-replace").ghost().xsmall().icon(icon).tooltip(tip).on_click(
                cx.listener(|this, _, window, cx| {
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
                }),
            );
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
        // Replace writes files here: not offered for a folder on a host.
        let on_host = tempest_core::hosts::is_host_path(&worktree);
        let search_row = hbox()
            .px_2()
            .py_1p5()
            .gap_1()
            .when(!on_host, |row| row.child(toggle_replace))
            .child(div().flex_1().child(Input::new(&panel.input).appearance(false)))
            .child(case_btn)
            .child(regex_btn)
            .child(close_btn);

        let replace_row = panel.replace_open.then(|| {
            let can_replace = sel_matches > 0
                && panel.running.is_none()
                && !worktree_busy
                && panel.bound_matches_live(&worktree, cx).is_some();
            let rtip = if worktree_busy && panel.running.is_none() {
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
                .tooltip(rtip)
                .disabled(!can_replace)
                .on_click(cx.listener(|this, _, _, cx| this.request_replace_all_confirm(cx)));
            hbox()
                .px_2()
                .pb_1p5()
                .pl(px(30.))
                .gap_1p5()
                .child(div().flex_1().child(Input::new(&panel.replace_input).appearance(false)))
                .when(panel.is_regex, |r| r.child(text_el(11., theme::overlay(), "$1 / ${name}")))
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
                let cancel = ghost_btn("find-cancel-confirm", "Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some(p) = &mut this.find {
                            p.confirming = None;
                        }
                        cx.notify();
                    },
                ));
                let ok_lbl = format!("Replace {}", plural(c.selected_matches, "match", "matches"));
                let ok =
                    Button::new("find-confirm-replace").primary().xsmall().label(ok_lbl).on_click(
                        cx.listener(|this, _, window, cx| this.confirm_replace_all(window, cx)),
                    );
                bar_strip()
                    .py_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(text_el(12., theme::text(), prompt).flex_1())
                    .child(hbox().gap_1().child(cancel).child(ok))
            });

        let progress_bar = panel.running.as_ref().map(|r| {
            let flag = r.cancel.clone();
            let text = if r.progress.current_file.is_empty() {
                format!("{} {}/{} files…", r.label, r.progress.done_files, r.progress.total_files)
            } else {
                format!(
                    "{} {}/{} — {}",
                    r.label, r.progress.done_files, r.progress.total_files, r.progress.current_file
                )
            };
            let cancel = ghost_btn("find-cancel-running", "Cancel").on_click(cx.listener(
                move |_, _, _, cx| {
                    flag.store(true, Ordering::Relaxed);
                    cx.notify();
                },
            ));
            bar_strip()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(text_el(12., theme::subtext(), text).flex_1().truncate())
                .child(cancel)
        });

        let status_bar =
            self.render_status_bar_for_find(panel, undo_record.as_deref(), worktree_busy, cx);
        let list = self.render_find_results(panel, &worktree, &replacement, worktree_busy, cx);
        let footer = (panel.replace_open && !panel.flat_matches.is_empty()).then(|| {
            let sel_txt = format!(
                "Selected: {} in {}",
                plural(sel_matches, "match", "matches"),
                plural(sel_files, "file", "files"),
            );
            let all = ghost_btn("find-select-all", "Select All").on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(p) = &mut this.find {
                        p.select_all();
                    }
                    cx.notify();
                },
            ));
            let none = ghost_btn("find-deselect-all", "Deselect All").on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(p) = &mut this.find {
                        p.deselect_all();
                    }
                    cx.notify();
                },
            ));
            hbox()
                .px_3()
                .py_1p5()
                .border_t_1()
                .border_color(theme::surface1())
                .justify_between()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(sel_txt)
                .child(hbox().gap_1().child(all).child(none))
        });

        let body = div()
            .w(px(WIDTH))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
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
        let mut top = hbox().justify_between().gap_2();
        if let Some(report) = &panel.last_report {
            let color = if report.is_error { theme::red() } else { theme::text() };
            let mut left =
                hbox().flex_1().gap_2().child(text_el(12., color, report.summary.clone()));
            if !report.skipped.is_empty() {
                let lbl = if panel.show_skipped_details { "Hide skipped" } else { "Show skipped" };
                left = left.child(ghost_btn("find-toggle-skipped", lbl).on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some(p) = &mut this.find {
                            p.show_skipped_details = !p.show_skipped_details;
                        }
                        cx.notify();
                    },
                )));
            }
            top = top.child(left);
        } else if let Some(rec) = undo_record {
            let msg = format!(
                "Last replace: {} in {}. {}",
                plural(rec.total_matches, "match", "matches"),
                plural(rec.file_count(), "file", "files"),
                replace_backup_retention_rule()
            );
            top = top.child(text_el(11., theme::overlay(), msg).flex_1());
        }
        if let Some(rec) = undo_record {
            let tip = format!(
                "Restore {} from replacing \"{}\" with \"{}\". {}",
                plural(rec.file_count(), "file", "files"),
                rec.query_text,
                rec.replacement,
                replace_backup_retention_rule()
            );
            let undo = Button::new("find-undo-replace")
                .outline()
                .xsmall()
                .icon(IconName::Undo2)
                .label("Undo")
                .tooltip(tip)
                .disabled(panel.running.is_some() || worktree_busy)
                .on_click(cx.listener(|this, _, window, cx| this.undo_last_replace(window, cx)));
            top = top.child(undo);
        }
        bar = bar.child(top);
        if panel.last_report.is_some() && undo_record.is_some() {
            bar = bar.child(text_el(11., theme::overlay(), replace_backup_retention_rule()));
        }
        if panel.show_skipped_details
            && let Some(report) = &panel.last_report
            && !report.skipped.is_empty()
        {
            let mut list = div()
                .id("find-skipped-list")
                .max_h(px(100.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_0p5()
                .pt_1();
            for s in &report.skipped {
                list = list.child(text_el(
                    11.,
                    theme::yellow(),
                    format!("{} — {}", s.relative_path, s.reason),
                ));
            }
            bar = bar.child(list);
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
        let status_line = |text: String| text_el(12., theme::overlay(), text).px_3().py_2();
        let found = match &panel.search {
            None if panel.searching => return list.child(status_line("Searching…".into())),
            None => return list,
            Some(b) if b.data.result.error.is_some() => {
                let err = b.data.result.error.clone().unwrap_or_default();
                return list.child(text_el(12., theme::red(), err).px_3().py_2());
            }
            Some(b) if b.data.files.is_empty() => {
                let msg = if b.data.result.truncated {
                    "Some matching lines were too long to inspect; narrow the search."
                } else {
                    "No results"
                };
                return list.child(status_line(msg.into()));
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

        let template = panel
            .replace_open
            .then(|| {
                panel.compiled.as_ref().map(|compiled| compiled.parse_replacement(replacement))
            })
            .flatten();
        let mut line_previews: HashMap<(usize, usize), (String, Vec<MatchRangePair>)> =
            HashMap::new();
        if let (Some(compiled), Some(tmpl)) = (panel.compiled.as_ref(), template.as_ref()) {
            for (&fi, items) in &visible {
                let file = &found.files[fi];
                if file.skip_reason.is_some() {
                    continue;
                }
                for &(_, item) in items {
                    let line = &file.lines[item.line_idx];
                    if line.line_truncated {
                        continue;
                    }
                    line_previews.entry((fi, item.line_idx)).or_insert_with(|| {
                        let sel: Vec<_> = (0..line.submatches.len())
                            .filter(|&s| panel.is_included(fi, item.line_idx, s))
                            .collect();
                        compiled.preview_line_all(&line.line_text, &sel, tmpl, MAX_MATCHES_PER_LINE)
                    });
                }
            }
        }

        for (file_idx, file) in found.files.iter().enumerate() {
            if let Some(reason) = &file.skip_reason
                && panel.replace_open
            {
                let row = hbox()
                    .mx_1()
                    .px_3()
                    .py_1()
                    .justify_between()
                    .child(text_el(12., theme::overlay(), file.relative_path.clone()))
                    .child(text_el(11., theme::yellow(), format!("Skipped: {reason}")));
                list = list.child(row);
                continue;
            }
            let Some(items) = visible.get(&file_idx) else { continue };
            if panel.replace_open {
                list =
                    list.child(self.render_file_header(panel, file_idx, file, worktree_busy, cx));
            }
            for &(flat_idx, item) in items {
                list = list.child(self.render_match_row(
                    panel,
                    file,
                    flat_idx,
                    item,
                    worktree,
                    line_previews.get(&(file_idx, item.line_idx)),
                    template.as_ref(),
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
        let count_text =
            if file.hit_file_limit { format!("{sel}/{total}+") } else { format!("{sel}/{total}") };
        let check = Checkbox::new(SharedString::from(format!("find-file-check-{file_idx}")))
            .small()
            .checked(sel == total && total > 0)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(p) = &mut this.find {
                    p.toggle_file(file_idx);
                }
                cx.notify();
            }));
        let left = hbox()
            .flex_1()
            .min_w_0()
            .gap_2()
            .child(check)
            .child(
                text_el(12., theme::text(), file.relative_path.clone())
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(text_el(11., theme::overlay(), count_text).flex_none())
            .when(file.is_unsaved_buffer, |row| {
                row.child(
                    text_el(10., theme::yellow(), "unsaved")
                        .flex_none()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme::surface1()),
                )
            });
        let btn = ghost_btn(format!("find-replace-file-{file_idx}"), "Replace File")
            .disabled(!can_replace)
            .on_click(cx.listener(move |this, _, _, cx| this.replace_single(file_idx, None, cx)));
        hbox()
            .id(SharedString::from(format!("find-file-{file_idx}")))
            .mx_1()
            .mt_1()
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(theme::mantle())
            .justify_between()
            .gap_2()
            .child(left)
            .child(btn)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_match_row(
        &self,
        panel: &FindPanel,
        file: &FileSearchGroup,
        flat_idx: usize,
        item: FlatMatch,
        worktree: &str,
        cached_preview: Option<&(String, Vec<MatchRangePair>)>,
        template: Option<&ReplacementTemplate<'_>>,
        worktree_busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let line = &file.lines[item.line_idx];
        let (path, line_no) = (file.file_path.clone(), line.line_number);
        let is_selected = flat_idx == panel.selected;
        let style = |c| HighlightStyle {
            color: Some(c),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };

        if !panel.replace_open {
            let (trimmed, hl) = if let Some(occ) = line.occurrences.get(item.submatch_idx) {
                crop_and_trim(&occ.snippet, occ.match_range)
            } else {
                let range = if line.line_truncated {
                    (0, 0)
                } else {
                    line.submatches.get(item.submatch_idx).copied().unwrap_or((0, 0))
                };
                crop_and_trim(&line.line_text, range)
            };
            let loc = format!("{}:{}", shown_path(worktree, &file.file_path), line.line_number);
            return hbox()
                .id(SharedString::from(format!("find-{flat_idx}")))
                .mx_1()
                .px_3()
                .py_1()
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
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .font_family(tempest_ui::theme::mono_font())
                        .child(highlighted_line(trimmed, hl, style(theme::blue()))),
                );
        }

        let included = panel.is_included(item.file_idx, item.line_idx, item.submatch_idx);
        let (before_el, after_el) = if line.line_truncated {
            if let Some(occ) = line.occurrences.get(item.submatch_idx) {
                let (bt, bh) = crop_and_trim(&occ.snippet, occ.match_range);
                let after = panel.compiled.as_ref().zip(template).and_then(|(c, t)| {
                    c.preview_occurrence_in_line(
                        line,
                        item.submatch_idx,
                        |si| panel.is_included(item.file_idx, item.line_idx, si),
                        t,
                    )
                });
                match after {
                    Some((after_str, ar)) => {
                        let (at, ah) = crop_and_trim(&after_str, ar);
                        (
                            highlighted_line(bt, bh, style(theme::red())),
                            highlighted_line(
                                at,
                                included.then_some(ah).flatten(),
                                style(theme::green()),
                            ),
                        )
                    }
                    None => (
                        highlighted_line(bt, bh, style(theme::red())),
                        StyledText::new("Preview unavailable (capture limit reached)"),
                    ),
                }
            } else {
                (StyledText::new("Preview unavailable"), StyledText::new("Preview unavailable"))
            }
        } else if let Some((after_str, (br, ar))) =
            cached_preview.and_then(|(s, rs)| rs.get(item.submatch_idx).map(|r| (s, *r)))
        {
            let ((bt, bh), (at, ah)) =
                (crop_and_trim(&line.line_text, br), crop_and_trim(after_str, ar));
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
        let btn = ghost_btn(format!("find-replace-one-{flat_idx}"), "Replace")
            .disabled(!can_replace)
            .on_click(
                cx.listener(move |this, _, _, cx| this.replace_single(fi, Some((li, si)), cx)),
            );
        div()
            .id(SharedString::from(format!("find-{flat_idx}")))
            .mx_1()
            .px_2()
            .py_1()
            .flex()
            .items_start()
            .gap_2()
            .rounded_md()
            .when(is_selected, |r| r.bg(theme::surface1()))
            .hover(|s| s.bg(theme::surface1()))
            .child(div().pt_0p5().child(check))
            .child(
                text_el(11., theme::overlay(), format!(":{}", line.line_number))
                    .w(px(40.))
                    .flex_none()
                    .pt_0p5(),
            )
            .child(open_col)
            .child(btn)
    }
}

fn build_op_report(
    error: Option<String>,
    headline: String,
    skipped: Vec<SkippedFile>,
    cancelled: bool,
    is_error: bool,
) -> OperationReport {
    if let Some(err) = error {
        return OperationReport { summary: err, skipped, is_error: true };
    }
    let mut parts = vec![headline];
    if !skipped.is_empty() {
        parts.push(format!("{} skipped", plural(skipped.len(), "file", "files")));
    }
    if cancelled {
        parts.push("cancelled".into());
    }
    OperationReport { summary: format!("{}.", parts.join("; ")), skipped, is_error }
}

fn build_replace_report(
    error: Option<String>,
    total_matches: usize,
    disk_count: usize,
    buf_count: usize,
    skipped: Vec<SkippedFile>,
    cancelled: bool,
) -> OperationReport {
    let headline = if total_matches > 0 {
        let mut s = format!(
            "Replaced {} in {}",
            plural(total_matches, "match", "matches"),
            plural(disk_count + buf_count, "file", "files"),
        );
        if buf_count > 0 {
            s.push_str(&format!(
                " ({} in open unsaved editor — save to write to disk)",
                plural(buf_count, "file", "files")
            ));
        }
        s
    } else {
        "No files were changed".into()
    };
    build_op_report(error, headline, skipped, cancelled, total_matches == 0 && !cancelled)
}

fn build_undo_report(
    error: Option<String>,
    total_restored: usize,
    skipped: Vec<SkippedFile>,
    cancelled: bool,
) -> OperationReport {
    let headline = if total_restored > 0 {
        format!("Undid replace in {}", plural(total_restored, "file", "files"))
    } else {
        "No files were restored".into()
    };
    build_op_report(error, headline, skipped, cancelled, total_restored == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use gpui_kit::{TestAppContext, VisualTestContext};
    use tempest_core::config::PathResolver;

    fn start_replace(
        v: &Entity<AppView>,
        cx: &mut VisualTestContext,
        find: &str,
        repl: &str,
        n: usize,
    ) {
        v.update_in(cx, |app, w, cx| {
            if app.find.is_none() {
                app.run_command("replace-in-files", w, cx);
            }
            let p = app.find.as_ref().unwrap();
            p.input.update(cx, |i, cx| i.set_value(find.to_owned(), w, cx));
            p.replace_input.update(cx, |i, cx| i.set_value(repl.to_owned(), w, cx));
            app.find_changed_with_delay(Duration::ZERO, cx);
        });
        eventually(cx, "search results", |cx| {
            v.read_with(cx, |app, _| {
                app.find
                    .as_ref()
                    .and_then(|p| p.search.as_ref())
                    .is_some_and(|s| s.data.files.len() == n)
            })
        });
    }

    fn confirm_and_wait(v: &Entity<AppView>, cx: &mut VisualTestContext) {
        v.update_in(cx, |app, w, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(w, cx);
        });
        wait_idle(v, cx);
    }

    fn wait_idle(v: &Entity<AppView>, cx: &mut VisualTestContext) {
        eventually(cx, "op idle", |cx| {
            v.read_with(cx, |app, _| {
                app.find.as_ref().is_some_and(|p| p.running.is_none() && p.last_report.is_some())
            })
        });
    }

    fn open_ed(
        v: &Entity<AppView>,
        cx: &mut VisualTestContext,
        path: &Path,
        count: usize,
    ) -> Entity<EditorView> {
        v.update_in(cx, |app, w, cx| {
            app.open_file(
                &path.to_string_lossy(),
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                w,
                cx,
            );
        });
        eventually(cx, "editors ready", |cx| {
            v.read_with(cx, |app, cx| {
                let c = app.core.read(cx);
                c.editors.len() == count && c.editors.values().all(|e| e.read(cx).is_ready())
            })
        });
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        v.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .editors
                .values()
                .find(|e| e.read(cx).path().ends_with(&name))
                .unwrap()
                .clone()
        })
    }

    fn file_idx(app: &AppView, suffix: &str) -> usize {
        app.find
            .as_ref()
            .unwrap()
            .search
            .as_ref()
            .unwrap()
            .data
            .files
            .iter()
            .position(|f| f.relative_path.ends_with(suffix))
            .unwrap()
    }

    fn install_gate(
        core: &Entity<AppCore>,
        cx: &mut VisualTestContext,
    ) -> (futures::channel::oneshot::Receiver<()>, futures::channel::oneshot::Sender<()>) {
        let ((etx, erx), (rtx, rrx)) =
            (futures::channel::oneshot::channel(), futures::channel::oneshot::channel());
        core.update(cx, |c, _| {
            c.replace_test_gate = Some(ReplaceTestGate { entered: etx, release: rrx })
        });
        (erx, rtx)
    }

    #[test]
    fn result_paths_are_shown_relative_to_the_worktree() {
        assert_eq!(shown_path("/ws/app", "/ws/app/src/main.rs"), "src/main.rs");
        assert_eq!(shown_path("/ws/app/", "/ws/app/src/main.rs"), "src/main.rs");
        assert_eq!(shown_path("/ws/app", "/elsewhere/x.rs"), "/elsewhere/x.rs");
    }

    #[gpui_kit::test]
    fn replace_all_exclusions_confirm_single_undo_and_plain_find(cx: &mut TestAppContext) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let (a, b, c) =
            (scratch.repo.join("a.txt"), scratch.repo.join("b.txt"), scratch.repo.join("c.txt"));
        std::fs::write(&a, "alpha + alpha\nkeep\n").unwrap();
        std::fs::write(&b, "alpha line\n").unwrap();
        std::fs::write(&c, "alpha skipped\n").unwrap();

        start_replace(&view, cx, "alpha", "omega", 3);
        view.update(cx, |app, cx| {
            let (ai, ci) = (file_idx(app, "a.txt"), file_idx(app, "c.txt"));
            let p = app.find.as_mut().unwrap();
            assert_eq!(p.selected_counts(), (4, 3, 0));
            p.toggle_match(ai, 0, 1);
            p.toggle_file(ci);
            assert_eq!(p.selected_counts(), (2, 2, 0));
            app.request_replace_all_confirm(cx);
            assert!(app.find.as_ref().unwrap().confirming.is_some());
        });
        view.update_in(cx, |app, w, cx| {
            app.find.as_ref().unwrap().input.update(cx, |i, cx| i.set_value("alpha2", w, cx));
            app.find_changed(cx);
            let p = app.find.as_ref().unwrap();
            assert!(p.search.is_none() && p.confirming.is_none());
        });

        start_replace(&view, cx, "alpha", "omega", 3);
        view.update(cx, |app, _| {
            let (ai, ci) = (file_idx(app, "a.txt"), file_idx(app, "c.txt"));
            app.find.as_mut().unwrap().toggle_match(ai, 0, 1);
            app.find.as_mut().unwrap().toggle_file(ci);
        });
        confirm_and_wait(&view, cx);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "omega + alpha\nkeep\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "omega line\n");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "alpha skipped\n");

        // Undo refuses externally modified `b`, restores `a`.
        std::fs::write(&b, "manual edit\n").unwrap();
        view.update_in(cx, |app, w, cx| app.undo_last_replace(w, cx));
        eventually(cx, "undo done", |cx| {
            view.read_with(cx, |app, _| {
                app.find
                    .as_ref()
                    .and_then(|p| p.last_report.as_ref())
                    .is_some_and(|r| r.summary.contains("Undid"))
            })
        });
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha + alpha\nkeep\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "manual edit\n");

        // Single-match and single-file replace.
        start_replace(&view, cx, "alpha", "beta", 2);
        view.update(cx, |app, cx| {
            let i = file_idx(app, "a.txt");
            app.replace_single(i, Some((0, 0)), cx);
        });
        eventually(cx, "one match", |_| {
            std::fs::read_to_string(&a).ok().as_deref() == Some("beta + alpha\nkeep\n")
        });
        wait_idle(&view, cx);
        start_replace(&view, cx, "alpha", "beta", 2);
        view.update(cx, |app, cx| {
            let i = file_idx(app, "c.txt");
            app.replace_single(i, None, cx);
        });
        eventually(cx, "one file", |_| {
            std::fs::read_to_string(&c).ok().as_deref() == Some("beta skipped\n")
        });

        // Plain Find keeps and opens non-UTF-8 skipped file.
        std::fs::write(scratch.repo.join("latin1.txt"), b"findable_tok\ncaf\xE9\n").unwrap();
        view.update_in(cx, |app, w, cx| {
            app.close_find_panel();
            app.toggle_find(w, cx);
            app.find.as_ref().unwrap().input.update(cx, |i, cx| i.set_value("findable_tok", w, cx));
            app.find_changed_with_delay(Duration::ZERO, cx);
        });
        eventually(cx, "plain Find hit", |cx| {
            view.read_with(cx, |app, _| {
                app.find
                    .as_ref()
                    .is_some_and(|p| !p.replace_open && !p.searching && p.flat_matches.len() == 1)
            })
        });
        view.update_in(cx, |app, w, cx| app.open_selected_match(w, cx));
        assert!(view.read_with(cx, |app, _| app.find.is_none()));
    }

    #[gpui_kit::test]
    fn dirty_editor_buffer_undo_clean_reload_and_partial_undo_retry(cx: &mut TestAppContext) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, view, cx) = app_on_repo(cx);
        let (dirty_f, clean_f) = (scratch.repo.join("dirty.txt"), scratch.repo.join("clean.txt"));
        std::fs::write(&dirty_f, "disk orig\n").unwrap();
        std::fs::write(&clean_f, "token clean\n").unwrap();
        let dirty_ed = open_ed(&view, cx, &dirty_f, 1);
        let clean_ed = open_ed(&view, cx, &clean_f, 2);
        dirty_ed.update_in(cx, |ed, w, cx| ed.set_text_for_test("token unsaved\n", w, cx));

        start_replace(&view, cx, "token", "VAL", 2);
        confirm_and_wait(&view, cx);
        eventually(cx, "clean reloads & dirty updates", |cx| {
            dirty_ed.read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("VAL unsaved\n"))
                && clean_ed
                    .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("VAL clean\n"))
        });
        assert_eq!(std::fs::read_to_string(&dirty_f).unwrap(), "disk orig\n");
        assert!(
            dirty_ed.read_with(cx, |e, _| e.is_dirty())
                && !clean_ed.read_with(cx, |e, _| e.is_dirty())
        );

        // In-editor Cmd+Z / Redo works on the replaced dirty buffer.
        view.update_in(cx, |app, w, cx| {
            app.close_find_panel();
            app.open_file(
                &dirty_f.to_string_lossy(),
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                w,
                cx,
            );
        });
        cx.run_until_parked();
        dirty_ed.update_in(cx, |ed, w, cx| ed.focus(w, cx));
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
            Some("VAL unsaved\n")
        );

        // Cancelled mixed Undo must not touch buffer; post-dispatch dirty disk skips disk and retries cleanly.
        let core = view.read_with(cx, |app, _| app.core.clone());
        view.update_in(cx, |app, w, cx| app.run_command("replace-in-files", w, cx));
        let (mut erx1, rtx1) = install_gate(&core, cx);
        view.update_in(cx, |app, w, cx| app.undo_last_replace(w, cx));
        eventually(cx, "undo gate 1", |_| erx1.try_recv().ok().flatten().is_some());
        view.update(cx, |app, _| {
            app.find
                .as_ref()
                .unwrap()
                .running
                .as_ref()
                .unwrap()
                .cancel
                .store(true, Ordering::Relaxed)
        });
        let _ = rtx1.send(());
        wait_idle(&view, cx);
        assert_eq!(
            dirty_ed.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(),
            Some("VAL unsaved\n")
        );

        let (mut erx2, rtx2) = install_gate(&core, cx);
        view.update_in(cx, |app, w, cx| app.undo_last_replace(w, cx));
        eventually(cx, "undo gate 2", |_| erx2.try_recv().ok().flatten().is_some());
        view.update_in(cx, |_, w, cx| {
            clean_ed.update(cx, |ed, cx| ed.apply_replaced_text("tmp\n", w, cx))
        });
        let _ = rtx2.send(());
        eventually(cx, "partial undo", |cx| {
            dirty_ed
                .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("token unsaved\n"))
                && view
                    .read_with(cx, |app, _| app.find.as_ref().is_some_and(|p| p.running.is_none()))
        });
        assert_eq!(std::fs::read_to_string(&clean_f).unwrap(), "VAL clean\n");
        clean_ed.update_in(cx, |ed, w, cx| ed.reload_for_test(w, cx));
        eventually(cx, "clean again", |cx| clean_ed.read_with(cx, |e, _| !e.is_dirty()));
        view.update_in(cx, |app, w, cx| app.undo_last_replace(w, cx));
        eventually(cx, "retry restores disk", |cx| {
            std::fs::read_to_string(&clean_f).ok().as_deref() == Some("token clean\n")
                && core.read_with(cx, |c, _| !c.replace_undos.contains_key(&scratch.worktree))
        });
    }

    #[gpui_kit::test]
    fn second_window_reloads_on_initiator_close_post_dispatch_dirty_and_nested_lock(
        cx: &mut TestAppContext,
    ) {
        if PathResolver::default().resolve("rg", None).is_err() {
            return;
        }
        let (scratch, win1, cx) = app_on_repo(cx);
        let (shared, nested_dir) = (scratch.repo.join("shared.txt"), scratch.repo.join("sub"));
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested_file = nested_dir.join("leaf.txt");
        std::fs::write(&shared, "before shared\n").unwrap();
        std::fs::write(&nested_file, "before leaf\n").unwrap();

        let ed_win2 = open_ed(&win1, cx, &shared, 1);
        win1.update_in(cx, |app, w, cx| app.run_command("tab.move-to-new-window", w, cx));
        eventually(cx, "win2 opens", |cx| {
            win1.read_with(cx, |app, cx| app.core.read(cx).windows.len() == 2)
        });
        let core = win1.read_with(cx, |app, _| app.core.clone());
        let win2_h =
            core.read_with(cx, |c, _| c.windows.iter().find(|w| w.detached).unwrap().handle);

        // Post-dispatch dirty edit in Window 2 skips writing shared.txt.
        let (mut erx, rtx) = install_gate(&core, cx);
        start_replace(&win1, cx, "before", "after", 2);
        win1.update_in(cx, |app, w, cx| {
            let li = file_idx(app, "leaf.txt");
            app.find.as_mut().unwrap().toggle_file(li);
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(w, cx);
        });
        eventually(cx, "gate 1", |_| erx.try_recv().ok().flatten().is_some());
        cx.update(|_, app| {
            win2_h
                .update(app, |_, w, cx| {
                    ed_win2.update(cx, |ed, cx| ed.set_text_for_test("dirty\n", w, cx))
                })
                .unwrap();
        });
        let _ = rtx.send(());
        wait_idle(&win1, cx);
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "before shared\n");
        win1.read_with(cx, |app, _| {
            assert_eq!(
                app.find.as_ref().unwrap().last_report.as_ref().unwrap().skipped[0].reason,
                SkipReason::EditorBecameDirty
            )
        });

        cx.update(|_, app| {
            win2_h
                .update(app, |_, w, cx| ed_win2.update(cx, |ed, cx| ed.reload_for_test(w, cx)))
                .unwrap();
        });
        eventually(cx, "clean again", |cx| ed_win2.read_with(cx, |e, _| !e.is_dirty()));

        // Nested worktree lock overlap.
        let canon_leaf = std::fs::canonicalize(&nested_file).unwrap();
        let lk = core
            .update(cx, |c, cx| {
                c.try_acquire_replace_lock(
                    scratch.worktree.clone(),
                    HashSet::from([canon_leaf.clone()]),
                    cx,
                )
            })
            .unwrap();
        assert!(core.read_with(cx, |c, _| {
            c.is_replace_active(&nested_dir.to_string_lossy(), &HashSet::from([canon_leaf]))
        }));
        core.update(cx, |c, cx| c.release_replace_lock(lk, cx));

        // Closing Window 1 mid-replace still releases lock and reloads Window 2.
        let (mut erx2, rtx2) = install_gate(&core, cx);
        start_replace(&win1, cx, "before", "after", 2);
        win1.update_in(cx, |app, w, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(w, cx);
        });
        eventually(cx, "gate 2", |_| erx2.try_recv().ok().flatten().is_some());
        let win1_h =
            core.read_with(cx, |c, _| c.windows.iter().find(|w| !w.detached).unwrap().handle);
        cx.update(|_, app| {
            let _ = win1_h.update(app, |_, w, _| w.remove_window());
        });
        cx.run_until_parked();
        let _ = rtx2.send(());
        eventually(cx, "unlocked and win2 reloaded", |cx| {
            core.read_with(cx, |c, _| c.active_replaces.is_empty())
                && ed_win2
                    .read_with(cx, |e, cx| e.text_for_test(cx).as_deref() == Some("after shared\n"))
        });
    }

    #[gpui_kit::test]
    fn mixed_undo_disk_error_clears_restored_buffers_and_buffer_cancel_reports_cancelled(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        if !PathResolver::default().resolve("rg", None).is_ok() {
            return;
        }
        let (scratch, win, cx) = app_on_repo(cx);
        let (disk_f, buf_f) = (scratch.repo.join("disk.txt"), scratch.repo.join("buf.txt"));
        std::fs::write(&disk_f, "tok disk\n").unwrap();
        std::fs::write(&buf_f, "disk orig\n").unwrap();

        let ed = open_ed(&win, cx, &buf_f, 1);
        win.update_in(cx, |_, w, cx| {
            ed.update(cx, |e, cx| e.set_text_for_test("tok buf\n", w, cx))
        });
        eventually(cx, "buffer dirty", |cx| ed.read_with(cx, |e, _| e.is_dirty()));

        // Mixed Replace across disk.txt + dirty buf.txt.
        start_replace(&win, cx, "tok", "rep", 2);
        win.update_in(cx, |app, w, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(w, cx);
        });
        wait_idle(&win, cx);
        assert_eq!(std::fs::read_to_string(&disk_f).unwrap(), "rep disk\n");
        assert_eq!(ed.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(), Some("rep buf\n"));

        // Corrupt the backup journal to force a disk Undo error while buffer Undo succeeds.
        let core = win.read_with(cx, |app, _| app.core.clone());
        let bid = core
            .read_with(cx, |c, _| c.replace_undos.get(&scratch.worktree).unwrap().backup_id.clone())
            .unwrap();
        let jpath =
            core.read_with(cx, |c, _| c.paths.replace_backups_dir()).join(&bid).join("batch.jsonl");
        std::fs::write(&jpath, b"{broken}\n").unwrap();

        win.update_in(cx, |app, w, cx| app.undo_last_replace(w, cx));
        wait_idle(&win, cx);
        assert_eq!(ed.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(), Some("tok buf\n"));
        // Buffer was restored, so it MUST NOT remain pending in replace_undos even though disk failed.
        core.read_with(cx, |c, _| {
            let rec = c.replace_undos.get(&scratch.worktree).expect("disk retry record kept");
            assert!(rec.backup_id.is_some());
            assert!(rec.buffer_undos.is_empty(), "restored buffer must not stay pending");
        });
        core.update(cx, |c, _| {
            c.replace_undos.remove(&scratch.worktree);
        });

        // Buffer-only cancel via the real production `yield_to_ui_turn()` scheduling point
        // (no test gate): when buffer 1 mutates, schedule a foreground cancel task on the next
        // UI turn, which can only fire before buffer 2 if the loop genuinely yields to GPUI.
        let buf2_f = scratch.repo.join("buf2.txt");
        std::fs::write(&buf2_f, "disk orig 2\n").unwrap();
        let ed2 = open_ed(&win, cx, &buf2_f, 2);
        win.update_in(cx, |_, w, cx| {
            ed2.update(cx, |e, cx| e.set_text_for_test("tok buf2\n", w, cx))
        });
        eventually(cx, "buffer 2 dirty", |cx| ed2.read_with(cx, |e, _| e.is_dirty()));

        start_replace(&win, cx, "tok", "next", 2);
        let cancel_armed = Arc::new(AtomicBool::new(false));
        let cancel_armed_obs = cancel_armed.clone();
        let ed_obs = ed.clone();
        let ed2_obs = ed2.clone();
        // Observe `AppView` (driven by the real progress pump when `yield_to_ui_turn()` yields
        // between buffer 1 and buffer 2). Cancel as soon as buffer 1's progress arrives.
        let _sub = win.update_in(cx, |_, _, cx| {
            let win_entity = cx.entity();
            cx.observe(&win_entity, move |app, _, cx| {
                let first_progress = app
                    .find
                    .as_ref()
                    .and_then(|p| p.running.as_ref())
                    .is_some_and(|r| r.progress.current_file == "buf.txt");
                if first_progress && !cancel_armed_obs.swap(true, Ordering::Relaxed) {
                    assert_eq!(
                        ed_obs.read(cx).text_for_test(cx).as_deref(),
                        Some("next buf\n"),
                        "buffer 1 must have mutated before yielding"
                    );
                    assert_eq!(
                        ed2_obs.read(cx).text_for_test(cx).as_deref(),
                        Some("tok buf2\n"),
                        "buffer 2 must not mutate before the yielded UI turn"
                    );
                    app.find
                        .as_ref()
                        .unwrap()
                        .running
                        .as_ref()
                        .unwrap()
                        .cancel
                        .store(true, Ordering::Relaxed);
                }
            })
        });
        win.update_in(cx, |app, w, cx| {
            app.request_replace_all_confirm(cx);
            app.confirm_replace_all(w, cx);
        });
        wait_idle(&win, cx);
        assert!(cancel_armed.load(Ordering::Relaxed), "observer should have fired on buffer 1");
        win.read_with(cx, |app, _| {
            let summary = &app.find.as_ref().unwrap().last_report.as_ref().unwrap().summary;
            assert!(
                summary.to_ascii_lowercase().contains("cancelled"),
                "expected cancelled report, got: {summary}"
            );
        });
        assert_eq!(ed.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(), Some("next buf\n"));
        assert_eq!(ed2.read_with(cx, |e, cx| e.text_for_test(cx)).as_deref(), Some("tok buf2\n"));
    }

    #[gpui_kit::test]
    fn a_folder_on_a_host_is_searched_there(cx: &mut TestAppContext) {
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("find") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let remote_dir = tempfile::tempdir().unwrap();
        let there = remote_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(there.join("src")).unwrap();
        std::fs::write(there.join("src/lib.rs"), "pub fn f() {}\n\nfn far_needle() {}\n").unwrap();
        std::fs::write(there.join("notes.txt"), "nothing to see\n").unwrap();
        let there_str = there.to_string_lossy().into_owned();

        let (scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.host_folders.add(&host.machine, &there_str).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            // Offered, not refused as on this Mac only.
            app.run_command("find-in-files", window, cx);
            assert!(app.notice.is_none(), "{:?}", app.notice);
            assert!(app.find.is_some());
            worktree
        });
        cx.simulate_input("far_NEEDLE");
        // Past the pause the search waits for.
        cx.run_until_parked();
        cx.executor().advance_clock(DEBOUNCE * 2);
        eventually(cx, "the host's match is listed", |cx| {
            view.read_with(cx, |app, _| {
                app.find
                    .as_ref()
                    .and_then(|panel| panel.search.as_ref())
                    .is_some_and(|search| !search.data.files.is_empty())
            })
        });
        let lib = format!("{worktree}/src/lib.rs");
        view.read_with(cx, |app, _| {
            let panel = app.find.as_ref().unwrap();
            let data = &panel.search.as_ref().unwrap().data;
            assert_eq!(data.result.error, None);
            assert_eq!(data.files.len(), 1);
            let file = &data.files[0];
            assert_eq!(
                (file.file_path.as_str(), file.relative_path.as_str()),
                (lib.as_str(), "src/lib.rs")
            );
            assert_eq!(file.lines.len(), 1);
            assert_eq!(file.lines[0].line_number, 3);
            assert_eq!(file.lines[0].submatches, [(3, 13)]);
            assert_eq!(panel.flat_matches.len(), 1);
            assert!(!panel.replace_open);
        });

        // Choosing it opens the file on the host, at its line.
        cx.simulate_keystrokes("enter");
        eventually(cx, "the host file is open at the match", |cx| {
            view.read_with(cx, |app, cx| {
                let Some(tab) = app.current_pane(cx).and_then(|pane| pane.selected_tab()) else {
                    return false;
                };
                tab.editor_file_path.as_deref() == Some(lib.as_str())
                    && app.core.read(cx).editors.get(&tab.id).is_some_and(|editor| {
                        let editor = editor.read(cx);
                        editor.text_for_test(cx).is_some_and(|text| text.contains("far_needle"))
                            && editor.cursor_line(cx) == Some(2)
                    })
            })
        });
        view.read_with(cx, |app, _| assert!(app.find.is_none()));

        // Replace is not offered there; going to another worktree closes Find.
        view.update_in(cx, |app, window, cx| {
            app.run_command("replace-in-files", window, cx);
            assert!(app.find.is_none());
            app.notice.clear();
            app.run_command("find-in-files", window, cx);
            assert!(app.find.is_some());
            app.select_worktree(&scratch.worktree, window, cx);
            assert!(app.find.is_none());
        });
    }
}
