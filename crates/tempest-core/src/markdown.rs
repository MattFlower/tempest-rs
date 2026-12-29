//! Markdown and Mermaid as pages: each a whole HTML document that needs
//! nothing from the network, for the browser pane to show.
//!
//! Markdown is rendered here; only Mermaid, which needs a DOM, runs in
//! the page, from a copy of mermaid.js that is built into the program.

use serde::{Deserialize, Serialize};

/// tempest2's stylesheet for rendered markdown.
const STYLE: &str = include_str!("../assets/markdown.css");

/// mermaid.js 12.4.0 (MIT; see `assets/mermaid.LICENSE`).
const MERMAID: &str = include_str!("../assets/mermaid.min.js");

/// Maximum number of characters carried from a single markdown text
/// selection (bounded before WebKit IPC and again on parse).
pub const MAX_SELECTION_CHARS: usize = 32_768;

/// Watches text selection in a rendered markdown document and reports the
/// selected passage and its nearest 1-based `data-source-line` through
/// the isolated `tempest.client` content world.
pub const MARKDOWN_SELECTION_SCRIPT: &str = r#"(() => {
  if (window.top !== window) {
    return;
  }
  const world = window;
  if (world.__tempestMdSelection) {
    world.__tempestMdSelection.stop();
  }
  const handler = world.webkit && world.webkit.messageHandlers && world.webkit.messageHandlers.tempestPicker;
  if (!handler) {
    return;
  }
  const MAX_CHARS = 32768;
  let lastKey = "";
  const post = (message) => {
    try {
      handler.postMessage(JSON.stringify(message));
    } catch (_) {}
  };
  const findSourceLine = (sel) => {
    if (!sel || sel.rangeCount === 0) {
      return null;
    }
    const range = sel.getRangeAt(0);
    let node = range.startContainer || sel.anchorNode;
    if (node && node.nodeType === 1 && node.childNodes && range.startOffset < node.childNodes.length) {
      node = node.childNodes[range.startOffset];
    }
    while (node && node !== document.body) {
      if (node.nodeType === 1) {
        const attr = node.getAttribute("data-source-line");
        if (attr) {
          const parsed = parseInt(attr, 10);
          if (Number.isFinite(parsed) && parsed > 0) {
            return parsed;
          }
        }
      }
      node = node.parentElement || node.parentNode;
    }
    return null;
  };
  const report = () => {
    const sel = window.getSelection();
    let text = sel ? sel.toString().trim() : "";
    if (text && sel.rangeCount > 0) {
      if (text.length > MAX_CHARS) {
        text = text.slice(0, MAX_CHARS - 1) + "…";
      }
      const sourceLine = findSourceLine(sel);
      const key = `${sourceLine ?? ""}\0${text}`;
      if (key === lastKey) {
        return;
      }
      lastKey = key;
      post({ kind: "markdown_selection", text, sourceLine });
    } else if (lastKey !== "") {
      lastKey = "";
      post({ kind: "markdown_selection_clear" });
    }
  };
  const onMouseUp = (event) => {
    if (!event || !event.isTrusted) {
      return;
    }
    report();
  };
  const onKeyUp = (event) => {
    if (!event || !event.isTrusted) {
      return;
    }
    if (
      event.key === "Shift" ||
      event.key === "Escape" ||
      (typeof event.key === "string" && event.key.startsWith("Arrow")) ||
      ((event.metaKey || event.ctrlKey) && (event.key === "a" || event.key === "A"))
    ) {
      report();
    }
  };
  document.addEventListener("mouseup", onMouseUp);
  document.addEventListener("keyup", onKeyUp);
  world.__tempestMdSelection = {
    clear() {
      const sel = window.getSelection();
      if (sel) {
        sel.removeAllRanges();
      }
      lastKey = "";
    },
    report,
    stop() {
      document.removeEventListener("mouseup", onMouseUp);
      document.removeEventListener("keyup", onKeyUp);
      if (world.__tempestMdSelection) {
        delete world.__tempestMdSelection;
      }
    },
  };
})();"#;

/// Clears the current text selection in a rendered markdown document and
/// resets the selection watcher's deduplication state.
pub const CLEAR_MARKDOWN_SELECTION_SCRIPT: &str = "if (window.__tempestMdSelection) { window.__tempestMdSelection.clear(); } else if (window.getSelection) { window.getSelection().removeAllRanges(); }";

/// Longest anchor text a [`ScrollAnchor`] carries, in characters.
const MAX_ANCHOR_TEXT_CHARS: usize = 200;

/// Watches where a rendered markdown document is scrolled to and reports
/// it, a moment after scrolling stops, through the same isolated content
/// world as [`MARKDOWN_SELECTION_SCRIPT`]: the topmost visible block
/// (its `data-source-line`, its opening text and how far its top is from
/// the top of the view), the scroll offset, and whether the view is at
/// the end of the document. The viewer keeps the latest report so that
/// [`restore_scroll_script`] can put the view back after the file changes
/// and the page is loaded again.
pub const MARKDOWN_SCROLL_SCRIPT: &str = r#"(() => {
  if (window.top !== window) {
    return;
  }
  const world = window;
  if (world.__tempestMdScroll) {
    world.__tempestMdScroll.stop();
  }
  const handler = world.webkit && world.webkit.messageHandlers && world.webkit.messageHandlers.tempestPicker;
  if (!handler) {
    return;
  }
  const lineOf = (el) => {
    const parsed = parseInt(el.getAttribute("data-source-line"), 10);
    return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
  };
  // The innermost block that reaches into the view at its top.
  const topBlock = () => {
    let scope = document;
    let found = null;
    for (;;) {
      let next = null;
      for (const el of scope.querySelectorAll("[data-source-line]")) {
        if (el.getBoundingClientRect().bottom > 0) {
          next = el;
          break;
        }
      }
      if (!next || next === found) {
        return found;
      }
      found = next;
      scope = next;
    }
  };
  const report = () => {
    const y = window.scrollY;
    const root = document.documentElement;
    const atBottom = y > 0 && y + window.innerHeight >= root.scrollHeight - 2;
    const el = topBlock();
    const message = { kind: "markdown_scroll", y, atBottom, line: null, text: "", offset: 0 };
    if (el) {
      message.line = lineOf(el);
      message.text = (el.textContent || "").trim().slice(0, 200);
      message.offset = el.getBoundingClientRect().top;
    }
    try {
      handler.postMessage(JSON.stringify(message));
    } catch (_) {}
  };
  let timer = null;
  const onScroll = () => {
    if (timer !== null) {
      clearTimeout(timer);
    }
    timer = setTimeout(() => {
      timer = null;
      report();
    }, 150);
  };
  window.addEventListener("scroll", onScroll, { passive: true });
  world.__tempestMdScroll = {
    report,
    stop() {
      window.removeEventListener("scroll", onScroll);
      if (timer !== null) {
        clearTimeout(timer);
      }
      delete world.__tempestMdScroll;
    },
  };
})();"#;

