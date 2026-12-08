//! Recognizing, linkifying, and resolving file links and file paths in agent
//! chats (terminals, Chat History, AI Context, Claude Cloud, and PR Review).
//!
//! Parsing and linkification are pure string/character operations with no
//! filesystem I/O so they can run during hover or Markdown preparation;
//! [`resolve_local_file`] performs filesystem checks and must only be called on
//! a background executor.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use comrak::nodes::{AstNode, NodeValue};
use comrak::{Arena, Options, parse_document};

use crate::config::home_dir;
use crate::files;
use crate::pr::checks::safe_http_url;

/// Maximum byte length of a single file path candidate we will inspect.
const MAX_PATH_BYTES: usize = 1024;

/// A parsed reference to a file and an optional 1-based line number.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileRef {
    pub path: String,
    pub line: Option<u32>,
    /// Non-local `file://<host>/...` authority when specified in a `file://` URI.
    pub host: Option<String>,
}

impl FileRef {
    pub fn new(path: impl Into<String>, line: Option<u32>) -> Self {
        Self { path: path.into(), line: line.filter(|n| *n > 0), host: None }
    }

    pub fn with_host(host: impl Into<String>, path: impl Into<String>, line: Option<u32>) -> Self {
        let host_str = host.into();
        let trimmed = host_str.trim();
        let normalized_host = if trimmed.is_empty() || is_loopback_host(trimmed) {
            None
        } else {
            Some(trimmed.to_owned())
        };
        Self { path: path.into(), line: line.filter(|n| *n > 0), host: normalized_host }
    }
}

/// A clickable target found in terminal output, OSC 8 hyperlinks, or chat text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatLink {
    /// Safe `http://` or `https://` web URL.
    Web(String),
    /// A file link or file path.
    File(FileRef),
}

/// Outcome of resolving a [`FileRef`] against local or remote directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedFile {
    /// Found an existing regular file at this absolute path.
    Found(String),
    /// The target path exists, but it is a directory rather than a file.
    Directory(String),
    /// A bare filename matched more than one file in the worktree.
    Ambiguous { name: String, count: usize },
    /// No matching file was found on disk.
    NotFound(String),
    /// Probing failed (e.g. disconnected SSH host, timeout, or unconnected URI host).
    Error(String),
}

/// Classify an OSC 8 hyperlink URI into a web URL or a file reference.
pub fn classify_osc8(uri: &str) -> Option<ChatLink> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || has_control_chars(trimmed) {
        return None;
    }
    if let Some(web) = safe_http_url(trimmed) {
        return Some(ChatLink::Web(web.to_owned()));
    }
    if let Some(file) = parse_file_scheme_uri(trimmed) {
        return Some(ChatLink::File(file));
    }
    if has_non_file_uri_scheme(trimmed) {
        return None;
    }
    parse_explicit_file_target(trimmed).map(ChatLink::File)
}

/// Classify a Markdown `[label](dest)` link destination into a web URL or a
/// file reference. Pure intra-document anchors (`#heading`) and unsafe schemes
/// (`javascript:`, `mailto:`, `data:`, etc.) return `None`.
pub fn parse_markdown_link(dest: &str) -> Option<ChatLink> {
    let trimmed = dest.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || has_control_chars(trimmed) {
        return None;
    }
    if let Some(web) = safe_http_url(trimmed) {
        return Some(ChatLink::Web(web.to_owned()));
    }
    if let Some(file) = parse_file_scheme_uri(trimmed) {
        return Some(ChatLink::File(file));
    }
    if has_non_file_uri_scheme(trimmed) {
        return None;
    }
    parse_explicit_file_target(trimmed).map(ChatLink::File)
}

/// Find the clickable link or file path covering character position `index` in
/// a terminal's unwrapped logical line `chars`, returning the character range
/// to underline and the resolved [`ChatLink`].
pub fn classify_terminal_line(chars: &[char], index: usize) -> Option<(Range<usize>, ChatLink)> {
    if index >= chars.len() {
        return None;
    }
    // Build UTF-8 string and map byte offsets back to char indices only when
    // needed; terminal logical lines are typically 80-300 chars.
    let mut line = String::with_capacity(chars.len());
    let mut byte_of_char = Vec::with_capacity(chars.len() + 1);
    for &c in chars {
        byte_of_char.push(line.len());
        line.push(c);
    }
    byte_of_char.push(line.len());
    let clicked_byte = byte_of_char[index];
    let clicked_end = byte_of_char[index + 1];

    for (byte_range, link) in find_line_links(&line) {
        if clicked_byte >= byte_range.start && clicked_end <= byte_range.end {
            let start_char = byte_of_char.partition_point(|&b| b < byte_range.start);
            let end_char = byte_of_char.partition_point(|&b| b < byte_range.end);
            if start_char < end_char {
                return Some((start_char..end_char, link));
            }
        }
    }
    None
}

/// Find all non-overlapping clickable web URLs, `file://` links, and file paths
/// in plain text `text`, returning UTF-8 byte ranges in `text`.
pub fn find_text_links(text: &str) -> Vec<(Range<usize>, ChatLink)> {
    let mut all = Vec::new();
    let mut line_offset = 0usize;
    for raw_line in text.split('\n') {
        let clean_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        for (range, link) in find_line_links(clean_line) {
            all.push(((line_offset + range.start)..(line_offset + range.end), link));
        }
        line_offset += raw_line.len() + 1;
    }
    all
}

/// Auto-linkify inline-code file paths (`` `crates/foo.rs:42` ``) and plain
/// prose file paths (`crates/foo.rs:42`, `file:///...`) in Markdown so
/// `TextView` renders them as clickable links without altering fenced code
/// blocks, existing links, images, or HTML, and without changing the rendered
/// visible text (so search highlights and copy-paste stay exact).
pub fn linkify_markdown(markdown: &str) -> String {
    if markdown.is_empty() {
        return String::new();
    }
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;

    let arena = Arena::new();
    let root = parse_document(&arena, markdown, &options);
    let line_starts = compute_line_starts(markdown);

    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    collect_markdown_edits(root, markdown, &line_starts, false, &mut edits);
    if edits.is_empty() {
        return markdown.to_owned();
    }

    edits.sort_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(markdown.len() + edits.len() * 32);
    let mut cursor = 0usize;
    for (range, replacement) in edits {
        if range.start < cursor || range.end > markdown.len() || range.start >= range.end {
            continue;
        }
        if !markdown.is_char_boundary(range.start) || !markdown.is_char_boundary(range.end) {
            continue;
        }
        out.push_str(&markdown[cursor..range.start]);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(&markdown[cursor..]);
    out
}

/// Encode a [`FileRef`] as a safe CommonMark link destination `(dest)`.
pub fn encode_markdown_file_dest(file: &FileRef) -> String {
    let mut out = String::with_capacity(file.path.len() + 24);
    if let Some(host) = file.host.as_deref() {
        out.push_str("file://");
        for ch in host.chars() {
            if ch.is_control()
                || matches!(
                    ch,
                    ' ' | '\t'
                        | '('
                        | ')'
                        | '<'
                        | '>'
                        | '"'
                        | '\''
                        | '\\'
                        | '['
                        | ']'
                        | '#'
                        | '?'
                        | '%'
                        | '/'
                )
            {
                for b in ch.to_string().bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            } else {
                out.push(ch);
            }
        }
    }
    for ch in file.path.chars() {
        if ch.is_control()
            || matches!(
                ch,
                ' ' | '\t'
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | '"'
                    | '\''
                    | '\\'
                    | '['
                    | ']'
                    | '#'
                    | '?'
                    | '%'
            )
        {
            for b in ch.to_string().bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(ch);
        }
    }
    if let Some(line) = file.line {
        out.push_str(&format!("#L{line}"));
    }
    out
}

/// Resolve a [`FileRef`] against local directories (`search_roots`, ordered
/// highest-priority first, e.g. `[shell_cwd, worktree_root]`).
///
/// Must be called off the main thread because it queries the filesystem and
/// (for bare filenames not at a root) scans `files::find_files_by_basename`.
pub fn resolve_local_file(
    file: &FileRef,
    search_roots: &[String],
    allow_sandbox_strip: bool,
) -> ResolvedFile {
    resolve_local_file_with_mounts(file, search_roots, allow_sandbox_strip, &[])
}

/// Same as [`resolve_local_file`], additionally stripping any caller-known
/// remote container mount prefixes (`extra_mounts`, e.g. a Managed Agents
/// repository `mount_path`) when `allow_sandbox_strip` is enabled.
pub fn resolve_local_file_with_mounts(
    file: &FileRef,
    search_roots: &[String],
    allow_sandbox_strip: bool,
    extra_mounts: &[String],
) -> ResolvedFile {
    if let Some(host) = file.host.as_deref()
        && !is_local_hostname(host)
    {
        return ResolvedFile::Error(format!(
            "Cannot open “{}”: file URI refers to remote host “{host}”.",
            file.path
        ));
    }
    let raw = file.path.trim();
    if raw.is_empty() || has_control_chars(raw) {
        return ResolvedFile::NotFound(file.path.clone());
    }

    let expanded = expand_tilde(raw);
    let mut saw_directory: Option<PathBuf> = None;

    // Probe the filesystem BEFORE collapsing `..` components so directory
    // symlinks (such as `docs/../notes.md` when `docs` is a symlink) traverse
    // the real symlink target rather than collapsing `docs/..` lexically.
    let mut check_path = |candidate: PathBuf| -> Option<String> {
        let has_parent_dir = candidate.components().any(|c| matches!(c, Component::ParentDir));
        let cleaned = strip_curdir_components(&candidate);
        if is_device_path(&cleaned.to_string_lossy()) {
            return None;
        }
        match std::fs::metadata(&cleaned) {
            Ok(meta) if meta.is_file() => {
                let canon = std::fs::canonicalize(&cleaned).ok();
                if let Some(ref c) = canon
                    && is_device_path(&c.to_string_lossy())
                {
                    return None;
                }
                if has_parent_dir {
                    Some(canon.unwrap_or(cleaned).to_string_lossy().into_owned())
                } else {
                    Some(cleaned.to_string_lossy().into_owned())
                }
            }
            Ok(meta) if meta.is_dir() => {
                if saw_directory.is_none() {
                    let dir = if has_parent_dir {
                        std::fs::canonicalize(&cleaned).unwrap_or(cleaned)
                    } else {
                        cleaned
                    };
                    saw_directory = Some(dir);
                }
                None
            }
            _ => None,
        }
    };

    if Path::new(&expanded).is_absolute() {
        if let Some(found) = check_path(expanded.clone()) {
            return ResolvedFile::Found(found);
        }
        // Cloud / Managed Agent sessions mount repositories at `/workspace/repo`,
        // `/workspace/...`, `/repo/...`, or a custom `mount_path`.
        if allow_sandbox_strip {
            let expanded_str = expanded.to_string_lossy();
            for rel in strip_sandbox_mount_candidates(&expanded_str, extra_mounts) {
                for root in search_roots {
                    if root.is_empty() || crate::hosts::is_host_path(root) {
                        continue;
                    }
                    if let Some(found) = check_path(Path::new(root).join(&rel)) {
                        return ResolvedFile::Found(found);
                    }
                }
            }
        }
        if let Some(dir) = saw_directory {
            return ResolvedFile::Directory(dir.to_string_lossy().into_owned());
        }
        return ResolvedFile::NotFound(file.path.clone());
    }

    // Relative path: try each search root directly, then without leading `a/` or `b/`
    // (git diff headers).
    let local_roots: Vec<&str> = search_roots
        .iter()
        .map(String::as_str)
        .filter(|r| !r.is_empty() && !crate::hosts::is_host_path(r))
        .collect();

    for root in &local_roots {
        if let Some(found) = check_path(Path::new(root).join(&expanded)) {
            return ResolvedFile::Found(found);
        }
    }

    if let Some(stripped) = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/"))
        && !stripped.is_empty()
    {
        for root in &local_roots {
            if let Some(found) = check_path(Path::new(root).join(stripped)) {
                return ResolvedFile::Found(found);
            }
        }
    }

    if let Some(dir) = saw_directory {
        return ResolvedFile::Directory(dir.to_string_lossy().into_owned());
    }

    // Bare filename (single segment, no `/`): search each root across the full
    // worktree (not capped at `MAX_FILES`) for a unique file with that basename.
    if !raw.contains('/') && raw != "." && raw != ".." {
        let mut seen_roots = Vec::new();
        for root in &local_roots {
            if seen_roots.contains(root) {
                continue;
            }
            seen_roots.push(*root);
            let root_path = Path::new(root);
            let Some(matches) = files::find_files_by_basename(root_path, raw) else {
                continue;
            };
            if matches.len() == 1 {
                let candidate = strip_curdir_components(&root_path.join(&matches[0]));
                if std::fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
                    return ResolvedFile::Found(candidate.to_string_lossy().into_owned());
                }
            } else if matches.len() > 1 {
                return ResolvedFile::Ambiguous { name: raw.to_owned(), count: matches.len() };
            }
        }
    }

    ResolvedFile::NotFound(file.path.clone())
}

