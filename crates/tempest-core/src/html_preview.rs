//! Sandboxed HTML preview preparation for PR Review.
//!
//! Renders untrusted pull-request HTML files safely inside a `WKWebView` by
//! injecting a strict Content Security Policy before any document markup while
//! preserving a leading `<!DOCTYPE ...>` declaration (so standards-mode pages
//! do not drop into quirks mode). JavaScript, remote network requests, iframes,
//! plugins, forms, and `<base>` overrides are blocked; inline CSS (`<style>`,
//! `style="..."`) and `data:` media/images/fonts remain allowed so static HTML
//! documents render faithfully.

use crate::diff::Row;
use crate::markdown_diff;
use crate::vcs::git_changes::ChangeType;

/// Maximum raw HTML document size (in bytes) accepted for rendered preview.
pub const MAX_HTML_PREVIEW_BYTES: usize = 5 * 1024 * 1024;

/// Strict Content Security Policy prepended to untrusted PR HTML documents.
///
/// Inline styles (`<style>` and `style="..."`) and `data:` images/fonts/media
/// are allowed; scripts, remote network loads, iframes, objects, forms, and
/// `<base>` URL overrides are denied.
pub const SANDBOX_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; media-src data:; form-action 'none'; base-uri 'none'; frame-src 'none'; object-src 'none';";

/// Default-deny WebKit `WKContentRuleList` JSON for HTML preview surfaces.
///
/// Uses only syntax accepted by WebKit's `URLFilterParser` (no `|` alternation
/// or `{m,n}` repetitions): blocks all loads except `about:blank` (the opaque
/// `loadHTMLString` document) and `data:` subresources (further constrained by
/// [`SANDBOX_CSP`]).
pub const HTML_PREVIEW_BLOCK_RULES_JSON: &str = concat!(
    r#"[{"trigger":{"url-filter":".*"},"action":{"type":"block"}},"#,
    r#"{"trigger":{"url-filter":"^about:blank"},"action":{"type":"ignore-previous-rules"}},"#,
    r#"{"trigger":{"url-filter":"^data:"},"action":{"type":"ignore-previous-rules"}}]"#,
);

/// Whether a file path is an HTML document eligible for rendered preview.
pub fn is_html_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(extension.to_ascii_lowercase().as_str(), "html" | "htm")
}

/// Which version(s) of a changed HTML file to display in rendered mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HtmlPreviewMode {
    /// Show the new (head) HTML document.
    #[default]
    After,
    /// Show the previous (base) HTML document.
    Before,
    /// Show the previous and new HTML documents side by side.
    SideBySide,
}

/// Prepared, sandboxed HTML for one PR diff file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlDiffSides {
    /// Sandboxed base (Before) HTML, present for modified/renamed/deleted files.
    pub before: Option<String>,
    /// Sandboxed head (After) HTML, present for modified/renamed/added files.
    pub after: Option<String>,
}

impl HtmlDiffSides {
    /// Build sandboxed before/after HTML from full-file diff rows.
    ///
    /// Returns an error if either side exceeds [`MAX_HTML_PREVIEW_BYTES`],
    /// checking total line bytes before allocating reconstructed documents.
    pub fn from_rows(status: ChangeType, rows: &[Row]) -> Result<Self, String> {
        let (want_before, want_after) = match status {
            ChangeType::Added | ChangeType::Untracked => (false, true),
            ChangeType::Deleted => (true, false),
            _ => (true, true),
        };
        let (mut before_bytes, mut after_bytes): (usize, usize) = (0, 0);
        for row in rows {
            let line_len = row.text.len().saturating_add(1);
            match row.kind {
                crate::diff::RowKind::Context => {
                    before_bytes = before_bytes.saturating_add(line_len);
                    after_bytes = after_bytes.saturating_add(line_len);
                }
                crate::diff::RowKind::Removed => {
                    before_bytes = before_bytes.saturating_add(line_len);
                }
                crate::diff::RowKind::Added => {
                    after_bytes = after_bytes.saturating_add(line_len);
                }
                crate::diff::RowKind::Gap => {}
            }
            if (want_before && before_bytes > MAX_HTML_PREVIEW_BYTES)
                || (want_after && after_bytes > MAX_HTML_PREVIEW_BYTES)
            {
                return Err("HTML file is too large to render (over 5 MB).".to_owned());
            }
        }
        let (old, new) = markdown_diff::sides_from_rows(rows);
        Ok(Self {
            before: want_before.then(|| prepare_sandboxed_html(&old)),
            after: want_after.then(|| prepare_sandboxed_html(&new)),
        })
    }