/// Where a rendered markdown document was scrolled to, as
/// [`MARKDOWN_SCROLL_SCRIPT`] reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScrollAnchor {
    /// The `data-source-line` of the topmost visible block.
    #[serde(default)]
    pub line: Option<usize>,
    /// The opening text of that block, to find it again when lines above
    /// it were added or taken away.
    #[serde(default)]
    pub text: String,
    /// How far the block's top was from the top of the view, in CSS
    /// pixels (negative when it began above the view).
    #[serde(default)]
    pub offset: f64,
    /// The document's scroll offset, for when no block is found.
    #[serde(default)]
    pub y: f64,
    /// The view was at the end of the document: it stays at the end, so
    /// text added there comes into view.
    #[serde(rename = "atBottom", default)]
    pub at_bottom: bool,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum RawScrollMessage {
    #[serde(rename = "markdown_scroll")]
    Scroll(ScrollAnchor),
}

impl ScrollAnchor {
    /// Parse a message from [`MARKDOWN_SCROLL_SCRIPT`]; `None` for any
    /// other message, or one whose numbers are not finite.
    pub fn parse(json: &str) -> Option<Self> {
        let RawScrollMessage::Scroll(mut anchor) = serde_json::from_str(json).ok()?;
        if !anchor.offset.is_finite() || !anchor.y.is_finite() {
            return None;
        }
        anchor.line = anchor.line.filter(|&line| line > 0);
        anchor.y = anchor.y.max(0.);
        anchor.text = cap_chars(anchor.text.trim(), MAX_ANCHOR_TEXT_CHARS);
        Some(anchor)
    }
}

/// A script, for the same content world, that puts a freshly loaded
/// document back where `anchor` says it was: at its end if it was at the
/// end, else with the same block at the same height (the block found by
/// its text, nearest its old line, or failing that the last block at or
/// before its old line), else at the same scroll offset. Pictures and
/// diagrams that finish later move what is below them, so the place is
/// kept as the page grows until the user scrolls or a few seconds pass.
pub fn restore_scroll_script(anchor: &ScrollAnchor) -> String {
    let anchor = serde_json::to_string(anchor).unwrap_or_else(|_| "null".to_owned());
    format!(
        r#"(() => {{
  const a = {anchor};
  if (!a || window.top !== window) {{
    return;
  }}
  const lineOf = (el) => {{
    const parsed = parseInt(el.getAttribute("data-source-line"), 10);
    return Number.isFinite(parsed) ? parsed : 0;
  }};
  const find = () => {{
    const blocks = Array.from(document.querySelectorAll("[data-source-line]"));
    if (a.text) {{
      let best = null;
      let distance = Infinity;
      for (const el of blocks) {{
        if ((el.textContent || "").trim().slice(0, 200) !== a.text) {{
          continue;
        }}
        const d = a.line === null ? 0 : Math.abs(lineOf(el) - a.line);
        // Ties go to the later, innermost block.
        if (d <= distance) {{
          best = el;
          distance = d;
        }}
      }}
      if (best) {{
        return best;
      }}
    }}
    if (a.line !== null) {{
      let best = null;
      let bestLine = 0;
      for (const el of blocks) {{
        const line = lineOf(el);
        if (line <= a.line && line >= bestLine) {{
          best = el;
          bestLine = line;
        }}
      }}
      return best;
    }}
    return null;
  }};
  const place = () => {{
    const root = document.documentElement;
    if (a.atBottom) {{
      window.scrollTo(0, root.scrollHeight);
      return;
    }}
    const el = find();
    if (el) {{
      window.scrollTo(0, window.scrollY + el.getBoundingClientRect().top - a.offset);
    }} else {{
      window.scrollTo(0, a.y);
    }}
  }};
  place();
  const observer = new ResizeObserver(place);
  observer.observe(document.body);
  const done = () => {{
    observer.disconnect();
    for (const name of ["wheel", "keydown", "mousedown", "touchstart"]) {{
      window.removeEventListener(name, done, true);
    }}
  }};
  for (const name of ["wheel", "keydown", "mousedown", "touchstart"]) {{
    window.addEventListener(name, done, true);
  }}
  setTimeout(done, 3000);
}})();"#
    )
}

/// Whether `actual` refers to the same document as `expected`, ignoring any
/// `#fragment` (so in-document heading jumps still match the preview file).
pub fn is_same_document_url(actual: &str, expected: &str) -> bool {
    let actual = actual.split('#').next().unwrap_or("");
    let expected = expected.split('#').next().unwrap_or("");
    !expected.is_empty() && actual == expected
}