/// Candidate remote absolute paths to probe on an SSH host for `file` given an
/// optional `remote_cwd` and `remote_worktree`. Preserves `..` segments so the
/// remote kernel resolves directory symlinks accurately before `pwd -P`.
pub fn remote_candidate_paths(
    file: &FileRef,
    remote_cwd: Option<&str>,
    remote_worktree: &str,
) -> Vec<String> {
    let raw = file.path.trim();
    if raw.is_empty() || has_control_chars(raw) {
        return Vec::new();
    }
    // Strip `ssh://<machine>` if the link was already written as a host path.
    let raw = match crate::hosts::parse_host_path(raw) {
        Some((_, remote_path)) => remote_path,
        None => raw,
    };
    let mut out = Vec::new();
    let mut push_unique = |p: String| {
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };

    if raw.starts_with('/') {
        push_unique(clean_posix_curdir(raw));
        return out;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        push_unique(format!("~/{}", clean_posix_curdir(rest)));
        return out;
    }

    if let Some(cwd) = remote_cwd.filter(|c| !c.is_empty()) {
        push_unique(clean_posix_curdir(&crate::hosts::join_remote_path(cwd, raw)));
    }
    if !remote_worktree.is_empty() {
        push_unique(clean_posix_curdir(&crate::hosts::join_remote_path(remote_worktree, raw)));
        if let Some(stripped) = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/"))
            && !stripped.is_empty()
        {
            push_unique(clean_posix_curdir(&crate::hosts::join_remote_path(
                remote_worktree,
                stripped,
            )));
        }
    }
    out
}

// ---- Internal Markdown AST Linkifier ----------------------------------------

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn sourcepos_to_range(
    text: &str,
    line_starts: &[usize],
    sp: comrak::nodes::Sourcepos,
) -> Option<Range<usize>> {
    if sp.start.line == 0 || sp.end.line == 0 || sp.start.column == 0 || sp.end.column == 0 {
        return None;
    }
    let start_line = *line_starts.get(sp.start.line - 1)?;
    let end_line = *line_starts.get(sp.end.line - 1)?;
    let start = start_line.checked_add(sp.start.column - 1)?;
    let end = end_line.checked_add(sp.end.column)?;
    (start < end && end <= text.len() && text.is_char_boundary(start) && text.is_char_boundary(end))
        .then_some(start..end)
}

fn collect_markdown_edits<'a>(
    node: &'a AstNode<'a>,
    markdown: &str,
    line_starts: &[usize],
    in_table: bool,
    edits: &mut Vec<(Range<usize>, String)>,
) {
    let (is_skip, is_table) = {
        let data = node.data.borrow();
        let skip = matches!(
            data.value,
            NodeValue::Link(_)
                | NodeValue::Image(_)
                | NodeValue::CodeBlock(_)
                | NodeValue::HtmlBlock(_)
                | NodeValue::HtmlInline(_)
                | NodeValue::Math(_)
        );
        let table = in_table || matches!(data.value, NodeValue::Table(_));
        (skip, table)
    };
    if is_skip {
        return;
    }

    let mut child_opt = node.first_child();
    while let Some(child) = child_opt {
        let next_sibling = child.next_sibling();
        let handled = try_linkify_child(child, markdown, line_starts, is_table, edits);
        if let Some(consumed_next) = handled {
            if consumed_next {
                child_opt = next_sibling.and_then(|n| n.next_sibling());
                continue;
            }
        } else {
            collect_markdown_edits(child, markdown, line_starts, is_table, edits);
        }
        child_opt = next_sibling;
    }
}

/// Attempt to linkify an inline `Code` or `Text` AST node.
/// Returns `Some(true)` if `child` AND an entire immediately-following `Text`
/// sibling were consumed, `Some(false)` if `child` (and optionally a prefix of
/// the next `Text` sibling) was handled, or `None` to recurse into children.
fn try_linkify_child<'a>(
    child: &'a AstNode<'a>,
    markdown: &str,
    line_starts: &[usize],
    in_table: bool,
    edits: &mut Vec<(Range<usize>, String)>,
) -> Option<bool> {
    let (sp, code_lit, text_lit) = {
        let data = child.data.borrow();
        match &data.value {
            NodeValue::Code(code) => (data.sourcepos, Some(code.literal.clone()), None),
            NodeValue::Text(text) => (data.sourcepos, None, Some(text.to_string())),
            _ => return None,
        }
    };

    if let Some(literal) = code_lit {
        let range = locate_code_span(markdown, line_starts, sp, &literal)?;
        let raw_span = &markdown[range.clone()];
        if raw_span.contains('\n') || (in_table && raw_span.contains('|')) {
            return Some(false);
        }
        // Check if an immediately adjacent `:line` or `#L<line>` sits right
        // after the closing backtick in the next `Text` sibling (e.g. `` `src/a.rs`:42 ``).
        let mut full_end = range.end;
        let mut combined = literal.trim().to_owned();
        let mut consumed_whole_sibling = false;
        let mut sibling_prefix_bytes = 0usize;

        if let Some(next) = child.next_sibling() {
            let next_info = {
                let nd = next.data.borrow();
                match &nd.value {
                    NodeValue::Text(t) => sourcepos_to_range(markdown, line_starts, nd.sourcepos)
                        .filter(|nr| nr.start == range.end && &markdown[nr.clone()] == t.as_ref())
                        .map(|nr| (nr, t.to_string())),
                    _ => None,
                }
            };
            if let Some((next_range, next_text)) = next_info
                && let Some(suffix_len) = leading_location_suffix_bytes(&next_text)
            {
                combined.push_str(&next_text[..suffix_len]);
                full_end = range.end + suffix_len;
                sibling_prefix_bytes = suffix_len;
                consumed_whole_sibling = suffix_len == next_range.len();
            }
        }

        if let Some(link) = parse_inline_code_link(&combined) {
            let label = escape_markdown_link_label(&markdown[range.start..full_end]);
            let dest = match &link {
                ChatLink::Web(url) => url.clone(),
                ChatLink::File(file) => encode_markdown_file_dest(file),
            };
            edits.push((range.start..full_end, format!("[{label}]({dest})")));

            // If we only consumed a `:line` prefix of the next Text sibling,
            // linkify the remainder of that sibling right here and skip it!
            if sibling_prefix_bytes > 0
                && !consumed_whole_sibling
                && let Some(next) = child.next_sibling()
            {
                let nd = next.data.borrow();
                if let NodeValue::Text(t) = &nd.value
                    && let Some(nr) = sourcepos_to_range(markdown, line_starts, nd.sourcepos)
                    && nr.start == range.end
                    && &markdown[nr.clone()] == t.as_ref()
                {
                    let rem_start = nr.start + sibling_prefix_bytes;
                    linkify_plain_text_slice(markdown, rem_start..nr.end, in_table, edits);
                    return Some(true);
                }
            }
            return Some(consumed_whole_sibling);
        }
        return Some(false);
    }

    if let Some(text) = text_lit {
        if let Some(range) = locate_text_span(markdown, line_starts, sp, &text) {
            linkify_plain_text_slice(markdown, range, in_table, edits);
        }
        return Some(false);
    }

    None
}

fn locate_code_span(
    markdown: &str,
    line_starts: &[usize],
    sp: comrak::nodes::Sourcepos,
    literal: &str,
) -> Option<Range<usize>> {
    if let Some(r) = sourcepos_to_range(markdown, line_starts, sp)
        && is_matching_code_slice(&markdown[r.clone()], literal)
    {
        return Some(r);
    }
    // Fallback when leading tabs or blockquote markers shifted comrak's column:
    // search only on the reported line when the literal is unique on that line.
    if sp.start.line > 0
        && sp.start.line == sp.end.line
        && let Some(&line_start) = line_starts.get(sp.start.line - 1)
    {
        let line_end =
            line_starts.get(sp.start.line).map_or(markdown.len(), |n| n.saturating_sub(1));
        let line_slice = markdown.get(line_start..line_end)?;
        let needle = format!("`{literal}`");
        let first = line_slice.find(&needle)?;
        if line_slice[first + needle.len()..].find(&needle).is_none() {
            let s = line_start + first;
            return Some(s..(s + needle.len()));
        }
    }
    None
}

fn is_matching_code_slice(slice: &str, literal: &str) -> bool {
    let ticks = slice.bytes().take_while(|&b| b == b'`').count();
    if ticks == 0 || slice.len() < ticks * 2 {
        return false;
    }
    let tail_ticks = slice.bytes().rev().take_while(|&b| b == b'`').count();
    if tail_ticks != ticks {
        return false;
    }
    let inner = &slice[ticks..slice.len() - ticks];
    if inner == literal {
        return true;
    }
    // CommonMark strips one leading and one trailing space when both are present.
    inner.len() >= 2
        && inner.starts_with(' ')
        && inner.ends_with(' ')
        && &inner[1..inner.len() - 1] == literal
}

fn locate_text_span(
    markdown: &str,
    line_starts: &[usize],
    sp: comrak::nodes::Sourcepos,
    text: &str,
) -> Option<Range<usize>> {
    if let Some(r) = sourcepos_to_range(markdown, line_starts, sp)
        && &markdown[r.clone()] == text
    {
        return Some(r);
    }
    if sp.start.line > 0
        && sp.start.line == sp.end.line
        && let Some(&line_start) = line_starts.get(sp.start.line - 1)
    {
        let line_end =
            line_starts.get(sp.start.line).map_or(markdown.len(), |n| n.saturating_sub(1));
        let line_slice = markdown.get(line_start..line_end)?;
        let first = line_slice.find(text)?;
        if line_slice[first + text.len()..].find(text).is_none() {
            let s = line_start + first;
            return Some(s..(s + text.len()));
        }
    }
    None
}