    /// Whether both Before and After versions are available (modified/renamed file).
    pub fn has_both_sides(&self) -> bool {
        self.before.is_some() && self.after.is_some()
    }

    /// Resolve the user's preferred mode against the sides available for this file.
    pub fn effective_mode(&self, preferred: HtmlPreviewMode) -> HtmlPreviewMode {
        match (self.before.is_some(), self.after.is_some()) {
            (true, true) => preferred,
            (false, true) => HtmlPreviewMode::After,
            (true, false) => HtmlPreviewMode::Before,
            (false, false) => HtmlPreviewMode::After,
        }
    }
}

/// Prepare untrusted HTML for safe rendering in a sandboxed `WKWebView`.
///
/// - Replaces interior NUL bytes with U+FFFD (matching HTML5 preprocessing and
///   preventing C-string truncation when bridged to `NSString`).
/// - Strips a leading UTF-8 BOM.
/// - Preserves a valid leading `<!DOCTYPE ...>` declaration (even when preceded
///   by whitespace or complete HTML comments) at the top of the document so
///   standards mode is preserved.
/// - Injects a strict `<meta http-equiv="Content-Security-Policy">` immediately
///   after the DOCTYPE (or at byte 0 if there is no leading DOCTYPE), so it
///   cannot be bypassed by comments or earlier tags.
pub fn prepare_sandboxed_html(raw_html: &str) -> String {
    let cleaned_cow: std::borrow::Cow<'_, str> = if raw_html.contains('\0') {
        std::borrow::Cow::Owned(raw_html.replace('\0', "\u{FFFD}"))
    } else {
        std::borrow::Cow::Borrowed(raw_html)
    };
    let trimmed = cleaned_cow.strip_prefix('\u{FEFF}').unwrap_or(cleaned_cow.as_ref());
    let meta = format!(r#"<meta http-equiv="Content-Security-Policy" content="{SANDBOX_CSP}">"#);

    if let Some((start, end)) = leading_doctype_span(trimmed) {
        let doctype = &trimmed[start..end];
        let before = &trimmed[..start];
        let after = &trimmed[end..];
        let mut out = String::with_capacity(trimmed.len() + meta.len() + 2);
        out.push_str(doctype);
        out.push('\n');
        out.push_str(&meta);
        out.push('\n');
        out.push_str(before);
        out.push_str(after);
        out
    } else {
        let mut out = String::with_capacity(trimmed.len() + meta.len() + 1);
        out.push_str(&meta);
        out.push('\n');
        out.push_str(trimmed);
        out
    }
}