/// Strip 7-bit ESC and 8-bit C1 terminal escape sequences and control
/// characters from `text`, normalizing CR/CRLF to LF while preserving
/// intentional newlines and tabs. CAN (`\x18`) and SUB (`\x1a`) end a sequence,
/// as in a terminal, and what follows them stays.
pub fn sanitize_terminal_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // 8-bit C1 CSI (U+009B).
            '\u{009b}' => {
                for c in chars.by_ref() {
                    if matches!(c, '@'..='~' | '\x18' | '\x1a') {
                        break;
                    }
                }
            }
            // 8-bit C1 OSC (U+009D), ended by BEL, C1 ST, or ESC \.
            '\u{009d}' => {
                while let Some(c) = chars.next() {
                    if matches!(c, '\x07' | '\u{009c}' | '\x18' | '\x1a') {
                        break;
                    }
                    if c == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // 8-bit C1 DCS, SOS, PM, APC: ended by ST.
            '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                while let Some(c) = chars.next() {
                    if matches!(c, '\u{009c}' | '\x18' | '\x1a') {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if matches!(c, '@'..='~' | '\x18' | '\x1a') {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if matches!(c, '\x07' | '\u{009c}' | '\x18' | '\x1a') {
                            break;
                        }
                        if c == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if matches!(c, '\u{009c}' | '\x18' | '\x1a') {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Character sets and the like: any number of these, then one
                // that ends it (`ESC ( B`, `ESC $ ( D`, `ESC SP G`).
                Some(' '..='/') => {
                    while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                    chars.next_if(|c| ('0'..='~').contains(c));
                }
                Some('0'..='~') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn cap_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut short: String = kept.chars().take(max_chars.saturating_sub(1)).collect();
        short.push('…');
        short
    } else {
        kept
    }
}

/// A passage selected in a rendered markdown document, with the 1-based
/// line number of its enclosing block in the source file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct MarkdownSelection {
    pub text: String,
    #[serde(rename = "sourceLine", default)]
    pub source_line: Option<usize>,
}

/// Messages posted by [`MARKDOWN_SELECTION_SCRIPT`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectionMessage {
    Selected(MarkdownSelection),
    Cleared,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum RawSelectionMessage {
    #[serde(rename = "markdown_selection")]
    Selected {
        #[serde(default)]
        text: String,
        #[serde(rename = "sourceLine", default)]
        source_line: Option<usize>,
    },
    #[serde(rename = "markdown_selection_clear")]
    Cleared,
}

impl SelectionMessage {
    /// Parse a message from [`MARKDOWN_SELECTION_SCRIPT`]. Returns `None`
    /// for messages that are not markdown selection events (such as
    /// browser element picks).
    pub fn parse(json: &str) -> Option<Self> {
        let raw: RawSelectionMessage = serde_json::from_str(json).ok()?;
        match raw {
            RawSelectionMessage::Cleared => Some(Self::Cleared),
            RawSelectionMessage::Selected { text, source_line } => {
                let text = text.trim();
                if text.is_empty() {
                    Some(Self::Cleared)
                } else {
                    Some(Self::Selected(MarkdownSelection {
                        text: cap_chars(text, MAX_SELECTION_CHARS),
                        source_line: source_line.filter(|&line| line > 0),
                    }))
                }
            }
        }
    }
}

/// Format the prompt sent to an agent about a selected markdown passage.
///
/// Matches tempest2's `askClaudeAboutSelection`:
/// `Regarding this excerpt from \`<fileName>\` (line <N>):\n\n"""\n<text>\n"""\n\n`
/// with any user question appended after the blank line. All fields are
/// sanitized of terminal escape sequences and control characters so every
/// sink (Send, Paste, Copy, and Start Claude) is safe.
pub fn format_selection_prompt(
    file_path: &str,
    selection: &MarkdownSelection,
    question: Option<&str>,
) -> String {
    let raw_name =
        file_path.rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(file_path);
    let file_name: String = sanitize_terminal_text(raw_name)
        .chars()
        .map(|c| if matches!(c, '\n' | '\t') { ' ' } else { c })
        .collect();
    let excerpt = sanitize_terminal_text(&selection.text);
    let line_ref = match selection.source_line {
        Some(line) if line > 0 => format!(" (line {line})"),
        _ => String::new(),
    };
    let mut prompt = format!(
        "Regarding this excerpt from `{file_name}`{line_ref}:\n\n\"\"\"\n{excerpt}\n\"\"\"\n\n"
    );
    if let Some(question) = question {
        let clean = sanitize_terminal_text(question);
        let trimmed = clean.trim();
        if !trimmed.is_empty() {
            prompt.push_str(trimmed);
        }
    }
    prompt
}

/// Short label for the Ask bar pill: `README.md:42` (or `README.md`),
/// plus a brief one-line snippet of the selected text (bounded to O(1)
/// work regardless of selection length).
pub fn selection_summary(file_path: &str, selection: &MarkdownSelection) -> String {
    let raw_name =
        file_path.rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(file_path);
    let file_name: String = sanitize_terminal_text(raw_name)
        .chars()
        .map(|c| if matches!(c, '\n' | '\t') { ' ' } else { c })
        .collect();
    let location = match selection.source_line {
        Some(line) if line > 0 => format!("{file_name}:{line}"),
        _ => file_name,
    };
    const MAX_SNIPPET: usize = 36;
    let mut snippet = String::with_capacity(MAX_SNIPPET + 4);
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;
    for c in selection.text.chars() {
        if c.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if c.is_control() {
            continue;
        }
        if pending_space {
            if count >= MAX_SNIPPET {
                truncated = true;
                break;
            }
            snippet.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= MAX_SNIPPET {
            truncated = true;
            break;
        }
        snippet.push(c);
        count += 1;
    }
    if snippet.is_empty() {
        return location;
    }
    if truncated {
        let mut short: String = snippet.chars().take(MAX_SNIPPET - 1).collect();
        short.push('…');
        snippet = short;
    }
    format!("{location} · “{snippet}”")
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Whether an HTML tag name is a block-level element that should carry
/// `data-source-line`, matching tempest2's markdown-it source_lines rule.
fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "pre"
            | "blockquote"
            | "ul"
            | "ol"
            | "li"
            | "table"
            | "thead"
            | "tbody"
            | "tr"
            | "th"
            | "td"
            | "hr"
            | "div"
            | "section"
            | "dl"
            | "dt"
            | "dd"
    )
}

/// Replace `data-sourcepos="start:col-end:col"` attributes emitted by
/// comrak on HTML opening tags with tempest2's `data-source-line="start"`
/// on block-level elements (stripping `data-sourcepos` from inline tags).
/// Text outside HTML tags is left untouched.
fn sourcepos_to_source_line(html: &str) -> String {
    const ATTR: &str = "data-sourcepos=\"";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after_lt = &rest[open..];
        let tag_len = find_tag_end(after_lt);
        let tag = &after_lt[..tag_len];
        if tag.starts_with("</") || tag.starts_with("<!") || !tag.contains(ATTR) {
            out.push_str(tag);
        } else {
            let name = tag_name(tag);
            rewrite_tag_sourcepos(tag, is_block_tag(&name), &mut out);
        }
        rest = &after_lt[tag_len..];
    }
    out.push_str(rest);
    out
}

fn tag_name(tag: &str) -> String {
    tag[1..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn find_tag_end(text: &str) -> usize {
    let mut quote: Option<char> = None;
    for (at, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return at + 1,
            _ => {}
        }
    }
    text.len()
}

fn rewrite_tag_sourcepos(tag: &str, keep_line: bool, out: &mut String) {
    const ATTR: &str = "data-sourcepos=\"";
    let mut rest = tag;
    while let Some(at) = rest.find(ATTR) {
        let preceded_by_ws = at > 0 && rest.as_bytes()[at - 1].is_ascii_whitespace();
        if !preceded_by_ws {
            out.push_str(&rest[..at + ATTR.len()]);
            rest = &rest[at + ATTR.len()..];
            continue;
        }
        let after_attr = &rest[at + ATTR.len()..];
        let Some(end_quote) = after_attr.find('"') else {
            out.push_str(rest);
            return;
        };
        let value = &after_attr[..end_quote];
        let line = value.split(':').next().unwrap_or_default();
        if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) {
            if keep_line {
                out.push_str(&rest[..at]);
                out.push_str("data-source-line=\"");
                out.push_str(line);
                out.push('"');
            } else {
                // Drop the preceding whitespace along with the attribute.
                out.push_str(&rest[..at - 1]);
            }
        } else {
            out.push_str(&rest[..at + ATTR.len() + end_quote + 1]);
        }
        rest = &after_attr[end_quote + 1..];
    }
    out.push_str(rest);
}

/// The markdown as HTML: GitHub's flavour, with any HTML written in it
/// left out, so that a document cannot run scripts in the page, and with
/// 1-based `data-source-line` attributes on block elements.
pub fn render_markdown(markdown: &str) -> String {
    let mut options = comrak::Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.extension.front_matter_delimiter = Some("---".to_owned());
    options.render.sourcepos = true;
    // Code in a named language is coloured (the app is dark, and so is
    // the theme). The grammars are read once.
    static COLOURS: std::sync::OnceLock<comrak::plugins::syntect::SyntectAdapter> =
        std::sync::OnceLock::new();
    let colours = COLOURS.get_or_init(|| {
        comrak::plugins::syntect::SyntectAdapterBuilder::new().theme("base16-ocean.dark").build()
    });
    let mut plugins = comrak::options::Plugins::default();
    plugins.render.codefence_syntax_highlighter = Some(colours);
    let html = comrak::markdown_to_html_with_plugins(markdown, &options, &plugins);
    sourcepos_to_source_line(&html)
}

/// Rendered markdown with each picture named by a relative path given
/// its place under `directory`. An address, an absolute path and a
/// picture carried in the document itself are left alone.
fn with_local_images(html: &str, directory: &std::path::Path) -> String {
    const OPENING: &str = "<img src=\"";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(OPENING) {
        let (before, after) = rest.split_at(at + OPENING.len());
        out.push_str(before);
        let end = after.find('"').unwrap_or(after.len());
        let source = &after[..end];
        let relative = !source.is_empty()
            && !source.starts_with(['/', '#'])
            && !source.split(['/', '?', '#']).next().is_some_and(|first| first.contains(':'));
        if relative {
            // The source is HTML-escaped and may be percent-encoded; the
            // path wanted is neither.
            let plain = source
                .replace("&quot;", "\"")
                .replace("&#x27;", "'")
                .replace("&#39;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            let (path, suffix) = match plain.find(['?', '#']) {
                Some(cut) => plain.split_at(cut),
                None => (plain.as_str(), ""),
            };
            let path = crate::url_utils::percent_decode(path);
            let file = directory.join(path);
            out.push_str(&escape_html(&crate::url_utils::file_url(&file.to_string_lossy())));
            out.push_str(&escape_html(suffix));
        } else {
            out.push_str(source);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// The script that turns `mermaid` code blocks into diagrams.
const RUN_MERMAID_BLOCKS: &str = r#"(function() {
  mermaid.initialize({
    startOnLoad: false,
    theme: window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'default'
  });
  document.querySelectorAll('pre > code.language-mermaid').forEach(function(el) {
    var pre = el.parentElement;
    var div = document.createElement('div');
    div.className = 'mermaid';
    if (pre.hasAttribute('data-source-line')) {
      div.setAttribute('data-source-line', pre.getAttribute('data-source-line'));
    }
    div.textContent = el.textContent;
    pre.replaceWith(div);
  });
  mermaid.run();
})();"#;

/// A whole page for a markdown document. mermaid.js is included only
/// when the document has a diagram in it.
pub fn build_markdown_html(markdown: &str, title: &str) -> String {
    build_markdown_html_in(markdown, title, None)
}

/// The same for a document that is a file in `directory`: a picture it
/// names by a relative path is looked for from there, as the document's
/// author meant, not from wherever the page is kept.
pub fn build_markdown_html_in(
    markdown: &str,
    title: &str,
    directory: Option<&std::path::Path>,
) -> String {
    let mut body = render_markdown(markdown);
    if let Some(directory) = directory {
        body = with_local_images(&body, directory);
    }
    let scripts = if body.contains("class=\"language-mermaid\"") {
        format!("<script>{MERMAID}</script>\n<script>\n{RUN_MERMAID_BLOCKS}\n</script>\n")
    } else {
        String::new()
    };
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n{body}{scripts}</body>\n</html>\n",
        escape_html(title)
    )
}

const MERMAID_PAGE_STYLE: &str = r#":root { color-scheme: light dark; }
@media (prefers-color-scheme: light) {
  :root {
    --bg: #f6f3ee;
    --text: #3d3a35;
    --bar-bg: rgba(255, 253, 249, 0.92);
    --bar-border: rgba(61, 58, 53, 0.16);
    --btn-hover: rgba(61, 58, 53, 0.08);
    --btn-active: rgba(59, 130, 246, 0.16);
    --btn-active-text: #1d4ed8;
    --shadow: 0 4px 16px rgba(0, 0, 0, 0.10);
  }
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #28272c;
    --text: #d6d2c8;
    --bar-bg: rgba(32, 31, 36, 0.92);
    --bar-border: rgba(214, 210, 200, 0.16);
    --btn-hover: rgba(214, 210, 200, 0.10);
    --btn-active: rgba(137, 180, 250, 0.20);
    --btn-active-text: #89b4fa;
    --shadow: 0 4px 18px rgba(0, 0, 0, 0.36);
  }
}
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden; }
body {
  background: var(--bg); color: var(--text);
  font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', 'Inter', system-ui, sans-serif;
}
#diagram-viewport {
  position: fixed; inset: 0; overflow: auto;
  cursor: grab;
}
#diagram-viewport.dragging { cursor: grabbing; user-select: none; }
.stage {
  min-width: 100%; min-height: 100%;
  display: flex;
  padding: 32px 32px 80px 32px;
}
.mermaid { margin: auto; flex: none; text-align: center; }
.mermaid svg { display: block; max-width: none; }
#diagram-controls {
  position: fixed; right: 16px; bottom: 16px; z-index: 20;
  display: flex; align-items: center; gap: 2px;
  padding: 4px; border-radius: 10px;
  background: var(--bar-bg); border: 1px solid var(--bar-border);
  box-shadow: var(--shadow);
  backdrop-filter: blur(10px); -webkit-backdrop-filter: blur(10px);
}
#diagram-controls[hidden] { display: none; }
#diagram-controls button {
  appearance: none; border: none; background: transparent; color: var(--text);
  font: 500 12px/1 -apple-system, BlinkMacSystemFont, 'SF Pro Text', system-ui, sans-serif;
  height: 28px; min-width: 28px; padding: 0 8px; border-radius: 6px;
  cursor: pointer; display: inline-flex; align-items: center; justify-content: center;
}
#diagram-controls button:hover:not(:disabled) { background: var(--btn-hover); }
#diagram-controls button:disabled { opacity: 0.38; cursor: default; }
#diagram-controls button.active { background: var(--btn-active); color: var(--btn-active-text); }
#diagram-controls .zoom-level { min-width: 52px; font-variant-numeric: tabular-nums; }
#diagram-controls .sep { width: 1px; height: 16px; margin: 0 2px; background: var(--bar-border); }
.error {
  margin: auto;
  color: #c94a4a; font-family: 'SF Mono', Menlo, Consolas, monospace;
  font-size: 13px; white-space: pre-wrap; padding: 16px;
  border: 1px solid #c94a4a; border-radius: 8px; background: rgba(201,74,74,0.08);
}
"#;

