//! Shared diff layout, syntax colouring, horizontal scroll, and row rendering
//! used by Git, Jujutsu, PR Review, Editor change overlays, and AI Context.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Hsla, MouseButton, SharedString, Window, div, px, uniform_list,
};
use tempest_core::diff::{self, Row, RowKind};
use tempest_core::diff_comments::DiffComment;
use tempest_core::markdown_diff::{self, DiffBlock};
use tempest_core::vcs::git_changes::FileDiff;
use tempest_core::vcs::git_patch::{
    ParsedFilePatch, PatchHunk, PatchRowMeta, SplitRowMeta, split_row_meta, to_diff_rows,
};

use crate::diff_comments_ui::{PrecomputedComments, precompute_diff_comments};
use crate::theme;
use crate::widgets::{button, highlighter_language, open_safe_markdown_link};

pub const ROW_HEIGHT: f32 = 18.;
pub const UNIFIED_GUTTER: f32 = 44. + 44. + 14.;
pub const SPLIT_GUTTER: f32 = 44.;
pub const DIFF_RIGHT_PAD: f32 = 24.;
pub const SCROLLBAR_HEIGHT: f32 = 10.;
pub const SCROLLBAR_MIN_THUMB: f32 = 28.;

#[derive(Clone)]
pub struct ShownPatch {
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

/// A diff row prepared off the main thread: tabs already expanded to 4-column
/// visual stops, long lines capped, and syntax + word-mark runs pre-merged.
#[derive(Clone)]
pub struct PreparedRow {
    pub kind: RowKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: SharedString,
    pub runs: Vec<(Range<usize>, gpui_kit::HighlightStyle)>,
}

/// Prepared unified and split rows produced off the main thread for one theme.
pub struct PreparedParts {
    pub rows: Vec<PreparedRow>,
    pub pairs: Vec<(Option<PreparedRow>, Option<PreparedRow>)>,
    pub max_cols: usize,
    pub is_light: bool,
}

/// Shared, paint-ready diff rows for the virtual list.
#[derive(Clone)]
pub struct PreparedDiff {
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
pub struct ShownDiff {
    pub path: String,
    /// The diff scope key that produced this diff (never inferred from a later
    /// pending selection).
    pub scope: String,
    pub added: usize,
    pub removed: usize,
    /// Neither side could be read as text, or both are empty.
    pub empty: bool,
    pub raw_rows: Arc<Vec<Row>>,
    pub pair_lines: Arc<Vec<(Option<usize>, Option<usize>)>>,
    pub prepared: PreparedDiff,
    /// Present for `CurrentChange` diffs loaded from `git diff`, enabling
    /// per-hunk and per-line stage/unstage/discard controls.
    pub patch: Option<ShownPatch>,
    /// Horizontal scroll state, shared with the diff viewer across paints.
    pub scroll: DiffScroll,
    /// For a Markdown file, its changes block by block, to read rendered.
    pub markdown: Option<Arc<Vec<DiffBlock>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl ShownDiff {
    pub fn scroll_offset(&self) -> f32 {
        self.scroll.offset()
    }
}

/// A diff laid out off the main thread, ready to be shown.
pub struct DiffParts {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub empty: bool,
    pub raw_rows: Vec<Row>,
    pub pair_lines: Vec<(Option<usize>, Option<usize>)>,
    pub prepared: PreparedParts,
    pub patch: Option<ShownPatch>,
    /// A Markdown file's changes block by block, to read rendered.
    pub markdown: Option<Vec<DiffBlock>>,
}

/// The syntax colours of one line: stretches of its shown text.
pub type LineColours = Vec<(Range<usize>, Hsla)>;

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
pub struct Colours {
    old: SideColours,
    new: SideColours,
}

impl Colours {
    /// The colours of a row's text: a removed line is the old side's.
    pub fn of(&self, row: &Row) -> Option<&LineColours> {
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
pub fn colour_lines(path: &str, text: &str) -> Vec<LineColours> {
    colour_lines_for_theme(path, text, theme::is_light())
}

fn colour_lines_for_theme(path: &str, text: &str, is_light: bool) -> Vec<LineColours> {
    use gpui_kit::component::highlighter::{HighlightTheme, SyntaxHighlighter};
    let language = highlighter_language(path);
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
pub fn colour_patch_for_theme(
    path: &str,
    old_path: Option<&str>,
    rows: &[Row],
    is_light: bool,
) -> Colours {
    let old_file = old_path.unwrap_or(path);
    let has_old_lang = highlighter_language(old_file) != "text";
    let has_new_lang = highlighter_language(path) != "text";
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
pub fn prepare_row(row: &Row, colours: Option<&Colours>, is_light: bool) -> (PreparedRow, usize) {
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
pub fn prepare_patch_diff(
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
    /// Cached advance width of one monospace 12px column (shaped once from `"m"`).
    char_width: Option<f32>,
    /// Active scrollbar thumb drag: `(start_mouse_x, start_offset, travel)`.
    drag: Option<(f32, f32, f32)>,
}

/// Shared horizontal scroll state for a diff viewer (unified or split).
#[derive(Clone, Default)]
pub struct DiffScroll(Rc<RefCell<DiffScrollState>>);

impl DiffScroll {
    pub fn reset(&self) {
        let mut state = self.0.borrow_mut();
        state.offset = 0.;
        state.drag = None;
    }

    pub fn offset(&self) -> f32 {
        self.0.borrow().offset
    }

    pub fn max_offset(&self) -> f32 {
        let state = self.0.borrow();
        (state.content - state.viewport).max(0.)
    }

    pub fn set_offset(&self, offset: f32) -> bool {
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

/// Measure one monospace column at 12px once, avoiding shaping long
/// lines on the main thread during paint.
pub fn measure_char_width(window: &Window) -> f32 {
    let font = gpui_kit::Font { family: crate::theme::mono_font(), ..gpui_kit::Font::default() };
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
pub fn lay_out(sides: FileDiff) -> DiffParts {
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
pub fn lay_out_patch(patch: ParsedFilePatch, staged: bool, untracked: bool) -> DiffParts {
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
    pub fn precompute_comments(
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
    pub fn from_parts(parts: DiffParts, scope: String) -> Self {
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

/// Whether a diff view shows Markdown files rendered, and where the
/// rendered file shown is scrolled to.
#[derive(Default)]
pub struct RenderedMarkdown {
    pub on: bool,
    /// The file the scroll position belongs to.
    path: String,
    scroll: gpui_kit::ScrollHandle,
}

impl RenderedMarkdown {
    pub fn starting(on: bool) -> Self {
        Self { on, ..Self::default() }
    }

    /// The toolbar's Rendered / Text switch, when the file shown is Markdown.
    pub fn toggle<V: 'static>(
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
    pub fn render(&mut self, id: &str, shown: Option<&ShownDiff>) -> Option<AnyElement> {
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
                    open_safe_markdown_link,
                )))
                .into_any_element(),
        )
    }
}

/// The diff viewer: a header, then the rows in one column or two.
pub fn render_diff(shown: Option<&ShownDiff>, side_by_side: bool) -> AnyElement {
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
        .child(div().flex_1().overflow_hidden().font_family(crate::theme::mono_font()).child(body))
        .into_any_element()
}

/// The scrollable rows of a prepared diff, in one column or two, with
/// horizontal scrolling of long lines and a horizontal scrollbar on overflow.
pub fn render_diff_rows(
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
pub fn wrap_diff_h_scroll(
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
    #[cfg(any(test, feature = "test-support"))]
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
    #[cfg(any(test, feature = "test-support"))]
    let strip = strip.debug_selector(|| "diff-h-scrollbar".to_owned());
    Some(strip.into_any_element())
}

pub fn line_number(line: Option<usize>) -> gpui_kit::Div {
    div()
        .w(px(44.))
        .flex_none()
        .pr_2()
        .text_right()
        .text_color(theme::overlay())
        .child(line.map(|line| line.to_string()).unwrap_or_default())
}

pub fn row_colors(kind: RowKind) -> (Option<Hsla>, &'static str) {
    match kind {
        RowKind::Added => (Some(theme::green().opacity(0.16)), "+"),
        RowKind::Removed => (Some(theme::red().opacity(0.16)), "−"),
        RowKind::Context => (None, " "),
        RowKind::Gap => (Some(theme::surface0()), ""),
    }
}

pub fn word_mark_color(kind: RowKind, is_light: bool) -> Option<Hsla> {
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
pub fn merge_highlights(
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
pub fn prepared_text(row: &PreparedRow) -> gpui_kit::StyledText {
    gpui_kit::StyledText::new(row.text.clone()).with_highlights(row.runs.clone())
}

/// Render an unprepared row without syntax colours (used by AI Context's
/// small inline diff cards).
pub fn plain_unified_row(row: &Row) -> gpui_kit::Div {
    let (prepared, _) = prepare_row(row, None, theme::is_light());
    unified_row(&prepared, 0.)
}

pub fn unified_row(row: &PreparedRow, h_scroll: f32) -> gpui_kit::Div {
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

pub fn split_row_side(row: &Option<PreparedRow>, old: bool, h_scroll: f32) -> gpui_kit::Div {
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

pub fn split_row(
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
