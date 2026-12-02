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

/// Watches text selection in a rendered markdown document and reports the
/// selected passage and its nearest 1-based `data-source-line` through
/// the isolated `tempest.client` content world.
pub const MARKDOWN_SELECTION_SCRIPT: &str = r#"(() => {
  const world = window;
  if (world.__tempestMdSelection) {
    world.__tempestMdSelection.stop();
  }
  const handler = world.webkit && world.webkit.messageHandlers && world.webkit.messageHandlers.tempestPicker;
  if (!handler) {
    return;
  }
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
    const text = sel ? sel.toString().trim() : "";
    if (text && sel.rangeCount > 0) {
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
  const onMouseUp = () => report();
  const onKeyUp = (event) => {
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
                let text = text.trim().to_owned();
                if text.is_empty() {
                    Some(Self::Cleared)
                } else {
                    Some(Self::Selected(MarkdownSelection {
                        text,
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
/// with any user question appended after the blank line.
pub fn format_selection_prompt(
    file_path: &str,
    selection: &MarkdownSelection,
    question: Option<&str>,
) -> String {
    let file_name =
        file_path.rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(file_path);
    let line_ref = match selection.source_line {
        Some(line) if line > 0 => format!(" (line {line})"),
        _ => String::new(),
    };
    let mut prompt = format!(
        "Regarding this excerpt from `{file_name}`{line_ref}:\n\n\"\"\"\n{}\n\"\"\"\n\n",
        selection.text
    );
    if let Some(question) = question.map(str::trim).filter(|q| !q.is_empty()) {
        prompt.push_str(question);
    }
    prompt
}

/// Short label for the Ask bar pill: `README.md:42` (or `README.md`),
/// plus a brief one-line snippet of the selected text.
pub fn selection_summary(file_path: &str, selection: &MarkdownSelection) -> String {
    let file_name =
        file_path.rsplit('/').next().filter(|name| !name.is_empty()).unwrap_or(file_path);
    let location = match selection.source_line {
        Some(line) if line > 0 => format!("{file_name}:{line}"),
        _ => file_name.to_owned(),
    };
    let single_line: String = selection.text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.is_empty() {
        return location;
    }
    const MAX_SNIPPET: usize = 36;
    let snippet = if single_line.chars().count() > MAX_SNIPPET {
        let mut s: String = single_line.chars().take(MAX_SNIPPET - 1).collect();
        s.push('…');
        s
    } else {
        single_line
    };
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
@media (prefers-color-scheme: light) { :root { --bg: #f6f3ee; --text: #3d3a35; } }
@media (prefers-color-scheme: dark)  { :root { --bg: #28272c; --text: #d6d2c8; } }
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; height: 100%; }
body {
  background: var(--bg); color: var(--text);
  font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', 'Inter', system-ui, sans-serif;
  display: flex; align-items: center; justify-content: center;
  padding: 24px; min-height: 100vh;
}
.mermaid { max-width: 100%; max-height: 100%; overflow: auto; text-align: center; }
.mermaid svg { max-width: 100%; height: auto; }
.error {
  color: #c94a4a; font-family: 'SF Mono', Menlo, Consolas, monospace;
  font-size: 13px; white-space: pre-wrap; padding: 16px;
  border: 1px solid #c94a4a; border-radius: 8px; background: rgba(201,74,74,0.08);
}
"#;

const RUN_MERMAID_PAGE: &str = r#"(function() {
  try {
    mermaid.initialize({
      startOnLoad: false,
      theme: window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'default'
    });
    mermaid.run();
  } catch (err) {
    var el = document.querySelector('.mermaid');
    if (el) {
      el.className = 'error';
      el.textContent = 'Mermaid render failed: ' + (err && err.message ? err.message : String(err));
    }
  }
})();"#;

/// A whole page that shows one Mermaid diagram, filling the pane.
pub fn build_mermaid_html(diagram: &str, title: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n<style>\n{MERMAID_PAGE_STYLE}</style>\n</head>\n<body>\n<div class=\"mermaid\">{}</div>\n<script>{MERMAID}</script>\n<script>\n{RUN_MERMAID_PAGE}\n</script>\n</body>\n</html>\n",
        escape_html(title),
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
    fn a_diagram_page_holds_its_source_as_text() {
        let page = build_mermaid_html("graph LR; A[\"<b>x</b>\"] --> B", "A & B");
        assert!(page.contains("<title>A &amp; B</title>"));
        assert!(page.contains(
            "<div class=\"mermaid\">graph LR; A[&quot;&lt;b&gt;x&lt;/b&gt;&quot;] --&gt; B</div>"
        ));
        assert!(page.contains("Mermaid render failed"));
    }
}