fn linkify_plain_text_slice(
    markdown: &str,
    range: Range<usize>,
    in_table: bool,
    edits: &mut Vec<(Range<usize>, String)>,
) {
    let slice = &markdown[range.clone()];
    for (rel, link) in find_text_links(slice) {
        // Leave `http(s)://` autolinks to TextView's own GFM autolink parser if
        // desired, or linkify file links only so web autolinks don't change.
        let ChatLink::File(file) = link else {
            continue;
        };
        let raw_label = &slice[rel.clone()];
        if raw_label.contains('\n') || (in_table && raw_label.contains('|')) {
            continue;
        }
        let label = escape_markdown_link_label(raw_label);
        let dest = encode_markdown_file_dest(&file);
        edits.push((
            (range.start + rel.start)..(range.start + rel.end),
            format!("[{label}]({dest})"),
        ));
    }
}

fn escape_markdown_link_label(label: &str) -> String {
    if label.starts_with('`') && label.ends_with('`') {
        // Inside a valid backtick code span, `[` and `]` are already inert.
        return label.to_owned();
    }
    let mut out = String::with_capacity(label.len());
    for c in label.chars() {
        if matches!(c, '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// If `text` begins with an attached `:line[:col]` or `#L<line>[-L<end>]`
/// location suffix (followed by whitespace, punctuation, or end-of-string),
/// return the byte length of that suffix.
fn leading_location_suffix_bytes(text: &str) -> Option<usize> {
    if let Some(rest) = text.strip_prefix(':') {
        let len = scan_colon_line_prefix(rest)?;
        return Some(1 + len);
    }
    if let Some(rest) = text.strip_prefix("#L").or_else(|| text.strip_prefix("#l")) {
        let len = scan_hash_line_prefix(rest)?;
        return Some(2 + len);
    }
    None
}

fn scan_colon_line_prefix(s: &str) -> Option<usize> {
    let d1 = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if d1 == 0 || s[..d1].parse::<u32>().ok().filter(|&n| n > 0).is_none() {
        return None;
    }
    let mut pos = d1;
    let tail = &s[pos..];
    if let Some(after) = tail.strip_prefix(':').or_else(|| tail.strip_prefix('-')) {
        let is_colon = tail.starts_with(':');
        let d2 = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if d2 > 0 {
            pos += 1 + d2;
            // Support `:line:col-endcol` and `:line:col-endline:endcol`.
            if is_colon
                && let Some(after_dash) =
                    s[pos..].strip_prefix('-').or_else(|| s[pos..].strip_prefix('–'))
            {
                let dash_len = s[pos..].len() - after_dash.len();
                let d3 = after_dash.bytes().take_while(|b| b.is_ascii_digit()).count();
                if d3 > 0 {
                    pos += dash_len + d3;
                    if let Some(after_c2) = s[pos..].strip_prefix(':') {
                        let d4 = after_c2.bytes().take_while(|b| b.is_ascii_digit()).count();
                        if d4 > 0 {
                            pos += 1 + d4;
                        }
                    }
                }
            }
        }
    }
    let next = s[pos..].chars().next();
    if next.is_none_or(|c| c.is_whitespace() || ".,;:!?)".contains(c)) { Some(pos) } else { None }
}

fn scan_hash_line_prefix(s: &str) -> Option<usize> {
    let d1 = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if d1 == 0 || s[..d1].parse::<u32>().ok().filter(|&n| n > 0).is_none() {
        return None;
    }
    let mut pos = d1;
    let tail = &s[pos..];
    if let Some(after_c) = tail.strip_prefix('C').or_else(|| tail.strip_prefix('c')) {
        let dc = after_c.bytes().take_while(|b| b.is_ascii_digit()).count();
        if dc > 0 {
            pos += 1 + dc;
        }
    }
    let tail = &s[pos..];
    if let Some(after_dash) = tail.strip_prefix('-') {
        let after_l = after_dash
            .strip_prefix('L')
            .or_else(|| after_dash.strip_prefix('l'))
            .unwrap_or(after_dash);
        let l_len = after_dash.len() - after_l.len();
        let d2 = after_l.bytes().take_while(|b| b.is_ascii_digit()).count();
        if d2 > 0 {
            pos += 1 + l_len + d2;
            let tail2 = &s[pos..];
            if let Some(after_c2) = tail2.strip_prefix('C').or_else(|| tail2.strip_prefix('c')) {
                let dc2 = after_c2.bytes().take_while(|b| b.is_ascii_digit()).count();
                if dc2 > 0 {
                    pos += 1 + dc2;
                }
            }
        }
    }
    let next = s[pos..].chars().next();
    if next.is_none_or(|c| c.is_whitespace() || ".,;:!?)".contains(c)) { Some(pos) } else { None }
}

// ---- Line Scanner (Shared by Terminal, User Messages, and Markdown Prose) ---

fn find_line_links(line: &str) -> Vec<(Range<usize>, ChatLink)> {
    if line.is_empty() {
        return Vec::new();
    }
    let mut claimed: Vec<(Range<usize>, ChatLink)> = Vec::new();

    // 1. Inline Markdown links `[label](dest)` present literally on the line.
    scan_inline_markdown_links(line, &mut claimed);

    // 2. Backticked or quoted single-file references (allows spaces in filenames
    //    such as `` `docs/Design Notes.md:12` `` or `"docs/Design Notes.md":12`).
    scan_delimited_file_spans(line, &mut claimed);

    // 3. Whitespace / quote / angle-bracket delimited tokens.
    let is_delim = |c: char| c.is_whitespace() || c == '\0' || "<>\"'`".contains(c);
    let mut token_start: Option<usize> = None;
    for (idx, ch) in line.char_indices() {
        if is_delim(ch) {
            if let Some(start) = token_start.take() {
                scan_unquoted_token(line, start..idx, &mut claimed);
            }
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
    }
    if let Some(start) = token_start {
        scan_unquoted_token(line, start..line.len(), &mut claimed);
    }

    claimed.sort_by_key(|(r, _)| r.start);
    claimed
}

fn overlaps_any(range: &Range<usize>, existing: &[(Range<usize>, ChatLink)]) -> bool {
    existing.iter().any(|(r, _)| range.start < r.end && r.start < range.end)
}

fn scan_inline_markdown_links(line: &str, claimed: &mut Vec<(Range<usize>, ChatLink)>) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'[' || (i > 0 && bytes[i - 1] == b'!') {
            i += 1;
            continue;
        }
        // Find matching `]` directly followed by `(`.
        let mut depth = 0usize;
        let mut close_bracket = None;
        let mut j = i;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => j += 1,
                b'[' => depth += 1,
                b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close_bracket = Some(j);
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        let Some(cb) = close_bracket else {
            i += 1;
            continue;
        };
        if cb <= i + 1 || bytes.get(cb + 1) != Some(&b'(') {
            i += 1;
            continue;
        }
        // Find matching `)` for `(dest)`.
        let dest_start = cb + 2;
        let mut pdepth = 1usize;
        let mut close_paren = None;
        let mut k = dest_start;
        while k < bytes.len() {
            match bytes[k] {
                b' ' | b'\t' => break,
                b'(' => pdepth += 1,
                b')' => {
                    pdepth -= 1;
                    if pdepth == 0 {
                        close_paren = Some(k);
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        let Some(cp) = close_paren else {
            i += 1;
            continue;
        };
        let label_range = (i + 1)..cb;
        let dest_range = dest_start..cp;
        if !dest_range.is_empty()
            && let Some(target) = parse_markdown_link(&line[dest_range.clone()])
        {
            if !overlaps_any(&label_range, claimed) {
                claimed.push((label_range, target.clone()));
            }
            if !overlaps_any(&dest_range, claimed) {
                claimed.push((dest_range, target));
            }
            i = cp + 1;
            continue;
        }
        i += 1;
    }
}

fn scan_delimited_file_spans(line: &str, claimed: &mut Vec<(Range<usize>, ChatLink)>) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let quote = bytes[i];
        if !matches!(quote, b'`' | b'"' | b'\'') {
            i += 1;
            continue;
        }
        // Avoid matching apostrophes inside words like `don't ... it's`.
        if quote == b'\'' && i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let inner_start = i + 1;
        let Some(rel_end) = line[inner_start..].find(quote as char) else {
            i += 1;
            continue;
        };
        let inner_end = inner_start + rel_end;
        if inner_end > inner_start && inner_end - inner_start <= MAX_PATH_BYTES {
            let after_quote = inner_end + 1;
            let ext_suffix = leading_location_suffix_bytes(&line[after_quote..]).unwrap_or(0);
            let mut candidate = String::with_capacity((inner_end - inner_start) + ext_suffix);
            candidate.push_str(&line[inner_start..inner_end]);
            if ext_suffix > 0 {
                candidate.push_str(&line[after_quote..after_quote + ext_suffix]);
            }
            let span =
                if ext_suffix > 0 { i..(after_quote + ext_suffix) } else { inner_start..inner_end };
            let parsed = if quote == b'`' {
                parse_inline_code_link(&candidate)
            } else {
                parse_quoted_file_link(&candidate)
            };
            if let Some(link) = parsed
                && !overlaps_any(&span, claimed)
            {
                claimed.push((span, link));
                i = after_quote + ext_suffix;
                continue;
            }
        }
        i += 1;
    }
}

fn scan_unquoted_token(
    line: &str,
    token_range: Range<usize>,
    claimed: &mut Vec<(Range<usize>, ChatLink)>,
) {
    if overlaps_any(&token_range, claimed) {
        return;
    }
    let word = &line[token_range.clone()];

    // a) Web URLs (`http://`, `https://`) — matching `tempest_term::url_span_at`.
    if let Some(at) = ["https://", "http://"].iter().filter_map(|s| word.find(s)).min() {
        let trimmed = trim_trailing_url_punct(&word[at..]);
        if trimmed.split_once("://").is_some_and(|(_, rest)| !rest.is_empty())
            && safe_http_url(trimmed).is_some()
        {
            let span = (token_range.start + at)..(token_range.start + at + trimmed.len());
            if !overlaps_any(&span, claimed) {
                claimed.push((span, ChatLink::Web(trimmed.to_owned())));
                return;
            }
        }
    }

    // b) Explicit file-scheme URIs (`file://`, `vscode://file/`, `cursor://file/`, `zed://file/`).
    if let Some(at) = find_file_scheme_in_word(word) {
        let trimmed = trim_trailing_url_punct(&word[at..]);
        if let Some(file) = parse_file_scheme_uri(trimmed) {
            let span = (token_range.start + at)..(token_range.start + at + trimmed.len());
            if !overlaps_any(&span, claimed) {
                claimed.push((span, ChatLink::File(file)));
                return;
            }
        }
    }

    // c) Plain file path inside the token.
    if let Some((rel_range, file)) = extract_plain_path_in_word(word, false) {
        let span = (token_range.start + rel_range.start)..(token_range.start + rel_range.end);
        if !overlaps_any(&span, claimed) {
            claimed.push((span, ChatLink::File(file)));
        }
    }
}

fn find_file_scheme_in_word(word: &str) -> Option<usize> {
    let lower = word.to_ascii_lowercase();
    ["file://", "vscode://file/", "cursor://file/", "zed://file/", "ssh://"]
        .iter()
        .filter_map(|scheme| lower.find(scheme))
        .min()
}

fn trim_trailing_url_punct(mut address: &str) -> &str {
    while let Some(last) = address.chars().next_back() {
        let closes = match last {
            ')' => Some('('),
            ']' => Some('['),
            '}' => Some('{'),
            _ => None,
        };
        let unmatched = closes
            .is_some_and(|open| address.matches(last).count() > address.matches(open).count());
        if ".,;:!?".contains(last) || unmatched {
            address = &address[..address.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    address
}

fn parse_inline_code_link(raw: &str) -> Option<ChatLink> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_BYTES || has_control_chars(trimmed) {
        return None;
    }
    if let Some(web) = safe_http_url(trimmed) {
        return Some(ChatLink::Web(web.to_owned()));
    }
    if let Some(file) = parse_file_scheme_uri(trimmed) {
        return Some(ChatLink::File(file));
    }
    if has_non_file_uri_scheme(trimmed) {
        return None;
    }
    // Inline code may hold a single file path (including spaces or 1-letter
    // extensions such as `main.c`), but must not be multi-word prose or shell
    // command lines such as `cargo test -p tempest-core`.
    parse_spaced_or_plain_file_ref(trimmed, true).map(ChatLink::File)
}

fn parse_quoted_file_link(raw: &str) -> Option<ChatLink> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_BYTES || has_control_chars(trimmed) {
        return None;
    }
    if let Some(file) = parse_file_scheme_uri(trimmed) {
        return Some(ChatLink::File(file));
    }
    if has_non_file_uri_scheme(trimmed) || safe_http_url(trimmed).is_some() {
        return None;
    }
    parse_spaced_or_plain_file_ref(trimmed, false).map(ChatLink::File)
}

fn parse_spaced_or_plain_file_ref(trimmed: &str, in_inline_code: bool) -> Option<FileRef> {
    if !trimmed.contains(char::is_whitespace) {
        let (range, file) = extract_plain_path_in_word(trimmed, in_inline_code)?;
        return (range.start == 0 && range.end == trimmed.len()).then_some(file);
    }
    // Path with spaces inside quotes or backticks (e.g. `docs/Design Notes.md:12`):
    // require a `/` separator (or `~/` / `./` / `../`) and a recognizable file
    // extension or line suffix, while rejecting shell commands (`cat src/main.rs`,
    // `cargo test --workspace`, `./scripts/run.py src/b.rs`).
    if trimmed.starts_with('-')
        || [" --", " -", " |", " &&", " ||", " ;", " >", " <"].iter().any(|op| trimmed.contains(op))
    {
        return None;
    }
    let (path_part, line) = split_location_suffix(trimmed);
    let (first_seg, _) = path_part.split_once('/')?;
    // Unless the path explicitly starts with `/`, `~/`, `./`, or `../`, the
    // first directory segment must not contain whitespace (so `cat src/main.rs`
    // is never mistaken for a directory named `cat src`).
    let rooted_prefix = path_part.starts_with('/')
        || path_part.starts_with("~/")
        || path_part.starts_with("./")
        || path_part.starts_with("../");
    if !rooted_prefix && first_seg.contains(char::is_whitespace) {
        return None;
    }
    // Also reject multi-argument command lines where an earlier token before the
    // end of the path already carries a file extension (e.g. `./run.py src/b.rs`,
    // `cp a.rs src/b.rs`) or a subsequent token starts a new rooted/relative path
    // (`/bin/cat /tmp/notes.md`, `./tool ./src/b.rs`).
    let words: Vec<&str> = path_part.split_whitespace().collect();
    if words.len() >= 2 {
        let earlier_has_ext =
            words[..words.len() - 1].iter().any(|w| has_known_file_extension(w, true));
        let later_starts_path = words[1..].iter().any(|w| {
            w.starts_with('/') || w.starts_with("~/") || w.starts_with("./") || w.starts_with("../")
        });
        if earlier_has_ext || later_starts_path {
            return None;
        }
    }
    let last_seg = path_part.rsplit('/').next().unwrap_or("");
    let looks_like_spaced_file =
        has_known_file_extension(last_seg, true) || is_known_extensionless_filename(last_seg);
    if !looks_like_spaced_file {
        return None;
    }
    is_plausible_plain_file_path(path_part, line.is_some(), true, true)
        .then(|| FileRef::new(path_part, line))
}

fn extract_plain_path_in_word(word: &str, in_inline_code: bool) -> Option<(Range<usize>, FileRef)> {
    if word.is_empty() || word.len() > MAX_PATH_BYTES {
        return None;
    }
    let mut start = 0usize;
    let mut end = word.len();

    // Strip leading punctuation `(`, `[`, `{`.
    while start < end {
        let ch = word[start..end].chars().next()?;
        if matches!(ch, '(' | '[' | '{') {
            start += ch.len_utf8();
        } else {
            break;
        }
    }

    // Strip `key=` or `--flag=` prefix (e.g. `--file=crates/foo.rs`).
    if let Some(eq) = word[start..end].find('=') {
        let key = &word[start..start + eq];
        if !key.is_empty()
            && !key.contains('/')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            start += eq + 1;
        }
    }

    // Strip tool-call wrapper `Read(crates/foo.rs)` or `Update(src/lib.rs:10)`.
    if let Some(open_p) = word[start..end].find('(') {
        let fn_name = &word[start..start + open_p];
        if !fn_name.is_empty()
            && fn_name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && fn_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            start += open_p + 1;
        }
    }

    // Strip trailing prose punctuation and unmatched closing brackets, keeping
    // `(line,col)` suffixes intact.
    loop {
        if start >= end {
            return None;
        }
        let slice = &word[start..end];
        let last = slice.chars().next_back()?;
        if ".,;!?".contains(last) {
            end -= last.len_utf8();
            continue;
        }
        if last == ')' {
            if has_paren_line_suffix(slice) {
                break;
            }
            if slice.matches(')').count() > slice.matches('(').count() {
                end -= 1;
                continue;
            }
        }
        if last == ']' && slice.matches(']').count() > slice.matches('[').count() {
            end -= 1;
            continue;
        }
        if last == '}' && slice.matches('}').count() > slice.matches('{').count() {
            end -= 1;
            continue;
        }
        // Trailing `:` after `path:line` or `path:line:col:` (e.g. `rustc` / `rg`).
        if last == ':' {
            let without_colon = &slice[..slice.len() - 1];
            let (_, line) = split_location_suffix(without_colon);
            if line.is_some() {
                end -= 1;
                continue;
            }
            // Also strip trailing prose colon on a clear path (`See src/lib.rs:`).
            end -= 1;
            continue;
        }
        break;
    }

    let candidate = &word[start..end];
    if candidate.is_empty() || has_non_file_uri_scheme(candidate) {
        return None;
    }
    let (path_part, line) = split_location_suffix(candidate);
    if !is_plausible_plain_file_path(path_part, line.is_some(), in_inline_code, false) {
        return None;
    }
    Some((start..end, FileRef::new(path_part, line)))
}

// ---- URI & Suffix Helpers ---------------------------------------------------

fn parse_file_scheme_uri(raw: &str) -> Option<FileRef> {
    if raw.len() > MAX_PATH_BYTES * 3 {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("file://") {
        let after_scheme = &raw["file://".len()..];
        let (path_and_query, fragment) = split_once_opt(after_scheme, '#');
        let (authority_and_path, _) = split_once_opt(path_and_query, '?');
        let (authority, encoded_path) = if authority_and_path.starts_with('/') {
            ("", authority_and_path)
        } else {
            let slash = authority_and_path.find('/')?;
            (&authority_and_path[..slash], &authority_and_path[slash..])
        };
        let decoded_authority = if authority.is_empty() {
            String::new()
        } else {
            let a = percent_decode(authority)?;
            if has_control_chars(&a) || a.len() > 255 {
                return None;
            }
            a
        };
        let decoded = percent_decode(encoded_path)?;
        if decoded.is_empty() || decoded.len() > MAX_PATH_BYTES || has_control_chars(&decoded) {
            return None;
        }
        let frag_line = fragment.and_then(parse_fragment_line);
        let (clean_path, colon_line) = if frag_line.is_some() {
            (decoded.as_str(), None)
        } else {
            split_colon_line_suffix(&decoded)
        };
        if clean_path.is_empty() || clean_path.len() > MAX_PATH_BYTES || is_device_path(clean_path)
        {
            return None;
        }
        let line = frag_line.or(colon_line);
        return Some(if decoded_authority.is_empty() {
            FileRef::new(clean_path, line)
        } else {
            FileRef::with_host(decoded_authority, clean_path, line)
        });
    }

    if lower.starts_with("ssh://") {
        let (path_and_query, fragment) = split_once_opt(raw, '#');
        let (encoded, _) = split_once_opt(path_and_query, '?');
        let decoded = percent_decode(encoded)?;
        if decoded.is_empty() || decoded.len() > MAX_PATH_BYTES || has_control_chars(&decoded) {
            return None;
        }
        // Normalize lowercase `ssh://` scheme prefix if written in mixed case.
        let normalized_scheme = format!("ssh://{}", &decoded["ssh://".len()..]);
        let (machine, remote_path) = crate::hosts::parse_host_path(&normalized_scheme)?;
        let frag_line = fragment.and_then(parse_fragment_line);
        let (clean_remote, colon_line) = if frag_line.is_some() {
            (remote_path, None)
        } else {
            split_colon_line_suffix(remote_path)
        };
        if clean_remote.len() <= 1 || is_device_path(clean_remote) {
            return None;
        }
        let full_host_path = crate::hosts::host_path(machine, clean_remote)?;
        if full_host_path.len() > MAX_PATH_BYTES {
            return None;
        }
        return Some(FileRef::new(full_host_path, frag_line.or(colon_line)));
    }

    for scheme in ["vscode://file/", "cursor://file/", "zed://file/"] {
        if lower.starts_with(scheme) {
            // Keep the leading `/` of `/path/...`.
            let with_slash = &raw[scheme.len() - 1..];
            let (path_and_query, fragment) = split_once_opt(with_slash, '#');
            let (encoded_path, _) = split_once_opt(path_and_query, '?');
            let decoded = percent_decode(encoded_path)?;
            if decoded.is_empty() || decoded.len() > MAX_PATH_BYTES || has_control_chars(&decoded) {
                return None;
            }
            let frag_line = fragment.and_then(parse_fragment_line);
            let (clean_path, colon_line) = if frag_line.is_some() {
                (decoded.as_str(), None)
            } else {
                split_colon_line_suffix(&decoded)
            };
            if clean_path.is_empty()
                || clean_path.len() > MAX_PATH_BYTES
                || is_device_path(clean_path)
            {
                return None;
            }
            return Some(FileRef::new(clean_path, frag_line.or(colon_line)));
        }
    }

    None
}

fn parse_explicit_file_target(raw: &str) -> Option<FileRef> {
    let (before_frag, fragment) = split_once_opt(raw, '#');
    let (before_query, _) = split_once_opt(before_frag, '?');
    let decoded = percent_decode(before_query)?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PATH_BYTES || has_control_chars(trimmed) {
        return None;
    }
    let frag_line = fragment.and_then(parse_fragment_line);
    let (path_part, inline_line) =
        if frag_line.is_some() { (trimmed, None) } else { split_location_suffix(trimmed) };
    let clean = path_part.trim();
    if clean.is_empty()
        || clean == "/"
        || clean.contains("://")
        || has_non_file_uri_scheme(clean)
        || is_device_path(clean)
        || !clean.chars().any(|c| c.is_alphanumeric())
    {
        return None;
    }
    Some(FileRef::new(clean, frag_line.or(inline_line)))
}

fn has_non_file_uri_scheme(s: &str) -> bool {
    if let Some((scheme, _)) = s.split_once("://") {
        let lower = scheme.to_ascii_lowercase();
        return !matches!(lower.as_str(), "file" | "vscode" | "cursor" | "zed" | "ssh");
    }
    let Some((prefix, rest)) = s.split_once(':') else {
        return false;
    };
    if prefix.is_empty()
        || prefix.contains('/')
        || prefix.contains('.')
        || !prefix.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        || !prefix.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    let lower = prefix.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "mailto"
            | "javascript"
            | "vbscript"
            | "data"
            | "blob"
            | "about"
            | "tel"
            | "sms"
            | "urn"
            | "cid"
            | "mid"
            | "irc"
            | "ws"
            | "wss"
            | "ftp"
            | "ftps"
            | "ssh"
            | "git"
            | "chrome"
            | "webkit"
            | "view-source"
            | "http"
            | "https"
    ) {
        return true;
    }
    // If `prefix` is NOT a known extensionless filename (`Makefile:10`) and
    // `rest` is not a `line[:col]` suffix, treat `prefix:rest` as a non-file
    // scheme/tag (e.g. `error:something`, `note:details`).
    !(is_known_extensionless_filename(prefix) && is_pure_line_col_suffix(rest))
}

fn percent_decode(encoded: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == b'%'
            && let Some(hex) = tail.get(..2).and_then(|h| std::str::from_utf8(h).ok())
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            if byte == 0 {
                return None;
            }
            bytes.push(byte);
            rest = &tail[2..];
        } else {
            if *first == 0 {
                return None;
            }
            bytes.push(*first);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

fn split_once_opt(s: &str, delim: char) -> (&str, Option<&str>) {
    match s.split_once(delim) {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    }
}

/// Parse `#L42`, `#L42-L55`, `#L42-55`, `#L42C10`, `#L42C10-L45C2`, or `#42`.
fn parse_fragment_line(fragment: &str) -> Option<u32> {
    let frag = fragment.trim();
    if frag.is_empty() {
        return None;
    }
    let rest = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')).unwrap_or(frag);
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let line: u32 = rest[..digits_len].parse().ok().filter(|&n| n > 0)?;
    let tail = &rest[digits_len..];
    if tail.is_empty() {
        return Some(line);
    }
    // Optional `C<col>`, `-L<end>`, `-<end>`, `-L<end>C<endcol>`.
    let tail = if let Some(after_c) = tail.strip_prefix('C').or_else(|| tail.strip_prefix('c')) {
        let dc = after_c.bytes().take_while(|b| b.is_ascii_digit()).count();
        if dc == 0 {
            return None;
        }
        &after_c[dc..]
    } else {
        tail
    };
    if tail.is_empty() {
        return Some(line);
    }
    let after_dash = tail.strip_prefix('-')?;
    let after_l =
        after_dash.strip_prefix('L').or_else(|| after_dash.strip_prefix('l')).unwrap_or(after_dash);
    let d2 = after_l.bytes().take_while(|b| b.is_ascii_digit()).count();
    if d2 == 0 {
        return None;
    }
    let tail2 = &after_l[d2..];
    if tail2.is_empty() {
        return Some(line);
    }
    let after_c2 = tail2.strip_prefix('C').or_else(|| tail2.strip_prefix('c'))?;
    (!after_c2.is_empty() && after_c2.bytes().all(|b| b.is_ascii_digit())).then_some(line)
}

fn has_paren_line_suffix(s: &str) -> bool {
    split_paren_line_suffix(s).1.is_some()
}

fn split_paren_line_suffix(s: &str) -> (&str, Option<u32>) {
    if !s.ends_with(')') {
        return (s, None);
    }
    let Some(open) = s.rfind('(') else {
        return (s, None);
    };
    if open == 0 {
        return (s, None);
    }
    let prefix = &s[..open];
    if prefix.ends_with('/') || prefix.ends_with(char::is_whitespace) {
        return (s, None);
    }
    let inside = &s[open + 1..s.len() - 1];
    let mut parts = inside.split(',');
    let Some(first) = parts.next() else {
        return (s, None);
    };
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return (s, None);
    }
    let Ok(line) = first.parse::<u32>() else {
        return (s, None);
    };
    if line == 0 {
        return (s, None);
    }
    if let Some(second) = parts.next() {
        let col = second.trim();
        if col.is_empty() || !col.bytes().all(|b| b.is_ascii_digit()) || parts.next().is_some() {
            return (s, None);
        }
    }
    (prefix, Some(line))
}

fn is_pure_line_col_suffix(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut parts = s.split([':', '-', '–']);
    let Some(first) = parts.next() else {
        return false;
    };
    if first.parse::<u32>().ok().filter(|&n| n > 0).is_none() {
        return false;
    }
    parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn split_colon_line_suffix(s: &str) -> (&str, Option<u32>) {
    // Handles `path:42`, `path:42:10`, `path:42-50`, `path:42:10-18`,
    // and 4-part ranges `path:42:10-45:2`.
    let mut cur = s;
    let mut parts: Vec<(u32, bool)> = Vec::new();
    while let Some((prefix, suffix)) = cur.rsplit_once(':') {
        if prefix.is_empty() {
            break;
        }
        let first_num = suffix.split(['-', '–']).next().unwrap_or(suffix);
        let tail = &suffix[first_num.len()..];
        let had_dash = tail.starts_with(['-', '–']);
        let rest_ok = tail
            .strip_prefix(['-', '–'])
            .is_none_or(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()));
        // A 3rd colon segment from the right is only part of a location suffix
        // when the 2nd segment had a `-` range (`:line:col-endline:endcol`) and
        // both the 1st and 3rd segments are pure positive integers.
        let allow_third = parts.len() == 2 && !parts[0].1 && parts[1].1 && !had_dash;
        if (parts.len() < 2 || allow_third)
            && rest_ok
            && !first_num.is_empty()
            && first_num.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = first_num.parse::<u32>()
        {
            parts.push((n, had_dash));
            cur = prefix;
            if parts.len() >= 3 || (parts.len() == 2 && !(!parts[0].1 && parts[1].1)) {
                break;
            }
        } else {
            break;
        }
    }
    // `parts` was pushed from right to left, so `parts.last()` is the line.
    match parts.last().copied() {
        Some((line, _)) if line > 0 => (cur, Some(line)),
        _ => (s, None),
    }
}

fn split_location_suffix(s: &str) -> (&str, Option<u32>) {
    // 1. `#L42` / `#L42-L50` (require leading `L`/`l` on plain text so GitHub
    //    issue slugs like `owner/repo#12` are never mistaken for file lines).
    if let Some((prefix, frag)) = s.rsplit_once('#')
        && !prefix.is_empty()
        && (frag.starts_with('L') || frag.starts_with('l'))
        && let Some(line) = parse_fragment_line(frag)
    {
        return (prefix, Some(line));
    }
    // 2. `path(42,10)`
    if let (prefix, Some(line)) = split_paren_line_suffix(s) {
        return (prefix, Some(line));
    }
    // 3. `path:42` or `path:42:10`
    split_colon_line_suffix(s)
}

// ---- Plausibility & False-Positive Filtering --------------------------------

fn has_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

pub fn is_device_path(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let norm = normalize_posix_path(path);
    norm == "/dev" || norm.starts_with("/dev/") || norm == "/proc" || norm.starts_with("/proc/")
}

fn is_plausible_plain_file_path(
    path: &str,
    has_line: bool,
    in_inline_code: bool,
    allow_spaces: bool,
) -> bool {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path == "."
        || path == ".."
        || path.ends_with('/')
        || path.contains("//")
        || path.contains("::")
        || path.contains("://")
        || path.contains('\\')
        || path.starts_with('$')
        || path.starts_with('-')
        || is_device_path(path)
    {
        return false;
    }
    if path.chars().any(|c| {
        c.is_control()
            || matches!(c, '<' | '>' | '"' | '\'' | '`' | '|' | '*' | '?' | '^')
            || (!allow_spaces && c.is_whitespace())
    }) {
        return false;
    }
    if !path.chars().any(char::is_alphanumeric) {
        return false;
    }

    // 1. Home-relative `~/...`
    if let Some(rest) = path.strip_prefix("~/") {
        return !rest.is_empty() && rest.split('/').all(|seg| !seg.is_empty());
    }

    // 2. Explicit dot-relative `./...` or `../...`
    if path.starts_with("./") || path.starts_with("../") {
        let mut real_segs = 0usize;
        for seg in path.split('/') {
            if seg.is_empty() {
                return false;
            }
            if seg != "." && seg != ".." {
                real_segs += 1;
            }
        }
        return real_segs > 0;
    }

    // 3. Absolute `/...`
    if let Some(rest) = path.strip_prefix('/') {
        let segs: Vec<&str> = rest.split('/').collect();
        if segs.is_empty() || segs.iter().any(|s| s.is_empty()) {
            return false;
        }
        let last = *segs.last().unwrap();
        if segs.len() == 1 {
            // Reject slash commands (`/plan`, `/swarm`, `/compact`) while
            // accepting `/Cargo.toml` or `/Makefile:10`.
            return has_known_file_extension(last, in_inline_code || has_line)
                || is_known_extensionless_filename(last)
                || is_known_dotfile(last);
        }
        return is_unix_root_prefix(segs[0])
            || has_plausible_multi_segment_extension(last)
            || is_known_extensionless_filename(last)
            || is_known_dotfile(last)
            || has_line;
    }

    // 4. Relative multi-segment `dir/.../file`
    if path.contains('/') {
        let segs: Vec<&str> = path.split('/').collect();
        if segs.iter().any(|s| s.is_empty()) {
            return false;
        }
        // Reject numeric ratios and dates (`2026/12/07`, `3/4`).
        if segs.iter().all(|s| s.bytes().all(|b| b.is_ascii_digit())) {
            return false;
        }
        // Reject domain/IP paths without scheme (`github.com/o/r`, `127.0.0.1/8`),
        // while keeping bundle/project folders (`MyApp.xcodeproj/...`, `MyApp.app/...`,
        // `myapp.app/Contents/...`).
        if looks_like_host_or_ip(segs[0], segs.get(1).copied()) {
            return false;
        }
        // Reject GitHub `owner/repo#12` issue references.
        if segs.len() == 2 && segs[1].contains('#') {
            return false;
        }
        let last = *segs.last().unwrap();
        return has_plausible_multi_segment_extension(last)
            || is_known_extensionless_filename(last)
            || is_known_dotfile(last)
            || has_line;
    }

    // 5. Bare single-segment filename (`PLAN.md`, `Cargo.toml`, `terminal_view.rs:642`, `Makefile`)
    if is_known_extensionless_filename(path) || is_known_dotfile(path) {
        return true;
    }
    if looks_like_bare_domain_or_ip(path) {
        return false;
    }
    let Some((stem, _)) = path.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty()
        || stem.bytes().all(|b| b.is_ascii_digit())
        || matches!(path.to_ascii_lowercase().as_str(), "e.g" | "i.e" | "vs" | "etc")
    {
        return false;
    }
    // Avoid `self.ts`, `this.js` member-access expressions unless `:line` is given.
    if !has_line && matches!(stem, "self" | "this") {
        return false;
    }
    // Reject chained member accesses like `this.event.ts` or `app.core.rs`
    // unless the middle component is a known compound extension (`foo.test.ts`,
    // `foo.spec.ts`, `foo.d.ts`, `foo.min.js`, `foo.config.js`).
    if let Some((_, mid)) = stem.rsplit_once('.')
        && !matches!(
            mid.to_ascii_lowercase().as_str(),
            "test"
                | "tests"
                | "spec"
                | "d"
                | "min"
                | "bundle"
                | "config"
                | "module"
                | "stories"
                | "story"
                | "generated"
                | "gen"
                | "pb"
                | "rb"
                | "tar"
                | "env"
        )
    {
        return false;
    }

    has_known_file_extension(path, in_inline_code || has_line)
}

fn is_unix_root_prefix(first_seg: &str) -> bool {
    matches!(
        first_seg,
        "Users"
            | "home"
            | "tmp"
            | "var"
            | "private"
            | "etc"
            | "opt"
            | "usr"
            | "Volumes"
            | "Applications"
            | "Library"
            | "System"
            | "workspace"
            | "workspaces"
            | "repo"
            | "app"
            | "srv"
            | "mnt"
            | "root"
    )
}

fn looks_like_host_or_ip(first_seg: &str, second_seg: Option<&str>) -> bool {
    if first_seg.contains(':') {
        return true;
    }
    // IPv4 `127.0.0.1`
    if first_seg.split('.').count() == 4
        && first_seg.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    if first_seg.starts_with('.') || first_seg.starts_with('-') || first_seg.ends_with('-') {
        return false;
    }
    // DNS hostnames in unschemed URLs (`github.com/o/r`, `linear.app/...`,
    // `docs.rs/...`, `gotempest.net/...`) consist of lowercase ASCII DNS labels
    // ending in a real web TLD. Mixed-case bundle names (`MyApp.app/...`,
    // `MyApp.xcodeproj/...`), macOS `.app/Contents/...` bundles, and project
    // directory suffixes (`.xcodeproj`, `.xcworkspace`, `.xcassets`, `.lproj`,
    // `.framework`, `.bundle`, `.d`, etc.) are preserved as file paths.
    if !first_seg
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
    {
        return false;
    }
    let Some((before, tld)) = first_seg.rsplit_once('.') else {
        return false;
    };
    if before.is_empty() || before.ends_with('.') {
        return false;
    }
    if tld == "app" && second_seg == Some("Contents") {
        return false;
    }
    is_common_web_tld(tld)
}

fn is_common_web_tld(tld: &str) -> bool {
    matches!(
        tld,
        "com"
            | "org"
            | "net"
            | "edu"
            | "gov"
            | "mil"
            | "int"
            | "io"
            | "ai"
            | "dev"
            | "app"
            | "rs"
            | "sh"
            | "co"
            | "me"
            | "tv"
            | "uk"
            | "de"
            | "fr"
            | "jp"
            | "ca"
            | "au"
            | "us"
            | "ch"
            | "nl"
            | "se"
            | "no"
            | "fi"
            | "es"
            | "it"
            | "br"
            | "in"
            | "cn"
            | "kr"
            | "tw"
            | "hk"
            | "sg"
            | "nz"
            | "xyz"
            | "tech"
            | "cloud"
            | "codes"
            | "tools"
            | "page"
            | "site"
            | "online"
            | "gg"
            | "so"
            | "to"
            | "fm"
            | "ly"
            | "be"
            | "at"
            | "cz"
            | "pl"
            | "pt"
            | "ie"
    )
}

fn looks_like_bare_domain_or_ip(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "docs.rs" | "bun.sh" | "brew.sh" | "cht.sh" | "crates.io" | "localhost"
    ) {
        return true;
    }
    if token.split('.').count() == 4
        && token.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    false
}

fn has_plausible_multi_segment_extension(filename: &str) -> bool {
    if let Some(rest) = filename.strip_prefix('.') {
        return rest.chars().any(|c| c.is_ascii_alphabetic());
    }
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 20
        && ext.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && ext.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn has_known_file_extension(filename: &str, strict_context: bool) -> bool {
    let name = filename.rsplit('/').next().unwrap_or(filename);
    let Some((stem, raw_ext)) = name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let ext = raw_ext.to_ascii_lowercase();
    if matches!(ext.as_str(), "c" | "h" | "m" | "r" | "s") {
        if strict_context {
            return true;
        }
        // In bare prose (without backticks, `/` directory prefix, or `:line`),
        // require a >=2-character stem so abbreviations (`a.m.`, `p.m.`, `U.S.`,
        // `B.C.`) and 1-letter struct fields (`c.r`, `r.h`) stay plain, and skip
        // common geometry/color member accesses (`rect.h`, `size.h`, `color.r`).
        if stem.chars().count() < 2 {
            return false;
        }
        if ext == "h" && matches!(stem, "rect" | "size" | "bounds" | "dim" | "dims") {
            return false;
        }
        if ext == "r"
            && raw_ext == "r"
            && matches!(stem, "color" | "colour" | "rgb" | "rgba" | "hsl" | "hsla")
        {
            return false;
        }
        return true;
    }
    matches!(
        ext.as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "py"
            | "pyi"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "swift"
            | "cpp"
            | "cc"
            | "cxx"
            | "hpp"
            | "hh"
            | "mm"
            | "cs"
            | "rb"
            | "php"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "jsonc"
            | "jsonl"
            | "md"
            | "mdx"
            | "markdown"
            | "txt"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "sql"
            | "graphql"
            | "gql"
            | "proto"
            | "xml"
            | "plist"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "bmp"
            | "avif"
            | "lock"
            | "patch"
            | "diff"
            | "log"
            | "csv"
            | "tsv"
            | "ini"
            | "cfg"
            | "conf"
            | "nix"
            | "lua"
            | "zig"
            | "gleam"
            | "ex"
            | "exs"
            | "erl"
            | "hs"
            | "ml"
            | "mli"
            | "scala"
            | "clj"
            | "cljs"
            | "dart"
            | "vue"
            | "svelte"
            | "astro"
            | "tf"
            | "tfvars"
            | "hcl"
            | "cmake"
            | "gradle"
            | "properties"
            | "jsonnet"
            | "libsonnet"
            | "dockerfile"
            | "wasm"
            | "wgsl"
            | "glsl"
            | "metal"
    )
}

/// Exact-case match for English words (`README`, `LICENSE`, `CHANGELOG`,
/// `NOTICE`, `AUTHORS`, `CODEOWNERS`) so lowercase prose words `"license"` or
/// `"notice"` are never falsely linked, plus case-insensitive build filenames
/// (`Makefile`, `Justfile`, `Dockerfile`, etc.).
fn is_known_extensionless_filename(name: &str) -> bool {
    if matches!(
        name,
        "README"
            | "LICENSE"
            | "LICENCE"
            | "CHANGELOG"
            | "NOTICE"
            | "AUTHORS"
            | "CODEOWNERS"
            | "BUILD"
            | "WORKSPACE"
    ) {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "makefile"
            | "gnumakefile"
            | "dockerfile"
            | "containerfile"
            | "justfile"
            | "procfile"
            | "gemfile"
            | "rakefile"
            | "brewfile"
            | "vagrantfile"
            | "jenkinsfile"
            | "tiltfile"
            | "earthfile"
    )
}

fn is_known_dotfile(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".gitignore"
            | ".gitattributes"
            | ".gitmodules"
            | ".editorconfig"
            | ".worktreeinclude"
            | ".prettierrc"
            | ".prettierignore"
            | ".eslintrc"
            | ".eslintignore"
            | ".npmrc"
            | ".nvmrc"
            | ".node-version"
            | ".python-version"
            | ".ruby-version"
            | ".tool-versions"
            | ".env"
            | ".env.local"
            | ".env.example"
            | ".env.development"
            | ".env.production"
            | ".env.test"
            | ".clang-format"
            | ".dockerignore"
            | ".zshrc"
            | ".bashrc"
            | ".zprofile"
    )
}

// ---- Path Normalization Helpers ---------------------------------------------

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed == "127.0.0.1"
        || trimmed == "::1"
        || trimmed == "[::1]"
}

/// Whether `host` names this machine (`localhost`, loopback, or the local
/// kernel hostname, with or without `.local`). Cached once in memory without
/// disk or network I/O.
pub fn is_local_hostname(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() || is_loopback_host(trimmed) {
        return true;
    }
    let Some(local) = local_machine_hostname() else {
        return false;
    };
    if trimmed.eq_ignore_ascii_case(local) {
        return true;
    }
    fn strip_local(s: &str) -> &str {
        if s.len() > 6 && s[s.len() - 6..].eq_ignore_ascii_case(".local") {
            &s[..s.len() - 6]
        } else {
            s
        }
    }
    strip_local(trimmed).eq_ignore_ascii_case(strip_local(local))
}

fn local_machine_hostname() -> Option<&'static str> {
    static HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            let mut buf = [0u8; 256];
            // SAFETY: `buf` is a valid mutable 256-byte buffer passed with its length.
            let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
            if rc != 0 {
                return None;
            }
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            std::str::from_utf8(&buf[..len])
                .ok()
                .map(|s| s.trim().trim_end_matches('.').to_owned())
                .filter(|s| !s.is_empty())
        })
        .as_deref()
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn strip_sandbox_mount_candidates(path: &str, extra_mounts: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |rel: &str| {
        let clean = rel.trim_start_matches('/');
        if !clean.is_empty() && !out.iter().any(|existing| existing == clean) {
            out.push(clean.to_owned());
        }
    };

    for mount in extra_mounts {
        let m = mount.trim().trim_end_matches('/');
        if m.starts_with('/')
            && m.len() > 1
            && let Some(rest) = path.strip_prefix(m).and_then(|r| r.strip_prefix('/'))
        {
            push_unique(rest);
        }
    }

    // Managed Agents defaults its GitHub mount to `/workspace/repo`; try that
    // ahead of `/workspace/` while keeping `/workspace/` too so repositories
    // with a real top-level `repo/` directory still resolve either way.
    for prefix in ["/workspace/repo/", "/workspace/", "/workspaces/", "/repo/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            push_unique(rest);
        }
    }
    // Codespaces / CCR often mount under `/workspaces/<repo-slug>/<rel>` or
    // `/workspace/<repo-slug>/<rel>`.
    for root in ["/workspaces/", "/workspace/"] {
        if let Some(after_root) = path.strip_prefix(root)
            && let Some((_, rest)) = after_root.split_once('/')
        {
            push_unique(rest);
        }
    }
    out
}