const RUN_MERMAID_PAGE: &str = r#"(async function() {
  var viewport = document.getElementById('diagram-viewport');
  var controls = document.getElementById('diagram-controls');
  var zoomOutBtn = document.getElementById('zoom-out');
  var zoomResetBtn = document.getElementById('zoom-reset');
  var zoomInBtn = document.getElementById('zoom-in');
  var zoomFitBtn = document.getElementById('zoom-fit');
  var STEPS = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4];
  var MIN_SCALE = STEPS[0];
  var MAX_SCALE = STEPS[STEPS.length - 1];
  try {
    mermaid.initialize({
      startOnLoad: false,
      securityLevel: 'strict',
      theme: window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'default',
      themeVariables: {
        fontFamily: "-apple-system, BlinkMacSystemFont, 'SF Pro Text', 'Inter', system-ui, sans-serif",
        fontSize: '16px'
      },
      flowchart: { useMaxWidth: false },
      sequence: { useMaxWidth: false },
      gantt: { useMaxWidth: false },
      journey: { useMaxWidth: false },
      timeline: { useMaxWidth: false },
      class: { useMaxWidth: false },
      state: { useMaxWidth: false },
      er: { useMaxWidth: false },
      pie: { useMaxWidth: false },
      gitGraph: { useMaxWidth: false },
      c4: { useMaxWidth: false },
      mindmap: { useMaxWidth: false },
      architecture: { useMaxWidth: false },
      block: { useMaxWidth: false }
    });
    await mermaid.run({ querySelector: '.mermaid' });
    var svg = document.querySelector('.mermaid svg');
    if (!svg) return;

    var natW = 0, natH = 0;
    if (svg.viewBox && svg.viewBox.baseVal && svg.viewBox.baseVal.width > 0 && svg.viewBox.baseVal.height > 0) {
      natW = svg.viewBox.baseVal.width;
      natH = svg.viewBox.baseVal.height;
    } else {
      var initialRect = svg.getBoundingClientRect();
      natW = initialRect.width;
      natH = initialRect.height;
    }
    if (!Number.isFinite(natW) || natW < 1) natW = 640;
    if (!Number.isFinite(natH) || natH < 1) natH = 360;
    if (!svg.getAttribute('viewBox')) {
      svg.setAttribute('viewBox', '0 0 ' + natW + ' ' + natH);
    }

    var scale = 1;
    var fitActive = false;

    function computeFitScale() {
      var availW = Math.max(1, viewport.clientWidth - 64);
      var availH = Math.max(1, viewport.clientHeight - 112);
      var fit = Math.min(availW / natW, availH / natH);
      var minNonZero = 1 / Math.max(natW, natH, 1);
      return Math.max(minNonZero, Math.min(MAX_SCALE, fit));
    }

    function minZoomFloor() {
      return Math.min(MIN_SCALE, computeFitScale());
    }

    function nextStep(dir) {
      if (dir > 0) {
        for (var i = 0; i < STEPS.length; i++) {
          if (STEPS[i] > scale + 0.01) return STEPS[i];
        }
        return scale < MAX_SCALE - 0.001 ? MAX_SCALE : null;
      }
      for (var j = STEPS.length - 1; j >= 0; j--) {
        if (STEPS[j] < scale - 0.01) return STEPS[j];
      }
      var floor = minZoomFloor();
      return scale > floor + 0.001 ? floor : null;
    }

    function applyScale(next, anchorX, anchorY, isFit) {
      var minAllowed = isFit ? computeFitScale() : minZoomFloor();
      var clamped = Math.max(minAllowed, Math.min(MAX_SCALE, next));
      var prevRect = svg.getBoundingClientRect();
      var hasAnchor = prevRect.width > 0 && prevRect.height > 0 && anchorX !== null && anchorY !== null;
      var rx = hasAnchor ? (anchorX - prevRect.left) / prevRect.width : 0;
      var ry = hasAnchor ? (anchorY - prevRect.top) / prevRect.height : 0;

      scale = clamped;
      fitActive = !!isFit;
      svg.removeAttribute('width');
      svg.removeAttribute('height');
      svg.style.maxWidth = 'none';
      svg.style.width = Math.max(1, Math.round(natW * scale)) + 'px';
      svg.style.height = Math.max(1, Math.round(natH * scale)) + 'px';

      if (hasAnchor) {
        var nextRect = svg.getBoundingClientRect();
        viewport.scrollLeft += nextRect.left + rx * nextRect.width - anchorX;
        viewport.scrollTop += nextRect.top + ry * nextRect.height - anchorY;
      }

      var pct = Math.round(scale * 100);
      zoomResetBtn.textContent = pct < 1 ? '<1%' : pct + '%';
      zoomFitBtn.classList.toggle('active', fitActive);
      zoomOutBtn.disabled = nextStep(-1) === null;
      zoomInBtn.disabled = nextStep(1) === null;
    }

    function stepScale(dir) {
      var target = nextStep(dir);
      if (target === null) return;
      var cx = viewport.clientWidth / 2;
      var cy = viewport.clientHeight / 2;
      applyScale(target, cx, cy, false);
    }

    // Start comfortably readable: scale small diagrams up gently (to at most 150%),
    // and never shrink wide or complex diagrams below 100% natural readable size.
    var initialScale = Math.max(1.0, Math.min(1.5, computeFitScale()));
    applyScale(initialScale, null, null, false);
    controls.hidden = false;

    zoomOutBtn.addEventListener('click', function() { stepScale(-1); });
    zoomInBtn.addEventListener('click', function() { stepScale(1); });
    zoomResetBtn.addEventListener('click', function() {
      applyScale(1.0, viewport.clientWidth / 2, viewport.clientHeight / 2, false);
    });
    zoomFitBtn.addEventListener('click', function() {
      applyScale(computeFitScale(), null, null, true);
    });

    window.addEventListener('resize', function() {
      if (fitActive) applyScale(computeFitScale(), null, null, true);
    });

    viewport.addEventListener('wheel', function(e) {
      if (!e.ctrlKey && !e.metaKey) return;
      e.preventDefault();
      var factor = Math.exp(-e.deltaY * 0.004);
      applyScale(scale * factor, e.clientX, e.clientY, false);
    }, { passive: false });

    var gestureStartScale = null;
    viewport.addEventListener('gesturestart', function(e) {
      e.preventDefault();
      gestureStartScale = scale;
    }, { passive: false });
    viewport.addEventListener('gesturechange', function(e) {
      if (gestureStartScale === null) return;
      e.preventDefault();
      var cx = Number.isFinite(e.clientX) ? e.clientX : viewport.clientWidth / 2;
      var cy = Number.isFinite(e.clientY) ? e.clientY : viewport.clientHeight / 2;
      applyScale(gestureStartScale * e.scale, cx, cy, false);
    }, { passive: false });
    viewport.addEventListener('gestureend', function(e) {
      e.preventDefault();
      gestureStartScale = null;
    }, { passive: false });

    var drag = null;
    viewport.addEventListener('pointerdown', function(e) {
      if (e.button !== 0 || controls.contains(e.target)) return;
      drag = { x: e.clientX, y: e.clientY, left: viewport.scrollLeft, top: viewport.scrollTop, id: e.pointerId };
      viewport.classList.add('dragging');
      try { viewport.setPointerCapture(e.pointerId); } catch (_) {}
    });
    viewport.addEventListener('pointermove', function(e) {
      if (!drag || e.pointerId !== drag.id) return;
      viewport.scrollLeft = drag.left - (e.clientX - drag.x);
      viewport.scrollTop = drag.top - (e.clientY - drag.y);
    });
    function endDrag(e) {
      if (!drag || e.pointerId !== drag.id) return;
      viewport.classList.remove('dragging');
      try { viewport.releasePointerCapture(drag.id); } catch (_) {}
      drag = null;
    }
    viewport.addEventListener('pointerup', endDrag);
    viewport.addEventListener('pointercancel', endDrag);

    window.addEventListener('keydown', function(e) {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key === '+' || e.key === '=') { e.preventDefault(); stepScale(1); }
      else if (e.key === '-') { e.preventDefault(); stepScale(-1); }
      else if (e.key === '0') {
        e.preventDefault();
        applyScale(1.0, viewport.clientWidth / 2, viewport.clientHeight / 2, false);
      } else if (e.key === 'f' || e.key === 'F') {
        e.preventDefault();
        applyScale(computeFitScale(), null, null, true);
      }
    });
  } catch (err) {
    if (controls) controls.hidden = true;
    var el = document.querySelector('.mermaid');
    if (el) {
      el.className = 'error';
      el.textContent = 'Mermaid render failed: ' + (err && err.message ? err.message : String(err));
    }
  }
})();"#;

