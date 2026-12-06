//! Progressive diff context expansion and enclosing-method detection.
//!
//! Given a unified diff file and the full new-side file text at the PR's head
//! commit, this module:
//! - Detects the enclosing function/method signature above each diff hunk across
//!   brace-based (Rust, TS/JS, Go, Java, Kotlin, C/C++, C#, Swift, PHP, Scala)
//!   and indentation-based (Python, Ruby) languages.
//! - Automatically reveals the enclosing method header for shorter methods
//!   (within [`AUTO_EXPAND_METHOD_MAX_LINES`] hidden lines above the hunk).
//! - For longer methods, attaches [`EnclosingMethod`] metadata to the hunk's
//!   [`DiffGap`] so the UI can offer a one-click **"Top of `<method>`"** button
//!   alongside incremental (`±20` / `All`) context expansion.
//! - Builds progressive [`ExpandedDiff`] rows with accurate old/new line numbers
//!   and top, middle, and trailing end-of-file gaps.
//!
//! Pure logic — no GPUI dependency and no I/O.

use std::collections::{HashMap, HashSet};

use super::signals;
use super::unified_diff::DiffFile;
use crate::diff::{Row, RowKind};
use crate::vcs::git_changes::ChangeType;

/// Maximum hidden lines above a hunk that are automatically revealed to bring
/// a short method's signature into view without clicking.
pub const AUTO_EXPAND_METHOD_MAX_LINES: usize = 15;

/// Default line chunk revealed by incremental up/down expand buttons.
pub const EXPAND_CHUNK_LINES: usize = 20;

/// Maximum lines scanned upward from an opening `{` when collecting a
/// multi-line function signature (e.g. Rust `where` clauses or wrapped params).
const MAX_SIGNATURE_LOOKBACK: usize = 15;

/// Maximum lines scanned upward when falling back to git's `@@ ... @@` hint.
const MAX_HUNK_HINT_LOOKBACK: usize = 400;

/// An enclosing function or method declaration found above a diff hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnclosingMethod {
    /// 1-based line number in the new file where the signature begins.
    pub start_line: usize,
    /// Extracted function or method name (e.g. `process_order`), if available.
    pub name: Option<String>,
    /// Trimmed text of `start_line`, useful for tooltips.
    pub signature: String,
}

/// One inclusive 1-based range of new-file lines revealed beyond the original
/// diff hunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

impl LineRange {
    pub fn new(start: usize, end: usize) -> Option<Self> {
        (start > 0 && start <= end).then_some(Self { start, end })
    }

    pub fn contains(&self, line: usize) -> bool {
        line >= self.start && line <= self.end
    }
}

/// Metadata for a single `RowKind::Gap` row inside an [`ExpandedDiff`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffGap {
    /// Index in [`ExpandedDiff::rows`] of this `RowKind::Gap` row.
    pub row_index: usize,
    /// First hidden 1-based line number in the new file (inclusive).
    pub new_start: usize,
    /// Last hidden 1-based line number in the new file (inclusive).
    pub new_end: usize,
    /// First hidden 1-based line number in the old file (inclusive).
    pub old_start: usize,
    /// Whether visible rows exist above this gap (`false` for top-of-file gap).
    pub has_above: bool,
    /// Whether visible rows exist below this gap (`false` for bottom-of-file gap).
    pub has_below: bool,
    /// If the hunk immediately below this gap starts inside a method whose
    /// signature is hidden inside `[new_start..=new_end]`, this names it.
    pub enclosing_method: Option<EnclosingMethod>,
}

impl DiffGap {
    /// Number of hidden context lines collapsed into this gap.
    pub fn hidden_lines(&self) -> usize {
        self.new_end.saturating_sub(self.new_start) + 1
    }

    /// Range to reveal when expanding downward by up to `count` lines from the
    /// hunk above this gap.
    pub fn expand_down_range(&self, count: usize) -> LineRange {
        let end = self.new_start.saturating_add(count.saturating_sub(1)).min(self.new_end);
        LineRange { start: self.new_start, end }
    }

    /// Range to reveal when expanding upward by up to `count` lines from the
    /// hunk below this gap.
    pub fn expand_up_range(&self, count: usize) -> LineRange {
        let start = self.new_end.saturating_sub(count.saturating_sub(1)).max(self.new_start);
        LineRange { start, end: self.new_end }
    }

    /// Range to reveal all hidden lines in this gap.
    pub fn expand_all_range(&self) -> LineRange {
        LineRange { start: self.new_start, end: self.new_end }
    }

    /// Range to reveal from the enclosing method's signature through the end of
    /// this gap (connecting seamlessly to the hunk below).
    pub fn expand_to_method_range(&self) -> Option<LineRange> {
        let method = self.enclosing_method.as_ref()?;
        if method.start_line < self.new_start || method.start_line > self.new_end {
            return None;
        }
        Some(LineRange { start: method.start_line, end: self.new_end })
    }

    /// How many lines expanding up to the enclosing method would reveal.
    pub fn lines_to_method(&self) -> Option<usize> {
        let range = self.expand_to_method_range()?;
        Some(range.end.saturating_sub(range.start) + 1)
    }
}

/// Progressively expanded diff rows plus structured metadata for every gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedDiff {
    pub rows: Vec<Row>,
    pub gaps: Vec<DiffGap>,
    pub total_new_lines: usize,
}

/// Whether a diff file can have surrounding context expanded from its full new
/// text (modified, renamed, or copied non-binary files with patch rows).
pub fn is_expandable_file(file: &DiffFile) -> bool {
    !file.binary
        && !file.rows.is_empty()
        && !matches!(file.status, ChangeType::Added | ChangeType::Deleted | ChangeType::Untracked)
}

