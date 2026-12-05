//! The Git view: what has changed in a worktree, with the diff of the
//! file that is chosen, staging and committing on the left, and the
//! branch operations across the top.
//!
//! Every git command runs on a background executor; the view only shows
//! what came back.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, Hsla, MouseButton, PromptLevel, SharedString,
    Window, div, px, uniform_list,
};
use tempest_core::config::Paths;
use tempest_core::diff::{self, Row, RowKind};
use tempest_core::diff_comments::DiffComment;
use tempest_core::hosts;
use tempest_core::markdown_diff::{self, DiffBlock};
use tempest_core::pane::DiffScope;
use tempest_core::pr::review::DiffSide;
use tempest_core::types::PaneTabKind;
use tempest_core::vcs::Tool;
use tempest_core::vcs::git_changes::{
    BranchList, ChangeType, CommitEntry, FileDiff, GitChanges, GitHost, HunkActionRequest,
    LocalGit, ScopedFile, Status,
};
use tempest_core::vcs::git_patch::{
    DiscardBackupSummary, HunkAction, HunkActionError, ParsedFilePatch, PatchHunk, PatchHunkKind,
    PatchRowMeta, RestoreDiscardError, SplitRowMeta, discard_backup_retention_rule,
    format_backup_age, list_discard_backups, split_row_meta, to_diff_rows,
};
use tempest_history::insights::service::Request as InsightsRequest;

use crate::ai_context_view::{self, AiContext, History};
use crate::browser_view::PickAgent;
use crate::diff_comments_ui::{
    DiffCommentAction, HunkUiBridge, LocalDiffComments, PrecomputedComments, SessionScopeSource,
    load_session_file_diff, load_session_files, parse_session_scope_key, precompute_diff_comments,
    session_scope_key,
};
use crate::host_fs::RemoteGit;
use crate::theme;

const LEFT_WIDTH: f32 = 300.;
const ROW_HEIGHT: f32 = 18.;
const UNIFIED_GUTTER: f32 = 44. + 44. + 14.;
const SPLIT_GUTTER: f32 = 44.;
const DIFF_RIGHT_PAD: f32 = 24.;
const SCROLLBAR_HEIGHT: f32 = 10.;
const SCROLLBAR_MIN_THUMB: f32 = 28.;
const TOAST_TIME: Duration = Duration::from_secs(4);
const BACKUP_TOAST_TIME: Duration = Duration::from_secs(10);

pub enum GitViewEvent {
    /// Open this file (an absolute path) in the editor.
    OpenFile(String),
    /// Open a local discard backup `.patch` file in the built-in editor
    /// (always local even when viewing an SSH host folder).
    OpenPatchFile(PathBuf),
    /// The lists were dragged to this width, to be remembered.
    ListWidth(f32),
    /// The AI Context panel was dragged to this share of the height.
    AiPanelRatio(f32),
    /// A local diff comment action for `AppView` to persist or send.
    Comment(DiffCommentAction),
    /// One or more files (or the whole worktree when `paths` is empty) changed
    /// in the index or working tree, so file badges and open editors should follow.
    FilesChanged { paths: Vec<String>, working_tree_modified: bool },
}

/// Toast notification shown in the bottom-right corner of the Git view,
/// optionally offering a one-click Undo (after a discard) or Open Patch button
/// (when a restore could not be applied cleanly).
#[derive(Clone, Debug)]
struct GitToast {
    text: String,
    is_error: bool,
    /// `(backup_filename, expected_patch_sha256)` for one-click Undo.
    undo_backup: Option<(String, String)>,
    open_patch: Option<PathBuf>,
}

/// State of the "Restore Discarded Changes…" overlay modal inside [`GitView`].
#[derive(Clone, Debug)]
struct RestoreBackupsModal {
    loading: bool,
    load_error: Option<String>,
    backups: Vec<DiscardBackupSummary>,
    selected_id: Option<String>,
    restore_error: Option<(String, PathBuf)>,
    restoring: bool,
}

/// Anchor for Shift-click line range selection inside the active hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineSelectAnchor {
    Unified { hunk_index: usize, line_index: usize },
    Split { hunk_index: usize, pair_index: usize, side: DiffSide },
}

/// Parsed git patch state attached to a `CurrentChange` [`ShownDiff`] so hunk
/// headers, line selection, and stale-diff checks stay anchored to git's output.
#[derive(Clone)]
pub(crate) struct ShownPatch {
    pub staged: bool,
    pub untracked: bool,
    pub old_path: Option<String>,
    pub is_binary: bool,
    pub is_non_utf8: bool,
    pub is_conflict: bool,
    pub whole_file_only_reason: Option<String>,
    pub fingerprint: String,
    pub source_machine_id: Option<String>,
    pub hunks: Arc<Vec<PatchHunk>>,
    pub row_meta: Arc<Vec<PatchRowMeta>>,
    pub split_meta: Arc<Vec<SplitRowMeta>>,
}

/// A branch operation that needs a branch chosen first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchOp {
    Merge,
    Rebase,
}

/// A diff row prepared off the main thread: tabs already expanded to 4-column
/// visual stops, long lines capped, and syntax + word-mark runs pre-merged.
#[derive(Clone)]
pub(crate) struct PreparedRow {
    pub kind: RowKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: SharedString,
    pub runs: Vec<(Range<usize>, gpui_kit::HighlightStyle)>,
}

/// Prepared unified and split rows produced off the main thread for one theme.
pub(crate) struct PreparedParts {
    pub rows: Vec<PreparedRow>,
    pub pairs: Vec<(Option<PreparedRow>, Option<PreparedRow>)>,
    pub max_cols: usize,
    pub is_light: bool,
}

/// Shared, paint-ready diff rows for the virtual list.
#[derive(Clone)]
pub(crate) struct PreparedDiff {
    pub rows: Rc<Vec<PreparedRow>>,
    pub pairs: Rc<Vec<(Option<PreparedRow>, Option<PreparedRow>)>>,
    pub max_cols: usize,
    pub is_light: bool,
}