/// Locate a leading `<!DOCTYPE ...>` token, allowing only ASCII whitespace and
/// complete HTML comments before it. Returns `(start, end)` byte offsets where
/// `end` is one byte past the closing `>`.
fn leading_doctype_span(html: &str) -> Option<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut pos = 0;

    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let rest = &html[pos..];
        if rest.starts_with("<!-->") {
            pos += 5;
            continue;
        }
        if rest.starts_with("<!--->") {
            pos += 6;
            continue;
        }
        if let Some(after_open) = rest.strip_prefix("<!--") {
            // Single linear scan for HTML5 comment close (`-->` or `--!>`) so
            // many leading comments never trigger quadratic scanning.
            let ab = after_open.as_bytes();
            let mut i = 0;
            let mut close_len = None;
            while i + 2 < ab.len() {
                if ab[i] == b'-' && ab[i + 1] == b'-' {
                    if ab[i + 2] == b'>' {
                        close_len = Some(i + 3);
                        break;
                    }
                    if ab[i + 2] == b'!' && i + 3 < ab.len() && ab[i + 3] == b'>' {
                        close_len = Some(i + 4);
                        break;
                    }
                }
                i += 1;
            }
            if let Some(len) = close_len {
                pos += 4 + len;
                continue;
            }
            // Unclosed comment: do not look past it; inject CSP at offset 0.
            return None;
        }
        break;
    }

    let rest = &html[pos..];
    let rest_bytes = rest.as_bytes();
    if rest_bytes.len() < 10 {
        return None;
    }
    if !rest_bytes[..9].eq_ignore_ascii_case(b"<!doctype") {
        return None;
    }
    let next = rest_bytes[9];
    if !next.is_ascii_whitespace() && next != b'>' {
        return None;
    }
    // Per HTML5 §13.2.5.52, the DOCTYPE token ends at the very first `>`.
    let gt = rest.find('>')?;
    Some((pos, pos + gt + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::RowKind;

    #[test]
    fn html_paths_recognized_case_insensitively() {
        assert!(is_html_path("index.html"));
        assert!(is_html_path("website/docs/ssh-hosts.HTML"));
        assert!(is_html_path("legacy/page.htm"));
        assert!(!is_html_path("docs/spec.xhtml"));
        assert!(!is_html_path("README.md"));
        assert!(!is_html_path("src/main.rs"));
        assert!(!is_html_path("html"));
        assert!(!is_html_path("dir.html/file.txt"));
        assert!(!is_html_path("image.svg"));
    }

    #[test]
    fn sandbox_csp_handles_multibyte_utf8_at_byte_nine_without_panicking() {
        for input in ["<h1>日本語</h1>", "<p>Café世界</p>", "éééééé"] {
            let out = prepare_sandboxed_html(input);
            assert!(out.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
            assert!(out.contains(input));
        }
    }

    #[test]
    fn sandbox_csp_scans_many_leading_comments_in_linear_time() {
        let mut input = String::new();
        for _ in 0..5_000 {
            input.push_str("<!-- section -->\n");
        }
        input.push_str("<!DOCTYPE html>\n<html><body>ok</body></html>");
        let out = prepare_sandboxed_html(&input);
        assert!(out.starts_with("<!DOCTYPE html>\n<meta http-equiv=\"Content-Security-Policy\""));
        assert!(out.contains("<body>ok</body>"));
    }

    #[test]
    fn sandbox_csp_preserves_doctype_and_precedes_all_markup() {
        let input = "<!DOCTYPE html>\n<html lang=\"en\"><head><style>body{color:red}</style></head><body>Hi</body></html>";
        let out = prepare_sandboxed_html(input);
        assert!(out.starts_with("<!DOCTYPE html>\n<meta http-equiv=\"Content-Security-Policy\""));
        let meta_pos = out.find("Content-Security-Policy").unwrap();
        let html_pos = out.find("<html").unwrap();
        assert!(meta_pos < html_pos);
        assert!(out.contains("body{color:red}"));
    }

    #[test]
    fn sandbox_csp_handles_bom_and_leading_comments_before_doctype() {
        let input =
            "\u{FEFF}  <!-- generated -->\n<!doctype html>\n<script>evil()</script><p>ok</p>";
        let out = prepare_sandboxed_html(input);
        assert!(out.starts_with("<!doctype html>\n<meta http-equiv=\"Content-Security-Policy\""));
        let meta_pos = out.find("Content-Security-Policy").unwrap();
        let script_pos = out.find("<script>").unwrap();
        assert!(meta_pos < script_pos);
    }

    #[test]
    fn sandbox_csp_cannot_be_swallowed_by_unclosed_comment() {
        let input = "<!-- <head> <!DOCTYPE html>\n<script>evil()</script>";
        let out = prepare_sandboxed_html(input);
        assert!(out.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
    }

    #[test]
    fn sandbox_csp_handles_fragment_without_doctype_and_replaces_nul() {
        let input = "<div>Hello\0World</div>";
        let out = prepare_sandboxed_html(input);
        assert!(out.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
        assert!(!out.contains('\0'));
        assert!(out.contains("Hello\u{FFFD}World"));
    }

    #[test]
    fn sandbox_csp_handles_abrupt_comments_and_doctype_with_embedded_angle() {
        let input = "<!--><!--->  <!DOCTYPE html><!--><body>ok</body>";
        let out = prepare_sandboxed_html(input);
        assert!(out.starts_with("<!DOCTYPE html>\n<meta http-equiv=\"Content-Security-Policy\""));
        assert!(out.contains("<body>ok</body>"));

        // Even a crafted DOCTYPE containing `<!-->` ends at the first `>` in HTML5,
        // so our CSP meta always lands in Data state outside any comment.
        let crafted = "<!DOCTYPE html<!--><img src=\"https://evil.example/p.gif\">";
        let out = prepare_sandboxed_html(crafted);
        assert!(
            out.starts_with("<!DOCTYPE html<!-->\n<meta http-equiv=\"Content-Security-Policy\"")
        );
    }

    #[test]
    fn block_rules_json_is_valid_json_without_alternation() {
        let parsed: serde_json::Value =
            serde_json::from_str(HTML_PREVIEW_BLOCK_RULES_JSON).expect("valid JSON");
        let rules = parsed.as_array().expect("rule array");
        assert_eq!(rules.len(), 3);
        assert!(!HTML_PREVIEW_BLOCK_RULES_JSON.contains('|'));
    }

    #[test]
    fn diff_sides_handles_added_deleted_modified_and_effective_mode() {
        let added_rows = vec![Row {
            kind: RowKind::Added,
            old_line: None,
            new_line: Some(1),
            text: "<h1>New</h1>".into(),
            marks: Vec::new(),
        }];
        let added = HtmlDiffSides::from_rows(ChangeType::Added, &added_rows).unwrap();
        assert!(added.before.is_none());
        assert!(added.after.as_deref().unwrap().contains("<h1>New</h1>"));
        assert!(!added.has_both_sides());
        assert_eq!(added.effective_mode(HtmlPreviewMode::Before), HtmlPreviewMode::After);
        assert_eq!(added.effective_mode(HtmlPreviewMode::SideBySide), HtmlPreviewMode::After);

        let deleted_rows = vec![Row {
            kind: RowKind::Removed,
            old_line: Some(1),
            new_line: None,
            text: "<h1>Gone</h1>".into(),
            marks: Vec::new(),
        }];
        let deleted = HtmlDiffSides::from_rows(ChangeType::Deleted, &deleted_rows).unwrap();
        assert!(deleted.before.as_deref().unwrap().contains("<h1>Gone</h1>"));
        assert!(deleted.after.is_none());
        assert!(!deleted.has_both_sides());
        assert_eq!(deleted.effective_mode(HtmlPreviewMode::After), HtmlPreviewMode::Before);
        assert_eq!(deleted.effective_mode(HtmlPreviewMode::SideBySide), HtmlPreviewMode::Before);

        let modified_rows = vec![
            Row {
                kind: RowKind::Context,
                old_line: Some(1),
                new_line: Some(1),
                text: "<!DOCTYPE html>".into(),
                marks: Vec::new(),
            },
            Row {
                kind: RowKind::Removed,
                old_line: Some(2),
                new_line: None,
                text: "<p>Old</p>".into(),
                marks: Vec::new(),
            },
            Row {
                kind: RowKind::Added,
                old_line: None,
                new_line: Some(2),
                text: "<p>New</p>".into(),
                marks: Vec::new(),
            },
        ];
        let modified = HtmlDiffSides::from_rows(ChangeType::Modified, &modified_rows).unwrap();
        assert!(modified.has_both_sides());
        assert!(modified.before.as_deref().unwrap().contains("<p>Old</p>"));
        assert!(!modified.before.as_deref().unwrap().contains("<p>New</p>"));
        assert!(modified.after.as_deref().unwrap().contains("<p>New</p>"));
        assert!(!modified.after.as_deref().unwrap().contains("<p>Old</p>"));
        assert_eq!(
            modified.effective_mode(HtmlPreviewMode::SideBySide),
            HtmlPreviewMode::SideBySide
        );
    }

    #[test]
    fn diff_sides_rejects_oversized_html() {
        let huge = "a".repeat(MAX_HTML_PREVIEW_BYTES + 1);
        let rows = vec![Row {
            kind: RowKind::Added,
            old_line: None,
            new_line: Some(1),
            text: huge,
            marks: Vec::new(),
        }];
        let err = HtmlDiffSides::from_rows(ChangeType::Added, &rows).unwrap_err();
        assert!(err.contains("too large"));
    }
}
