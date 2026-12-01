//! Markdown and Mermaid as pages: each a whole HTML document that needs
//! nothing from the network, for the browser pane to show.
//!
//! Markdown is rendered here; only Mermaid, which needs a DOM, runs in
//! the page, from a copy of mermaid.js that is built into the program.

/// tempest2's stylesheet for rendered markdown.
const STYLE: &str = include_str!("../assets/markdown.css");

/// mermaid.js 12.4.0 (MIT; see `assets/mermaid.LICENSE`).
const MERMAID: &str = include_str!("../assets/mermaid.min.js");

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

/// The markdown as HTML: GitHub's flavour, with any HTML written in it
/// left out, so that a document cannot run scripts in the page.
pub fn render_markdown(markdown: &str) -> String {
    let mut options = comrak::Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.extension.front_matter_delimiter = Some("---".to_owned());
    // Code in a named language is coloured (the app is dark, and so is
    // the theme). The grammars are read once.
    static COLOURS: std::sync::OnceLock<comrak::plugins::syntect::SyntectAdapter> =
        std::sync::OnceLock::new();
    let colours = COLOURS.get_or_init(|| {
        comrak::plugins::syntect::SyntectAdapterBuilder::new().theme("base16-ocean.dark").build()
    });
    let mut plugins = comrak::options::Plugins::default();
    plugins.render.codefence_syntax_highlighter = Some(colours);
    comrak::markdown_to_html_with_plugins(markdown, &options, &plugins)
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
        assert!(html.contains("<h1>Title</h1>"));
        assert!(html.contains("<em>text</em>") && html.contains("<del>struck</del>"));
        assert!(html.contains("<a href=\"https://example.com\">"));
        assert!(html.contains("<table>") && html.contains("type=\"checkbox\""));
        assert!(html.contains("<code class=\"language-rust\">"));
        assert!(!html.contains("<script>") && !html.contains("title: skipped"));
    }

    #[test]
    fn a_markdown_page_carries_mermaid_only_when_it_needs_it() {
        let plain = build_markdown_html("# Notes\n\nNothing to draw.", "Design <Notes>");
        assert!(plain.starts_with("<!DOCTYPE html>"));
        assert!(plain.contains("<title>Design &lt;Notes&gt;</title>"));
        assert!(plain.contains("<h1>Notes</h1>") && plain.contains("--blockquote-border"));
        assert!(plain.len() < 100_000, "no mermaid in a page without a diagram");

        let drawn = build_markdown_html("```mermaid\ngraph LR; A-->B\n```\n", "Flow");
        assert!(drawn.contains("class=\"language-mermaid\""));
        assert!(drawn.contains("mermaid.run()") && drawn.len() > 1_000_000);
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