/// Merge overlapping or directly adjacent [`LineRange`]s into sorted, disjoint
/// ranges.
pub fn merge_ranges(ranges: &[LineRange]) -> Vec<LineRange> {
    let mut sorted: Vec<LineRange> =
        ranges.iter().copied().filter(|r| r.start > 0 && r.start <= r.end).collect();
    sorted.sort_unstable();
    let mut merged: Vec<LineRange> = Vec::with_capacity(sorted.len());
    for range in sorted {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end.saturating_add(1)
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

/// Insert one additional [`LineRange`] into `existing` and keep it normalized.
pub fn add_revealed_range(existing: &mut Vec<LineRange>, extra: LineRange) {
    existing.push(extra);
    *existing = merge_ranges(existing);
}

/// Compute initial auto-revealed ranges for shorter methods: whenever a diff
/// hunk starts inside a function/method whose signature lies within
/// [`AUTO_EXPAND_METHOD_MAX_LINES`] hidden lines above the hunk, reveal from
/// that signature down to the hunk.
pub fn auto_revealed_ranges(file: &DiffFile, full_new_text: &str) -> Vec<LineRange> {
    if !is_expandable_file(file) {
        return Vec::new();
    }
    let lines: Vec<&str> = full_new_text.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }

    let mut ranges = Vec::new();
    let mut prev_new_end: usize = 0;
    let mut current_hunk_header: Option<&str> = None;
    let mut waiting_first_row = true;

    for row in &file.rows {
        if row.kind == RowKind::Gap {
            if row.text.starts_with("@@") {
                current_hunk_header = Some(row.text.as_str());
                waiting_first_row = true;
            }
            continue;
        }
        if waiting_first_row {
            waiting_first_row = false;
            if let Some(hunk_start) = row.new_line
                && hunk_start > 1
                && hunk_start > prev_new_end + 1
            {
                let gap_start = prev_new_end + 1;
                if let Some(method) =
                    find_enclosing_method(&file.path, &lines, hunk_start, current_hunk_header)
                    && method.start_line >= gap_start
                    && method.start_line < hunk_start
                    && hunk_start - method.start_line <= AUTO_EXPAND_METHOD_MAX_LINES
                {
                    ranges.push(LineRange { start: method.start_line, end: hunk_start - 1 });
                }
            }
        }
        if let Some(new_line) = row.new_line {
            prev_new_end = prev_new_end.max(new_line);
        }
    }

    merge_ranges(&ranges)
}

/// Build an [`ExpandedDiff`] from `file`, its `full_new_text`, and the set of
/// `revealed` 1-based new-file line ranges.
///
/// When `full_file` is `true`, every line in `full_new_text` is shown with no
/// gaps. Otherwise, every original diff row plus every line in `revealed` is
/// shown, and every contiguous run of hidden lines becomes a single
/// `RowKind::Gap` row with corresponding [`DiffGap`] metadata (including top,
/// middle, and trailing end-of-file gaps).
pub fn build_expanded_diff(
    file: &DiffFile,
    full_new_text: &str,
    revealed: &[LineRange],
    full_file: bool,
) -> ExpandedDiff {
    let lines: Vec<&str> = full_new_text.lines().collect();
    let total_new_lines = lines.len();
    if !is_expandable_file(file) || total_new_lines == 0 {
        return ExpandedDiff { rows: file.rows.clone(), gaps: Vec::new(), total_new_lines };
    }

    let full_rows = signals::expand_diff_with_full_context(file, full_new_text);
    if full_file {
        return ExpandedDiff { rows: full_rows, gaps: Vec::new(), total_new_lines };
    }

    let merged = merge_ranges(revealed);

    // Map each hunk's first new-side line to its original git `@@ ... @@`
    // header so we preserve git's context hint on remaining gaps.
    let mut hunk_headers: HashMap<usize, &str> = HashMap::new();
    let mut orig_context_new: HashSet<usize> = HashSet::new();
    let mut pending_header: Option<&str> = None;
    for row in &file.rows {
        if row.kind == RowKind::Gap {
            if row.text.starts_with("@@") {
                pending_header = Some(row.text.as_str());
            }
            continue;
        }
        if let Some(header) = pending_header.take()
            && let Some(new_line) = row.new_line
        {
            hunk_headers.insert(new_line, header);
        }
        if row.kind == RowKind::Context
            && let Some(new_line) = row.new_line
        {
            orig_context_new.insert(new_line);
        }
    }

    let is_revealed = |line: usize| merged.iter().any(|r| r.contains(line));
    let is_visible = |row: &Row| -> bool {
        if row.kind != RowKind::Context {
            return true;
        }
        row.new_line.is_none_or(|n| orig_context_new.contains(&n) || is_revealed(n))
    };

    let mut rows: Vec<Row> = Vec::with_capacity(file.rows.len() + 32);
    let mut gaps: Vec<DiffGap> = Vec::new();
    let mut idx = 0;

    while idx < full_rows.len() {
        if is_visible(&full_rows[idx]) {
            rows.push(full_rows[idx].clone());
            idx += 1;
            continue;
        }

        // Start of a hidden context run.
        let run_start = idx;
        while idx < full_rows.len() && !is_visible(&full_rows[idx]) {
            idx += 1;
        }
        let run_end = idx; // exclusive
        let first = &full_rows[run_start];
        let last = &full_rows[run_end - 1];
        let (Some(new_start), Some(new_end)) = (first.new_line, last.new_line) else {
            continue;
        };
        let old_start = first.old_line.unwrap_or(new_start);
        let has_above = run_start > 0;
        let has_below = run_end < full_rows.len();

        let next_new_line =
            if has_below { full_rows[run_end..].iter().find_map(|r| r.new_line) } else { None };
        let hunk_header = next_new_line.and_then(|n| hunk_headers.get(&n).copied());

        let enclosing_method = if has_below {
            let below_start = new_end + 1;
            find_enclosing_method(&file.path, &lines, below_start, hunk_header)
                .filter(|m| m.start_line >= new_start && m.start_line <= new_end)
        } else {
            None
        };

        let hidden_count = new_end.saturating_sub(new_start) + 1;
        let label = format_gap_text(
            new_start,
            new_end,
            hidden_count,
            hunk_header,
            enclosing_method.as_ref(),
        );

        let row_index = rows.len();
        rows.push(Row {
            kind: RowKind::Gap,
            old_line: None,
            new_line: None,
            text: label,
            marks: Vec::new(),
        });
        gaps.push(DiffGap {
            row_index,
            new_start,
            new_end,
            old_start,
            has_above,
            has_below,
            enclosing_method,
        });
    }

    ExpandedDiff { rows, gaps, total_new_lines }
}

fn format_gap_text(
    new_start: usize,
    new_end: usize,
    hidden_count: usize,
    hunk_header: Option<&str>,
    enclosing_method: Option<&EnclosingMethod>,
) -> String {
    let range_text = if hidden_count == 1 {
        format!("Line {new_start} hidden")
    } else {
        format!("Lines {new_start}–{new_end} ({hidden_count} hidden)")
    };
    if let Some(method) = enclosing_method {
        return format!("{range_text} · {}", method.signature);
    }
    if let Some(hint) = hunk_header.and_then(hunk_header_context) {
        return format!("{range_text} · {hint}");
    }
    range_text
}

/// Extract the trailing context snippet from `@@ -old +new @@ <context>`, if any.
fn hunk_header_context(header: &str) -> Option<&str> {
    let rest = header.strip_prefix("@@")?;
    let (_, after) = rest.split_once("@@")?;
    let trimmed = after.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

// ---------------------------------------------------------------------------
// Enclosing function / method detection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LangStyle {
    Rust,
    Go,
    Kotlin,
    Swift,
    JsTs,
    CStyle, // Java, C#, C, C++, PHP, Scala
    Python,
    Ruby,
    Unknown,
}

fn lang_style(path: &str) -> LangStyle {
    let ext = path.rsplit('/').next().unwrap_or(path).rsplit_once('.').map(|(_, e)| e);
    match ext.map(str::to_ascii_lowercase).as_deref() {
        Some("rs") => LangStyle::Rust,
        Some("go") => LangStyle::Go,
        Some("kt" | "kts") => LangStyle::Kotlin,
        Some("swift") => LangStyle::Swift,
        Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs") => LangStyle::JsTs,
        Some("java" | "cs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "php" | "scala") => {
            LangStyle::CStyle
        }
        Some("py" | "pyi") => LangStyle::Python,
        Some("rb" | "rake" | "gemspec") => LangStyle::Ruby,
        _ => LangStyle::Unknown,
    }
}

/// Find the enclosing function or method declaration strictly above
/// `hunk_new_start` (1-based line number in `lines`).
///
/// Returns `None` if `hunk_new_start` is at file/class/impl scope, if it
/// already begins on a function/method declaration line, or if no enclosing
/// function can be identified.
pub fn find_enclosing_method(
    file_path: &str,
    lines: &[&str],
    hunk_new_start: usize,
    hunk_header: Option<&str>,
) -> Option<EnclosingMethod> {
    if hunk_new_start <= 1 || lines.is_empty() {
        return None;
    }
    let idx = (hunk_new_start - 1).min(lines.len());
    if idx == 0 {
        return None;
    }

    let style = lang_style(file_path);

    // If the hunk itself already starts on a method/function header line,
    // the signature is already visible.
    if let Some(first_line) = lines.get(idx)
        && line_starts_method_header(style, first_line)
    {
        return None;
    }

    let found = match style {
        LangStyle::Python | LangStyle::Ruby => find_enclosing_indent(style, lines, idx),
        LangStyle::Rust
        | LangStyle::Go
        | LangStyle::Kotlin
        | LangStyle::Swift
        | LangStyle::JsTs
        | LangStyle::CStyle => find_enclosing_brace(style, lines, idx),
        LangStyle::Unknown => None,
    };

    if found.is_some() {
        return found;
    }

    // Fallback: match git's `@@ ... @@ <context>` hint above the hunk.
    let hint = hunk_header.and_then(hunk_header_context)?;
    find_by_hunk_hint(style, lines, idx, hint)
}

fn line_starts_method_header(style: LangStyle, line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
        return false;
    }
    match style {
        LangStyle::Python => trimmed.starts_with("def ") || trimmed.starts_with("async def "),
        LangStyle::Ruby => trimmed.starts_with("def "),
        LangStyle::Rust => parse_rust_fn_name(trimmed).is_some(),
        LangStyle::Go => parse_go_func_name(trimmed).is_some(),
        LangStyle::Kotlin => parse_kotlin_fun_name(trimmed).is_some(),
        LangStyle::Swift => parse_swift_func_name(trimmed).is_some(),
        LangStyle::JsTs => parse_jsts_method_name(trimmed).is_some(),
        LangStyle::CStyle => parse_cstyle_method_name(trimmed).is_some(),
        LangStyle::Unknown => false,
    }
}