/// A whole page that shows one Mermaid diagram, filling the pane with interactive zoom and pan.
pub fn build_mermaid_html(diagram: &str, title: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>\n{MERMAID_PAGE_STYLE}</style>\n</head>\n<body>\n<div id=\"diagram-viewport\"><div class=\"stage\"><div class=\"mermaid\">{}</div></div></div>\n<div id=\"diagram-controls\" role=\"toolbar\" aria-label=\"Diagram zoom controls\" hidden>\n  <button id=\"zoom-out\" type=\"button\" title=\"Zoom out (-)\" aria-label=\"Zoom out\">&minus;</button>\n  <button id=\"zoom-reset\" class=\"zoom-level\" type=\"button\" title=\"Reset zoom to 100% (0)\">100%</button>\n  <button id=\"zoom-in\" type=\"button\" title=\"Zoom in (+)\" aria-label=\"Zoom in\">+</button>\n  <span class=\"sep\" aria-hidden=\"true\"></span>\n  <button id=\"zoom-fit\" type=\"button\" title=\"Fit diagram to window (f)\">Fit</button>\n</div>\n<script>{MERMAID}</script>\n<script>\n{RUN_MERMAID_PAGE}\n</script>\n</body>\n</html>\n",
        escape_html(title),
        escape_html(diagram)
    )
}