impl From<PreparedParts> for PreparedDiff {
    fn from(parts: PreparedParts) -> Self {
        Self {
            rows: Rc::new(parts.rows),
            pairs: Rc::new(parts.pairs),
            max_cols: parts.max_cols,
            is_light: parts.is_light,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ShownDiff {
    pub path: String,
    /// The diff scope key that produced this diff (never inferred from a later
    /// pending selection).
    pub scope: String,
    pub added: usize,
    pub removed: usize,
    /// Neither side could be read as text, or both are empty.
    pub(crate) empty: bool,
    pub(crate) raw_rows: Arc<Vec<Row>>,
    pub(crate) pair_lines: Arc<Vec<(Option<usize>, Option<usize>)>>,
    pub(crate) prepared: PreparedDiff,
    /// Present for `CurrentChange` diffs loaded from `git diff`, enabling
    /// per-hunk and per-line stage/unstage/discard controls.
    pub(crate) patch: Option<ShownPatch>,
    /// Horizontal scroll state, shared with the diff viewer across paints.
    pub(crate) scroll: DiffScroll,
    /// For a Markdown file, its changes block by block, to read rendered.
    pub(crate) markdown: Option<Arc<Vec<DiffBlock>>>,
}

#[cfg(test)]
impl ShownDiff {
    pub(crate) fn scroll_offset(&self) -> f32 {
        self.scroll.offset()
    }
}

/// A diff laid out off the main thread, ready to be shown.
pub(crate) struct DiffParts {
    path: String,
    added: usize,
    removed: usize,
    empty: bool,
    raw_rows: Vec<Row>,
    pair_lines: Vec<(Option<usize>, Option<usize>)>,
    prepared: PreparedParts,
    patch: Option<ShownPatch>,
    /// A Markdown file's changes block by block, to read rendered.
    markdown: Option<Vec<DiffBlock>>,
}

/// The syntax colours of one line: stretches of its shown text.
type LineColours = Vec<(Range<usize>, Hsla)>;

/// Syntax colours for one side of a diff: either every line of a whole file
/// (indexed by `line - 1`) or only the lines present in a patch (by 1-based line).
enum SideColours {
    Dense(Vec<LineColours>),
    Sparse(HashMap<usize, LineColours>),
}

impl Default for SideColours {
    fn default() -> Self {
        Self::Dense(Vec::new())
    }
}

impl SideColours {
    fn get(&self, line: usize) -> Option<&LineColours> {
        match self {
            Self::Dense(lines) => lines.get(line.checked_sub(1)?),
            Self::Sparse(map) => map.get(&line),
        }
    }
}

/// The syntax colours of both sides of a diff, line by line.
#[derive(Default)]
pub(crate) struct Colours {
    old: SideColours,
    new: SideColours,
}

impl Colours {
    /// The colours of a row's text: a removed line is the old side's.
    fn of(&self, row: &Row) -> Option<&LineColours> {
        let (side, line) = match row.kind {
            RowKind::Removed => (&self.old, row.old_line?),
            _ => (&self.new, row.new_line?),
        };
        side.get(line)
    }
}

/// Files longer than this are shown without syntax colours.
const MAX_COLOURED_BYTES: usize = 400_000;

/// Up to this many hunks in a patch are highlighted independently; any hunks
/// beyond this cap stay plain rather than being joined across hunk boundaries.
const MAX_COLOURED_HUNKS: usize = 48;

/// Colour a file's text by its syntax, line by line. The offsets are into
/// each line as it is shown, with tabs expanded to 4-column visual stops.
pub(crate) fn colour_lines(path: &str, text: &str) -> Vec<LineColours> {
    colour_lines_for_theme(path, text, theme::is_light())
}

fn colour_lines_for_theme(path: &str, text: &str, is_light: bool) -> Vec<LineColours> {
    use gpui_kit::component::highlighter::{HighlightTheme, SyntaxHighlighter};
    let language = crate::editor_view::highlighter_language(path);
    if language == "text" || text.is_empty() || text.len() > MAX_COLOURED_BYTES {
        return Vec::new();
    }
    let text = diff::expand_tabs_text(text);
    let rope = gpui_kit::component::Rope::from_str(&text);
    let mut highlighter = SyntaxHighlighter::new(language);
    highlighter.update(None, &rope, None);
    let theme =
        if is_light { HighlightTheme::default_light() } else { HighlightTheme::default_dark() };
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

/// Colour a diff patch when only its hunks are available (PR Review).
/// Each hunk's old and new sides are reconstructed with their context lines
/// and run independently through the editor's highlighter within byte and hunk
/// caps so an unclosed delimiter in one hunk cannot leak into another.
pub(crate) fn colour_patch_for_theme(
    path: &str,
    old_path: Option<&str>,
    rows: &[Row],
    is_light: bool,
) -> Colours {
    let old_file = old_path.unwrap_or(path);
    let has_old_lang = crate::editor_view::highlighter_language(old_file) != "text";
    let has_new_lang = crate::editor_view::highlighter_language(path) != "text";
    if (!has_old_lang && !has_new_lang) || rows.is_empty() {
        return Colours::default();
    }
    let total_bytes: usize =
        rows.iter().filter(|row| row.kind != RowKind::Gap).map(|row| row.text.len() + 1).sum();
    if total_bytes > MAX_COLOURED_BYTES {
        return Colours::default();
    }
    let hunks: Vec<&[Row]> = rows
        .split(|row| row.kind == RowKind::Gap && !row.text.starts_with('\\'))
        .filter(|hunk| !hunk.is_empty())
        .take(MAX_COLOURED_HUNKS)
        .collect();

    let mut old_map: HashMap<usize, LineColours> = HashMap::new();
    let mut new_map: HashMap<usize, LineColours> = HashMap::new();

    let colour_hunk =
        |file_path: &str, hunk: &[Row], is_old: bool, target: &mut HashMap<usize, LineColours>| {
            let mut lines: Vec<(Option<usize>, &str)> = Vec::new();
            let mut has_owned = false;
            for row in hunk {
                match (is_old, row.kind) {
                    (true, RowKind::Removed) => {
                        has_owned = true;
                        lines.push((row.old_line, &row.text));
                    }
                    (true, RowKind::Context) => {
                        // Included for parser context; `Colours::of` reads context from `new`.
                        lines.push((None, &row.text));
                    }
                    (false, RowKind::Added | RowKind::Context) => {
                        has_owned = true;
                        lines.push((row.new_line, &row.text));
                    }
                    _ => {}
                }
            }
            if !has_owned || lines.is_empty() {
                return;
            }
            let joined: String = lines
                .iter()
                .enumerate()
                .flat_map(|(i, (_, text))| [if i > 0 { "\n" } else { "" }, *text])
                .collect();
            for ((line_no, _), colours) in
                lines.into_iter().zip(colour_lines_for_theme(file_path, &joined, is_light))
            {
                if let Some(line_no) = line_no
                    && !colours.is_empty()
                {
                    target.insert(line_no, colours);
                }
            }
        };

    for hunk in &hunks {
        if has_old_lang {
            colour_hunk(old_file, hunk, true, &mut old_map);
        }
        if has_new_lang {
            colour_hunk(path, hunk, false, &mut new_map);
        }
    }

    Colours { old: SideColours::Sparse(old_map), new: SideColours::Sparse(new_map) }
}

/// Prepare a single row off the main thread: expand tabs to 4-column visual
/// stops, cap display width, and merge syntax colours with word marks.
fn prepare_row(row: &Row, colours: Option<&Colours>, is_light: bool) -> (PreparedRow, usize) {
    if row.kind == RowKind::Gap {
        return (
            PreparedRow {
                kind: RowKind::Gap,
                old_line: None,
                new_line: None,
                text: SharedString::from(row.text.clone()),
                runs: Vec::new(),
            },
            0,
        );
    }
    let expanded = diff::expand_tabs_line(&row.text, Some(diff::MAX_DISPLAY_COLS));
    let bg = expanded.map_raw_ranges(&row.marks);
    let fg: &[(Range<usize>, Hsla)] =
        colours.and_then(|colours| colours.of(row)).map_or(&[], Vec::as_slice);
    let runs = merge_highlights(
        &expanded.text,
        expanded.content_byte_len(),
        fg,
        &bg,
        word_mark_color(row.kind, is_light),
    );
    let cols = expanded.cols;
    (
        PreparedRow {
            kind: row.kind,
            old_line: row.old_line,
            new_line: row.new_line,
            text: SharedString::from(expanded.text),
            runs,
        },
        cols,
    )
}

fn prepare_rows_and_pairs(
    rows: &[Row],
    pairs: &[(Option<Row>, Option<Row>)],
    colours: &Colours,
    is_light: bool,
) -> PreparedParts {
    let mut max_cols = 0usize;
    let prepared_rows: Vec<PreparedRow> = rows
        .iter()
        .map(|row| {
            let (prepared, cols) = prepare_row(row, Some(colours), is_light);
            max_cols = max_cols.max(cols);
            prepared
        })
        .collect();
    let prepared_pairs: Vec<(Option<PreparedRow>, Option<PreparedRow>)> = pairs
        .iter()
        .map(|(left, right)| {
            let left = left.as_ref().map(|row| {
                let (prepared, cols) = prepare_row(row, Some(colours), is_light);
                max_cols = max_cols.max(cols);
                prepared
            });
            let right = right.as_ref().map(|row| {
                let (prepared, cols) = prepare_row(row, Some(colours), is_light);
                max_cols = max_cols.max(cols);
                prepared
            });
            (left, right)
        })
        .collect();
    PreparedParts { rows: prepared_rows, pairs: prepared_pairs, max_cols, is_light }
}

/// Prepare a single PR Review patch file off the main thread: word marks,
/// aligned split pairs, patch syntax colours, visual tab expansion, and
/// pre-merged text highlight runs.
pub(crate) fn prepare_patch_diff(
    path: &str,
    old_path: Option<&str>,
    rows: &[Row],
    is_light: bool,
) -> PreparedParts {
    let mut marked = rows.to_vec();
    diff::mark_words(&mut marked);
    let pairs = diff::side_by_side(&marked);
    let colours = colour_patch_for_theme(path, old_path, &marked, is_light);
    prepare_rows_and_pairs(&marked, &pairs, &colours, is_light)
}

#[derive(Default)]
struct DiffScrollState {
    /// Pixels scrolled to the right (>= 0).
    offset: f32,
    /// Last measured code viewport width (per half in split mode).
    viewport: f32,
    /// Last measured width of the widest line plus right padding.
    content: f32,
    /// Cached advance width of one Menlo 12px column (shaped once from `"m"`).
    char_width: Option<f32>,
    /// Active scrollbar thumb drag: `(start_mouse_x, start_offset, travel)`.
    drag: Option<(f32, f32, f32)>,
}

/// Shared horizontal scroll state for a diff viewer (unified or split).
#[derive(Clone, Default)]
pub(crate) struct DiffScroll(Rc<RefCell<DiffScrollState>>);

impl DiffScroll {
    pub(crate) fn reset(&self) {
        let mut state = self.0.borrow_mut();
        state.offset = 0.;
        state.drag = None;
    }

    pub(crate) fn offset(&self) -> f32 {
        self.0.borrow().offset
    }

    pub(crate) fn max_offset(&self) -> f32 {
        let state = self.0.borrow();
        (state.content - state.viewport).max(0.)
    }

    pub(crate) fn set_offset(&self, offset: f32) -> bool {
        let mut state = self.0.borrow_mut();
        let max = (state.content - state.viewport).max(0.);
        let clamped = offset.clamp(0., max);
        if (clamped - state.offset).abs() > 0.25 {
            state.offset = clamped;
            true
        } else {
            false
        }
    }

    fn update_metrics(&self, viewport: f32, max_cols: usize, window: &Window) -> bool {
        let mut state = self.0.borrow_mut();
        let char_width = *state.char_width.get_or_insert_with(|| measure_char_width(window));
        let content =
            if max_cols == 0 { 0. } else { max_cols as f32 * char_width + DIFF_RIGHT_PAD };
        let max = (content - viewport).max(0.);
        let clamped = state.offset.clamp(0., max);
        let changed = (state.viewport - viewport).abs() > 0.5
            || (state.content - content).abs() > 0.5
            || (state.offset - clamped).abs() > 0.25;
        state.viewport = viewport;
        state.content = content;
        state.offset = clamped;
        changed
    }
}

/// Measure one monospace column in Menlo 12px once, avoiding shaping long
/// lines on the main thread during paint.
fn measure_char_width(window: &Window) -> f32 {
    let font = gpui_kit::Font { family: SharedString::from("Menlo"), ..gpui_kit::Font::default() };
    let run = gpui_kit::TextRun {
        len: 1,
        font,
        color: theme::text(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = window.text_system().shape_line(SharedString::from("m"), px(12.), &[run], None);
    f32::from(shaped.width).max(7.2)
}

/// Lay out the two sides of a file. This is the slow part; run it in the background.
pub(crate) fn lay_out(sides: FileDiff) -> DiffParts {
    let is_light = theme::is_light();
    let rows = diff::unified(&sides.original_content, &sides.modified_content, diff::CONTEXT);
    let pairs = diff::side_by_side(&rows);
    let (added, removed) = diff::totals(&rows);
    let empty = sides.original_content.is_empty() && sides.modified_content.is_empty();
    let colours = Colours {
        old: SideColours::Dense(colour_lines_for_theme(
            &sides.file_path,
            &sides.original_content,
            is_light,
        )),
        new: SideColours::Dense(colour_lines_for_theme(
            &sides.file_path,
            &sides.modified_content,
            is_light,
        )),
    };
    let prepared = prepare_rows_and_pairs(&rows, &pairs, &colours, is_light);
    let pair_lines: Vec<(Option<usize>, Option<usize>)> = prepared
        .pairs
        .iter()
        .map(|(left, right)| {
            (
                left.as_ref().filter(|r| r.kind != RowKind::Gap).and_then(|r| r.old_line),
                right.as_ref().filter(|r| r.kind != RowKind::Gap).and_then(|r| r.new_line),
            )
        })
        .collect();
    let markdown = (!empty && markdown_diff::is_markdown_path(&sides.file_path))
        .then(|| markdown_diff::diff_blocks(&sides.original_content, &sides.modified_content));
    DiffParts {
        path: sides.file_path,
        added,
        removed,
        empty,
        raw_rows: rows,
        pair_lines,
        prepared,
        patch: None,
        markdown,
    }
}

/// Lay out a parsed `git diff` patch off the main thread for `CurrentChange`
/// scope, preserving exact hunk boundaries, per-row metadata, and stale-diff
/// fingerprint alongside syntax colours, word marks, and split alignment.
pub(crate) fn lay_out_patch(patch: ParsedFilePatch, staged: bool, untracked: bool) -> DiffParts {
    let is_light = theme::is_light();
    let (rows, row_meta) = to_diff_rows(&patch);
    let pair_indices = diff::side_by_side_indexed(&rows);
    let pairs: Vec<(Option<Row>, Option<Row>)> = pair_indices
        .iter()
        .map(|&(l, r)| (l.map(|i| rows[i].clone()), r.map(|i| rows[i].clone())))
        .collect();
    let split_meta = split_row_meta(&row_meta, &pair_indices);
    let (added, removed) = diff::totals(&rows);
    let empty = !patch.is_binary
        && !patch.is_non_utf8
        && !patch.is_conflict
        && patch.whole_file_only_reason.is_none()
        && patch.hunks.is_empty();
    let colours = colour_patch_for_theme(&patch.path, patch.old_path.as_deref(), &rows, is_light);
    let prepared = prepare_rows_and_pairs(&rows, &pairs, &colours, is_light);
    let pair_lines: Vec<(Option<usize>, Option<usize>)> = prepared
        .pairs
        .iter()
        .map(|(left, right)| {
            (
                left.as_ref().filter(|r| r.kind != RowKind::Gap).and_then(|r| r.old_line),
                right.as_ref().filter(|r| r.kind != RowKind::Gap).and_then(|r| r.new_line),
            )
        })
        .collect();
    let path = patch.path.clone();
    let shown_patch = ShownPatch {
        staged,
        untracked,
        old_path: patch.old_path,
        is_binary: patch.is_binary,
        is_non_utf8: patch.is_non_utf8,
        is_conflict: patch.is_conflict,
        whole_file_only_reason: patch.whole_file_only_reason,
        fingerprint: patch.fingerprint,
        source_machine_id: patch.source_machine_id,
        hunks: Arc::new(patch.hunks),
        row_meta: Arc::new(row_meta),
        split_meta: Arc::new(split_meta),
    };
    DiffParts {
        path,
        added,
        removed,
        empty,
        raw_rows: rows,
        pair_lines,
        prepared,
        patch: Some(shown_patch),
        markdown: None,
    }
}

impl DiffParts {
    /// Precompute comment reconciliation, draft revalidation, and unified/split
    /// placements off the main thread using the diff's prepared rows and pairs.
    pub(crate) fn precompute_comments(
        &self,
        comments: &[DiffComment],
        comments_gen: u64,
        scope: &str,
        draft_probe: Option<(u64, &DiffComment)>,
    ) -> PrecomputedComments {
        precompute_diff_comments(
            comments,
            comments_gen,
            &self.path,
            &self.raw_rows,
            &self.pair_lines,
            scope,
            draft_probe,
        )
    }
}

impl ShownDiff {
    pub(crate) fn from_parts(parts: DiffParts, scope: String) -> Self {
        Self {
            path: parts.path,
            scope,
            added: parts.added,
            removed: parts.removed,
            empty: parts.empty,
            raw_rows: Arc::new(parts.raw_rows),
            pair_lines: Arc::new(parts.pair_lines),
            prepared: parts.prepared.into(),
            patch: parts.patch,
            scroll: DiffScroll::default(),
            markdown: parts.markdown.map(Arc::new),
        }
    }
}

impl From<DiffParts> for ShownDiff {
    fn from(parts: DiffParts) -> Self {
        Self::from_parts(parts, String::new())
    }
}

pub struct GitView {
    worktree: String,
    git: Arc<dyn GitHost>,
    local_tool: Option<Tool>,
    remote_git: Option<Arc<RemoteGit>>,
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
    diff_error: Option<String>,
    baseline_note: Option<String>,
    side_by_side: bool,
    /// Markdown files are shown rendered, their changes marked.
    rendered_markdown: RenderedMarkdown,
    message: Entity<TextareaState>,
    amend: bool,
    /// What is running, for the toolbar to say so.
    busy: Option<&'static str>,
    toast: Option<GitToast>,
    toast_count: u64,
    picker: Option<(BranchOp, BranchList)>,
    /// "Restore Discarded Changes…" modal listing this worktree's saved discard backups.
    restore_modal: Option<RestoreBackupsModal>,
    /// Request counter for background backup listing so stale scans are ignored.
    backups_request: u64,
    /// Counts diff requests, so an answer to an older one is ignored.
    diff_request: u64,
    /// Counts scoped file-list requests (including "This Session"), so an older
    /// response never overwrites a newer scope/session.
    scoped_request: u64,
    /// How wide the lists are, and where a drag of their edge last was.
    left_width: f32,
    width_drag: Option<gpui_kit::Pixels>,
    status_request: u64,
    /// The menu of a changed file: where, which file, and whether staged.
    file_menu: Option<(gpui_kit::Point<gpui_kit::Pixels>, String, bool)>,
    ai: AiContext,
    /// Local diff comments, inline cards, range selection and pending-comments tray.
    comments: LocalDiffComments,
    /// Handles for the "This Session" scope (local worktrees only).
    session_source: Option<SessionScopeSource>,
    /// Active agent session in the worktree (followed unless pinned).
    active_session_request: Option<InsightsRequest>,
    /// Historical session explicitly pinned via a tray jump; cleared when the
    /// user returns to the "This Session" toolbar scope.
    pinned_session_request: Option<InsightsRequest>,
    /// Generation counter for background comment placement recomputations.
    placement_request: u64,
    /// The theme in which `diff` was prepared; a mismatch triggers a refresh.
    theme_light: bool,
    /// Where recoverable backup patches are saved before discarding hunks or lines.
    discard_backups_dir: PathBuf,
    /// Active hunk index in the current `CurrentChange` diff (target for hunk commands).
    active_hunk: usize,
    /// Selected changed `line_index`es inside `active_hunk`.
    selected_lines: BTreeSet<usize>,
    /// Anchor for Shift-click line range selection inside `active_hunk`.
    line_anchor: Option<LineSelectAnchor>,
    /// Target hunk index to focus after a hunk action refreshes `(path, staged)`.
    pending_hunk_index: Option<(String, bool, usize)>,
    /// True while a hunk stage/unstage/discard operation is in flight.
    hunk_busy: bool,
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

/// Tabs take no fixed width in a text run; expand them to 4-column visual stops.
#[cfg(test)]
fn shown_text(text: &str) -> String {
    diff::expand_tabs_text(text)
}

impl GitView {
    pub fn new(
        worktree: PathBuf,
        tool: Tool,
        history: Option<History>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let local_tool = Some(tool.clone());
        let git: Arc<dyn GitHost> = Arc::new(LocalGit::new(tool, worktree.clone()));
        Self::with_host(
            worktree.to_string_lossy().into_owned(),
            git,
            local_tool,
            None,
            history,
            window,
            cx,
        )
    }

    /// A Git view for a folder on an SSH host, backed by a [`RemoteGit`].
    pub fn new_on_host(
        worktree: String,
        remote: Arc<RemoteGit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let git: Arc<dyn GitHost> = remote.clone();
        Self::with_host(worktree, git, None, Some(remote), None, window, cx)
    }

    /// Rebind this view's remote Git backend after local herdr-core reconnects.
    pub fn rebind_host(&mut self, client: tempest_hc::HcClient, cx: &mut Context<Self>) {
        if let Some(remote) = &self.remote_git {
            remote.rebind_client(client);
            // Invalidate any displayed or in-flight diff preview from before
            // reconnect so hunk actions cannot run against a stale preview.
            self.diff_request += 1;
            self.diff = None;
            self.diff_error = None;
            self.active_hunk = 0;
            self.selected_lines.clear();
            self.line_anchor = None;
            self.refresh(cx);
        }
    }

    fn with_host(
        worktree: String,
        git: Arc<dyn GitHost>,
        local_tool: Option<Tool>,
        remote_git: Option<Arc<RemoteGit>>,
        history: Option<History>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let message = cx.new(|cx| TextareaState::new(window, cx).placeholder("Commit message"));
        let mut view = Self {
            worktree,
            git,
            local_tool,
            remote_git,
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
            diff_error: None,
            baseline_note: None,
            side_by_side: false,
            rendered_markdown: RenderedMarkdown::starting(
                std::env::var_os("TEMPEST_VCS_MARKDOWN").is_some(),
            ),
            message,
            amend: false,
            busy: None,
            toast: None,
            toast_count: 0,
            picker: None,
            restore_modal: None,
            backups_request: 0,
            diff_request: 0,
            scoped_request: 0,
            left_width: LEFT_WIDTH,
            width_drag: None,
            status_request: 0,
            file_menu: None,
            ai: AiContext::new(history),
            comments: LocalDiffComments::new(window, cx),
            session_source: None,
            active_session_request: None,
            pinned_session_request: None,
            placement_request: 0,
            theme_light: theme::is_light(),
            discard_backups_dir: Paths::from_env().discard_backups_dir(),
            active_hunk: 0,
            selected_lines: BTreeSet::new(),
            line_anchor: None,
            pending_hunk_index: None,
            hunk_busy: false,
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

    fn full_path(&self, rel: &str) -> String {
        if hosts::is_host_path(&self.worktree) {
            hosts::join_host_path(&self.worktree, rel)
        } else {
            Path::new(&self.worktree).join(rel).to_string_lossy().into_owned()
        }
    }

    fn copy_path(&self, rel: &str) -> String {
        if let Some((_, remote_root)) = hosts::parse_host_path(&self.worktree) {
            hosts::join_remote_path(remote_root, rel)
        } else {
            Path::new(&self.worktree).join(rel).to_string_lossy().into_owned()
        }
    }

    /// Run git off the main thread and come back with what it said.
    fn run<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&GitChanges) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let git = self.git.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { work(&GitChanges::on_host(git.as_ref())) })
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

    pub(crate) fn set_session_source(&mut self, source: SessionScopeSource) {
        self.session_source = Some(source);
    }

    pub fn set_discard_backups_dir(&mut self, dir: PathBuf) {
        self.discard_backups_dir = dir;
    }

    fn effective_session_request(&self) -> Option<&InsightsRequest> {
        self.pinned_session_request.as_ref().or(self.active_session_request.as_ref())
    }

    pub(crate) fn set_session_request(
        &mut self,
        request: Option<InsightsRequest>,
        cx: &mut Context<Self>,
    ) {
        if self.active_session_request == request {
            return;
        }
        self.active_session_request = request;
        // Do not overwrite an explicitly pinned historical session from a tray jump.
        if self.scope == DiffScope::SessionChanges && self.pinned_session_request.is_none() {
            self.scoped_request += 1;
            self.diff_request += 1;
            self.scoped_selected = None;
            self.diff = None;
            self.diff_error = None;
            self.baseline_note = None;
            self.load_scoped(cx);
        }
        cx.notify();
    }

    pub(crate) fn set_comments(&mut self, comments: Vec<DiffComment>, cx: &mut Context<Self>) {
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
                        cx.emit(GitViewEvent::Comment(DiffCommentAction::Reconciled(updates)));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn set_in_flight(&mut self, ids: HashSet<String>, cx: &mut Context<Self>) {
        self.comments.set_in_flight(ids);
        cx.notify();
    }

    pub(crate) fn set_agents(
        &mut self,
        agents: Vec<PickAgent>,
        default_id: Option<String>,
        default_new_agent: PaneTabKind,
        cx: &mut Context<Self>,
    ) {
        self.comments.set_agents(agents, default_id, default_new_agent);
        cx.notify();
    }

    pub(crate) fn set_sending(
        &mut self,
        sending: bool,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.comments.set_sending(sending, error);
        cx.notify();
    }

    pub(crate) fn set_unconfirmed_launch(
        &mut self,
        launch: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.comments.set_unconfirmed_launch(launch);
        cx.notify();
    }

    pub(crate) fn toggle_comments_tray(&mut self, cx: &mut Context<Self>) {
        if self.comments.toggle_tray() {
            cx.emit(GitViewEvent::Comment(DiffCommentAction::RequestAgents));
        }
        cx.notify();
    }

    pub(crate) fn add_comment_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(crate) fn send_comments_command(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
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
        cx.emit(GitViewEvent::Comment(DiffCommentAction::SendPending { recipient }));
        cx.notify();
        Ok(())
    }

    fn scope_key(&self) -> String {
        match self.scope {
            DiffScope::CurrentChange => {
                if self.selected.as_ref().is_some_and(|(_, staged)| *staged) {
                    "staged".to_owned()
                } else {
                    "working".to_owned()
                }
            }
            DiffScope::SinceTrunk => "since-trunk".to_owned(),
            DiffScope::SingleCommit => {
                format!("commit:{}", self.commit.as_deref().unwrap_or_default())
            }
            DiffScope::SessionChanges => session_scope_key(self.effective_session_request()),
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
        // Invalidate any in-flight diff immediately so an older load cannot
        // install over the jumped target while file lists load.
        self.diff_request += 1;
        self.scoped_request += 1;
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.comments.request_jump(file_path.clone(), side, line, saved_scope.clone());
        match saved_scope.as_deref() {
            Some("working") => {
                self.scope = DiffScope::CurrentChange;
                self.pinned_session_request = None;
                self.commit = None;
                self.selected = Some((file_path, false));
                self.load_diff(cx);
            }
            Some("staged") => {
                self.scope = DiffScope::CurrentChange;
                self.pinned_session_request = None;
                self.commit = None;
                self.selected = Some((file_path, true));
                self.load_diff(cx);
            }
            Some("since-trunk") => {
                let changed = self.scope != DiffScope::SinceTrunk;
                self.scope = DiffScope::SinceTrunk;
                self.pinned_session_request = None;
                self.commit = None;
                self.selected = None;
                self.scoped_selected = Some(file_path);
                if changed || self.scoped.is_empty() {
                    self.load_scoped(cx);
                } else {
                    self.load_diff(cx);
                }
            }
            Some(s) if s.starts_with("commit:") => {
                let hash = s.trim_start_matches("commit:").to_owned();
                let changed = self.scope != DiffScope::SingleCommit
                    || self.commit.as_deref() != Some(hash.as_str());
                self.scope = DiffScope::SingleCommit;
                self.pinned_session_request = None;
                self.commit = (!hash.is_empty()).then_some(hash);
                self.selected = None;
                self.scoped_selected = Some(file_path);
                if self.commits.is_empty() {
                    self.load_commits(cx);
                } else if changed || self.scoped.is_empty() {
                    self.load_scoped(cx);
                } else {
                    self.load_diff(cx);
                }
            }
            Some(s) if s == "session" || s.starts_with("session:") => {
                self.pinned_session_request = parse_session_scope_key(&self.worktree, s);
                self.scope = DiffScope::SessionChanges;
                self.commit = None;
                self.selected = None;
                self.scoped_selected = Some(file_path);
                // Load via `load_scoped` so session membership & containment are checked.
                self.load_scoped(cx);
            }
            _ => match self.scope {
                DiffScope::CurrentChange => {
                    let staged = self
                        .status
                        .as_ref()
                        .and_then(|status| {
                            status
                                .files
                                .iter()
                                .find(|f| f.path == file_path && !f.staged)
                                .or_else(|| status.files.iter().find(|f| f.path == file_path))
                        })
                        .is_some_and(|f| f.staged);
                    self.selected = Some((file_path, staged));
                    self.load_diff(cx);
                }
                _ => {
                    self.scoped_selected = Some(file_path);
                    self.load_diff(cx);
                }
            },
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn comments_for_test(&self) -> &LocalDiffComments {
        &self.comments
    }

    #[cfg(test)]
    pub(crate) fn comments_mut_for_test(&mut self) -> &mut LocalDiffComments {
        &mut self.comments
    }

    #[cfg(test)]
    pub(crate) fn select_file_for_test(
        &mut self,
        path: &str,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        self.selected = Some((path.to_owned(), staged));
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.load_diff(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_scope_for_test(&mut self, scope: DiffScope, cx: &mut Context<Self>) {
        self.set_scope(scope, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_side_by_side_for_test(&mut self, split: bool, cx: &mut Context<Self>) {
        if self.side_by_side != split {
            self.side_by_side = split;
            let shown = self.diff.clone();
            let scope = shown.as_ref().map_or_else(|| self.scope_key(), |d| d.scope.clone());
            self.comments.on_layout_toggled(shown.as_ref(), &scope, self.side_by_side);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn diff_for_test(&self) -> Option<&ShownDiff> {
        self.diff.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn diff_scope_key_for_test(&self) -> String {
        self.scope_key()
    }

    #[cfg(test)]
    pub(crate) fn diff_error_for_test(&self) -> Option<&str> {
        self.diff_error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn baseline_note_for_test(&self) -> Option<&str> {
        self.baseline_note.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn diff_loaded_path_for_test(&self) -> Option<&str> {
        self.diff.as_ref().map(|d| d.path.as_str())
    }

    #[cfg(test)]
    pub(crate) fn scoped_files_for_test(&self) -> Vec<String> {
        self.scoped.iter().map(|f| f.path.clone()).collect()
    }

    #[cfg(test)]
    pub(crate) fn has_status_file_for_test(&self, path: &str, staged: bool) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.files.iter().any(|f| f.path == path && f.staged == staged))
    }

    #[cfg(test)]
    pub(crate) fn stage_for_test(&mut self, path: &str, cx: &mut Context<Self>) {
        self.toggle_staged(path.to_owned(), false, cx);
    }

    #[cfg(test)]
    pub(crate) fn commit_for_test(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message.update(cx, |m, cx| m.set_value(text.to_owned(), window, cx));
        self.commit(false, window, cx);
    }

    /// Whether an agent changed a listed file, for its marker.
    fn agent_changed(&self, path: &str) -> bool {
        self.ai.is_marked(&self.full_path(path))
    }

    /// Find out which of the listed files agents changed.
    fn mark_files(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<&String> = match self.scope {
            DiffScope::CurrentChange => {
                self.status.iter().flat_map(|status| &status.files).map(|f| &f.path).collect()
            }
            _ => self.scoped.iter().map(|file| &file.path).collect(),
        };
        let files = paths.into_iter().map(|path| self.full_path(path)).collect();
        let worktree = self.worktree.clone();
        ai_context_view::mark(self, cx, |view| &mut view.ai, files, worktree);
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
                            let next_same_section = this
                                .selected
                                .as_ref()
                                .filter(|(path, staged)| {
                                    this.pending_hunk_index
                                        .as_ref()
                                        .is_some_and(|(p, s, _)| p == path && s == staged)
                                })
                                .and_then(|(_, staged)| {
                                    status
                                        .files
                                        .iter()
                                        .find(|f| f.staged == *staged)
                                        .map(|f| (f.path.clone(), f.staged))
                                });
                            this.pending_hunk_index = None;
                            this.selected = next_same_section;
                            this.diff = None;
                            this.active_hunk = 0;
                            this.selected_lines.clear();
                            this.line_anchor = None;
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
            DiffScope::SinceTrunk | DiffScope::SessionChanges => self.load_scoped(cx),
            DiffScope::SingleCommit => self.load_commits(cx),
        }
        cx.notify();
    }

    pub(crate) fn set_scope(&mut self, scope: DiffScope, cx: &mut Context<Self>) {
        if self.scope == scope
            && !(scope == DiffScope::SessionChanges && self.pinned_session_request.is_some())
        {
            return;
        }
        self.scope = scope;
        self.pinned_session_request = None;
        self.selected = None;
        self.scoped_selected = None;
        self.scoped.clear();
        self.summary.clear();
        self.diff = None;
        self.diff_error = None;
        self.baseline_note = None;
        self.diff_request += 1;
        self.scoped_request += 1;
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
                // Start on the newest commit unless one was explicitly chosen (e.g. tray jump).
                if this.commit.is_none() {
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
        self.scoped_request += 1;
        let scoped_request = self.scoped_request;
        if scope == DiffScope::SessionChanges {
            let scope_key = self.scope_key();
            let Some(source) = self.session_source.clone() else {
                self.scoped.clear();
                self.summary = "Session changes are unavailable here".into();
                self.diff = None;
                self.diff_error = None;
                self.baseline_note = None;
                self.comments.on_diff_loaded(None, &scope_key, self.side_by_side, None);
                cx.notify();
                return;
            };
            let expected_session = self.effective_session_request().cloned();
            let request = expected_session.clone().unwrap_or(InsightsRequest {
                workspace_path: self.worktree.clone(),
                agent_kind: None,
                session_id: None,
            });
            let worktree = self.worktree.clone();
            cx.spawn(async move |this, cx| {
                let (files, summary) = cx
                    .background_executor()
                    .spawn(async move { load_session_files(&source, &request, &worktree) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.scoped_request != scoped_request
                        || this.scope != DiffScope::SessionChanges
                        || this.effective_session_request() != expected_session.as_ref()
                    {
                        return;
                    }
                    let still = this
                        .scoped_selected
                        .as_ref()
                        .is_some_and(|path| files.iter().any(|file| &file.path == path));
                    if !still {
                        this.scoped_selected = files.first().map(|f| f.path.clone());
                        this.diff = None;
                        this.diff_error = None;
                        this.baseline_note = None;
                    }
                    this.scoped = files;
                    this.summary = summary;
                    this.mark_files(cx);
                    this.load_diff(cx);
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        self.run(
            cx,
            move |git| (git.scoped_files(scope, commit.as_deref()), commit),
            move |this, (files, commit), cx| {
                // The scope or commit moved on while git ran.
                if this.scoped_request != scoped_request
                    || this.scope != scope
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
                            this.diff_error = None;
                            this.baseline_note = None;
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
        let scope = self.scope;
        let scope_key = self.scope_key();
        let (comments_snap, comments_gen) = self.comments.snapshot_for_bg();
        self.diff_error = None;
        self.baseline_note = None;
        let target = match scope {
            DiffScope::CurrentChange => self.selected.clone(),
            _ => self.scoped_selected.clone().map(|path| (path, false)),
        };
        // What agents did to the file is shown under its diff.
        let file = target.as_ref().map(|(path, _)| self.full_path(path));
        let worktree = self.worktree.clone();
        ai_context_view::load(self, cx, |view| &mut view.ai, file, worktree);
        let Some((path, staged)) = target else {
            self.diff = None;
            self.active_hunk = 0;
            self.selected_lines.clear();
            self.line_anchor = None;
            self.comments.on_diff_loaded(None, &scope_key, self.side_by_side, None);
            return;
        };
        let draft_probe = self.comments.active_draft_probe(&path, &scope_key);
        if scope == DiffScope::SessionChanges {
            let Some(source) = self.session_source.clone() else {
                self.diff = None;
                self.comments.on_diff_loaded(None, &scope_key, self.side_by_side, None);
                return;
            };
            let session_req =
                self.effective_session_request().cloned().unwrap_or(InsightsRequest {
                    workspace_path: self.worktree.clone(),
                    agent_kind: None,
                    session_id: None,
                });
            let worktree = self.worktree.clone();
            cx.spawn(async move |this, cx| {
                let loaded = cx
                    .background_executor()
                    .spawn(async move {
                        let sfd = load_session_file_diff(&source, &session_req, &worktree, &path)?;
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
                                cx.emit(GitViewEvent::Comment(DiffCommentAction::Reconciled(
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
        let worktree = self.worktree.clone();
        let local_tool = self.local_tool.clone();
        let remote_git = self.remote_git.clone();
        let git_host = self.git.clone();
        let status_entry = self
            .status
            .as_ref()
            .and_then(|status| status.files.iter().find(|f| f.path == path && f.staged == staged))
            .map(|f| (f.old_path.clone(), f.change_type == ChangeType::Untracked));
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let load_whole = |scope_key: &str| -> Result<FileDiff, String> {
                        if let Some(remote) = &remote_git {
                            crate::app_view::diff_comments::load_checked_git_file_diff_remote(
                                remote, scope_key, &path,
                            )
                        } else if let Some(tool) = &local_tool {
                            crate::app_view::diff_comments::load_checked_git_file_diff_local(
                                tool,
                                Path::new(&worktree),
                                scope_key,
                                &path,
                            )
                        } else {
                            Err("Git backend is unavailable.".to_owned())
                        }
                    };
                    let parts = if scope == DiffScope::CurrentChange {
                        let git = GitChanges::on_host(git_host.as_ref());
                        let (old_path, untracked) = match status_entry {
                            Some(found) => found,
                            None => git
                                .status()
                                .ok()
                                .and_then(|s| {
                                    s.files
                                        .into_iter()
                                        .find(|f| f.path == path && f.staged == staged)
                                })
                                .map(|f| (f.old_path, f.change_type == ChangeType::Untracked))
                                .unwrap_or((None, false)),
                        };
                        let patch = git
                            .file_patch(&path, old_path.as_deref(), staged, untracked)
                            .map_err(|e| e.0)?;
                        let mut parts = lay_out_patch(patch, staged, untracked);
                        // The patch holds only the changed lines; reading a
                        // Markdown file rendered needs both whole versions.
                        // Without them the file stays text only.
                        if !parts.empty && markdown_diff::is_markdown_path(&parts.path) {
                            parts.markdown = load_whole(&scope_key).ok().map(|whole| {
                                markdown_diff::diff_blocks(
                                    &whole.original_content,
                                    &whole.modified_content,
                                )
                            });
                        }
                        parts
                    } else {
                        lay_out(load_whole(&scope_key)?)
                    };
                    let pre = parts.precompute_comments(
                        &comments_snap,
                        comments_gen,
                        &scope_key,
                        draft_probe.as_ref().map(|(g, p)| (*g, p)),
                    );
                    Ok::<_, String>((parts, pre, scope_key))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request {
                    return;
                }
                match loaded {
                    Ok((parts, pre, captured_scope)) => {
                        let shown = ShownDiff::from_parts(parts, captured_scope.clone());
                        let outcome = this.comments.on_diff_loaded(
                            Some(&shown),
                            &captured_scope,
                            this.side_by_side,
                            Some(pre),
                        );
                        let mut reveal_hunk = false;
                        let mut keep_selection = false;
                        if let Some(patch) = &shown.patch {
                            let hunk_count = patch.hunks.len();
                            let prev_identity = this.diff.as_ref().and_then(|prev| {
                                prev.patch
                                    .as_ref()
                                    .map(|p| (prev.path.as_str(), p.staged, p.fingerprint.as_str()))
                            });
                            let same_file_and_side = prev_identity
                                .is_some_and(|(p, s, _)| p == shown.path && s == patch.staged);
                            let same_fingerprint = same_file_and_side
                                && prev_identity.is_some_and(|(_, _, fp)| fp == patch.fingerprint);
                            if let Some((p_path, p_staged, target_ix)) =
                                this.pending_hunk_index.take()
                                && p_path == shown.path
                                && p_staged == patch.staged
                            {
                                this.active_hunk =
                                    if hunk_count == 0 { 0 } else { target_ix.min(hunk_count - 1) };
                                reveal_hunk = hunk_count > 0;
                            } else if same_fingerprint {
                                if hunk_count == 0 {
                                    this.active_hunk = 0;
                                } else {
                                    this.active_hunk = this.active_hunk.min(hunk_count - 1);
                                    keep_selection = true;
                                }
                            } else if same_file_and_side {
                                this.active_hunk = if hunk_count == 0 {
                                    0
                                } else {
                                    this.active_hunk.min(hunk_count - 1)
                                };
                            } else {
                                this.active_hunk = 0;
                            }
                        } else {
                            this.active_hunk = 0;
                            this.pending_hunk_index = None;
                        }
                        if !keep_selection {
                            this.selected_lines.clear();
                            this.line_anchor = None;
                        }
                        this.diff = Some(shown);
                        this.diff_error = None;
                        this.baseline_note = None;
                        if reveal_hunk {
                            this.scroll_to_active_hunk();
                        }
                        if let Some(notice) = outcome.draft_notice {
                            this.show_toast(notice, false, cx);
                        }
                        if !outcome.updates.is_empty() {
                            cx.emit(GitViewEvent::Comment(DiffCommentAction::Reconciled(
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
                        this.active_hunk = 0;
                        this.selected_lines.clear();
                        this.line_anchor = None;
                        this.comments.on_diff_loaded(None, &active_scope, this.side_by_side, None);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_toast(&mut self, text: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.show_toast_for(text, is_error, TOAST_TIME, cx);
    }

    fn show_toast_for(
        &mut self,
        text: impl Into<String>,
        is_error: bool,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        self.show_toast_with_actions(
            GitToast { text: text.into(), is_error, undo_backup: None, open_patch: None },
            duration,
            cx,
        );
    }

    fn show_toast_with_actions(
        &mut self,
        toast: GitToast,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        let is_error = toast.is_error;
        self.toast = Some(toast);
        self.toast_count += 1;
        let count = self.toast_count;
        // A failure stays until it is dismissed.
        if !is_error {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(duration).await;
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

    // --- Per-hunk and per-line selection and actions ---

    fn row_index_for_hunk(&self, hunk_index: usize) -> Option<usize> {
        let patch = self.diff.as_ref()?.patch.as_ref()?;
        if self.side_by_side {
            patch.split_meta.iter().position(|meta| match meta {
                SplitRowMeta::HunkHeader { hunk_index: h } => *h == hunk_index,
                SplitRowMeta::Pair { header_before: Some(h), .. } => *h == hunk_index,
                _ => false,
            })
        } else {
            patch.row_meta.iter().position(|meta| match meta {
                PatchRowMeta::HunkHeader { hunk_index: h } => *h == hunk_index,
                PatchRowMeta::Line { header_before: Some(h), .. } => *h == hunk_index,
                _ => false,
            })
        }
    }

    fn scroll_to_active_hunk(&mut self) {
        if let Some(row_index) = self.row_index_for_hunk(self.active_hunk) {
            self.comments.scroll_to_diff_row(row_index);
        }
    }

    fn select_hunk(&mut self, hunk_index: usize, cx: &mut Context<Self>) {
        self.active_hunk = hunk_index;
        self.selected_lines.clear();
        self.line_anchor = None;
        cx.notify();
    }

    fn click_unified_line(
        &mut self,
        hunk_index: usize,
        line_index: usize,
        selectable: bool,
        shift: bool,
        platform: bool,
        cx: &mut Context<Self>,
    ) {
        if !selectable {
            self.select_hunk(hunk_index, cx);
            return;
        }
        let Some(patch) = self.diff.as_ref().and_then(|d| d.patch.as_ref()) else {
            return;
        };
        let Some(PatchHunkKind::Content { lines, .. }) =
            patch.hunks.get(hunk_index).map(|h| &h.kind)
        else {
            return;
        };
        if shift
            && self.active_hunk == hunk_index
            && let Some(LineSelectAnchor::Unified {
                hunk_index: anchor_hunk,
                line_index: anchor_line,
            }) = self.line_anchor
            && anchor_hunk == hunk_index
        {
            let (lo, hi) = (anchor_line.min(line_index), anchor_line.max(line_index));
            self.selected_lines.clear();
            for (idx, line) in lines.iter().enumerate() {
                if idx >= lo
                    && idx <= hi
                    && line.kind != tempest_core::vcs::git_patch::PatchLineKind::Context
                {
                    self.selected_lines.insert(idx);
                }
            }
        } else if platform && self.active_hunk == hunk_index {
            if !self.selected_lines.remove(&line_index) {
                self.selected_lines.insert(line_index);
            }
            self.line_anchor = Some(LineSelectAnchor::Unified { hunk_index, line_index });
        } else if self.active_hunk == hunk_index
            && self.selected_lines.len() == 1
            && self.selected_lines.contains(&line_index)
        {
            self.selected_lines.clear();
            self.line_anchor = None;
        } else {
            self.active_hunk = hunk_index;
            self.selected_lines.clear();
            self.selected_lines.insert(line_index);
            self.line_anchor = Some(LineSelectAnchor::Unified { hunk_index, line_index });
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn click_split_line(
        &mut self,
        hunk_index: usize,
        pair_index: usize,
        side: DiffSide,
        meta: Option<(usize, bool)>,
        shift: bool,
        platform: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((line_index, true)) = meta else {
            self.select_hunk(hunk_index, cx);
            return;
        };
        let Some(patch) = self.diff.as_ref().and_then(|d| d.patch.as_ref()) else {
            return;
        };
        if shift
            && self.active_hunk == hunk_index
            && let Some(LineSelectAnchor::Split {
                hunk_index: anchor_hunk,
                pair_index: anchor_pair,
                side: anchor_side,
            }) = self.line_anchor
            && anchor_hunk == hunk_index
        {
            let (lo, hi) = (anchor_pair.min(pair_index), anchor_pair.max(pair_index));
            let include_left = anchor_side == DiffSide::Left || side == DiffSide::Left;
            let include_right = anchor_side == DiffSide::Right || side == DiffSide::Right;
            self.selected_lines.clear();
            for pair_meta in patch.split_meta.get(lo..=hi).unwrap_or_default() {
                if let SplitRowMeta::Pair { hunk_index: h, left_line, right_line, .. } = pair_meta
                    && *h == hunk_index
                {
                    if include_left && let Some((idx, true)) = *left_line {
                        self.selected_lines.insert(idx);
                    }
                    if include_right && let Some((idx, true)) = *right_line {
                        self.selected_lines.insert(idx);
                    }
                }
            }
        } else if platform && self.active_hunk == hunk_index {
            if !self.selected_lines.remove(&line_index) {
                self.selected_lines.insert(line_index);
            }
            self.line_anchor = Some(LineSelectAnchor::Split { hunk_index, pair_index, side });
        } else if self.active_hunk == hunk_index
            && self.selected_lines.len() == 1
            && self.selected_lines.contains(&line_index)
        {
            self.selected_lines.clear();
            self.line_anchor = None;
        } else {
            self.active_hunk = hunk_index;
            self.selected_lines.clear();
            self.selected_lines.insert(line_index);
            self.line_anchor = Some(LineSelectAnchor::Split { hunk_index, pair_index, side });
        }
        cx.notify();
    }

    fn trigger_hunk_action(
        &mut self,
        hunk_index: usize,
        selected_only: bool,
        action: HunkAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.hunk_busy || self.restore_modal.is_some() {
            return;
        }
        if self.scope != DiffScope::CurrentChange {
            self.show_toast(
                "Switch to Working Changes to stage, unstage, or discard hunks.",
                false,
                cx,
            );
            return;
        }
        let Some(shown) = self.diff.clone() else {
            self.show_toast("Select a file first.", false, cx);
            return;
        };
        let Some(patch) = shown.patch.clone() else {
            return;
        };
        if patch.is_binary {
            self.show_toast(HunkActionError::BinaryFile.to_string(), true, cx);
            return;
        }
        if patch.is_non_utf8 {
            self.show_toast(HunkActionError::NonUtf8File.to_string(), true, cx);
            return;
        }
        if patch.is_conflict {
            self.show_toast(HunkActionError::MergeConflict.to_string(), true, cx);
            return;
        }
        if let Some(reason) = &patch.whole_file_only_reason {
            self.show_toast(reason.clone(), true, cx);
            return;
        }
        match action {
            HunkAction::Stage | HunkAction::Discard if patch.staged => {
                self.show_toast("Select an unstaged file to stage or discard hunks.", false, cx);
                return;
            }
            HunkAction::Unstage if !patch.staged => {
                self.show_toast("Select a staged file to unstage hunks.", false, cx);
                return;
            }
            _ => {}
        }
        let Some(hunk) = patch.hunks.get(hunk_index) else {
            self.show_toast("No hunk selected.", false, cx);
            return;
        };
        let chosen_lines: Option<BTreeSet<usize>> = if selected_only {
            if self.active_hunk != hunk_index || self.selected_lines.is_empty() {
                self.show_toast("Select changed lines inside a hunk first.", false, cx);
                return;
            }
            Some(self.selected_lines.clone())
        } else {
            None
        };

        if action == HunkAction::Discard {
            let (added, removed) = hunk.change_counts(chosen_lines.as_ref());
            let total = added + removed;
            let title = match &hunk.kind {
                PatchHunkKind::ModeChange { old_mode, new_mode } => {
                    format!("Discard mode change ({old_mode} → {new_mode}) in “{}”?", shown.path)
                }
                PatchHunkKind::EmptyFile { deleted: true, .. } => {
                    format!("Restore deleted empty file “{}”?", shown.path)
                }
                PatchHunkKind::EmptyFile { deleted: false, .. } => {
                    format!("Discard new empty file “{}”?", shown.path)
                }
                _ if selected_only => format!(
                    "Discard {total} selected {} in “{}”?",
                    if total == 1 { "line" } else { "lines" },
                    shown.path
                ),
                _ => format!("Discard hunk in “{}”?", shown.path),
            };
            let loss_summary = if total > 0 {
                format!(
                    "{total} changed {} (+{added} added, −{removed} removed) will be discarded.",
                    if total == 1 { "line" } else { "lines" }
                )
            } else {
                "This file change will be discarded.".to_owned()
            };
            let detail = format!(
                "{loss_summary} A backup patch will be saved under {} so you can restore it with git apply.",
                self.discard_backups_dir.display()
            );
            let answer = window.prompt(
                PromptLevel::Warning,
                &title,
                Some(&detail),
                &["Discard", "Cancel"],
                cx,
            );
            cx.spawn(async move |this, cx| {
                if answer.await != Ok(0) {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    this.execute_hunk_action(shown, patch, hunk_index, chosen_lines, action, cx);
                });
            })
            .detach();
            return;
        }

        self.execute_hunk_action(shown, patch, hunk_index, chosen_lines, action, cx);
    }

    fn execute_hunk_action(
        &mut self,
        shown: ShownDiff,
        patch: ShownPatch,
        hunk_index: usize,
        chosen_lines: Option<BTreeSet<usize>>,
        action: HunkAction,
        cx: &mut Context<Self>,
    ) {
        if self.hunk_busy {
            return;
        }
        self.hunk_busy = true;
        let path = shown.path.clone();
        let old_path = patch.old_path.clone();
        let staged = patch.staged;
        let untracked = patch.untracked;
        let expected_fingerprint = patch.fingerprint.clone();
        let expected_machine_id = patch.source_machine_id.clone();
        let backup_dir = self.discard_backups_dir.clone();
        let worktree_label = self.worktree.clone();
        let selected_only = chosen_lines.is_some();
        let done_path = path.clone();

        self.run(
            cx,
            move |git| {
                let req = HunkActionRequest {
                    path: &path,
                    old_path: old_path.as_deref(),
                    staged,
                    untracked,
                    hunk_index,
                    selected_lines: chosen_lines.as_ref(),
                    action,
                    expected_fingerprint: &expected_fingerprint,
                    backup_dir: (action == HunkAction::Discard).then_some(backup_dir.as_path()),
                    worktree_label: &worktree_label,
                };
                git.apply_hunk_action_with_machine(&req, expected_machine_id.as_deref())
            },
            move |this, result, cx| {
                this.hunk_busy = false;
                match result {
                    Ok(res) => {
                        let total = res.added + res.removed;
                        this.pending_hunk_index = Some((done_path.clone(), staged, hunk_index));
                        this.selected_lines.clear();
                        this.line_anchor = None;
                        match action {
                            HunkAction::Stage => {
                                let msg = if selected_only {
                                    format!(
                                        "Staged {total} {}",
                                        if total == 1 { "line" } else { "lines" }
                                    )
                                } else {
                                    "Staged hunk".to_owned()
                                };
                                this.show_toast(msg, false, cx);
                            }
                            HunkAction::Unstage => {
                                let msg = if selected_only {
                                    format!(
                                        "Unstaged {total} {}",
                                        if total == 1 { "line" } else { "lines" }
                                    )
                                } else {
                                    "Unstaged hunk".to_owned()
                                };
                                this.show_toast(msg, false, cx);
                            }
                            HunkAction::Discard => {
                                let backup_note = res
                                    .backup_path
                                    .as_ref()
                                    .map(|p| format!(" Backup saved to {}", p.display()))
                                    .unwrap_or_default();
                                let prefix = if selected_only {
                                    format!(
                                        "Discarded {total} {}.",
                                        if total == 1 { "line" } else { "lines" }
                                    )
                                } else {
                                    "Discarded hunk.".to_owned()
                                };
                                let undo_backup = res
                                    .backup_path
                                    .as_ref()
                                    .and_then(|p| p.file_name()?.to_str().map(str::to_owned))
                                    .zip(res.patch_sha256.clone());
                                this.show_toast_with_actions(
                                    GitToast {
                                        text: format!("{prefix}{backup_note}"),
                                        is_error: false,
                                        undo_backup,
                                        open_patch: None,
                                    },
                                    BACKUP_TOAST_TIME,
                                    cx,
                                );
                            }
                        }
                        cx.emit(GitViewEvent::FilesChanged {
                            paths: vec![done_path],
                            working_tree_modified: action == HunkAction::Discard,
                        });
                        this.refresh(cx);
                    }
                    Err(HunkActionError::StaleDiff) => {
                        this.show_toast(HunkActionError::StaleDiff.to_string(), true, cx);
                        this.refresh(cx);
                    }
                    Err(error) => {
                        this.show_toast(error.to_string(), true, cx);
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn stage_hunk_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_hunk_action(self.active_hunk, false, HunkAction::Stage, window, cx);
    }

    pub(crate) fn unstage_hunk_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_hunk_action(self.active_hunk, false, HunkAction::Unstage, window, cx);
    }

    pub(crate) fn discard_hunk_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_hunk_action(self.active_hunk, false, HunkAction::Discard, window, cx);
    }

    pub(crate) fn stage_lines_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_hunk_action(self.active_hunk, true, HunkAction::Stage, window, cx);
    }

    pub(crate) fn unstage_lines_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_hunk_action(self.active_hunk, true, HunkAction::Unstage, window, cx);
    }

    pub(crate) fn discard_lines_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_hunk_action(self.active_hunk, true, HunkAction::Discard, window, cx);
    }

    pub(crate) fn step_hunk_command(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(count) = self
            .diff
            .as_ref()
            .and_then(|d| d.patch.as_ref())
            .map(|p| p.hunks.len())
            .filter(|&n| n > 0)
        else {
            return;
        };
        let next = if delta >= 0 {
            (self.active_hunk + delta as usize).min(count - 1)
        } else {
            self.active_hunk.saturating_sub(delta.unsigned_abs())
        };
        self.active_hunk = next;
        self.selected_lines.clear();
        self.line_anchor = None;
        self.scroll_to_active_hunk();
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn active_hunk_for_test(&self) -> usize {
        self.active_hunk
    }

    #[cfg(test)]
    pub(crate) fn selected_lines_for_test(&self) -> &BTreeSet<usize> {
        &self.selected_lines
    }

    #[cfg(test)]
    pub(crate) fn toast_for_test(&self) -> Option<(&str, bool)> {
        self.toast.as_ref().map(|t| (t.text.as_str(), t.is_error))
    }

    #[cfg(test)]
    pub(crate) fn toast_has_undo_for_test(&self) -> bool {
        self.toast.as_ref().is_some_and(|t| t.undo_backup.is_some())
    }

    #[cfg(test)]
    pub(crate) fn restore_modal_open_for_test(&self) -> bool {
        self.restore_modal.is_some()
    }

    #[cfg(test)]
    pub(crate) fn restore_modal_backups_for_test(&self) -> Vec<DiscardBackupSummary> {
        self.restore_modal.as_ref().map(|m| m.backups.clone()).unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn restore_modal_error_for_test(&self) -> Option<&str> {
        self.restore_modal
            .as_ref()
            .and_then(|m| m.restore_error.as_ref().map(|(msg, _)| msg.as_str()))
    }

    /// Open the "Restore Discarded Changes…" overlay modal and load this
    /// worktree's saved backups on a background executor.
    pub(crate) fn open_restore_backups(&mut self, cx: &mut Context<Self>) {
        self.picker = None;
        self.file_menu = None;
        let selected_id = self.restore_modal.as_ref().and_then(|m| m.selected_id.clone());
        self.restore_modal = Some(RestoreBackupsModal {
            loading: true,
            load_error: None,
            backups: Vec::new(),
            selected_id,
            restore_error: None,
            restoring: false,
        });
        self.reload_restore_backups(cx);
        cx.notify();
    }

    fn reload_restore_backups(&mut self, cx: &mut Context<Self>) {
        self.backups_request += 1;
        let request = self.backups_request;
        let backup_dir = self.discard_backups_dir.clone();
        let worktree = self.worktree.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { list_discard_backups(&backup_dir, Some(&worktree)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.backups_request != request {
                    return;
                }
                let Some(modal) = this.restore_modal.as_mut() else {
                    return;
                };
                modal.loading = false;
                match result {
                    Ok(backups) => {
                        modal.load_error = None;
                        let keep = modal
                            .selected_id
                            .as_ref()
                            .filter(|id| backups.iter().any(|b| &b.id == *id))
                            .cloned();
                        modal.selected_id = keep.or_else(|| backups.first().map(|b| b.id.clone()));
                        modal.backups = backups;
                    }
                    Err(err) => {
                        modal.load_error = Some(err.0);
                        modal.backups.clear();
                        modal.selected_id = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn is_restore_modal_open(&self) -> bool {
        self.restore_modal.is_some()
    }

    pub(crate) fn dismiss_restore_modal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.restore_modal.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Restore a saved discard backup patch into the current worktree via the
    /// active [`GitChanges`] backend (local or SSH host), opening it strictly
    /// relative to `self.discard_backups_dir` and verifying its patch SHA-256
    /// digest against the previewed/discarded bytes. When `from_modal` is true,
    /// errors are displayed inline inside the modal with an "Open Patch File"
    /// action; otherwise errors appear in the toast with "Open Patch".
    pub(crate) fn restore_discard_backup_entry(
        &mut self,
        filename: String,
        expected_patch_sha256: Option<String>,
        from_modal: bool,
        cx: &mut Context<Self>,
    ) {
        if self.hunk_busy {
            return;
        }
        self.hunk_busy = true;
        if let Some(modal) = self.restore_modal.as_mut() {
            modal.restoring = true;
            modal.restore_error = None;
        }
        if !from_modal {
            self.toast = None;
        }
        let backup_dir = self.discard_backups_dir.clone();
        let worktree_label = self.worktree.clone();
        let patch_for_err = backup_dir.join(&filename);
        self.run(
            cx,
            move |git| {
                git.restore_discard_backup_checked(
                    &backup_dir,
                    &filename,
                    Some(&worktree_label),
                    expected_patch_sha256.as_deref(),
                )
            },
            move |this, result, cx| {
                this.hunk_busy = false;
                if let Some(modal) = this.restore_modal.as_mut() {
                    modal.restoring = false;
                }
                match result {
                    Ok(res) => {
                        let mut msg = format!("Restored discarded changes to {}.", res.file_path);
                        if let Some(mode) = res.mode_restored
                            && !matches!(mode, 0o644 | 0o755)
                        {
                            msg.push_str(&format!(" (mode {:04o})", mode));
                        }
                        if let Some(warn) = res.warning {
                            msg.push_str(&format!(" Note: {warn}"));
                        }
                        if from_modal {
                            this.restore_modal = None;
                        }
                        this.scope = DiffScope::CurrentChange;
                        this.selected = Some((res.file_path.clone(), false));
                        this.show_toast(msg, false, cx);
                        cx.emit(GitViewEvent::FilesChanged {
                            paths: vec![res.file_path],
                            working_tree_modified: true,
                        });
                        this.refresh(cx);
                    }
                    Err(err) => {
                        let message = err.to_string();
                        let offer_patch = matches!(
                            err,
                            RestoreDiscardError::DoesNotApply { .. }
                                | RestoreDiscardError::WorktreeMismatch { .. }
                                | RestoreDiscardError::InvalidBackup(_)
                                | RestoreDiscardError::BackupChanged
                                | RestoreDiscardError::MachineMismatch
                                | RestoreDiscardError::UnverifiedRemoteBackup
                        );
                        if from_modal && let Some(modal) = this.restore_modal.as_mut() {
                            modal.restore_error = Some((message, patch_for_err));
                        } else {
                            this.show_toast_with_actions(
                                GitToast {
                                    text: message,
                                    is_error: true,
                                    undo_backup: None,
                                    open_patch: offer_patch.then_some(patch_for_err),
                                },
                                BACKUP_TOAST_TIME,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn hunk_count_for_test(&self) -> usize {
        self.diff.as_ref().and_then(|d| d.patch.as_ref()).map_or(0, |p| p.hunks.len())
    }

    /// Change the index, then show the result.
    fn index_op(
        &mut self,
        paths: Vec<String>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&GitChanges) -> Result<(), tempest_core::vcs::VcsError> + Send + 'static,
    ) {
        self.run(cx, work, move |this, result, cx| {
            if let Err(error) = result {
                this.show_toast(error.0, true, cx);
            } else {
                cx.emit(GitViewEvent::FilesChanged { paths, working_tree_modified: false });
            }
            this.refresh(cx);
        });
    }

    fn toggle_staged(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        // Follow the file to the other list.
        if self.selected.as_ref() == Some(&(path.clone(), staged)) {
            self.selected = Some((path.clone(), !staged));
            self.diff = None;
            self.diff_error = None;
            self.baseline_note = None;
            self.diff_request += 1;
        }
        let changed = vec![path.clone()];
        self.index_op(
            changed,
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
                    let full = this.full_path(&open);
                    cx.emit(GitViewEvent::OpenFile(full));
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
                    let full = this.copy_path(&copy);
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(full));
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
                            Ok(()) => {
                                this.show_toast(format!("Reverted {reverted}"), false, cx);
                                cx.emit(GitViewEvent::FilesChanged {
                                    paths: vec![reverted],
                                    working_tree_modified: true,
                                });
                            }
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
                        cx.emit(GitViewEvent::FilesChanged {
                            paths: Vec::new(),
                            working_tree_modified: false,
                        });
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
            .when(self.session_source.is_some() && !hosts::is_host_path(&self.worktree), |bar| {
                bar.child(scope("scope-session", "This Session", DiffScope::SessionChanges))
            })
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
            .child(self.comments.render_tray_button("git-comments-tray", cx, |this, cx| {
                this.toggle_comments_tray(cx);
            }))
            .children(self.rendered_markdown.toggle(
                "git-diff-markdown",
                self.diff.as_ref(),
                cx,
                |view| &mut view.rendered_markdown,
            ))
            .child(
                button("diff-layout", if self.side_by_side { "Unified" } else { "Split" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.side_by_side = !this.side_by_side;
                        let shown = this.diff.clone();
                        let scope =
                            shown.as_ref().map_or_else(|| this.scope_key(), |d| d.scope.clone());
                        this.comments.on_layout_toggled(shown.as_ref(), &scope, this.side_by_side);
                        cx.notify();
                    })),
            )
            .child(
                button("git-refresh", "Refresh")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child({
                let view = cx.entity().downgrade();
                Button::new("git-more-menu")
                    .debug_selector(|| "git-more-menu".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::Ellipsis)
                    .dropdown_menu(move |menu, _, _| {
                        let restore_view = view.clone();
                        let refresh_view = view.clone();
                        menu.item(PopupMenuItem::new("Restore Discarded Changes…").on_click(
                            move |_, window, cx| {
                                let restore_view = restore_view.clone();
                                window.defer(cx, move |_, cx| {
                                    let _ = restore_view
                                        .update(cx, |this, cx| this.open_restore_backups(cx));
                                });
                            },
                        ))
                        .item(PopupMenuItem::new("Refresh").on_click(
                            move |_, window, cx| {
                                let refresh_view = refresh_view.clone();
                                window.defer(cx, move |_, cx| {
                                    let _ = refresh_view.update(cx, |this, cx| this.refresh(cx));
                                });
                            },
                        ))
                    })
            })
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
                this.index_op(Vec::new(), cx, move |git| {
                    if staged { git.unstage_all() } else { git.stage_all() }
                })
            }));
            list = list.child(section(title).child(all));
            for file in files {
                let selected = self.selected.as_ref() == Some(&(file.path.clone(), staged));
                let id = format!("{}-{}", if staged { "staged" } else { "change" }, file.path);
                let (select, toggle, revert, open) =
                    (file.path.clone(), file.path.clone(), file.path.clone(), file.path.clone());
                let comment_count = self.comments.file_pending_count(&file.path);
                list = list.child(
                    file_row_marked(
                        id.clone(),
                        &file.path,
                        file.change_type,
                        selected,
                        self.agent_changed(&file.path),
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
                    .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                        if event.click_count() > 1 {
                            let full = this.full_path(&open);
                            cx.emit(GitViewEvent::OpenFile(full));
                            return;
                        }
                        this.selected = Some((select.clone(), staged));
                        this.diff = None;
                        this.diff_error = None;
                        this.baseline_note = None;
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
                            this.diff_error = None;
                            this.baseline_note = None;
                            this.diff_request += 1;
                            this.scoped_request += 1;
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
            let comment_count = self.comments.file_pending_count(&file.path);
            files = files.child(
                file_row_marked(
                    format!("scoped-{}", file.path),
                    &file.path,
                    file.change_type,
                    selected,
                    self.agent_changed(&file.path),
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scoped_selected = Some(path.clone());
                    this.diff = None;
                    this.diff_error = None;
                    this.baseline_note = None;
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

    fn render_restore_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let modal = self.restore_modal.as_ref()?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let selected = modal
            .selected_id
            .as_ref()
            .and_then(|id| modal.backups.iter().find(|b| &b.id == id))
            .or_else(|| modal.backups.first());

        let mut list = div()
            .id("restore-backups-list")
            .w(px(280.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme::surface0())
            .py_1();

        if modal.loading {
            list = list.child(
                div()
                    .p_3()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Loading backups…"),
            );
        } else if let Some(err) = &modal.load_error {
            list = list
                .child(div().p_3().text_size(px(12.)).text_color(theme::red()).child(err.clone()));
        } else if modal.backups.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("No discarded-change backups found for this worktree."),
            );
        } else {
            for (idx, backup) in modal.backups.iter().enumerate() {
                let is_sel = selected.is_some_and(|s| s.id == backup.id);
                let id_for_click = backup.id.clone();
                let age = format_backup_age(backup.created_at_ms, now_ms);
                let restored_badge = backup.restored_at_ms.map(|_| "Restored");
                let mode_badge = backup
                    .original_mode
                    .filter(|m| !matches!(m, 0o644 | 0o755))
                    .map(|m| format!("{m:04o}"));
                let counts = if backup.added > 0 || backup.removed > 0 {
                    format!("+{} −{}", backup.added, backup.removed)
                } else if backup.is_new_file {
                    "new file".to_owned()
                } else {
                    "change".to_owned()
                };
                list = list.child(
                    div()
                        .id(SharedString::from(format!("backup-row-{idx}")))
                        .debug_selector(move || format!("backup-row-{idx}"))
                        .mx_1()
                        .px_2()
                        .py_1p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(is_sel, |row| row.bg(theme::surface1()))
                        .hover(|style| style.bg(theme::surface0()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(m) = this.restore_modal.as_mut() {
                                m.selected_id = Some(id_for_click.clone());
                                m.restore_error = None;
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(theme::text())
                                        .child(backup.file_path.clone()),
                                )
                                .children(restored_badge.map(|label| {
                                    div()
                                        .flex_none()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(theme::surface0())
                                        .text_size(px(10.))
                                        .text_color(theme::green())
                                        .child(label)
                                })),
                        )
                        .child(
                            div()
                                .mt_0p5()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(counts)
                                .child(age)
                                .children(mode_badge.map(|m| {
                                    div().text_color(theme::subtext()).child(format!("mode {m}"))
                                })),
                        ),
                );
            }
        }

        let right: AnyElement = if let Some(backup) = selected {
            let restore_id = backup.id.clone();
            let restore_sha = backup.patch_sha256.clone();
            let open_path = backup.path.clone();
            let age = format_backup_age(backup.created_at_ms, now_ms);
            let restored_note = backup
                .restored_at_ms
                .map(|ms| format!("Restored {}", format_backup_age(ms, now_ms)));
            let mut preview_box = div()
                .id("restore-backup-preview")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2()
                .bg(theme::crust())
                .font_family("Menlo")
                .text_size(px(11.));
            for line in backup.preview.lines() {
                let (color, bg) = if line.starts_with('+') && !line.starts_with("+++") {
                    (theme::green(), Some(theme::green().opacity(0.08)))
                } else if line.starts_with('-') && !line.starts_with("---") {
                    (theme::red(), Some(theme::red().opacity(0.08)))
                } else if line.starts_with("@@ ") {
                    (theme::blue(), Some(theme::surface0().opacity(0.6)))
                } else if line.starts_with("diff --git")
                    || line.starts_with("---")
                    || line.starts_with("+++")
                    || line.starts_with("new file mode")
                    || line.starts_with("deleted file mode")
                {
                    (theme::overlay(), None)
                } else {
                    (theme::text(), None)
                };
                preview_box = preview_box.child(
                    div()
                        .px_1()
                        .text_color(color)
                        .when_some(bg, |d, c| d.bg(c))
                        .child(if line.is_empty() { " ".to_owned() } else { line.to_owned() }),
                );
            }
            if backup.preview_truncated {
                preview_box =
                    preview_box.child(div().mt_2().px_1().text_color(theme::overlay()).child(
                        "… Preview truncated. Use Open Patch File to inspect the full patch.",
                    ));
            }
            let error_banner = modal.restore_error.as_ref().map(|(msg, err_path)| {
                let err_open = err_path.clone();
                div()
                    .mx_3()
                    .mt_2()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::red())
                    .bg(theme::red().opacity(0.10))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(theme::text())
                            .child(msg.clone()),
                    )
                    .child(
                        div().flex_none().child(
                            Button::new("restore-open-patch-error")
                                .debug_selector(|| "restore-open-patch-error".to_owned())
                                .label("Open Patch File")
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restore_modal = None;
                                    cx.emit(GitViewEvent::OpenPatchFile(err_open.clone()));
                                    cx.notify();
                                })),
                        ),
                    )
            });
            let restore_label = if modal.restoring {
                "Restoring…"
            } else if backup.restored_at_ms.is_some() {
                "Restore Again"
            } else {
                "Restore"
            };
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(theme::surface0())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::text())
                                .child(backup.file_path.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(11.))
                                .child(
                                    div()
                                        .text_color(theme::green())
                                        .child(format!("+{}", backup.added)),
                                )
                                .child(
                                    div()
                                        .text_color(theme::red())
                                        .child(format!("−{}", backup.removed)),
                                )
                                .child(div().text_color(theme::overlay()).child(age))
                                .children(
                                    restored_note
                                        .map(|note| div().text_color(theme::green()).child(note)),
                                ),
                        ),
                )
                .children(error_banner)
                .child(preview_box)
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(theme::surface0())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(backup.path.display().to_string()),
                        )
                        .child(
                            div().flex_none().child(
                                Button::new("restore-open-patch")
                                    .debug_selector(|| "restore-open-patch".to_owned())
                                    .label("Open Patch File")
                                    .xsmall()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.restore_modal = None;
                                        cx.emit(GitViewEvent::OpenPatchFile(open_path.clone()));
                                        cx.notify();
                                    })),
                            ),
                        )
                        .child(
                            div().flex_none().child(
                                Button::new("restore-apply-btn")
                                    .debug_selector(|| "restore-apply-btn".to_owned())
                                    .label(restore_label)
                                    .xsmall()
                                    .primary()
                                    .disabled(modal.restoring || self.hunk_busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.restore_discard_backup_entry(
                                            restore_id.clone(),
                                            Some(restore_sha.clone()),
                                            true,
                                            cx,
                                        );
                                    })),
                            ),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("Select a backup to preview its patch.")
                .into_any_element()
        };

        let dialog = div()
            .id("restore-backups-modal")
            .debug_selector(|| "restore-backups-modal".to_owned())
            .w(px(820.))
            .max_w(px(960.))
            .h(px(520.))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::base())
            .shadow_xl()
            .overflow_hidden()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(theme::text())
                                    .child("Restore Discarded Changes"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .child(discard_backup_retention_rule()),
                            ),
                    )
                    .child(
                        Button::new("git-restore-close")
                            .debug_selector(|| "git-restore-close".to_owned())
                            .label("Close")
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dismiss_restore_modal(cx);
                            })),
                    ),
            )
            .child(div().flex_1().min_h_0().flex().overflow_hidden().child(list).child(right));

        Some(
            div()
                .id("restore-backups-backdrop")
                .absolute()
                .inset_0()
                .bg(theme::crust().opacity(0.6))
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.dismiss_restore_modal(cx);
                    }),
                )
                .child(dialog)
                .into_any_element(),
        )
    }
}

pub(crate) fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    // Shaped as the small outlined buttons of the worktree toolbar are.
    let id: SharedString = id.into();
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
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

/// Whether a diff view shows Markdown files rendered, and where the
/// rendered file shown is scrolled to.
#[derive(Default)]
pub(crate) struct RenderedMarkdown {
    pub(crate) on: bool,
    /// The file the scroll position belongs to.
    path: String,
    scroll: gpui_kit::ScrollHandle,
}

impl RenderedMarkdown {
    pub(crate) fn starting(on: bool) -> Self {
        Self { on, ..Self::default() }
    }

    /// The toolbar's Rendered / Text switch, when the file shown is Markdown.
    pub(crate) fn toggle<V: 'static>(
        &self,
        id: &'static str,
        shown: Option<&ShownDiff>,
        cx: &mut Context<V>,
        access: fn(&mut V) -> &mut RenderedMarkdown,
    ) -> Option<gpui_kit::Stateful<gpui_kit::Div>> {
        shown.and_then(|shown| shown.markdown.as_ref())?;
        let label = if self.on { "Text" } else { "Rendered" };
        Some(button(id, label).on_click(cx.listener(move |view, _, _, cx| {
            let state = access(view);
            state.on = !state.on;
            cx.notify();
        })))
    }

    /// The rendered file, when it is to be shown rendered.
    pub(crate) fn render(&mut self, id: &str, shown: Option<&ShownDiff>) -> Option<AnyElement> {
        let shown = shown.filter(|_| self.on)?;
        let blocks = shown.markdown.as_ref()?;
        if self.path != shown.path {
            self.path = shown.path.clone();
            self.scroll = gpui_kit::ScrollHandle::new();
        }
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
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(header)
                .child(div().flex_1().min_h_0().child(crate::markdown_diff_view::render(
                    &format!("{id}-{}", shown.path),
                    blocks,
                    &self.scroll,
                    crate::pr_review_view::open_safe_markdown_link,
                )))
                .into_any_element(),
        )
    }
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
    let body: AnyElement = if shown.prepared.rows.is_empty() {
        message(if shown.empty { "Nothing to show for this file" } else { "No differences" })
    } else {
        render_diff_rows(
            SharedString::from(if side_by_side { "diff-split" } else { "diff-unified" }),
            &shown.prepared,
            shown.scroll.clone(),
            side_by_side,
        )
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(div().flex_1().overflow_hidden().font_family("Menlo").child(body))
        .into_any_element()
}

/// The scrollable rows of a prepared diff, in one column or two, with
/// horizontal scrolling of long lines and a horizontal scrollbar on overflow.
pub(crate) fn render_diff_rows(
    id: SharedString,
    prepared: &PreparedDiff,
    scroll: DiffScroll,
    side_by_side: bool,
) -> AnyElement {
    let h_scroll = scroll.offset();
    let max_cols = prepared.max_cols;
    let mut list = if side_by_side {
        let pairs = prepared.pairs.clone();
        uniform_list(id, pairs.len(), move |range, _, _| {
            range.map(|index| split_row(&pairs[index], h_scroll)).collect::<Vec<_>>()
        })
    } else {
        let rows = prepared.rows.clone();
        uniform_list(id, rows.len(), move |range, _, _| {
            range.map(|index| unified_row(&rows[index], h_scroll)).collect::<Vec<_>>()
        })
    }
    .size_full();
    // Horizontal scroll belongs to the diff viewer; keep the list strictly vertical.
    list.style().restrict_scroll_to_axis = Some(true);
    wrap_diff_h_scroll(list.into_any_element(), scroll, max_cols, side_by_side, 0.)
}

/// Wrap a diff list with horizontal wheel scrolling and a bottom scrollbar
/// when lines overflow the viewport. `extra_gutter` is any width taken beside
/// the diff rows (such as PR Review's line-comment buttons).
pub(crate) fn wrap_diff_h_scroll(
    body: AnyElement,
    scroll: DiffScroll,
    max_cols: usize,
    side_by_side: bool,
    extra_gutter: f32,
) -> AnyElement {
    let measure_scroll = scroll.clone();
    let overlay = gpui_kit::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal),
        move |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, hitbox, window, cx| {
            let total = f32::from(bounds.size.width);
            let viewport = if side_by_side {
                ((total - 1. - extra_gutter) / 2. - SPLIT_GUTTER).max(0.)
            } else {
                (total - extra_gutter - UNIFIED_GUTTER).max(0.)
            };
            let current_view = window.current_view();
            if measure_scroll.update_metrics(viewport, max_cols, window) {
                // `cx.notify` during paint does not mark the window dirty;
                // defer it so the scrollbar and clamped offset repaint next frame.
                cx.defer(move |cx| cx.notify(current_view));
            }
            let line_height = window.line_height();
            let wheel_scroll = measure_scroll.clone();
            window.on_mouse_event(move |event: &gpui_kit::ScrollEvent, phase, window, cx| {
                if phase != gpui_kit::DispatchPhase::Capture || !hitbox.is_hovered(window) {
                    return;
                }
                let delta = event.delta.pixel_delta(line_height);
                let (dx_raw, dy_raw) = (f32::from(delta.x), f32::from(delta.y));
                let dx = if dx_raw != 0. && dx_raw.abs() >= dy_raw.abs() {
                    dx_raw
                } else if event.modifiers.shift && dx_raw == 0. && dy_raw != 0. {
                    dy_raw
                } else {
                    return;
                };
                if wheel_scroll.max_offset() <= 0. {
                    return;
                }
                let next = wheel_scroll.offset() - dx;
                if wheel_scroll.set_offset(next) {
                    cx.notify(current_view);
                }
                // Keep horizontal swipes and Shift+wheel from also scrolling vertically.
                cx.stop_propagation();
            });
        },
    )
    .absolute()
    .inset_0();

    let viewport = div().relative().flex_1().min_h_0().overflow_hidden().child(body).child(overlay);
    #[cfg(test)]
    let viewport = viewport.debug_selector(|| "diff-body".to_owned());

    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(viewport)
        .children(render_h_scrollbar(scroll))
        .into_any_element()
}

fn render_h_scrollbar(scroll: DiffScroll) -> Option<AnyElement> {
    let (offset, viewport, content, dragging) = {
        let state = scroll.0.borrow();
        (state.offset, state.viewport, state.content, state.drag.is_some())
    };
    let max_offset = (content - viewport).max(0.);
    if max_offset <= 0.5 || content <= 0. {
        return None;
    }
    let ratio = (viewport / content).clamp(0.05, 1.);
    let progress = (offset / max_offset).clamp(0., 1.);
    let track = gpui_kit::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal),
        move |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, hitbox, window, _| {
            let track_left = f32::from(bounds.left());
            let track_width = f32::from(bounds.size.width);
            if track_width <= 0. {
                return;
            }
            let thumb_width = (ratio * track_width).max(SCROLLBAR_MIN_THUMB).min(track_width);
            let travel = (track_width - thumb_width).max(0.);
            let thumb_left = track_left + progress * travel;
            let thumb_bounds = gpui_kit::Bounds::new(
                gpui_kit::point(px(thumb_left), bounds.top() + px(2.)),
                gpui_kit::size(px(thumb_width), (bounds.size.height - px(4.)).max(px(2.))),
            );
            let color = if dragging { theme::subtext() } else { theme::surface2() };
            window.paint_quad(gpui_kit::fill(thumb_bounds, color).corner_radii(px(3.)));

            let current_view = window.current_view();
            let down_scroll = scroll.clone();
            window.on_mouse_event(move |event: &gpui_kit::MouseDownEvent, phase, window, cx| {
                if phase != gpui_kit::DispatchPhase::Bubble
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let x = f32::from(event.position.x);
                let mut state = down_scroll.0.borrow_mut();
                let current_max = (state.content - state.viewport).max(0.);
                if current_max <= 0. || travel <= 0. {
                    return;
                }
                let current_progress = (state.offset / current_max).clamp(0., 1.);
                let current_thumb_left = track_left + current_progress * travel;
                if x < current_thumb_left || x > current_thumb_left + thumb_width {
                    let target = ((x - track_left - thumb_width / 2.) / travel).clamp(0., 1.);
                    state.offset = target * current_max;
                }
                state.drag = Some((x, state.offset, travel));
                cx.notify(current_view);
                cx.stop_propagation();
            });

            if dragging {
                let move_scroll = scroll.clone();
                window.on_mouse_event(move |event: &gpui_kit::MouseMoveEvent, phase, _, cx| {
                    if phase != gpui_kit::DispatchPhase::Bubble {
                        return;
                    }
                    let mut state = move_scroll.0.borrow_mut();
                    let Some((start_x, start_offset, drag_travel)) = state.drag else {
                        return;
                    };
                    if !event.dragging() {
                        state.drag = None;
                        cx.notify(current_view);
                        return;
                    }
                    let current_max = (state.content - state.viewport).max(0.);
                    if drag_travel > 0. && current_max > 0. {
                        let dx = f32::from(event.position.x) - start_x;
                        let next =
                            (start_offset + dx / drag_travel * current_max).clamp(0., current_max);
                        if (next - state.offset).abs() > 0.25 {
                            state.offset = next;
                            cx.notify(current_view);
                        }
                    }
                });
                let up_scroll = scroll.clone();
                window.on_mouse_event(move |_: &gpui_kit::MouseUpEvent, phase, _, cx| {
                    if phase != gpui_kit::DispatchPhase::Bubble {
                        return;
                    }
                    if up_scroll.0.borrow_mut().drag.take().is_some() {
                        cx.notify(current_view);
                    }
                });
            }
        },
    )
    .size_full();
    let strip = div()
        .h(px(SCROLLBAR_HEIGHT))
        .w_full()
        .flex_none()
        .px_1()
        .border_t_1()
        .border_color(theme::surface0())
        .bg(theme::crust())
        .cursor_pointer()
        .child(track);
    #[cfg(test)]
    let strip = strip.debug_selector(|| "diff-h-scrollbar".to_owned());
    Some(strip.into_any_element())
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

fn word_mark_color(kind: RowKind, is_light: bool) -> Option<Hsla> {
    let tint = |dark: u32, light: u32| -> Hsla {
        let base: Hsla = gpui_kit::rgb(if is_light { light } else { dark }).into();
        base.opacity(0.32)
    };
    match kind {
        RowKind::Added => Some(tint(0x5ec85e, 0x2c9e2c)),
        RowKind::Removed => Some(tint(0xeb6f92, 0xd20f39)),
        RowKind::Context | RowKind::Gap => None,
    }
}

/// Combine sorted syntax foreground runs and sorted word-diff background
/// ranges into disjoint, sorted `HighlightStyle` runs in O(F + B) time.
fn merge_highlights(
    text: &str,
    content_limit: usize,
    fg: &[(Range<usize>, Hsla)],
    bg: &[Range<usize>],
    bg_color: Option<Hsla>,
) -> Vec<(Range<usize>, gpui_kit::HighlightStyle)> {
    let limit = content_limit.min(text.len());
    let clamp = |range: &Range<usize>| -> Option<Range<usize>> {
        let start = range.start.min(limit);
        let end = range.end.min(limit);
        (start < end && text.is_char_boundary(start) && text.is_char_boundary(end))
            .then_some(start..end)
    };
    let bg = if bg_color.is_some() { bg } else { &[] };
    if bg.is_empty() {
        let mut runs = Vec::with_capacity(fg.len());
        let mut cursor = 0usize;
        for (range, colour) in fg {
            if let Some(mut r) = clamp(range) {
                if r.start < cursor {
                    r.start = cursor;
                }
                if r.start < r.end && text.is_char_boundary(r.start) {
                    runs.push((r.clone(), gpui_kit::HighlightStyle::color(*colour)));
                    cursor = r.end;
                }
            }
        }
        return runs;
    }

    let mut fg_clean: Vec<(Range<usize>, Hsla)> = Vec::with_capacity(fg.len());
    let mut fg_end = 0usize;
    for (range, colour) in fg {
        if let Some(mut r) = clamp(range) {
            if r.start < fg_end {
                r.start = fg_end;
            }
            if r.start < r.end && text.is_char_boundary(r.start) {
                fg_end = r.end;
                fg_clean.push((r, *colour));
            }
        }
    }
    let mut bg_clean: Vec<Range<usize>> = Vec::with_capacity(bg.len());
    let mut bg_end = 0usize;
    for range in bg {
        if let Some(mut r) = clamp(range) {
            if r.start < bg_end {
                r.start = bg_end;
            }
            if r.start < r.end && text.is_char_boundary(r.start) {
                bg_end = r.end;
                bg_clean.push(r);
            }
        }
    }

    let mut runs: Vec<(Range<usize>, gpui_kit::HighlightStyle)> = Vec::new();
    let (mut fi, mut bi, mut pos) = (0usize, 0usize, 0usize);
    while fi < fg_clean.len() || bi < bg_clean.len() {
        while fi < fg_clean.len() && fg_clean[fi].0.end <= pos {
            fi += 1;
        }
        while bi < bg_clean.len() && bg_clean[bi].end <= pos {
            bi += 1;
        }
        let cur_fg = fg_clean.get(fi);
        let cur_bg = bg_clean.get(bi);
        let next_start = match (cur_fg, cur_bg) {
            (Some((f, _)), Some(b)) => f.start.min(b.start),
            (Some((f, _)), None) => f.start,
            (None, Some(b)) => b.start,
            (None, None) => break,
        };
        if pos < next_start {
            pos = next_start;
        }
        let fg_active = cur_fg.filter(|(f, _)| f.start <= pos && pos < f.end);
        let bg_active = cur_bg.filter(|b| b.start <= pos && pos < b.end);
        let mut next_pos = usize::MAX;
        if let Some((f, _)) = cur_fg {
            next_pos = next_pos.min(if f.start > pos { f.start } else { f.end });
        }
        if let Some(b) = cur_bg {
            next_pos = next_pos.min(if b.start > pos { b.start } else { b.end });
        }
        if next_pos <= pos || next_pos == usize::MAX {
            break;
        }
        let color = fg_active.map(|(_, c)| *c);
        let background_color = bg_active.and(bg_color);
        if color.is_some() || background_color.is_some() {
            let style = gpui_kit::HighlightStyle { color, background_color, ..Default::default() };
            match runs.last_mut() {
                Some((last_range, last_style)) if last_range.end == pos && *last_style == style => {
                    last_range.end = next_pos;
                }
                _ => runs.push((pos..next_pos, style)),
            }
        }
        pos = next_pos;
    }
    runs
}

/// Paint a pre-prepared row's text (no tab expansion or highlight merging on
/// the main thread).
fn prepared_text(row: &PreparedRow) -> gpui_kit::StyledText {
    gpui_kit::StyledText::new(row.text.clone()).with_highlights(row.runs.clone())
}

/// Render an unprepared row without syntax colours (used by AI Context's
/// small inline diff cards).
pub(crate) fn plain_unified_row(row: &Row) -> gpui_kit::Div {
    let (prepared, _) = prepare_row(row, None, theme::is_light());
    unified_row(&prepared, 0.)
}

pub(crate) fn unified_row(row: &PreparedRow, h_scroll: f32) -> gpui_kit::Div {
    let (background, mark) = row_colors(row.kind);
    let line = div().w_full().h(px(ROW_HEIGHT)).flex().items_center().text_size(px(12.));
    if row.kind == RowKind::Gap {
        return line
            .bg(theme::surface0())
            .text_color(theme::overlay())
            .overflow_hidden()
            .child(div().pl(px(100.)).whitespace_nowrap().child(row.text.clone()));
    }
    line.when_some(background, |line, background| line.bg(background))
        .child(line_number(row.old_line))
        .child(line_number(row.new_line))
        .child(div().w(px(14.)).flex_none().text_color(theme::subtext()).child(mark))
        .child(div().flex_1().min_w_0().h_full().flex().items_center().overflow_hidden().child(
            div().flex_none().whitespace_nowrap().ml(px(-h_scroll)).child(prepared_text(row)),
        ))
}

pub(crate) fn split_row_side(row: &Option<PreparedRow>, old: bool, h_scroll: f32) -> gpui_kit::Div {
    let half = div().flex_1().min_w_0().h_full().flex().items_center().overflow_hidden();
    let Some(row) = row else {
        return half.bg(theme::crust());
    };
    if row.kind == RowKind::Gap {
        return half.bg(theme::surface0()).text_color(theme::overlay()).child(
            div().pl(px(52.)).whitespace_nowrap().child(if old {
                row.text.clone()
            } else {
                SharedString::default()
            }),
        );
    }
    let (background, _) = row_colors(row.kind);
    half.when_some(background, |half, background| half.bg(background))
        .child(line_number(if old { row.old_line } else { row.new_line }))
        .child(div().flex_1().min_w_0().h_full().flex().items_center().overflow_hidden().child(
            div().flex_none().whitespace_nowrap().ml(px(-h_scroll)).child(prepared_text(row)),
        ))
}

pub(crate) fn split_row(
    pair: &(Option<PreparedRow>, Option<PreparedRow>),
    h_scroll: f32,
) -> gpui_kit::Div {
    div()
        .w_full()
        .h(px(ROW_HEIGHT))
        .flex()
        .text_size(px(12.))
        .child(split_row_side(&pair.0, true, h_scroll))
        .child(div().w(px(1.)).h_full().flex_none().bg(theme::surface0()))
        .child(split_row_side(&pair.1, false, h_scroll))
}

impl Render for GitView {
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
        let shown = self.diff.clone();
        let scope_key = shown.as_ref().map_or_else(|| self.scope_key(), |d| d.scope.clone());
        let diff_error = self.diff_error.clone();
        let baseline_note = self.baseline_note.clone();
        let hunk_bridge = (self.scope == DiffScope::CurrentChange)
            .then(|| {
                let patch = shown.as_ref()?.patch.as_ref()?;
                Some(HunkUiBridge {
                    staged: patch.staged,
                    is_binary: patch.is_binary,
                    is_non_utf8: patch.is_non_utf8,
                    is_conflict: patch.is_conflict,
                    whole_file_only_reason: patch.whole_file_only_reason.clone(),
                    busy: self.hunk_busy,
                    hunks: patch.hunks.clone(),
                    row_meta: patch.row_meta.clone(),
                    split_meta: patch.split_meta.clone(),
                    active_hunk: self.active_hunk,
                    selected_lines: Rc::new(self.selected_lines.clone()),
                    on_action: Self::trigger_hunk_action,
                    on_select_hunk: Self::select_hunk,
                    on_click_unified_line: Self::click_unified_line,
                    on_click_split_line: Self::click_split_line,
                })
            })
            .flatten();
        let rendered = self.rendered_markdown.render("git-markdown", shown.as_ref());
        let diff_el = match rendered {
            Some(rendered) => rendered,
            None => self.comments.render_commented_diff_with_hunks(
                shown.as_ref(),
                diff_error.as_deref(),
                baseline_note.as_deref(),
                scope_key,
                self.side_by_side,
                hunk_bridge,
                cx,
                |view| &mut view.comments,
                |view| view.diff.as_ref(),
                |view| view.side_by_side,
                |_, action, cx| cx.emit(GitViewEvent::Comment(action)),
            ),
        };
        let tray = self.comments.render_tray(
            cx,
            |view| &mut view.comments,
            |view| view.side_by_side,
            |_, action, cx| cx.emit(GitViewEvent::Comment(action)),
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
                        cx.emit(GitViewEvent::ListWidth(this.left_width));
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
                        |_, ratio, cx| cx.emit(GitViewEvent::AiPanelRatio(ratio)),
                    ))
                    .children(tray),
            )
            .children(self.render_picker(cx))
            .children(self.render_file_menu(cx))
            .children(self.render_restore_modal(cx))
            .children(self.toast.clone().map(|toast| {
                let undo_entry = toast.undo_backup.clone();
                let open_patch_path = toast.open_patch.clone();
                div()
                    .id("git-toast")
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .max_w(px(540.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(if toast.is_error { theme::red() } else { theme::surface1() })
                    .bg(theme::surface0())
                    .text_size(px(12.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .occlude()
                    .child(
                        div()
                            .id("git-toast-text")
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toast = None;
                                cx.notify();
                            }))
                            .child(toast.text),
                    )
                    .children(undo_entry.map(|(filename, sha)| {
                        div().flex_none().child(
                            Button::new("git-toast-undo")
                                .debug_selector(|| "git-toast-undo".to_owned())
                                .label("Undo")
                                .xsmall()
                                .primary()
                                .disabled(self.hunk_busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restore_discard_backup_entry(
                                        filename.clone(),
                                        Some(sha.clone()),
                                        false,
                                        cx,
                                    );
                                })),
                        )
                    }))
                    .children(open_patch_path.map(|path| {
                        div().flex_none().child(
                            Button::new("git-toast-open-patch")
                                .debug_selector(|| "git-toast-open-patch".to_owned())
                                .label("Open Patch")
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toast = None;
                                    cx.emit(GitViewEvent::OpenPatchFile(path.clone()));
                                    cx.notify();
                                })),
                        )
                    }))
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
            assert_eq!(shown.prepared.pairs.len(), 2);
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
                view.toast.as_ref().is_some_and(|toast| {
                    toast.text.starts_with("Committed ") && !toast.is_error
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

    #[test]
    fn tabs_and_word_marks_merge_with_syntax_colours() {
        let raw = "\tlet x = old_name + \"café\";";
        let expanded = diff::expand_tabs_line(raw, None);
        let mark_start = raw.find("old_name").unwrap();
        let mark_end = mark_start + "old_name".len();
        let cafe_start = raw.find("café").unwrap();
        let cafe_end = cafe_start + "café".len();
        let mapped = expanded.map_raw_ranges(&[0..1, mark_start..mark_end, cafe_start..cafe_end]);
        assert_eq!(&expanded.text[mapped[0].clone()], "    ");
        assert_eq!(&expanded.text[mapped[1].clone()], "old_name");
        assert_eq!(&expanded.text[mapped[2].clone()], "café");

        // Overlapping syntax colour and word mark produce disjoint sorted runs
        // that keep both foreground colour and word-mark background.
        let fg_a = theme::blue();
        let fg_b = theme::yellow();
        let bg = theme::green().opacity(0.32);
        let runs = merge_highlights(
            "abcdef",
            6,
            &[(0..4, fg_a), (4..6, fg_b)],
            std::slice::from_ref(&(2..5)),
            Some(bg),
        );
        assert_eq!(
            runs,
            [
                (0..2, gpui_kit::HighlightStyle::color(fg_a)),
                (
                    2..4,
                    gpui_kit::HighlightStyle {
                        color: Some(fg_a),
                        background_color: Some(bg),
                        ..Default::default()
                    }
                ),
                (
                    4..5,
                    gpui_kit::HighlightStyle {
                        color: Some(fg_b),
                        background_color: Some(bg),
                        ..Default::default()
                    }
                ),
                (5..6, gpui_kit::HighlightStyle::color(fg_b)),
            ]
        );
    }

    #[test]
    fn patch_hunks_are_coloured_by_syntax() {
        let mut patch = String::from(
            "diff --git a/src/lib.rs b/src/lib.rs\n\
             --- a/src/lib.rs\n\
             +++ b/src/lib.rs\n\
             @@ -10,4 +10,4 @@\n\
             \x20fn first() {\n\
             -\tlet old = \"hi\";\n\
             +\tlet new = \"hi\";\n\
             \x20/* unclosed comment in hunk 1\n",
        );
        // Include 18 independent hunks so we verify many-hunk patches never
        // concatenate across hunk boundaries and leak unclosed comments.
        for h in 0..18 {
            let line = 40 + h * 20;
            patch.push_str(&format!(
                "@@ -{line},3 +{line},3 @@\n\
                 \x20fn hunk_{h}() {{\n\
                 -    return 1;\n\
                 +    return 2;\n\
                 \x20}}\n"
            ));
        }
        let files = tempest_core::pr::unified_diff::parse_unified_diff(&patch);
        let file = &files[0];
        let colours =
            colour_patch_for_theme(&file.path, file.old_path.as_deref(), &file.rows, false);

        let removed_1 = file.rows.iter().find(|r| r.old_line == Some(11)).unwrap();
        let added_1 = file.rows.iter().find(|r| r.new_line == Some(11)).unwrap();
        let last_line = 40 + 17 * 20;
        let last_fn = file.rows.iter().find(|r| r.new_line == Some(last_line)).unwrap();
        let last_ret = file.rows.iter().find(|r| r.new_line == Some(last_line + 1)).unwrap();

        // Tab is expanded to 4-column stop, so `let` starts at byte 4.
        assert!(colours.of(removed_1).unwrap().iter().any(|(r, _)| *r == (4..7)));
        assert!(colours.of(added_1).unwrap().iter().any(|(r, _)| *r == (4..7)));
        // Hunk 18 is highlighted independently, so hunk 1's unclosed `/*` does not swallow `fn`.
        assert!(colours.of(last_fn).unwrap().iter().any(|(r, _)| *r == (0..2)));
        assert!(colours.of(last_ret).unwrap().iter().any(|(r, _)| *r == (4..10)));

        // Plaintext patches produce no syntax colours.
        let plain = colour_patch_for_theme("LICENSE", None, &file.rows, false);
        assert!(plain.of(added_1).is_none());
    }

    #[gpui_kit::test]
    fn a_markdown_diff_switches_between_text_and_rendered(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&root, &["config", key, value]);
        }
        std::fs::write(
            root.join("README.md"),
            "# Title\n\nThe quick brown fox.\n\nGoing away soon, all of it.\n",
        )
        .unwrap();
        std::fs::write(root.join("main.rs"), "fn a() {}\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "first"]);
        std::fs::write(root.join("README.md"), "# Title\n\nThe quick red fox.\n\n- new item\n")
            .unwrap();
        std::fs::write(root.join("main.rs"), "fn b() {}\n").unwrap();

        let tool = Tool::new("git", None, tempest_core::config::PathResolver::default());
        let (view, cx) =
            cx.add_window_view(|window, cx| GitView::new(root.clone(), tool, None, window, cx));
        cx.run_until_parked();

        // A source file offers no rendered view.
        view.update(cx, |view, cx| {
            view.selected = Some(("main.rs".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("git-diff-markdown").is_none(), "no switch for main.rs");

        view.update(cx, |view, cx| {
            view.selected = Some(("README.md".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();
        let switch = cx.debug_bounds("git-diff-markdown").expect("switch for a Markdown file");
        assert!(cx.debug_bounds("markdown-diff-changed").is_none(), "starts as text");

        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        for selector in [
            "markdown-diff-unchanged",
            "markdown-diff-changed",
            "markdown-diff-removed",
            "markdown-diff-added",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector} is drawn");
        }
        assert!(cx.debug_bounds("diff-body").is_none(), "the text rows give way");

        let switch = cx.debug_bounds("git-diff-markdown").expect("switch stays");
        cx.simulate_click(switch.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("markdown-diff-changed").is_none(), "back to text");
        assert!(cx.debug_bounds("diff-body").is_some(), "the text rows are back");
    }

    #[gpui_kit::test]
    fn long_diff_lines_scroll_horizontally_in_unified_and_split(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&root, &["config", key, value]);
        }
        let padding = "x".repeat(260);
        std::fs::write(
            root.join("long.rs"),
            format!("fn demo() {{ let old_val = \"{padding}\"; }}\n"),
        )
        .unwrap();
        std::fs::write(root.join("short.rs"), "fn a() {}\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "first"]);
        std::fs::write(
            root.join("long.rs"),
            format!("fn demo() {{ let new_val = \"{padding}\"; }}\n"),
        )
        .unwrap();
        std::fs::write(root.join("short.rs"), "fn b() {}\n").unwrap();

        let tool = Tool::new("git", None, tempest_core::config::PathResolver::default());
        let (view, cx) =
            cx.add_window_view(|window, cx| GitView::new(root.clone(), tool, None, window, cx));
        cx.run_until_parked();

        // Select the long file: it should overflow horizontally and show a scrollbar.
        view.update(cx, |view, cx| {
            view.selected = Some(("long.rs".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();

        let (unified_max, initial_offset) = view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap();
            (shown.scroll.max_offset(), shown.scroll.offset())
        });
        assert!(unified_max > 0., "long line should overflow unified viewport");
        assert_eq!(initial_offset, 0.);
        assert!(cx.debug_bounds("diff-h-scrollbar").is_some(), "scrollbar should show");

        // Trackpad horizontal scroll pans right, and Shift+vertical wheel pans further.
        let send_scroll = |cx: &mut gpui_kit::VisualTestContext,
                           position: gpui_kit::Point<gpui_kit::Pixels>,
                           delta: gpui_kit::Point<gpui_kit::Pixels>,
                           modifiers: Modifiers| {
            cx.simulate_event(ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(delta),
                modifiers,
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            });
        };
        let body_center = cx.debug_bounds("diff-body").expect("diff body drawn").center();
        send_scroll(cx, body_center, point(px(-120.), px(0.)), Modifiers::default());
        let after_swipe = view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert!(after_swipe > 100., "horizontal scroll should move right: {after_swipe}");

        send_scroll(
            cx,
            body_center,
            point(px(0.), px(-80.)),
            Modifiers { shift: true, ..Modifiers::default() },
        );
        let after_shift = view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert!(
            after_shift > after_swipe,
            "shift+wheel should scroll right: {after_shift} > {after_swipe}"
        );

        // Scrolling far right clamps to max_offset, and scrolling back left clamps to 0.
        send_scroll(cx, body_center, point(px(-10_000.), px(0.)), Modifiers::default());
        let at_end = view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert!((at_end - unified_max).abs() < 1., "clamped at end: {at_end} vs {unified_max}");

        send_scroll(cx, body_center, point(px(10_000.), px(0.)), Modifiers::default());
        let at_start = view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert_eq!(at_start, 0.);

        // Clicking on the track past the thumb jumps right, and dragging moves smoothly.
        let bar = cx.debug_bounds("diff-h-scrollbar").expect("scrollbar drawn");
        let far_right = point(bar.right() - px(6.), bar.center().y);
        cx.simulate_mouse_down(far_right, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(far_right, MouseButton::Left, Modifiers::default());
        let after_click = view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert!(after_click > 0., "clicking scrollbar track should scroll right: {after_click}");

        // Dragging the thumb left moves back toward the start.
        let drag_start = point(bar.right() - px(10.), bar.center().y);
        let drag_end = point(bar.left() + px(40.), bar.center().y);
        cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(drag_end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::default());
        let after_drag = view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert!(
            after_drag < after_click,
            "dragging scrollbar thumb left should scroll left: {after_drag} < {after_click}"
        );

        // Split mode has narrower columns, so max_offset is larger and scrolling works there too.
        view.update(cx, |view, cx| {
            view.side_by_side = true;
            cx.notify();
        });
        cx.run_until_parked();
        let split_max =
            view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.max_offset());
        assert!(split_max > unified_max, "split columns are narrower: {split_max} > {unified_max}");
        send_scroll(cx, body_center, point(px(-90.), px(0.)), Modifiers::default());
        let split_scrolled =
            view.read_with(cx, |view, _| view.diff.as_ref().unwrap().scroll.offset());
        assert!(split_scrolled > after_drag, "split mode should scroll horizontally");

        // Switching to a short file resets horizontal scroll and hides the scrollbar.
        view.update(cx, |view, cx| {
            view.selected = Some(("short.rs".into(), false));
            view.load_diff(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap();
            assert_eq!(shown.scroll.offset(), 0.);
            assert_eq!(shown.scroll.max_offset(), 0.);
        });
        assert!(cx.debug_bounds("diff-h-scrollbar").is_none());
    }
}