/// Measure visual indentation (spaces; tabs count as 4 spaces).
fn indent_width(line: &str) -> usize {
    let mut width = 0;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 4,
            _ => break,
        }
    }
    width
}

fn find_enclosing_indent(
    style: LangStyle,
    lines: &[&str],
    hunk_zero_idx: usize,
) -> Option<EnclosingMethod> {
    // Baseline indentation: first non-blank, non-comment line at or after the
    // hunk start. If the hunk starts on a blank/comment line, look a few lines
    // forward inside the hunk.
    let mut min_indent = lines[hunk_zero_idx..]
        .iter()
        .take(12)
        .find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                None
            } else {
                Some(indent_width(line))
            }
        })
        .unwrap_or(usize::MAX);

    // If the hunk is at column 0, it's at top-level module scope unless inside
    // a multi-line signature, so only lines with strictly smaller indent can
    // enclose it.
    for row in (0..hunk_zero_idx).rev() {
        let line = lines[row];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = indent_width(line);
        if indent < min_indent {
            min_indent = indent;
            if let Some(name) = parse_indent_method_name(style, trimmed) {
                return Some(EnclosingMethod {
                    start_line: row + 1,
                    name: Some(name),
                    signature: trimmed.to_owned(),
                });
            }
            // Entering an enclosing `class` or `module` means the hunk is at
            // class/module level, not inside a method.
            if trimmed.starts_with("class ")
                || (style == LangStyle::Ruby && trimmed.starts_with("module "))
            {
                return None;
            }
            if indent == 0 {
                return None;
            }
        }
    }
    None
}