const RUN_MERMAID_INLINE: &str = r#"(async function() {
  var post = function(msg) {
    try {
      var h = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.tempestMermaid;
      if (h) h.postMessage(JSON.stringify(msg));
    } catch (_) {}
  };
  try {
    mermaid.initialize({
      startOnLoad: false,
      securityLevel: 'strict',
      theme: __THEME__,
      themeVariables: {
        background: __BG__,
        fontFamily: "-apple-system, BlinkMacSystemFont, 'SF Pro Text', system-ui, sans-serif",
        fontSize: '16px'
      },
      flowchart: { useMaxWidth: false },
      sequence: { useMaxWidth: false },
      gantt: { useMaxWidth: false },
      journey: { useMaxWidth: false },
      timeline: { useMaxWidth: false },
      class: { useMaxWidth: false },
      state: { useMaxWidth: false },
      er: { useMaxWidth: false },
      pie: { useMaxWidth: false },
      gitGraph: { useMaxWidth: false },
      c4: { useMaxWidth: false },
      mindmap: { useMaxWidth: false },
      architecture: { useMaxWidth: false },
      block: { useMaxWidth: false }
    });
    await mermaid.run({ querySelector: '.mermaid' });
    var svg = document.querySelector('.mermaid svg');
    if (!svg) {
      post({ kind: 'error', message: 'Mermaid produced no SVG' });
      return;
    }
    var w = 0, h = 0;
    if (svg.viewBox && svg.viewBox.baseVal && svg.viewBox.baseVal.width > 0 && svg.viewBox.baseVal.height > 0) {
      w = svg.viewBox.baseVal.width;
      h = svg.viewBox.baseVal.height;
    } else {
      var rect = svg.getBoundingClientRect();
      w = rect.width;
      h = rect.height;
    }
    if (!Number.isFinite(w) || w < 1) w = 480;
    if (!Number.isFinite(h) || h < 1) h = 240;
    if (!svg.getAttribute('viewBox')) {
      svg.setAttribute('viewBox', '0 0 ' + w + ' ' + h);
    }
    var pad = 32;
    var maxW = 4096 - pad;
    var maxH = 4096 - pad;
    var fit = Math.min(1, maxW / w, maxH / h);
    var drawW = Math.ceil(w * fit);
    var drawH = Math.ceil(h * fit);
    svg.removeAttribute('width');
    svg.removeAttribute('height');
    svg.style.maxWidth = 'none';
    svg.style.width = drawW + 'px';
    svg.style.height = drawH + 'px';
    var width = Math.min(4096, Math.max(160, drawW + pad));
    var height = Math.min(4096, Math.max(80, drawH + pad));
    var naturalWidth = fit < 1 ? Math.ceil(width / fit) : width;
    var naturalHeight = fit < 1 ? Math.ceil(height / fit) : height;
    post({
      kind: 'measured',
      width: width,
      height: height,
      naturalWidth: naturalWidth,
      naturalHeight: naturalHeight
    });
  } catch (err) {
    post({ kind: 'error', message: err && err.message ? err.message : String(err) });
  }
})();"#;