fn strip_curdir_components(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        if !matches!(comp, Component::CurDir) {
            out.push(comp.as_os_str());
        }
    }
    out
}

fn clean_posix_curdir(path: &str) -> String {
    let absolute = path.starts_with('/');
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if absolute { format!("/{}", parts.join("/")) } else { parts.join("/") }
}

pub fn normalize_posix_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if stack.last().is_some_and(|last| *last != "..") {
                    stack.pop();
                } else if !absolute {
                    stack.push("..");
                }
            }
            seg => stack.push(seg),
        }
    }
    if absolute { format!("/{}", stack.join("/")) } else { stack.join("/") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_osc8_web_and_file_hyperlinks() {
        assert_eq!(
            classify_osc8("https://linear.app/tempest-rs/issue/TEM-29"),
            Some(ChatLink::Web("https://linear.app/tempest-rs/issue/TEM-29".into()))
        );
        assert_eq!(
            classify_osc8("file:///Users/mflower/code/tempest3/PLAN.md#L42-L50"),
            Some(ChatLink::File(FileRef::new("/Users/mflower/code/tempest3/PLAN.md", Some(42))))
        );
        assert_eq!(
            classify_osc8("file://localhost/Users/mflower/My%20Docs/notes.md#L7"),
            Some(ChatLink::File(FileRef::new("/Users/mflower/My Docs/notes.md", Some(7))))
        );
        assert_eq!(
            classify_osc8("file://devbox.corp/Users/mflower/My%20Docs/notes.md#L7"),
            Some(ChatLink::File(FileRef::with_host(
                "devbox.corp",
                "/Users/mflower/My Docs/notes.md",
                Some(7),
            )))
        );
        assert_eq!(
            classify_osc8("ssh://devbox/srv/repo/src/main.rs:19"),
            Some(ChatLink::File(FileRef::new("ssh://devbox/srv/repo/src/main.rs", Some(19))))
        );
        assert_eq!(
            classify_osc8("vscode://file/Users/mflower/src/main.rs:19:5"),
            Some(ChatLink::File(FileRef::new("/Users/mflower/src/main.rs", Some(19))))
        );
        assert_eq!(
            classify_osc8("crates/tempest-app/src/terminal_view.rs:642"),
            Some(ChatLink::File(FileRef::new(
                "crates/tempest-app/src/terminal_view.rs",
                Some(642)
            )))
        );
        assert_eq!(classify_osc8("javascript:alert(1)"), None);
        assert_eq!(classify_osc8("mailto:matt@example.com"), None);
        assert_eq!(classify_osc8("file:///dev/null"), None);
        assert_eq!(classify_osc8("file:///tmp/bad%00name.rs"), None);
    }

    #[test]
    fn parses_markdown_links_and_blocks_unsafe_schemes() {
        assert_eq!(
            parse_markdown_link("file:///Users/mflower/repo/src/lib.rs#L10-L20"),
            Some(ChatLink::File(FileRef::new("/Users/mflower/repo/src/lib.rs", Some(10))))
        );
        assert_eq!(
            parse_markdown_link("crates/tempest-ui/src/history_view.rs:78"),
            Some(ChatLink::File(FileRef::new("crates/tempest-ui/src/history_view.rs", Some(78))))
        );
        assert_eq!(
            parse_markdown_link("docs/Design%20Notes.md#L12"),
            Some(ChatLink::File(FileRef::new("docs/Design Notes.md", Some(12))))
        );
        // Non-line markdown heading anchor still opens the file itself.
        assert_eq!(
            parse_markdown_link("README.md#installation"),
            Some(ChatLink::File(FileRef::new("README.md", None)))
        );
        assert_eq!(
            parse_markdown_link("Makefile:10"),
            Some(ChatLink::File(FileRef::new("Makefile", Some(10))))
        );
        assert_eq!(parse_markdown_link("#section-2"), None);
        assert_eq!(parse_markdown_link("javascript:void(0)"), None);
        assert_eq!(parse_markdown_link("mailto:user@example.com"), None);
        assert_eq!(parse_markdown_link("tel:12345"), None);
    }

    #[test]
    fn terminal_line_recognizes_file_paths_urls_and_tool_wrappers() {
        let check = |line: &str, needle: &str| {
            let chars: Vec<char> = line.chars().collect();
            let byte_pos = line.find(needle).expect("needle in line");
            let char_idx = line[..byte_pos].chars().count() + 1;
            let (span, link) = classify_terminal_line(&chars, char_idx)
                .unwrap_or_else(|| panic!("expected link at `{needle}` in `{line}`"));
            let matched: String = chars[span].iter().collect();
            (matched, link)
        };

        // Compiler / ripgrep diagnostic with trailing colon.
        assert_eq!(
            check("  --> crates/tempest-term/src/lib.rs:1074:13: error", "crates/tempest-term"),
            (
                "crates/tempest-term/src/lib.rs:1074:13".into(),
                ChatLink::File(FileRef::new("crates/tempest-term/src/lib.rs", Some(1074)))
            )
        );

        // Claude Code tool call wrapper `Read(...)` / `Update(...)`.
        assert_eq!(
            check("⏺ Read(crates/tempest-app/src/terminal_view.rs)", "terminal_view.rs"),
            (
                "crates/tempest-app/src/terminal_view.rs".into(),
                ChatLink::File(FileRef::new("crates/tempest-app/src/terminal_view.rs", None))
            )
        );

        // Raw markdown link printed in terminal: both `[label]` and `(file:///...)` work!
        let md_line = "Updated [notes.md](file:///Users/mflower/repo/docs/notes.md#L15-L20) today.";
        assert_eq!(
            check(md_line, "notes.md]"),
            (
                "notes.md".into(),
                ChatLink::File(FileRef::new("/Users/mflower/repo/docs/notes.md", Some(15)))
            )
        );
        assert_eq!(
            check(md_line, "file:///Users"),
            (
                "file:///Users/mflower/repo/docs/notes.md#L15-L20".into(),
                ChatLink::File(FileRef::new("/Users/mflower/repo/docs/notes.md", Some(15)))
            )
        );

        // Next.js App Router route groups and dynamic segments.
        assert_eq!(
            check("Edited app/(auth)/[slug]/page.tsx:24.", "page.tsx"),
            (
                "app/(auth)/[slug]/page.tsx:24".into(),
                ChatLink::File(FileRef::new("app/(auth)/[slug]/page.tsx", Some(24)))
            )
        );

        // TypeScript `(line,col)` format.
        assert_eq!(
            check("src/components/App.tsx(42,10): TS2322", "App.tsx"),
            (
                "src/components/App.tsx(42,10)".into(),
                ChatLink::File(FileRef::new("src/components/App.tsx", Some(42)))
            )
        );

        // Quoted path with spaces and trailing `:line`.
        assert_eq!(
            check("Check \"docs/Design Notes.md\":18 for context", "Design Notes"),
            (
                "\"docs/Design Notes.md\":18".into(),
                ChatLink::File(FileRef::new("docs/Design Notes.md", Some(18)))
            )
        );

        // Bare filenames and extensionless project files.
        assert_eq!(
            check("Read PLAN.md and Cargo.toml:5 and Makefile.", "PLAN.md"),
            ("PLAN.md".into(), ChatLink::File(FileRef::new("PLAN.md", None)))
        );
        assert_eq!(
            check("Read PLAN.md and Cargo.toml:5 and Makefile.", "Cargo.toml"),
            ("Cargo.toml:5".into(), ChatLink::File(FileRef::new("Cargo.toml", Some(5))))
        );
        assert_eq!(
            check("Read PLAN.md and Cargo.toml:5 and Makefile.", "Makefile"),
            ("Makefile".into(), ChatLink::File(FileRef::new("Makefile", None)))
        );
    }

    #[test]
    fn rejects_prose_slashes_slash_commands_domains_and_member_expressions() {
        let falses = [
            "Use and/or, yes/no, true/false, read/write, client/server, text/plain.",
            "Date 2026/12/07 ratio 3/4 version v0.40.0 HTTP/1.1 127.0.0.1:8080",
            "Run /plan or /swarm or /compact or /release in chat.",
            "Visit github.com/owner/repo or linear.app/tempest-rs/issue/TEM-29 or docs.rs or claude.ai or crates.io.",
            "Code self.terminal, this.menu, cx.notify(), std::fs::File, color.r, rect.h, self.ts, this.event.ts.",
            "Issue owner/repo#12 under the MIT license; please notice that e.g. i.e. etc.",
            "Redirect > /dev/null 2>&1",
            "Schedule at 10 a.m. or 3 p.m. in the U.S. (500 B.C.).",
        ];
        for sample in falses {
            let found = find_text_links(sample);
            assert!(
                found.is_empty(),
                "expected no false-positive links in `{sample}`, got: {found:?}"
            );
        }
    }

    #[test]
    fn linkifies_markdown_inline_code_and_prose_without_touching_fences_or_existing_links() {
        let md = "\
Updated `crates/tempest-ui/src/history_view.rs:78`, `main.c`, and `src/lib.rs`:42.
Also see PLAN.md, [existing](file:///tmp/a.rs#L5), and [web](https://example.com).
Command `cargo test -p tempest-core` should stay plain code.

```rust
// Inside fenced code block: crates/tempest-app/src/main.rs:10
let x = \"PLAN.md\";
```
";
        let out = linkify_markdown(md);
        assert!(
            out.contains("[`crates/tempest-ui/src/history_view.rs:78`](crates/tempest-ui/src/history_view.rs#L78)"),
            "{out}"
        );
        assert!(out.contains("[`main.c`](main.c)"), "{out}");
        assert!(out.contains("[`src/lib.rs`:42](src/lib.rs#L42)"), "{out}");
        assert!(out.contains("[PLAN.md](PLAN.md)"), "{out}");
        // Existing links stay untouched (not double-wrapped).
        assert!(out.contains(", [existing](file:///tmp/a.rs#L5),"), "{out}");
        assert!(out.contains("and [web](https://example.com)."), "{out}");
        // Shell commands in inline code stay untouched.
        assert!(out.contains("Command `cargo test -p tempest-core` should"), "{out}");
        // Fenced code blocks stay completely untouched.
        assert!(
            out.contains("```rust\n// Inside fenced code block: crates/tempest-app/src/main.rs:10\nlet x = \"PLAN.md\";\n```"),
            "{out}"
        );

        // Multi-byte UTF-8, blockquotes, lists, and GFM tables all linkify cleanly.
        let rich = "\
> 🎉 Olá — updated `crates/app/src/main.rs:12` and scripts/bundle.sh!

- Item 1: see `docs/Design Notes.md:7`
- Item 2: file:///Users/mflower/repo/Cargo.toml#L3

| File | Notes |
| --- | --- |
| `src/lib.rs:9` | crates/core/src/files.rs |
";
        let rich_out = linkify_markdown(rich);
        assert!(
            rich_out.contains("[`crates/app/src/main.rs:12`](crates/app/src/main.rs#L12)"),
            "{rich_out}"
        );
        assert!(rich_out.contains("[scripts/bundle.sh](scripts/bundle.sh)"), "{rich_out}");
        assert!(
            rich_out.contains("[`docs/Design Notes.md:7`](docs/Design%20Notes.md#L7)"),
            "{rich_out}"
        );
        assert!(
            rich_out.contains(
                "[file:///Users/mflower/repo/Cargo.toml#L3](/Users/mflower/repo/Cargo.toml#L3)"
            ),
            "{rich_out}"
        );
        assert!(rich_out.contains("| [`src/lib.rs:9`](src/lib.rs#L9) | [crates/core/src/files.rs](crates/core/src/files.rs) |"), "{rich_out}");
    }

    #[test]
    fn resolves_local_files_relative_git_diff_sandbox_and_unique_basenames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/app/src")).unwrap();
        std::fs::create_dir_all(root.join("crates/core/src")).unwrap();
        let unique = root.join("crates/app/src/terminal_view.rs");
        let dup1 = root.join("crates/app/src/lib.rs");
        let dup2 = root.join("crates/core/src/lib.rs");
        std::fs::write(&unique, "// terminal_view\n").unwrap();
        std::fs::write(&dup1, "// app lib\n").unwrap();
        std::fs::write(&dup2, "// core lib\n").unwrap();

        let root_str = root.to_string_lossy().into_owned();
        let roots = vec![root_str.clone()];

        // Direct relative path.
        assert_eq!(
            resolve_local_file(
                &FileRef::new("crates/app/src/terminal_view.rs", Some(10)),
                &roots,
                false,
            ),
            ResolvedFile::Found(unique.to_string_lossy().into_owned())
        );

        // Git diff `b/...` prefix fallback.
        assert_eq!(
            resolve_local_file(
                &FileRef::new("b/crates/app/src/terminal_view.rs", None),
                &roots,
                false,
            ),
            ResolvedFile::Found(unique.to_string_lossy().into_owned())
        );

        // Cloud sandbox `/workspace/...` strip when enabled.
        assert_eq!(
            resolve_local_file(
                &FileRef::new("/workspace/crates/app/src/terminal_view.rs", Some(5)),
                &roots,
                true,
            ),
            ResolvedFile::Found(unique.to_string_lossy().into_owned())
        );

        // Unique bare filename resolves to `crates/app/src/terminal_view.rs`!
        assert_eq!(
            resolve_local_file(&FileRef::new("terminal_view.rs", Some(642)), &roots, false),
            ResolvedFile::Found(unique.to_string_lossy().into_owned())
        );

        // Ambiguous bare filename reports ambiguity instead of guessing.
        assert_eq!(
            resolve_local_file(&FileRef::new("lib.rs", Some(1)), &roots, false),
            ResolvedFile::Ambiguous { name: "lib.rs".into(), count: 2 }
        );

        // Directory reports Directory.
        assert_eq!(
            resolve_local_file(&FileRef::new("crates/app/src", None), &roots, false),
            ResolvedFile::Directory(root.join("crates/app/src").to_string_lossy().into_owned())
        );

        // Percent-encoded unsafe schemes, `/dev`/`/proc` traversals, and `?` filenames.
        assert_eq!(parse_markdown_link("javascript%3Aalert(1)"), None);
        assert_eq!(classify_osc8("javascript%3Aalert(1)"), None);
        assert_eq!(parse_markdown_link("file:///tmp/../dev/zero"), None);
        assert_eq!(parse_markdown_link("/tmp/../dev/fd/0"), None);
        let q_ref = FileRef::new("docs/What? Why.md", Some(12));
        let encoded = encode_markdown_file_dest(&q_ref);
        assert_eq!(parse_markdown_link(&encoded), Some(ChatLink::File(q_ref)));
    }

    #[test]
    fn handles_unicode_mounts_shell_commands_symlinks_uri_limits_and_large_repos() {
        // 1. Non-ASCII UTF-8 filenames survive Markdown linkification intact (F1 / F17).
        let md = linkify_markdown("Updated `docs/café.md:14` and 日本語/ノート.md.");
        assert_eq!(
            md,
            "Updated [`docs/café.md:14`](docs/café.md#L14) and [日本語/ノート.md](日本語/ノート.md)."
        );
        assert_eq!(
            parse_markdown_link("docs/café.md#L14"),
            Some(ChatLink::File(FileRef::new("docs/café.md", Some(14))))
        );

        // 2. Shell commands in inline code or terminal backticks are not turned into
        //    a single spaced filename, while `src/main.rs` inside terminal backticks
        //    remains clickable on its own (F7 / F20).
        let shell_md = "Run `cat src/main.rs`, `cp a.rs src/b.rs`, or `./scripts/run.py src/b.rs`.";
        assert_eq!(linkify_markdown(shell_md), shell_md);
        let term_chars: Vec<char> = "Run `cat src/main.rs` now".chars().collect();
        let src_idx = "Run `cat ".chars().count() + 2;
        assert_eq!(
            classify_terminal_line(&term_chars, src_idx).map(|(_, l)| l),
            Some(ChatLink::File(FileRef::new("src/main.rs", None)))
        );

        // 3. Four-part diagnostic range `src/lib.rs:42:10-45:2` parses path + start line (F22).
        let diag_links = find_text_links("error at src/lib.rs:42:10-45:2 and `src/a.rs`:12:3-15:8");
        assert_eq!(
            diag_links.iter().map(|(_, l)| l.clone()).collect::<Vec<_>>(),
            vec![
                ChatLink::File(FileRef::new("src/lib.rs", Some(42))),
                ChatLink::File(FileRef::new("src/a.rs", Some(12))),
            ]
        );

        // 4. Tempest `ssh://machine/path` links parse across OSC 8, Markdown, and prose (F9),
        //    while non-Tempest `ssh://user@host/path` is rejected.
        assert_eq!(
            parse_markdown_link("ssh://devbox/srv/repo/src/lib.rs#L42"),
            Some(ChatLink::File(FileRef::new("ssh://devbox/srv/repo/src/lib.rs", Some(42))))
        );
        assert_eq!(
            find_text_links("Opened ssh://devbox/srv/repo/src/lib.rs:42."),
            vec![(
                7..42,
                ChatLink::File(FileRef::new("ssh://devbox/srv/repo/src/lib.rs", Some(42))),
            )]
        );
        assert_eq!(parse_markdown_link("ssh://git@github.com/org/repo.git"), None);

        // 5. Explicit `file://` and editor URIs enforce `MAX_PATH_BYTES` (F21),
        //    and non-local `file://host/...` authorities do not open local files (F8).
        let overlong = format!("file:///tmp/{}", "a".repeat(MAX_PATH_BYTES + 1));
        assert_eq!(classify_osc8(&overlong), None);
        let overlong_vs = format!("vscode://file/tmp/{}", "a".repeat(MAX_PATH_BYTES + 1));
        assert_eq!(classify_osc8(&overlong_vs), None);
        let remote_uri = classify_osc8("file://unconnected-box.corp/etc/hosts");
        let Some(ChatLink::File(remote_ref)) = remote_uri else {
            panic!("expected FileRef with host");
        };
        assert_eq!(remote_ref.host.as_deref(), Some("unconnected-box.corp"));
        assert!(matches!(resolve_local_file(&remote_ref, &[], false), ResolvedFile::Error(_)));

        // 6. Managed Agents `/workspace/repo/...` default mount, custom `mount_path`,
        //    directory symlink `docs/../notes.md` traversal (F10, F18), and > 5,000
        //    file basename ambiguity/discovery (F6 / F19).
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(shared.join("manual")).unwrap();
        let target_main = project.join("src/main.rs");
        std::fs::write(&target_main, "fn main() {}\n").unwrap();
        std::fs::write(project.join("notes.md"), "project notes\n").unwrap();
        let shared_notes = shared.join("notes.md");
        std::fs::write(&shared_notes, "shared notes\n").unwrap();
        std::os::unix::fs::symlink(shared.join("manual"), project.join("docs")).unwrap();

        let roots = vec![project.to_string_lossy().into_owned()];
        assert_eq!(
            resolve_local_file(&FileRef::new("/workspace/repo/src/main.rs", Some(1)), &roots, true,),
            ResolvedFile::Found(target_main.to_string_lossy().into_owned())
        );
        assert_eq!(
            resolve_local_file_with_mounts(
                &FileRef::new("/opt/custom/checkout/src/main.rs", Some(1)),
                &roots,
                true,
                &["/opt/custom/checkout".to_owned()],
            ),
            ResolvedFile::Found(target_main.to_string_lossy().into_owned())
        );
        assert_eq!(
            resolve_local_file(&FileRef::new("docs/../notes.md", None), &roots, false),
            ResolvedFile::Found(
                shared_notes.canonicalize().unwrap().to_string_lossy().into_owned()
            )
        );

        // Create > MAX_FILES (5,005) filler files in `b/`, plus `a/widget.rs` and `z/widget.rs`
        // and a unique `z/only_after_limit.rs`.
        let big = dir.path().join("big");
        std::fs::create_dir_all(big.join("a")).unwrap();
        std::fs::create_dir_all(big.join("b")).unwrap();
        std::fs::create_dir_all(big.join("z")).unwrap();
        std::fs::write(big.join("a/widget.rs"), "").unwrap();
        for n in 0..5005 {
            std::fs::write(big.join(format!("b/f{n:04}.txt")), "").unwrap();
        }
        std::fs::write(big.join("z/widget.rs"), "").unwrap();
        let late_unique = big.join("z/only_after_limit.rs");
        std::fs::write(&late_unique, "").unwrap();
        let big_roots = vec![big.to_string_lossy().into_owned()];
        assert_eq!(
            resolve_local_file(&FileRef::new("widget.rs", None), &big_roots, false),
            ResolvedFile::Ambiguous { name: "widget.rs".into(), count: 2 }
        );
        assert_eq!(
            resolve_local_file(&FileRef::new("only_after_limit.rs", None), &big_roots, false),
            ResolvedFile::Found(late_unique.to_string_lossy().into_owned())
        );

        // 7. Dotted project/bundle directories and bare C/ObjC/Assembly/R filenames in prose.
        let bundle_and_c = find_text_links(
            "Updated main.c, config.h, AppDelegate.m, boot.S, plot.R, MyApp.xcodeproj/project.pbxproj, app.xcodeproj/project.pbxproj, MyApp.xcworkspace/contents.xcworkspacedata, MyApp.app/Contents/Info.plist, and myapp.app/Contents/Info.plist.",
        );
        let paths: Vec<String> = bundle_and_c
            .into_iter()
            .filter_map(|(_, l)| match l {
                ChatLink::File(f) => Some(f.path),
                ChatLink::Web(_) => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "main.c",
                "config.h",
                "AppDelegate.m",
                "boot.S",
                "plot.R",
                "MyApp.xcodeproj/project.pbxproj",
                "app.xcodeproj/project.pbxproj",
                "MyApp.xcworkspace/contents.xcworkspacedata",
                "MyApp.app/Contents/Info.plist",
                "myapp.app/Contents/Info.plist",
            ]
        );
    }
}
