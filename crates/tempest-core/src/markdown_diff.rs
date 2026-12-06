//! A Markdown file's changes, for reading rendered: the new document cut
//! into blocks (paragraphs, headings, list items, code fences, tables),
//! each marked unchanged, added, removed or changed. A changed block that
//! is prose carries its word-level changes inline, as `<del>` and `<mark>`
//! tags the Markdown renderer draws as struck-through and highlighted text.

use std::time::{Duration, Instant};

use similar::{Algorithm, ChangeTag, DiffOp, TextDiff};

use crate::diff::{Row, RowKind};

/// Highlight behind removed words: translucent, so it reads on a light or a
/// dark background.
pub const REMOVED_HIGHLIGHT: &str = "#f8514955";
/// Highlight behind added words.
pub const ADDED_HIGHLIGHT: &str = "#2ea04366";

/// How long the word diff of one changed block may take before it settles
/// for a coarser answer.
const WORD_DIFF_TIMEOUT: Duration = Duration::from_millis(100);

/// Whether a file is Markdown, by its name.
pub fn is_markdown_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockChange {
    Unchanged,
    Added,
    Removed,
    /// Reworded: the block's text carries its removed and added words inline.
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffBlock {
    pub change: BlockChange,
    /// Markdown to render for this block on its own.
    pub markdown: String,
}

/// Both sides of a file from diff rows that cover all of it (a patch
/// expanded to the full file, or one that adds or deletes the whole file):
/// the original, then the modified text.
pub fn sides_from_rows(rows: &[Row]) -> (String, String) {
    let mut old = String::new();
    let mut new = String::new();
    for row in rows {
        match row.kind {
            RowKind::Context => {
                old.push_str(&row.text);
                old.push('\n');
                new.push_str(&row.text);
                new.push('\n');
            }
            RowKind::Removed => {
                old.push_str(&row.text);
                old.push('\n');
            }
            RowKind::Added => {
                new.push_str(&row.text);
                new.push('\n');
            }
            RowKind::Gap => {}
        }
    }
    (old, new)
}

/// The blocks of the modified document with what happened to each, and the
/// removed blocks where they stood.
pub fn diff_blocks(old: &str, new: &str) -> Vec<DiffBlock> {
    let old_blocks = split_blocks(old);
    let new_blocks = split_blocks(new);
    let ops = similar::capture_diff_slices(Algorithm::Myers, &old_blocks, &new_blocks);
    let mut out = Vec::with_capacity(new_blocks.len());
    let whole = |change, markdown: &String| DiffBlock { change, markdown: markdown.clone() };
    for op in ops {
        match op {
            DiffOp::Equal { new_index, len, .. } => {
                for block in &new_blocks[new_index..new_index + len] {
                    out.push(whole(BlockChange::Unchanged, block));
                }
            }
            DiffOp::Delete { old_index, old_len, .. } => {
                for block in &old_blocks[old_index..old_index + old_len] {
                    out.push(whole(BlockChange::Removed, block));
                }
            }
            DiffOp::Insert { new_index, new_len, .. } => {
                for block in &new_blocks[new_index..new_index + new_len] {
                    out.push(whole(BlockChange::Added, block));
                }
            }
            DiffOp::Replace { old_index, old_len, new_index, new_len } => {
                let olds = &old_blocks[old_index..old_index + old_len];
                let news = &new_blocks[new_index..new_index + new_len];
                pair_replaced(olds, news, &mut out);
            }
        }
    }
    out
}

/// Blocks that took the place of others: each old block that reads like the
/// new block at its place becomes one changed block, and the rest are
/// removed and added whole.
fn pair_replaced(olds: &[String], news: &[String], out: &mut Vec<DiffBlock>) {
    let (mut o, mut n) = (0, 0);
    while o < olds.len() && n < news.len() {
        if let Some(merged) = inline_changes(&olds[o], &news[n]) {
            out.push(DiffBlock { change: BlockChange::Changed, markdown: merged });
            o += 1;
            n += 1;
            continue;
        }
        // A block that matches the next one on the other side was inserted
        // or removed here; otherwise both were rewritten past recognition.
        if n + 1 < news.len() && similar_enough(&olds[o], &news[n + 1]) {
            out.push(DiffBlock { change: BlockChange::Added, markdown: news[n].clone() });
            n += 1;
        } else if o + 1 < olds.len() && similar_enough(&olds[o + 1], &news[n]) {
            out.push(DiffBlock { change: BlockChange::Removed, markdown: olds[o].clone() });
            o += 1;
        } else {
            out.push(DiffBlock { change: BlockChange::Removed, markdown: olds[o].clone() });
            out.push(DiffBlock { change: BlockChange::Added, markdown: news[n].clone() });
            o += 1;
            n += 1;
        }
    }
    for block in &olds[o..] {
        out.push(DiffBlock { change: BlockChange::Removed, markdown: block.clone() });
    }
    for block in &news[n..] {
        out.push(DiffBlock { change: BlockChange::Added, markdown: block.clone() });
    }
}

fn word_diff<'a>(old: &'a str, new: &'a str) -> TextDiff<'a, 'a, 'a, str> {
    TextDiff::configure().timeout(WORD_DIFF_TIMEOUT).diff_words(old, new)
}

fn similar_enough(old: &str, new: &str) -> bool {
    kind_of(old) == kind_of(new) && word_diff(old, new).ratio() >= 0.5
}

/// What a block is, by its first line.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Heading(usize),
    /// A list item and its marker (`-`, `*`, `1.`).
    ListItem(String),
    Quote,
    Fence,
    Table,
    Html,
    Paragraph,
}