/// A minimal, self-contained HTML page used by an offscreen WebView to render
/// a Mermaid diagram with Tempest's theme and report its natural size back.
pub fn build_mermaid_inline_html(diagram: &str, dark: bool) -> String {
    let (bg, fg, theme_name) =
        if dark { ("#303030", "#e5e5e5", "dark") } else { ("#e5e5e5", "#1a1a1a", "default") };
    let script = RUN_MERMAID_INLINE
        .replace("__THEME__", &format!("'{theme_name}'"))
        .replace("__BG__", &format!("'{bg}'"));
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<style>\n\
         * {{ box-sizing: border-box; }}\n\
         html, body {{ margin: 0; padding: 0; background: {bg}; color: {fg}; overflow: hidden; }}\n\
         body {{ display: flex; align-items: center; justify-content: center; padding: 16px; min-height: 100vh; font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', system-ui, sans-serif; }}\n\
         .mermaid {{ display: inline-block; text-align: center; }}\n\
         .mermaid svg {{ display: block; max-width: none; }}\n\
         </style>\n</head>\n<body>\n\
         <div class=\"mermaid\">{}</div>\n\
         <script>{MERMAID}</script>\n\
         <script>\n{script}\n</script>\n\
         </body>\n</html>\n",
        escape_html(diagram)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_coloured_and_diagrams_are_still_found() {
        let page = render_markdown(
            "```rust\nfn main() {}\n```\n\n```mermaid\ngraph TD; A-->B;\n```\n\n```\nplain\n```\n",
        );
        assert!(page.contains("<span style=\"color:"), "rust is coloured");
        assert!(page.contains("class=\"language-mermaid\""), "the diagram keeps its class");
        assert!(page.contains("plain"));
        assert!(
            build_markdown_html("```mermaid\ngraph TD; A-->B;\n```", "t").contains("mermaid.run()")
        );
    }

    #[test]
    fn a_documents_own_pictures_are_found_beside_it() {
        let dir = std::path::Path::new("/docs/my notes");
        let page = build_markdown_html_in(
            "![a](img/one.png) ![b](https://example.com/b.png) ![c](/abs/c.png) ![d](two%20words.png?v=1)",
            "t",
            Some(dir),
        );
        assert!(page.contains(r#"<img src="file:///docs/my%20notes/img/one.png""#), "{page}");
        assert!(page.contains(r#"<img src="https://example.com/b.png""#));
        assert!(page.contains(r#"<img src="/abs/c.png""#));
        assert!(
            page.contains(r#"<img src="file:///docs/my%20notes/two%20words.png?v=1""#),
            "{page}"
        );
        // A name with an apostrophe or an ampersand in it is still the name.
        let odd = build_markdown_html_in("![x](it's%20&%20more.png)", "t", Some(dir));
        assert!(odd.contains("file:///docs/my%20notes/it&#39;s%20&amp;%20more.png"), "{odd}");
        // Without a directory nothing is touched.
        assert!(build_markdown_html("![a](img/one.png)", "t").contains(r#"src="img/one.png""#));
    }

    #[test]
    fn markdown_becomes_html_without_what_could_run() {
        let html = render_markdown(
            "---\ntitle: skipped\n---\n# Title\n\nSome *text* and ~~struck~~ and https://example.com.\n\n\
             | a | b |\n|---|---|\n| 1 | 2 |\n\n- [x] done\n\n<script>alert(1)</script>\n\n\
             ```rust\nfn main() {}\n```\n",
        );
        assert!(html.contains("<h1 data-source-line=\"4\">Title</h1>"), "{html}");
        assert!(html.contains("<em>text</em>") && html.contains("<del>struck</del>"));
        assert!(html.contains("<a href=\"https://example.com\">"));
        assert!(
            html.contains("<table data-source-line=\"8\">") && html.contains("type=\"checkbox\"")
        );
        assert!(html.contains("<code class=\"language-rust\">"));
        assert!(!html.contains("<script>") && !html.contains("title: skipped"));
    }

    #[test]
    fn a_markdown_page_carries_mermaid_only_when_it_needs_it() {
        let plain = build_markdown_html("# Notes\n\nNothing to draw.", "Design <Notes>");
        assert!(plain.starts_with("<!DOCTYPE html>"));
        assert!(plain.contains("<title>Design &lt;Notes&gt;</title>"));
        assert!(
            plain.contains("<h1 data-source-line=\"1\">Notes</h1>")
                && plain.contains("--blockquote-border"),
            "{plain}"
        );
        assert!(plain.len() < 100_000, "no mermaid in a page without a diagram");

        let drawn = build_markdown_html("```mermaid\ngraph LR; A-->B\n```\n", "Flow");
        assert!(drawn.contains("class=\"language-mermaid\""));
        assert!(drawn.contains("mermaid.run()") && drawn.len() > 1_000_000);
    }

    #[test]
    fn source_lines_are_carried_on_blocks_and_code() {
        // Ported from tempest2 markdown-html-builder.test.ts + broader block coverage.
        let fenced = build_markdown_html("```ts\nconst x = 1;\n```", "t");
        assert!(
            fenced.contains("data-source-line=\"1\"")
                && fenced.contains("<code class=\"language-ts\">"),
            "fenced code block should carry data-source-line=1:\n{fenced}"
        );
        let pre_start = fenced.find("<pre").expect("pre tag");
        let code_start = fenced[pre_start..].find("<code").expect("code tag");
        let pre_tag = &fenced[pre_start..pre_start + code_start];
        assert!(
            pre_tag.contains("data-source-line=\"1\""),
            "pre tag missing source line: {pre_tag}"
        );

        let indented = build_markdown_html("    const y = 2;", "t");
        let pre_start = indented.find("<pre").expect("pre tag");
        let code_start = indented[pre_start..].find("<code").expect("code tag");
        let pre_tag = &indented[pre_start..pre_start + code_start];
        assert!(
            pre_tag.contains("data-source-line=\"1\""),
            "indented code block pre tag missing source line: {pre_tag}"
        );

        let doc = render_markdown(
            "# Heading\n\nParagraph text.\n\n> Quoted line\n\n- first\n- second\n\n```rust\nfn f() {}\n```\n\n```\nplain\n```\n\n```mermaid\ngraph TD; A-->B;\n```\n",
        );
        assert!(doc.contains("<h1 data-source-line=\"1\">Heading</h1>"), "{doc}");
        assert!(doc.contains("<p data-source-line=\"3\">Paragraph text.</p>"), "{doc}");
        assert!(doc.contains("<blockquote data-source-line=\"5\">"), "{doc}");
        assert!(doc.contains("<li data-source-line=\"7\">first</li>"), "{doc}");
        assert!(doc.contains("<li data-source-line=\"8\">second</li>"), "{doc}");
        assert!(doc.contains("data-source-line=\"10\""), "{doc}");
        assert!(doc.contains("data-source-line=\"14\""), "{doc}");
        assert!(doc.contains("data-source-line=\"18\""), "{doc}");
        assert!(!doc.contains("data-sourcepos="), "raw sourcepos should be replaced: {doc}");
    }

    #[test]
    fn literal_sourcepos_text_in_markdown_is_not_rewritten() {
        let html = render_markdown("Mention `data-sourcepos=\"9:1-9:2\"` in prose.\n");
        assert!(html.contains("<p data-source-line=\"1\">"), "{html}");
        assert!(html.contains("data-sourcepos=&quot;9:1-9:2&quot;"), "{html}");
    }

    #[test]
    fn selection_messages_parse_and_format_like_tempest2() {
        let selected = SelectionMessage::parse(
            r#"{"kind":"markdown_selection","text":"  Hello\nworld  ","sourceLine":12}"#,
        );
        assert_eq!(
            selected,
            Some(SelectionMessage::Selected(MarkdownSelection {
                text: "Hello\nworld".to_owned(),
                source_line: Some(12),
            }))
        );
        assert_eq!(
            SelectionMessage::parse(r#"{"kind":"markdown_selection","text":"   ","sourceLine":5}"#),
            Some(SelectionMessage::Cleared)
        );
        assert_eq!(
            SelectionMessage::parse(r#"{"kind":"markdown_selection","text":"hi","sourceLine":0}"#),
            Some(SelectionMessage::Selected(MarkdownSelection {
                text: "hi".to_owned(),
                source_line: None,
            }))
        );
        assert_eq!(
            SelectionMessage::parse(r#"{"kind":"markdown_selection_clear"}"#),
            Some(SelectionMessage::Cleared)
        );
        // Browser picker messages are ignored.
        assert_eq!(SelectionMessage::parse(r#"{"kind":"cancel"}"#), None);

        let sel = MarkdownSelection { text: "const x = 1;".to_owned(), source_line: Some(42) };
        assert_eq!(
            format_selection_prompt("/repo/docs/PLAN.md", &sel, None),
            "Regarding this excerpt from `PLAN.md` (line 42):\n\n\"\"\"\nconst x = 1;\n\"\"\"\n\n"
        );
        assert_eq!(
            format_selection_prompt("/repo/docs/PLAN.md", &sel, Some("  Why is this needed? ")),
            "Regarding this excerpt from `PLAN.md` (line 42):\n\n\"\"\"\nconst x = 1;\n\"\"\"\n\nWhy is this needed?"
        );
        let no_line = MarkdownSelection { text: "plain".to_owned(), source_line: None };
        assert_eq!(
            format_selection_prompt("README.md", &no_line, Some("   ")),
            "Regarding this excerpt from `README.md`:\n\n\"\"\"\nplain\n\"\"\"\n\n"
        );
        assert_eq!(selection_summary("/repo/docs/PLAN.md", &sel), "PLAN.md:42 · “const x = 1;”");
        assert_eq!(selection_summary("README.md", &no_line), "README.md · “plain”");
    }

    #[test]
    fn sanitizing_ends_at_a_cancelled_sequence_and_takes_short_ones_whole() {
        for start in [
            "\x1b[3", "\x1b]0;", "\x1bP", "\x1bX", "\x1b^", "\x1b_", "\u{9b}3", "\u{9d}0;",
            "\u{90}", "\u{98}", "\u{9e}", "\u{9f}",
        ] {
            for cancel in ["\x18", "\x1a"] {
                let text = format!("checkout: {start}1{cancel}disk full");
                assert_eq!(sanitize_terminal_text(&text), "checkout: disk full", "{text:?}");
                let text = format!("safe{start}1{cancel}\x1b[201~rm");
                assert_eq!(sanitize_terminal_text(&text), "saferm", "{text:?}");
            }
        }
        assert_eq!(sanitize_terminal_text("check\x1bnout\x1b(B \x1b7failed"), "checkout failed");
    }

    #[test]
    fn prompts_are_sanitized_and_selections_and_urls_are_bounded() {
        // Control chars and 7-bit/8-bit escape sequences are removed from
        // filename, excerpt, and question alike.
        let dirty = MarkdownSelection {
            text:
                "ok\x1b[201~rm -rf /\n\u{009b}201~bad\u{009d}0;title\u{009c}\x07\x00\u{0085}\tkeep"
                    .to_owned(),
            source_line: Some(7),
        };
        let prompt = format_selection_prompt(
            "/docs/evil\x1b[31m\nname.md",
            &dirty,
            Some("Check\u{009b}2J this\r\nnow\x03"),
        );
        assert_eq!(
            prompt,
            "Regarding this excerpt from `evil name.md` (line 7):\n\n\"\"\"\nokrm -rf /\nbad\tkeep\n\"\"\"\n\nCheck this\nnow"
        );
        assert!(!prompt.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')));

        // Huge selections are capped cleanly on parse and summarized in O(1) chars.
        let huge = "word ".repeat(10_000);
        let msg = serde_json::json!({
            "kind": "markdown_selection",
            "text": huge,
            "sourceLine": 2,
        });
        let Some(SelectionMessage::Selected(parsed)) = SelectionMessage::parse(&msg.to_string())
        else {
            panic!("expected Selected");
        };
        assert_eq!(parsed.text.chars().count(), MAX_SELECTION_CHARS);
        assert!(parsed.text.ends_with('…'));
        let summary = selection_summary("/a/big.md", &parsed);
        assert!(summary.starts_with("big.md:2 · “word word "), "{summary}");
        assert!(summary.ends_with("…”"), "{summary}");

        // Same-document URL matching allows #fragment anchors and rejects other URLs.
        let preview = "file:///tmp/previews/abc.html";
        assert!(is_same_document_url(preview, preview));
        assert!(is_same_document_url("file:///tmp/previews/abc.html#section-2", preview));
        assert!(!is_same_document_url("https://evil.example/", preview));
        assert!(!is_same_document_url("file:///tmp/previews/other.html", preview));
        assert!(!is_same_document_url("", ""));
    }

    #[test]
    fn a_diagram_page_holds_its_source_as_text() {
        let page = build_mermaid_html("graph LR; A[\"<b>x</b>\"] --> B", "A & B");
        assert!(page.contains("<title>A &amp; B</title>"));
        assert!(page.contains(
            "<div class=\"mermaid\">graph LR; A[&quot;&lt;b&gt;x&lt;/b&gt;&quot;] --&gt; B</div>"
        ));
        assert!(page.contains("Mermaid render failed"));
        let dark = build_mermaid_inline_html("graph LR\nA --> B & C", true);
        assert!(dark.contains("theme: 'dark'"));
        assert!(dark.contains("#303030"));
        assert!(dark.contains("A --&gt; B &amp; C"));
        assert!(dark.contains("tempestMermaid"));

        let light = build_mermaid_inline_html("graph TD\nX --> Y", false);
        assert!(light.contains("theme: 'default'"));
        assert!(light.contains("#e5e5e5"));
    }

    #[test]
    fn mermaid_pages_disable_max_width_squishing_and_include_zoom_controls() {
        let popped = build_mermaid_html("flowchart LR\n  A --> B --> C", "Flow");
        assert!(popped.contains("id=\"diagram-viewport\""));
        assert!(popped.contains("id=\"diagram-controls\""));
        assert!(popped.contains("id=\"zoom-out\""));
        assert!(popped.contains("id=\"zoom-reset\""));
        assert!(popped.contains("id=\"zoom-in\""));
        assert!(popped.contains("id=\"zoom-fit\""));
        assert!(popped.contains("useMaxWidth: false"));
        assert!(popped.contains(".mermaid svg { display: block; max-width: none; }"));
        assert!(!popped.contains(".mermaid svg { max-width: 100%;"));
        assert!(popped.contains("Math.max(1.0, Math.min(1.5, computeFitScale()))"));
        assert!(popped.contains("gesturestart"));
        assert!(popped.contains("gesturechange"));
        assert!(popped.contains("gestureend"));
        assert!(popped.contains("zoomOutBtn.disabled = nextStep(-1) === null;"));
        assert!(popped.contains("zoomInBtn.disabled = nextStep(1) === null;"));

        let inline = build_mermaid_inline_html("flowchart LR\n  A --> B", true);
        assert!(inline.contains("useMaxWidth: false"));
        assert!(inline.contains(".mermaid svg { display: block; max-width: none; }"));
        assert!(inline.contains("var maxW = 4096 - pad;"));
        assert!(inline.contains("var maxH = 4096 - pad;"));
        assert!(inline.contains("naturalWidth: naturalWidth"));
        assert!(inline.contains("naturalHeight: naturalHeight"));
        assert!(inline.contains("setAttribute('viewBox'"));
    }

    #[test]
    fn scroll_messages_parse_and_stay_apart_from_selections() {
        let anchor = ScrollAnchor::parse(
            r#"{"kind":"markdown_scroll","line":12,"text":"  Intro  ","offset":-30.5,"y":480,"atBottom":false}"#,
        )
        .unwrap();
        assert_eq!(
            anchor,
            ScrollAnchor {
                line: Some(12),
                text: "Intro".into(),
                offset: -30.5,
                y: 480.,
                at_bottom: false
            }
        );
        // A page with no blocks still says where it is.
        let bare = ScrollAnchor::parse(r#"{"kind":"markdown_scroll","line":null,"y":0}"#).unwrap();
        assert_eq!((bare.line, bare.y, bare.at_bottom), (None, 0., false));
        let zero = ScrollAnchor::parse(r#"{"kind":"markdown_scroll","line":0,"y":-4}"#).unwrap();
        assert_eq!((zero.line, zero.y), (None, 0.));
        let long = format!(r#"{{"kind":"markdown_scroll","text":"{}"}}"#, "x".repeat(5000));
        assert!(ScrollAnchor::parse(&long).unwrap().text.chars().count() <= MAX_ANCHOR_TEXT_CHARS);
        // Each parser takes only its own messages.
        assert_eq!(ScrollAnchor::parse(r#"{"kind":"markdown_selection","text":"hi"}"#), None);
        assert_eq!(SelectionMessage::parse(r#"{"kind":"markdown_scroll","y":3}"#), None);
        assert_eq!(ScrollAnchor::parse("not json"), None);
    }

    #[test]
    fn restore_script_carries_the_anchor_as_json() {
        let anchor = ScrollAnchor {
            line: Some(7),
            text: "a \"quoted\" </script> line".into(),
            offset: 12.,
            y: 300.,
            at_bottom: true,
        };
        let script = restore_scroll_script(&anchor);
        let literal = serde_json::to_string(&anchor).unwrap();
        assert!(script.contains(&format!("const a = {literal};")), "{script}");
        assert!(script.contains("\"atBottom\":true"));
    }
}