fn parse_indent_method_name(style: LangStyle, trimmed: &str) -> Option<String> {
    let rest = match style {
        LangStyle::Python => trimmed
            .strip_prefix("async def ")
            .or_else(|| trimmed.strip_prefix("def "))?
            .trim_start(),
        LangStyle::Ruby => {
            let after = trimmed.strip_prefix("def ")?.trim_start();
            // Handle `def self.foo` or `def foo`
            after.strip_prefix("self.").unwrap_or(after)
        }
        _ => return None,
    };
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '?' || *c == '!')
        .collect();
    (!name.is_empty()).then_some(name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BraceBlockKind {
    Method(Option<String>),
    Container,
    Other,
}

fn find_enclosing_brace(
    style: LangStyle,
    lines: &[&str],
    hunk_zero_idx: usize,
) -> Option<EnclosingMethod> {
    let mut depth: i32 = 0;
    let mut min_depth: i32 = 0;

    for row in (0..hunk_zero_idx).rev() {
        let stripped = strip_line_comment_and_strings(lines[row]);
        let mut line_min_depth = depth;
        // Scan right-to-left: `}` increases nesting depth we need to escape;
        // `{` decreases depth. Crossing below `min_depth` means this `{`
        // genuinely encloses `hunk_zero_idx`.
        for ch in stripped.chars().rev() {
            match ch {
                '}' => depth += 1,
                '{' => {
                    depth -= 1;
                    if depth < line_min_depth {
                        line_min_depth = depth;
                    }
                }
                _ => {}
            }
        }

        if line_min_depth < min_depth {
            min_depth = line_min_depth;
            let (start_row, header) = collect_brace_header(lines, row);
            match classify_brace_header(style, &header) {
                BraceBlockKind::Method(name) => {
                    return Some(EnclosingMethod {
                        start_line: start_row + 1,
                        name,
                        signature: lines[start_row].trim().to_owned(),
                    });
                }
                BraceBlockKind::Container => {
                    // We reached `class` / `impl` / `struct` / `mod` without
                    // passing through a method header, so the hunk sits at
                    // container level (e.g., fields or associated consts).
                    return None;
                }
                BraceBlockKind::Other => {}
            }
        }
    }

    None
}

/// Strip `//` line comments and neutralize quoted string/char contents so
/// braces inside comments or strings do not confuse depth tracking.
fn strip_line_comment_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut in_quote: Option<char> = None;

    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = in_quote {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'/') {
            break;
        }
        // In Rust, `'a` is a lifetime, not a char literal; only treat `'` as a
        // char literal when closed within a few chars (e.g. `'{'`, `'\''`).
        if ch == '"' || ch == '`' {
            in_quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '\'' {
            let is_char_lit = (chars.get(i + 1) == Some(&'\\') && chars.get(i + 3) == Some(&'\''))
                || (chars.get(i + 1).is_some() && chars.get(i + 2) == Some(&'\''));
            if is_char_lit {
                in_quote = Some('\'');
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Collect the header lines leading up to an opening `{` on `brace_row`
/// (handling multi-line signatures, Rust `where` clauses, and wrapped
/// parameter lists). Returns `(start_row_0based, joined_header)`.
fn collect_brace_header(lines: &[&str], brace_row: usize) -> (usize, String) {
    let mut start = brace_row;
    let min_row = brace_row.saturating_sub(MAX_SIGNATURE_LOOKBACK);

    // Take everything before the last `{` on `brace_row`.
    let brace_line_code = strip_line_comment_and_strings(lines[brace_row]);
    let brace_prefix = brace_line_code
        .rsplit_once('{')
        .map_or(brace_line_code.as_str(), |(before, _)| before)
        .trim();

    let mut paren_depth: i32 = 0;
    let count_parens = |s: &str, depth: &mut i32| {
        for ch in s.chars().rev() {
            match ch {
                ')' => *depth += 1,
                '(' => *depth -= 1,
                _ => {}
            }
        }
    };
    count_parens(brace_prefix, &mut paren_depth);

    // Decide whether we need to walk upward from `brace_row`:
    // - `brace_prefix` is empty (`{` alone on its own line)
    // - Unbalanced `)` (`paren_depth > 0`)
    // - Starts with a continuation token (`where`, `->`, `throws`, `:`, `)`, `=>`, `extends`, `implements`)
    let needs_more = |first_trimmed: &str, p_depth: i32| -> bool {
        if p_depth > 0 {
            return true;
        }
        first_trimmed.is_empty()
            || first_trimmed.starts_with(')')
            || first_trimmed.starts_with("->")
            || first_trimmed.starts_with("=>")
            || first_trimmed.starts_with("where")
            || first_trimmed.starts_with("throws")
            || first_trimmed.starts_with(':')
            || first_trimmed.starts_with(',')
    };

    let mut cur_first = brace_prefix.to_owned();
    while start > min_row && needs_more(&cur_first, paren_depth) {
        let prev_idx = start - 1;
        let prev_code = strip_line_comment_and_strings(lines[prev_idx]);
        let prev_trimmed = prev_code.trim();
        if prev_trimmed.is_empty() {
            break;
        }
        // Stop at statement/block terminators or attributes/comments.
        if prev_trimmed.ends_with(';')
            || prev_trimmed.ends_with('}')
            || prev_trimmed.ends_with('{')
            || prev_trimmed.starts_with("#[")
            || prev_trimmed.starts_with('@')
        {
            break;
        }
        // Special case: a `where` clause line above `{` still needs the `fn ...`
        // signature above `where`.
        start = prev_idx;
        count_parens(prev_trimmed, &mut paren_depth);
        cur_first = prev_trimmed.to_owned();
        // If `prev_trimmed` is a `where` clause bound (e.g. `T: Clone,`) and
        // `paren_depth == 0`, keep walking until we pass `where` and hit `)` or
        // the `fn` line.
        if !needs_more(&cur_first, paren_depth)
            && !looks_like_signature_start(&cur_first)
            && start > min_row
        {
            let above_code = strip_line_comment_and_strings(lines[start - 1]);
            let above_trimmed = above_code.trim();
            if above_trimmed.starts_with("where")
                || above_trimmed.ends_with(',')
                || above_trimmed.ends_with("->")
            {
                // Continue into `where` / signature lines above.
                cur_first = String::new();
            }
        }
    }

    let mut joined = String::new();
    for (offset, &raw) in lines[start..=brace_row].iter().enumerate() {
        let code = strip_line_comment_and_strings(raw);
        let piece = if start + offset == brace_row {
            code.rsplit_once('{').map_or(code.as_str(), |(before, _)| before).trim()
        } else {
            code.trim()
        };
        if !piece.is_empty() {
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(piece);
        }
    }
    (start, joined)
}

fn looks_like_signature_start(line: &str) -> bool {
    let first = line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or("");
    matches!(
        first,
        "fn" | "pub"
            | "async"
            | "unsafe"
            | "const"
            | "extern"
            | "default"
            | "func"
            | "fun"
            | "function"
            | "export"
            | "public"
            | "private"
            | "protected"
            | "internal"
            | "static"
            | "override"
            | "virtual"
            | "inline"
            | "suspend"
            | "let"
            | "var"
            | "init"
            | "constructor"
            | "impl"
            | "class"
            | "struct"
            | "enum"
            | "trait"
            | "interface"
            | "mod"
            | "namespace"
            | "if"
            | "else"
            | "for"
            | "while"
            | "match"
            | "switch"
            | "loop"
    )
}

fn classify_brace_header(style: LangStyle, header: &str) -> BraceBlockKind {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return BraceBlockKind::Other;
    }

    // Check container blocks first (`impl`, `class`, `struct`, `trait`, `mod`, etc.).
    if is_container_header(trimmed) {
        return BraceBlockKind::Container;
    }

    let name = match style {
        LangStyle::Rust => parse_rust_fn_name(trimmed),
        LangStyle::Go => parse_go_func_name(trimmed),
        LangStyle::Kotlin => parse_kotlin_fun_name(trimmed),
        LangStyle::Swift => parse_swift_func_name(trimmed),
        LangStyle::JsTs => parse_jsts_method_name(trimmed),
        LangStyle::CStyle => parse_cstyle_method_name(trimmed),
        _ => None,
    };

    match name {
        Some(n) => BraceBlockKind::Method(Some(n)),
        None => BraceBlockKind::Other,
    }
}

fn strip_leading_modifiers<'a>(mut s: &'a str, modifiers: &[&str]) -> &'a str {
    loop {
        s = s.trim_start();
        if let Some(after) = s.strip_prefix("pub(")
            && let Some(close) = after.find(')')
        {
            s = &after[close + 1..];
            continue;
        }
        if let Some(after) = s.strip_prefix("extern \"")
            && let Some(close) = after.find('"')
        {
            s = &after[close + 1..];
            continue;
        }
        let Some((word, rest)) = s.split_once(char::is_whitespace) else {
            break;
        };
        if modifiers.contains(&word) {
            s = rest;
        } else {
            break;
        }
    }
    s.trim_start()
}

fn is_container_header(header: &str) -> bool {
    let rest = strip_leading_modifiers(
        header,
        &[
            "pub",
            "export",
            "default",
            "abstract",
            "final",
            "sealed",
            "open",
            "data",
            "static",
            "public",
            "private",
            "protected",
            "internal",
            "unsafe",
            "declare",
            "partial",
            "readonly",
            "fileprivate",
        ],
    );
    let first = rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or("");
    matches!(
        first,
        "class"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "interface"
            | "protocol"
            | "mod"
            | "module"
            | "namespace"
            | "object"
            | "union"
            | "record"
            | "extension"
            | "actor"
    )
}

fn take_ident(s: &str) -> Option<String> {
    let name: String = s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    let first = name.chars().next()?;
    (first.is_ascii_alphabetic() || first == '_').then_some(name)
}

fn parse_rust_fn_name(header: &str) -> Option<String> {
    let rest =
        strip_leading_modifiers(header, &["pub", "default", "const", "async", "unsafe", "extern"]);
    let after = rest.strip_prefix("fn ")?.trim_start();
    take_ident(after)
}

fn parse_go_func_name(header: &str) -> Option<String> {
    let mut after = header.trim_start().strip_prefix("func ")?.trim_start();
    // Optional method receiver: `func (s *Server) Handle(...)`
    if after.starts_with('(') {
        let close = after.find(')')?;
        after = after[close + 1..].trim_start();
    }
    take_ident(after)
}

fn parse_kotlin_fun_name(header: &str) -> Option<String> {
    let rest = strip_leading_modifiers(
        header,
        &[
            "public",
            "private",
            "protected",
            "internal",
            "override",
            "open",
            "final",
            "abstract",
            "inline",
            "noinline",
            "crossinline",
            "suspend",
            "tailrec",
            "operator",
            "infix",
            "external",
            "actual",
            "expect",
        ],
    );
    if rest.starts_with("init") && rest[4..].trim_start().is_empty() {
        return Some("init".to_owned());
    }
    let mut after = rest.strip_prefix("fun ")?.trim_start();
    // Optional type params: `fun <T> Foo.bar(...)`
    if after.starts_with('<') {
        let close = after.find('>')?;
        after = after[close + 1..].trim_start();
    }
    // Optional extension receiver: `String.trimSpaces(`
    let before_paren = after.split('(').next()?;
    let method_part = before_paren.rsplit('.').next()?.trim();
    take_ident(method_part)
}

fn parse_swift_func_name(header: &str) -> Option<String> {
    let rest = strip_leading_modifiers(
        header,
        &[
            "public",
            "private",
            "fileprivate",
            "internal",
            "open",
            "static",
            "class",
            "final",
            "override",
            "mutating",
            "nonmutating",
            "convenience",
            "required",
            "nonisolated",
            "discardableResult",
        ],
    );
    if rest.starts_with("init(") || rest.starts_with("init?(") || rest.starts_with("init!(") {
        return Some("init".to_owned());
    }
    if rest == "deinit" || rest.starts_with("deinit ") {
        return Some("deinit".to_owned());
    }
    let after = rest.strip_prefix("func ")?.trim_start();
    take_ident(after)
}

const CONTROL_KEYWORDS: &[&str] = &[
    "if",
    "else",
    "for",
    "while",
    "switch",
    "catch",
    "with",
    "try",
    "do",
    "match",
    "loop",
    "synchronized",
    "using",
    "lock",
    "when",
    "guard",
    "return",
    "yield",
    "throw",
    "await",
    "new",
    "delete",
    "typeof",
    "sizeof",
    "case",
    "default",
    "select",
    "defer",
];

fn parse_jsts_method_name(header: &str) -> Option<String> {
    let rest = strip_leading_modifiers(
        header,
        &[
            "export",
            "default",
            "declare",
            "public",
            "private",
            "protected",
            "static",
            "abstract",
            "override",
            "readonly",
            "async",
            "get",
            "set",
        ],
    );
    // `function foo(...)` or `function* foo(...)`
    if let Some(after) = rest.strip_prefix("function") {
        let after = after.trim_start();
        let after = after.strip_prefix('*').unwrap_or(after).trim_start();
        if let Some(name) = take_ident(after) {
            return Some(name);
        }
    }
    // `const foo = [async] (...) =>`
    if let Some(after) = rest
        .strip_prefix("const ")
        .or_else(|| rest.strip_prefix("let "))
        .or_else(|| rest.strip_prefix("var "))
    {
        let name = take_ident(after.trim_start())?;
        if after.contains("=>") {
            return Some(name);
        }
        return None;
    }
    // Class / object method: `[*]name[<T>](...) [: ReturnType]`
    let rest = rest.strip_prefix('*').unwrap_or(rest).trim_start();
    // Reject calls/expressions like `foo.bar(...)`, `return fn(...)`, `x = fn(...)`
    let open_paren = rest.find('(')?;
    let before_paren = rest[..open_paren].trim();
    // Strip optional generic params `<T, U>` right before `(`
    let before_generic = if let Some(lt) = before_paren.find('<') {
        before_paren[..lt].trim()
    } else {
        before_paren
    };
    // Must be a single identifier (no dots, spaces, operators, assignments).
    if before_generic.is_empty()
        || !before_generic.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    {
        return None;
    }
    if CONTROL_KEYWORDS.contains(&before_generic) {
        return None;
    }
    // Must also have a closing `)` in the header.
    if !rest[open_paren..].contains(')') {
        return None;
    }
    Some(before_generic.to_owned())
}

fn parse_cstyle_method_name(header: &str) -> Option<String> {
    let rest = strip_leading_modifiers(
        header,
        &[
            "public",
            "private",
            "protected",
            "internal",
            "static",
            "final",
            "abstract",
            "override",
            "virtual",
            "inline",
            "extern",
            "async",
            "synchronized",
            "native",
            "strictfp",
            "const",
            "constexpr",
            "explicit",
            "friend",
            "sealed",
            "partial",
            "unsafe",
            "def",
            "function",
        ],
    );
    // Reject assignments or member calls (`x = foo(...)`, `obj.foo(...)`, `ptr->foo(...)`)
    let open_paren = rest.find('(')?;
    let before_paren = rest[..open_paren].trim();
    if before_paren.is_empty()
        || before_paren.contains('=')
        || before_paren.contains('.')
        || before_paren.contains("->")
        || !rest[open_paren..].contains(')')
    {
        return None;
    }
    // The method name is the last identifier token right before `(` (allowing
    // C++ `ClassName::method` and destructor `~ClassName`, stripping `<T>`).
    let trimmed = if before_paren.ends_with('>') {
        before_paren.rfind('<').map_or(before_paren, |i| before_paren[..i].trim())
    } else {
        before_paren
    };
    let last_token = trimmed.split_whitespace().last()?;
    let name_part = last_token.rsplit("::").next().unwrap_or(last_token);
    let name_part = name_part.trim_start_matches(['*', '&', '~']);
    if name_part.is_empty() || CONTROL_KEYWORDS.contains(&name_part) {
        return None;
    }
    // Also reject if the first word on the line is a control keyword (`if`, `for`, `return`, etc.)
    let first_word =
        trimmed.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or("");
    if CONTROL_KEYWORDS.contains(&first_word) {
        return None;
    }
    take_ident(name_part)
}

fn find_by_hunk_hint(
    style: LangStyle,
    lines: &[&str],
    hunk_zero_idx: usize,
    hint: &str,
) -> Option<EnclosingMethod> {
    let min_row = hunk_zero_idx.saturating_sub(MAX_HUNK_HINT_LOOKBACK);
    for row in (min_row..hunk_zero_idx).rev() {
        let trimmed = lines[row].trim();
        if trimmed.contains(hint) || hint.contains(trimmed) && trimmed.len() >= 6 {
            // Only accept if it looks like a method/function header, not a struct/class/impl.
            if is_container_header(trimmed) {
                return None;
            }
            let name = match style {
                LangStyle::Python | LangStyle::Ruby => parse_indent_method_name(style, trimmed),
                LangStyle::Rust => parse_rust_fn_name(trimmed),
                LangStyle::Go => parse_go_func_name(trimmed),
                LangStyle::Kotlin => parse_kotlin_fun_name(trimmed),
                LangStyle::Swift => parse_swift_func_name(trimmed),
                LangStyle::JsTs => parse_jsts_method_name(trimmed),
                LangStyle::CStyle => parse_cstyle_method_name(trimmed),
                LangStyle::Unknown => parse_rust_fn_name(trimmed)
                    .or_else(|| parse_go_func_name(trimmed))
                    .or_else(|| parse_jsts_method_name(trimmed))
                    .or_else(|| parse_indent_method_name(LangStyle::Python, trimmed)),
            };
            if name.is_some() {
                return Some(EnclosingMethod {
                    start_line: row + 1,
                    name,
                    signature: trimmed.to_owned(),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::unified_diff::parse_unified_diff_raw;

    #[test]
    fn finds_rust_multiline_and_where_fn_headers() {
        let src = "\
struct Service;

impl Service {
    pub async fn process_order<T>(
        &self,
        item: T,
    ) -> Result<(), String>
    where
        T: Clone,
    {
        if true {
            let step1 = 1;
            let step2 = 2;
            let step3 = 3;
        }
        Ok(())
    }
}
";
        let lines: Vec<&str> = src.lines().collect();
        // Line 13 is `let step2 = 2;` inside nested `if true { ... }`
        let found = find_enclosing_method("src/service.rs", &lines, 13, None).unwrap();
        assert_eq!(found.start_line, 4);
        assert_eq!(found.name.as_deref(), Some("process_order"));
    }

    #[test]
    fn ignores_rust_closures_and_stops_at_impl_or_struct() {
        let src = "\
struct Config {
    host: String,
    port: u16,
    retries: usize,
}

fn outer() {
    let items = vec![1, 2, 3];
    items.into_iter().for_each(|item| {
        let a = item + 1;
        let b = a + 1;
        println!(\"{b}\");
    });
}
";
        let lines: Vec<&str> = src.lines().collect();
        // Inside `struct Config`: not inside a method.
        assert_eq!(find_enclosing_method("src/cfg.rs", &lines, 4, None), None);
        // Inside closure `.for_each(|item| { ... })`: resolves to `outer`, not `for_each`.
        let found = find_enclosing_method("src/cfg.rs", &lines, 12, None).unwrap();
        assert_eq!(found.start_line, 7);
        assert_eq!(found.name.as_deref(), Some("outer"));
    }

    #[test]
    fn finds_typescript_function_arrow_and_class_method() {
        let src = "\
class Runner {
    async executeJob(id: string): Promise<void> {
        const a = 1;
        const b = 2;
        return;
    }
}

export const buildQuery = (name: string) => {
    const trimmed = name.trim();
    return trimmed;
};
";
        let lines: Vec<&str> = src.lines().collect();
        let m1 = find_enclosing_method("src/runner.ts", &lines, 5, None).unwrap();
        assert_eq!(m1.start_line, 2);
        assert_eq!(m1.name.as_deref(), Some("executeJob"));

        let m2 = find_enclosing_method("src/runner.ts", &lines, 11, None).unwrap();
        assert_eq!(m2.start_line, 9);
        assert_eq!(m2.name.as_deref(), Some("buildQuery"));
    }

    #[test]
    fn finds_python_def_and_stops_at_class() {
        let src = "\
class Worker:
    DEFAULT_TIMEOUT = 30
    MAX_RETRIES = 3

    async def run_batch(self, items):
        total = 0
        for item in items:
            if item > 0:
                total += item
        return total
";
        let lines: Vec<&str> = src.lines().collect();
        // Class attribute is not inside a method.
        assert_eq!(find_enclosing_method("worker.py", &lines, 3, None), None);
        // Deeply indented body resolves to `run_batch`.
        let found = find_enclosing_method("worker.py", &lines, 9, None).unwrap();
        assert_eq!(found.start_line, 5);
        assert_eq!(found.name.as_deref(), Some("run_batch"));
    }

    #[test]
    fn finds_go_and_java_methods() {
        let go_src = "\
package srv

func (s *Server) HandleHealth(w ResponseWriter, r *Request) {
    status := 200
    w.WriteHeader(status)
}
";
        let go_lines: Vec<&str> = go_src.lines().collect();
        let go_m = find_enclosing_method("server.go", &go_lines, 5, None).unwrap();
        assert_eq!(go_m.start_line, 3);
        assert_eq!(go_m.name.as_deref(), Some("HandleHealth"));

        let java_src = "\
public class Billing {
    public BigDecimal computeTotal(List<Item> items) throws IOException {
        BigDecimal sum = BigDecimal.ZERO;
        return sum;
    }
}
";
        let java_lines: Vec<&str> = java_src.lines().collect();
        let java_m = find_enclosing_method("Billing.java", &java_lines, 4, None).unwrap();
        assert_eq!(java_m.start_line, 2);
        assert_eq!(java_m.name.as_deref(), Some("computeTotal"));
    }

    #[test]
    fn auto_expands_short_method_and_offers_button_for_long_method() {
        // Build a Rust file with a short method (8 lines before change) and a
        // long method (30 lines before change).
        let mut full_lines: Vec<String> = vec![
            "// header comment".into(),
            "fn short_fn(x: i32) -> i32 {".into(), // line 2
        ];
        for i in 1..=7 {
            full_lines.push(format!("    let s{i} = x + {i};")); // lines 3..=9
        }
        full_lines.push("    let answer = s7 * 2;".into()); // line 10 (changed)
        full_lines.push("    answer".into()); // line 11
        full_lines.push("}".into()); // line 12
        full_lines.push(String::new()); // line 13
        full_lines.push("fn long_fn(y: i32) -> i32 {".into()); // line 14
        for i in 1..=30 {
            full_lines.push(format!("    let l{i} = y + {i};")); // lines 15..=44
        }
        full_lines.push("    let done = l30 * 3;".into()); // line 45 (changed)
        full_lines.push("    done".into()); // line 46
        full_lines.push("}".into()); // line 47
        full_lines.push("// trailing footer".into()); // line 48
        let full_text = full_lines.join("\n") + "\n";

        // Unified diff with standard 3 context lines around line 10 and line 45.
        let diff = "\
diff --git a/src/calc.rs b/src/calc.rs
--- a/src/calc.rs
+++ b/src/calc.rs
@@ -7,6 +7,6 @@ fn short_fn(x: i32) -> i32 {
     let s5 = x + 5;
     let s6 = x + 6;
     let s7 = x + 7;
-    let answer = s7;
+    let answer = s7 * 2;
     answer
 }
@@ -42,6 +42,6 @@ fn long_fn(y: i32) -> i32 {
     let l28 = y + 28;
     let l29 = y + 29;
     let l30 = y + 30;
-    let done = l30;
+    let done = l30 * 3;
     done
 }
";
        let files = parse_unified_diff_raw(diff);
        let file = &files[0];

        // Auto-reveal should expand `short_fn` (lines 2..=6, 5 lines) but NOT
        // `long_fn` (lines 14..=41, 28 lines > 15).
        let mut revealed = auto_revealed_ranges(file, &full_text);
        assert_eq!(revealed, vec![LineRange { start: 2, end: 6 }]);

        let expanded = build_expanded_diff(file, &full_text, &revealed, false);
        // `fn short_fn` (line 2) is immediately visible in rows!
        assert!(
            expanded.rows.iter().any(|r| r.new_line == Some(2) && r.text.contains("fn short_fn"))
        );
        // `fn long_fn` (line 14) is NOT visible yet.
        assert!(!expanded.rows.iter().any(|r| r.new_line == Some(14)));

        // There should be 3 gaps: line 1 (top), lines 13..=41 (middle, with
        // enclosing_method = `long_fn` @ line 14), and line 48 (trailing EOF).
        assert_eq!(expanded.gaps.len(), 3);
        assert_eq!((expanded.gaps[0].new_start, expanded.gaps[0].new_end), (1, 1));
        assert!(expanded.gaps[0].enclosing_method.is_none());

        let mid_gap = &expanded.gaps[1];
        assert_eq!((mid_gap.new_start, mid_gap.new_end), (13, 41));
        let method = mid_gap.enclosing_method.as_ref().expect("middle gap knows long_fn");
        assert_eq!(method.start_line, 14);
        assert_eq!(method.name.as_deref(), Some("long_fn"));
        assert_eq!(mid_gap.lines_to_method(), Some(28));

        // Clicking "Top of long_fn" reveals 14..=41.
        let to_method = mid_gap.expand_to_method_range().unwrap();
        assert_eq!(to_method, LineRange { start: 14, end: 41 });
        add_revealed_range(&mut revealed, to_method);

        let after_click = build_expanded_diff(file, &full_text, &revealed, false);
        assert!(
            after_click
                .rows
                .iter()
                .any(|r| r.new_line == Some(14) && r.text.contains("fn long_fn"))
        );
        // Line 13 remains as a 1-line gap with no enclosing method button.
        let remaining_mid = after_click.gaps.iter().find(|g| g.new_start == 13).unwrap();
        assert_eq!(remaining_mid.new_end, 13);
        assert!(remaining_mid.enclosing_method.is_none());

        // Trailing EOF gap covers line 48.
        let trailing = after_click.gaps.last().unwrap();
        assert_eq!((trailing.new_start, trailing.new_end), (48, 48));
        assert!(trailing.has_above && !trailing.has_below);

        // Full-file mode shows every line with zero gaps.
        let full = build_expanded_diff(file, &full_text, &revealed, true);
        assert!(full.gaps.is_empty());
        assert!(full.rows.iter().all(|r| r.kind != RowKind::Gap));
        assert!(full.rows.iter().any(|r| r.new_line == Some(48)));
    }

    #[test]
    fn merge_ranges_combines_adjacent_and_overlapping_spans() {
        let merged = merge_ranges(&[
            LineRange { start: 10, end: 15 },
            LineRange { start: 16, end: 20 },
            LineRange { start: 2, end: 5 },
            LineRange { start: 4, end: 8 },
        ]);
        assert_eq!(merged, vec![LineRange { start: 2, end: 8 }, LineRange { start: 10, end: 20 }]);
    }
}