fn kind_of(block: &str) -> Kind {
    let first = block.lines().next().unwrap_or_default();
    let trimmed = first.trim_start();
    if let Some(level) = atx_level(first) {
        return Kind::Heading(level);
    }
    if fence_open(first).is_some() {
        return Kind::Fence;
    }
    if let Some(marker) = list_marker(first) {
        return Kind::ListItem(marker.to_owned());
    }
    if trimmed.starts_with('>') {
        return Kind::Quote;
    }
    if trimmed.starts_with('|') {
        return Kind::Table;
    }
    if trimmed.starts_with('<') {
        return Kind::Html;
    }
    if block.lines().any(|line| line.trim_start().starts_with('|')) {
        // A table without leading pipes still has its delimiter row.
        if block.lines().nth(1).is_some_and(is_table_delimiter) {
            return Kind::Table;
        }
    }
    Kind::Paragraph
}

fn is_table_delimiter(line: &str) -> bool {
    let line = line.trim();
    line.contains('-')
        && line.contains('|')
        && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

/// The old and new block as one, its removed words struck through and its
/// added words highlighted, if that can be said in Markdown without
/// changing what the block is: both must be prose of the same kind, and no
/// changed word may carry Markdown syntax of its own.
fn inline_changes(old: &str, new: &str) -> Option<String> {
    let kind = kind_of(new);
    if kind != kind_of(old)
        || !matches!(kind, Kind::Heading(_) | Kind::ListItem(_) | Kind::Quote | Kind::Paragraph)
    {
        return None;
    }
    let old_tokens = tokens(old);
    let new_tokens = tokens(new);
    let deadline = Instant::now() + WORD_DIFF_TIMEOUT;
    let ops = similar::capture_diff_slices_deadline(
        Algorithm::Myers,
        &old_tokens,
        &new_tokens,
        Some(deadline),
    );
    if similar::get_diff_ratio(&ops, old_tokens.len(), new_tokens.len()) < 0.5 {
        return None;
    }
    let mut out = String::with_capacity(new.len() + 64);
    let mut removed = String::new();
    let mut added = String::new();
    for op in &ops {
        for change in op.iter_changes(&old_tokens, &new_tokens) {
            match change.tag() {
                ChangeTag::Equal => {
                    flush(&mut out, &mut removed, &mut added)?;
                    out.push_str(change.value());
                }
                ChangeTag::Delete => removed.push_str(change.value()),
                ChangeTag::Insert => added.push_str(change.value()),
            }
        }
    }
    flush(&mut out, &mut removed, &mut added)?;
    Some(out)
}

/// Write out a run of removed and added words. `None` when the run cannot
/// be marked safely.
fn flush(out: &mut String, removed: &mut String, added: &mut String) -> Option<()> {
    let removed_run = std::mem::take(removed);
    let added_run = std::mem::take(added);
    let (removed_lead, removed_core, removed_trail) = split_space(&removed_run);
    let (added_lead, added_core, added_trail) = split_space(&added_run);
    if !removed_core.is_empty() {
        out.push_str(removed_lead);
        if !safe_run(out, removed_core) {
            return None;
        }
        out.push_str("<del><mark color=\"");
        out.push_str(REMOVED_HIGHLIGHT);
        out.push_str("\">");
        out.push_str(removed_core);
        out.push_str("</mark></del>");
        if added_core.is_empty() {
            out.push_str(removed_trail);
        } else if removed_trail.is_empty() && added_lead.is_empty() {
            out.push(' ');
        } else {
            out.push_str(if removed_trail.is_empty() { added_lead } else { removed_trail });
        }
    } else if !removed_run.is_empty() && added_core.is_empty() {
        // Only space went: keep the words apart.
        out.push_str(if removed_run.contains('\n') { "\n" } else { " " });
    }
    if !added_core.is_empty() {
        if removed_core.is_empty() {
            out.push_str(added_lead);
        }
        if !safe_run(out, added_core) {
            return None;
        }
        out.push_str("<mark color=\"");
        out.push_str(ADDED_HIGHLIGHT);
        out.push_str("\">");
        out.push_str(added_core);
        out.push_str("</mark>");
        out.push_str(added_trail);
    } else if removed_core.is_empty() && !added_run.is_empty() {
        out.push_str(&added_run);
    }
    Some(())
}

/// Words, runs of space, and each other character on its own, so that a
/// word's punctuation is not counted as part of it.
fn tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut previous: Option<char> = None;
    for (index, c) in text.char_indices() {
        let joins = previous.is_some_and(|p| {
            (p.is_alphanumeric() && c.is_alphanumeric()) || (p.is_whitespace() && c.is_whitespace())
        });
        if previous.is_some() && !joins {
            out.push(&text[start..index]);
            start = index;
        }
        previous = Some(c);
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn split_space(text: &str) -> (&str, &str, &str) {
    let core_start = text.len() - text.trim_start().len();
    let core_end = text.trim_end().len().max(core_start);
    (&text[..core_start], &text[core_start..core_end], &text[core_end..])
}

/// Whether `run` can be wrapped in tags where it falls, right after `out`:
/// it has no Markdown syntax of its own, and nothing in it starts a line
/// that would read as the start of a new block.
fn safe_run(out: &str, run: &str) -> bool {
    const SYNTAX: &[char] = &['*', '_', '`', '[', ']', '<', '>', '|', '#', '~', '\\', '!'];
    if run.contains(SYNTAX) {
        return false;
    }
    // Inside a code span, a link's address, an autolink or a bare address,
    // tags would be read as text or cut the link short.
    let line_start = out.rfind("\n\n").map_or(0, |i| i + 2);
    let block = &out[line_start..];
    let in_code = block.matches('`').count() % 2 == 1;
    let in_address = block.rfind("](").is_some_and(|open| !block[open..].contains(')'));
    let in_angle = block.rfind('<').is_some_and(|open| !block[open..].contains('>'));
    let word = out.rsplit(char::is_whitespace).next().unwrap_or_default();
    if in_code || in_address || in_angle || word.contains("://") || word.ends_with(']') {
        return false;
    }
    if run.contains('(') && out.ends_with(']') {
        return false;
    }
    let at_line_start = out.rsplit('\n').next().is_none_or(|line| line.trim().is_empty());
    let mut lines = run.split('\n');
    if let Some(first) = lines.next()
        && at_line_start
        && starts_block(first)
    {
        return false;
    }
    lines.all(|line| !starts_block(line))
}

/// Whether a line, found inside a paragraph, would begin a block of its own.
fn starts_block(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with(['-', '+', '=', '>', '#', '*'])
        || list_marker(line).is_some()
        || trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// The level of an ATX heading line (`## Title`).
fn atx_level(line: &str) -> Option<usize> {
    let trimmed = line.strip_prefix("   ").or(line.strip_prefix("  ")).or(line.strip_prefix(' '));
    let trimmed = trimmed.unwrap_or(line);
    let level = trimmed.chars().take_while(|&c| c == '#').count();
    let rest = &trimmed[level..];
    ((1..=6).contains(&level) && (rest.is_empty() || rest.starts_with([' ', '\t'])))
        .then_some(level)
}

/// The marker of a list item line (`- `, `* `, `+ `, `1. `, `2) `) when it
/// is not indented under another item.
fn list_marker(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 1 {
        return None;
    }
    let rest = &line[indent..];
    let marker_len = if rest.starts_with(['-', '*', '+']) {
        1
    } else {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 || digits > 9 || !rest[digits..].starts_with(['.', ')']) {
            return None;
        }
        digits + 1
    };
    let after = &rest[marker_len..];
    if !(after.is_empty() || after.starts_with([' ', '\t'])) {
        return None;
    }
    // `---` and `***` are thematic breaks, not items.
    if marker_len == 1 && rest.trim().chars().all(|c| c == '-' || c == '*' || c == ' ') {
        let marks = rest.chars().filter(|c| !c.is_whitespace()).count();
        if marks >= 3 {
            return None;
        }
    }
    Some(&rest[..marker_len])
}

/// The fence character and length of a line opening a code fence.
fn fence_open(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let fence = trimmed.chars().next().filter(|&c| c == '`' || c == '~')?;
    let len = trimmed.chars().take_while(|&c| c == fence).count();
    (len >= 3 && !(fence == '`' && trimmed[len..].contains('`'))).then_some((fence, len))
}

fn fence_closes(line: &str, (fence, len): (char, usize)) -> bool {
    let trimmed = line.trim();
    trimmed.chars().take_while(|&c| c == fence).count() >= len
        && trimmed.chars().all(|c| c == fence)
}

/// Cut a Markdown document into blocks that each render on their own:
/// headings, list items (with what is indented under them), code fences,
/// and the paragraphs, tables and quotes between blank lines.
pub(crate) fn split_blocks(text: &str) -> Vec<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    // Whether the block being built is a list item, which takes indented
    // lines after a blank one.
    let mut current_is_item = false;
    let mut fence: Option<(char, usize)> = None;
    let mut blank_before = false;

    fn flush(blocks: &mut Vec<String>, current: &mut Vec<&str>) {
        if !current.is_empty() {
            blocks.push(current.join("\n"));
            current.clear();
        }
    }

    for line in text.lines() {
        if let Some(open) = fence {
            current.push(line);
            if fence_closes(line, open) {
                fence = None;
                if !current_is_item {
                    flush(&mut blocks, &mut current);
                }
            }
            continue;
        }
        if line.trim().is_empty() {
            blank_before = !current.is_empty() || blank_before;
            continue;
        }
        let indented = line.starts_with("  ") || line.starts_with('\t');
        if blank_before {
            blank_before = false;
            if current_is_item && indented && !current.is_empty() {
                current.push("");
            } else {
                flush(&mut blocks, &mut current);
                current_is_item = false;
            }
        }
        if atx_level(line).is_some() {
            flush(&mut blocks, &mut current);
            blocks.push(line.to_owned());
            current_is_item = false;
            continue;
        }
        if list_marker(line).is_some() {
            flush(&mut blocks, &mut current);
            current_is_item = true;
        } else if let Some(open) = fence_open(line) {
            if !(current_is_item && indented) {
                flush(&mut blocks, &mut current);
                current_is_item = false;
            }
            fence = Some(open);
        }
        current.push(line);
    }
    flush(&mut blocks, &mut current);
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(blocks: &[DiffBlock]) -> Vec<BlockChange> {
        blocks.iter().map(|block| block.change).collect()
    }

    #[test]
    fn markdown_paths_by_extension() {
        assert!(is_markdown_path("README.md"));
        assert!(is_markdown_path("docs/Guide.MARKDOWN"));
        assert!(is_markdown_path("a/b.mdx"));
        assert!(!is_markdown_path("src/main.rs"));
        assert!(!is_markdown_path("md"));
        assert!(!is_markdown_path("dir.md/file"));
    }

    #[test]
    fn splits_headings_paragraphs_items_and_fences() {
        let text = "# Title\nIntro line one\nline two\n\n- one\n- two\n  more of two\n\n  \
                    still two\n\n```rust\nfn a() {}\n\nfn b() {}\n```\nAfter\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        assert_eq!(
            split_blocks(text),
            [
                "# Title",
                "Intro line one\nline two",
                "- one",
                "- two\n  more of two\n\n  still two",
                "```rust\nfn a() {}\n\nfn b() {}\n```",
                "After",
                "| a | b |\n|---|---|\n| 1 | 2 |",
            ]
        );
    }

    #[test]
    fn thematic_break_is_not_an_item() {
        assert_eq!(list_marker("---"), None);
        assert_eq!(list_marker("* * *"), None);
        assert_eq!(list_marker("- item"), Some("-"));
        assert_eq!(list_marker("12. item"), Some("12."));
        assert_eq!(list_marker("    - nested"), None);
    }

    #[test]
    fn unchanged_added_and_removed_blocks() {
        let old = "# Title\n\nKeep me.\n\nDrop me entirely, nothing alike.\n";
        let new = "# Title\n\nKeep me.\n\nBrand new paragraph.\n\n- and a list\n";
        let blocks = diff_blocks(old, new);
        assert_eq!(
            changes(&blocks),
            [
                BlockChange::Unchanged,
                BlockChange::Unchanged,
                BlockChange::Removed,
                BlockChange::Added,
                BlockChange::Added,
            ]
        );
        assert_eq!(blocks[2].markdown, "Drop me entirely, nothing alike.");
    }

    #[test]
    fn reworded_paragraph_marks_words_inline() {
        let old = "The quick brown fox jumps over the dog.\n";
        let new = "The quick red fox jumps over the lazy dog.\n";
        let blocks = diff_blocks(old, new);
        assert_eq!(changes(&blocks), [BlockChange::Changed]);
        assert_eq!(
            blocks[0].markdown,
            format!(
                "The quick <del><mark color=\"{REMOVED_HIGHLIGHT}\">brown</mark></del> \
                 <mark color=\"{ADDED_HIGHLIGHT}\">red</mark> fox jumps over the \
                 <mark color=\"{ADDED_HIGHLIGHT}\">lazy</mark> dog."
            )
        );
    }

    #[test]
    fn punctuation_stays_apart_from_words() {
        assert_eq!(tokens("over HTTP. (it)"), ["over", " ", "HTTP", ".", " ", "(", "it", ")"]);
        let blocks = diff_blocks("Served over HTTP.\n", "Served over HTTP and gRPC.\n");
        assert_eq!(
            blocks[0].markdown,
            format!("Served over HTTP <mark color=\"{ADDED_HIGHLIGHT}\">and gRPC</mark>.")
        );
        // Parentheses in prose are fine to mark.
        let blocks = diff_blocks("2. Run the build.\n", "2. Run the build (needs Go).\n");
        assert_eq!(blocks[0].change, BlockChange::Changed, "{blocks:?}");
    }

    #[test]
    fn words_inside_code_and_addresses_are_not_wrapped() {
        assert_eq!(
            changes(&diff_blocks("Run `make build` now.\n", "Run `make test` now.\n")),
            [BlockChange::Removed, BlockChange::Added]
        );
        assert_eq!(
            changes(&diff_blocks(
                "See <https://a.example/one> here.\n",
                "See <https://a.example/two> here.\n"
            )),
            [BlockChange::Removed, BlockChange::Added]
        );
        assert_eq!(
            changes(&diff_blocks(
                "See https://a.example/one here.\n",
                "See https://a.example/two here.\n"
            )),
            [BlockChange::Removed, BlockChange::Added]
        );
    }

    #[test]
    fn reworded_list_item_keeps_its_marker() {
        let blocks = diff_blocks("- add the tests first\n", "- add the unit tests first\n");
        assert_eq!(changes(&blocks), [BlockChange::Changed]);
        assert!(blocks[0].markdown.starts_with("- add the <mark"), "{}", blocks[0].markdown);
    }

    #[test]
    fn changed_syntax_falls_back_to_whole_blocks() {
        // A link's address changed: wrapping it would break the link.
        let old = "See [the docs](https://a.example/one) for more.\n";
        let new = "See [the docs](https://a.example/two) for more.\n";
        assert_eq!(changes(&diff_blocks(old, new)), [BlockChange::Removed, BlockChange::Added]);
        // A heading changed level.
        assert_eq!(
            changes(&diff_blocks("## Setup steps\n", "### Setup steps\n")),
            [BlockChange::Removed, BlockChange::Added]
        );
        // Code is never marked inside.
        assert_eq!(
            changes(&diff_blocks("```\nlet a = 1;\n```\n", "```\nlet a = 2;\n```\n")),
            [BlockChange::Removed, BlockChange::Added]
        );
    }

    #[test]
    fn a_run_that_would_start_a_block_is_not_wrapped() {
        // At the start of a line, a tag would leave "- note" reading as an item.
        assert!(!safe_run("First line\n", "- note"));
        assert!(!safe_run("First line\n", "2. note"));
        assert!(!safe_run("First ", "words\n# heading"));
        assert!(safe_run("First line\n", "note"));
        assert!(safe_run("First ", "- note"));
        assert!(!safe_run("", "*stars*"));
    }

    #[test]
    fn inserted_paragraph_between_changed_ones_pairs_by_likeness() {
        let old = "Alpha paragraph text here.\n\nOmega paragraph text here.\n";
        let new =
            "Alpha paragraph text there.\n\nSomething inserted.\n\nOmega paragraph text here.\n";
        assert_eq!(
            changes(&diff_blocks(old, new)),
            [BlockChange::Changed, BlockChange::Added, BlockChange::Unchanged]
        );
    }

    #[test]
    fn sides_from_full_rows() {
        let rows = crate::diff::unified("a\nb\nc\n", "a\nB\nc\nd\n", 1000);
        assert_eq!(sides_from_rows(&rows), ("a\nb\nc\n".to_owned(), "a\nB\nc\nd\n".to_owned()));
    }
}
