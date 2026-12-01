//! Pointing at part of a page and telling an agent about it.
//!
//! The browser pane's picker (`picker.js`, run in a content world of the
//! pane's own) sends back what was picked as JSON: an element (its
//! selector, markup, box and styles) or a region (its box and the elements
//! inside it). Here that becomes the text typed into an agent's terminal:
//! cleaned of anything secret, cut down to a size a terminal prompt can
//! take, with the whole capture kept in a file beside the screenshot when
//! the text had to be cut.
//!
//! The text is shaped for several numbered annotations on one page, each
//! with its own note, though the pane sends one at a time for now:
//!
//! ```text
//! [Browser pick from http://localhost:3000/settings (viewport 1280×800), 1 annotation]
//! Page title: Settings
//!
//! #1 Element: button[data-testid="save"]
//! Note: Align this with the search field.
//! HTML: <button class="btn" data-testid="save">Save</button>
//! Box: x=912 y=124 w=142 h=36
//! Styles: display=inline-flex; padding=8px 12px; font-size=14px
//! Screenshot: /…/browser-captures/9b4a….png
//! ```

use std::cell::Cell;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// The picker script, evaluated in the pane's own content world.
pub const PICKER_SCRIPT: &str = include_str!("picker.js");

/// Stops the picker, if it is running, in the pane's content world.
pub const STOP_PICKER_SCRIPT: &str = "window.__tempestPick && window.__tempestPick.stop();";

/// The name of the content world the picker runs in, and of the message
/// handler it posts to (registered only in that world).
pub const CONTENT_WORLD: &str = "tempest.client";
pub const MESSAGE_HANDLER: &str = "tempestPicker";

/// At most this much of what came from the page goes in the text typed
/// into a terminal. The user's note is not counted.
pub const INLINE_LIMIT: usize = 2048;
/// An element's markup, inline: at most this many characters and lines.
pub const HTML_CHARS: usize = 1500;
pub const HTML_LINES: usize = 25;
/// How many of the elements in a region are listed inline.
pub const REGION_ELEMENTS: usize = 10;

/// How many captures are kept, and for how long.
pub const KEEP_CAPTURES: usize = 50;
pub const KEEP_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// What the picker sent.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PickMessage {
    Element(ElementPick),
    Region(RegionPick),
    /// The user gave up (Escape in the page).
    Cancel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    /// The rectangle grown by `by` on every side and kept within a
    /// viewport of `width` by `height`.
    pub fn padded_within(&self, by: f64, width: f64, height: f64) -> Rect {
        let left = (self.x - by).max(0.);
        let top = (self.y - by).max(0.);
        let right = (self.x + self.width + by).min(width.max(0.));
        let bottom = (self.y + self.height + by).min(height.max(0.));
        Rect { x: left, y: top, width: (right - left).max(0.), height: (bottom - top).max(0.) }
    }

    pub fn is_empty(&self) -> bool {
        self.width < 1. || self.height < 1.
    }

    fn describe(&self) -> String {
        format!(
            "x={} y={} w={} h={}",
            self.x.round() as i64,
            self.y.round() as i64,
            self.width.round() as i64,
            self.height.round() as i64
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
}

/// The page a pick was made on.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct PageInfo {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub viewport: Viewport,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ElementPick {
    #[serde(flatten)]
    pub page: PageInfo,
    /// Where the element is in the viewport, in CSS pixels.
    pub rect: Rect,
    pub element: Element,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Element {
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub html: String,
    #[serde(default)]
    pub text: String,
    /// Computed styles, by property. The picker sends a fixed list;
    /// [`curated_styles`] keeps those that say something.
    #[serde(default)]
    pub styles: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct RegionPick {
    #[serde(flatten)]
    pub page: PageInfo,
    pub rect: Rect,
    pub region: Region,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Region {
    /// The nearest element holding everything listed.
    #[serde(default)]
    pub ancestor: String,
    /// How many elements were found in the region; more than are listed
    /// when there were many.
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub elements: Vec<RegionElement>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct RegionElement {
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub rect: Rect,
}

impl PickMessage {
    /// Read what the picker posted. Whatever came from the page is cleaned
    /// of secret values before anything else sees it.
    pub fn parse(json: &str) -> Option<PickMessage> {
        let mut message: PickMessage = serde_json::from_str(json).ok()?;
        if let PickMessage::Element(pick) = &mut message {
            pick.element.html = redact_html(&pick.element.html);
        }
        Some(message)
    }
}

/// One thing pointed at, with what the user said about it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Annotation {
    pub target: Target,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Target {
    Element { rect: Rect, element: Element },
    Region { rect: Rect, region: Region },
}

impl Target {
    pub fn rect(&self) -> Rect {
        match self {
            Target::Element { rect, .. } | Target::Region { rect, .. } => *rect,
        }
    }

    /// What the Send bar calls it: `button.save (142×36)`, `Region (420×180)`.
    pub fn summary(&self) -> String {
        let rect = self.rect();
        let size = format!("{}×{}", rect.width.round() as i64, rect.height.round() as i64);
        match self {
            Target::Element { element, .. } => {
                let name = if element.selector.is_empty() {
                    element.tag.clone()
                } else {
                    shorten(&element.selector, 60).0
                };
                format!("{name} ({size})")
            }
            Target::Region { .. } => format!("Region ({size})"),
        }
    }

    /// The area to screenshot, in CSS pixels of the viewport: an element
    /// with a margin around it, a region as it was drawn.
    pub fn capture_rect(&self, viewport: Viewport) -> Rect {
        let pad = match self {
            Target::Element { .. } => 16.,
            Target::Region { .. } => 0.,
        };
        self.rect().padded_within(pad, viewport.width, viewport.height)
    }
}

/// Everything picked on a page, to be sent together.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Pick {
    pub page: PageInfo,
    pub annotations: Vec<Annotation>,
}

impl Pick {
    /// A pick of one element or region, from what the picker sent; `None`
    /// for a cancel.
    pub fn from_message(message: PickMessage) -> Option<Pick> {
        let (page, target) = match message {
            PickMessage::Element(pick) => {
                (pick.page, Target::Element { rect: pick.rect, element: pick.element })
            }
            PickMessage::Region(pick) => {
                (pick.page, Target::Region { rect: pick.rect, region: pick.region })
            }
            PickMessage::Cancel => return None,
        };
        Some(Pick { page, annotations: vec![Annotation { target, note: String::new() }] })
    }
}

/// Files that go with an annotation, by where they are on this machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attachments {
    /// The cropped screenshot of each annotation, in order, if one was saved.
    pub screenshots: Vec<Option<String>>,
    /// Where the whole capture is written if the text had to be cut.
    pub full_capture: Option<String>,
}

/// The text to send, and whether anything was left out of it (in which
/// case the full capture belongs in its file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formatted {
    pub text: String,
    pub truncated: bool,
}

/// The text typed into an agent's terminal for a pick.
///
/// Files are named only if `attachments` names them; for an agent on
/// another machine, pass none, since a path here means nothing there.
pub fn format_pick(pick: &Pick, attachments: &Attachments) -> Formatted {
    // The markup gives way first when there is too much: down to a floor,
    // then the region lists shorten.
    let mut html_chars = HTML_CHARS;
    let mut region_elements = REGION_ELEMENTS;
    loop {
        let (text, page_bytes, truncated) =
            format_with(pick, attachments, html_chars, region_elements);
        if page_bytes <= INLINE_LIMIT || (html_chars <= 200 && region_elements <= 3) {
            return Formatted { text, truncated };
        }
        if html_chars > 200 {
            html_chars = (html_chars / 2).max(200);
        } else {
            region_elements -= 1;
        }
    }
}

/// The text, how many of its bytes came from the page, and whether any of
/// the page's part was cut.
fn format_with(
    pick: &Pick,
    attachments: &Attachments,
    html_chars: usize,
    region_elements: usize,
) -> (String, usize, bool) {
    let mut lines: Vec<String> = Vec::new();
    let mut note_bytes = 0;
    let truncated = Cell::new(false);
    let cut = |text: &str, limit: usize| {
        let (text, was_cut) = shorten(&one_line(text), limit);
        truncated.set(truncated.get() || was_cut);
        text
    };
    let count = pick.annotations.len();
    let viewport = pick.page.viewport;
    lines.push(format!(
        "[Browser pick from {} (viewport {}×{}), {count} annotation{}]",
        cut(&pick.page.url, 300),
        viewport.width.round() as i64,
        viewport.height.round() as i64,
        if count == 1 { "" } else { "s" }
    ));
    if !pick.page.title.trim().is_empty() {
        lines.push(format!("Page title: {}", cut(&pick.page.title, 120)));
    }
    for (index, annotation) in pick.annotations.iter().enumerate() {
        lines.push(String::new());
        let number = index + 1;
        match &annotation.target {
            Target::Element { rect, element } => {
                let name =
                    if element.selector.is_empty() { &element.tag } else { &element.selector };
                lines.push(format!("#{number} Element: {}", cut(name, 200)));
                note_bytes += push_note(&mut lines, &annotation.note);
                if !element.html.trim().is_empty() {
                    let (html, was_cut) = shorten_markup(&element.html, html_chars);
                    truncated.set(truncated.get() || was_cut);
                    lines.push(format!("HTML: {html}"));
                }
                if !element.text.trim().is_empty() && element.html.trim().is_empty() {
                    lines.push(format!("Text: {}", cut(&element.text, 200)));
                }
                lines.push(format!("Box: {}", rect.describe()));
                let styles = curated_styles(&element.styles);
                if !styles.is_empty() {
                    let styles: Vec<String> = styles
                        .iter()
                        .map(|(name, value)| format!("{name}={}", cut(value, 80)))
                        .collect();
                    lines.push(format!("Styles: {}", styles.join("; ")));
                }
            }
            Target::Region { rect, region } => {
                lines.push(format!("#{number} Region: {}", rect.describe()));
                note_bytes += push_note(&mut lines, &annotation.note);
                if !region.ancestor.is_empty() {
                    lines.push(format!("Inside: {}", cut(&region.ancestor, 200)));
                }
                let total = region.total.max(region.elements.len());
                if total > 0 {
                    let shown = region.elements.len().min(region_elements);
                    truncated.set(truncated.get() || shown < total);
                    lines.push(if shown < total {
                        format!("Elements ({shown} of {total}):")
                    } else {
                        format!("Elements ({total}):")
                    });
                    for element in &region.elements[..shown] {
                        let text = cut(&element.text, 60);
                        let name = cut(&element.selector, 100);
                        lines.push(if text.is_empty() {
                            format!("- {name}")
                        } else {
                            format!("- {name} \"{text}\"")
                        });
                    }
                }
            }
        }
        if let Some(Some(screenshot)) = attachments.screenshots.get(index) {
            lines.push(format!("Screenshot: {screenshot}"));
        }
    }
    let truncated = truncated.get();
    if truncated && let Some(full) = &attachments.full_capture {
        lines.push(String::new());
        lines.push(format!("Full capture (the above is shortened): {full}"));
    }
    let text = lines.join("\n");
    let page_bytes = text.len().saturating_sub(note_bytes);
    (text, page_bytes, truncated)
}

/// Add the user's note, if there is one; returns its size.
fn push_note(lines: &mut Vec<String>, note: &str) -> usize {
    let note = note.trim();
    if note.is_empty() {
        return 0;
    }
    let line = if note.contains('\n') { format!("Note:\n{note}") } else { format!("Note: {note}") };
    let size = line.len() + 1;
    lines.push(line);
    size
}

/// Text on one line, its runs of white space made single spaces.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `limit` characters, with an ellipsis if any were cut.
fn shorten(text: &str, limit: usize) -> (String, bool) {
    if text.chars().count() <= limit {
        return (text.to_owned(), false);
    }
    let mut short: String = text.chars().take(limit.saturating_sub(1)).collect();
    short.push('…');
    (short, true)
}

/// Markup cut to `chars` characters and [`HTML_LINES`] lines.
fn shorten_markup(html: &str, chars: usize) -> (String, bool) {
    let trimmed = html.trim();
    let lines: Vec<&str> = trimmed.lines().collect();
    let mut cut = lines.len() > HTML_LINES;
    let kept = lines[..lines.len().min(HTML_LINES)].join("\n");
    let (mut kept, was_cut) = shorten(&kept, chars);
    cut |= was_cut;
    if cut && !kept.ends_with('…') {
        kept.push('…');
    }
    // A multi-line fragment starts on its own line, so it reads as markup.
    if kept.contains('\n') {
        kept = format!("\n{kept}");
    }
    (kept, cut)
}

/// The computed styles worth telling, in the picker's order, without the
/// values every element has unless something set them.
pub fn curated_styles(
    styles: &serde_json::Map<String, serde_json::Value>,
) -> Vec<(String, String)> {
    const ORDER: [&str; 22] = [
        "display",
        "position",
        "flex-direction",
        "justify-content",
        "align-items",
        "gap",
        "grid-template-columns",
        "width",
        "height",
        "margin",
        "padding",
        "color",
        "background-color",
        "font-family",
        "font-size",
        "font-weight",
        "line-height",
        "border",
        "border-radius",
        "opacity",
        "overflow",
        "z-index",
    ];
    let flex = styles
        .get("display")
        .and_then(|value| value.as_str())
        .is_some_and(|display| display.contains("flex"));
    let grid = styles
        .get("display")
        .and_then(|value| value.as_str())
        .is_some_and(|display| display.contains("grid"));
    ORDER
        .iter()
        .filter_map(|&name| {
            let value = styles.get(name)?.as_str()?.trim();
            let noise = value.is_empty()
                || match name {
                    "position" => value == "static",
                    "flex-direction" => !flex || value == "row",
                    "justify-content" | "align-items" => {
                        !(flex || grid) || matches!(value, "normal" | "stretch")
                    }
                    "gap" => !(flex || grid) || matches!(value, "normal" | "0px" | "normal normal"),
                    "grid-template-columns" => !grid || value == "none",
                    "margin" | "padding" => matches!(value, "0px" | "0px 0px 0px 0px"),
                    "background-color" => {
                        matches!(value, "rgba(0, 0, 0, 0)" | "transparent")
                    }
                    "line-height" => value == "normal",
                    "border" => {
                        value.starts_with("0px") || value.contains("none") && !value.contains("px ")
                    }
                    "border-radius" => value == "0px",
                    "opacity" => value == "1",
                    "overflow" => value == "visible" || value == "visible visible",
                    "z-index" => value == "auto",
                    _ => false,
                };
            (!noise).then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

/// Markup with the values of password, card and one-time-code fields
/// replaced by `[redacted]`: in `<input value="…">` and in the text of
/// such a `<textarea>`. The picker does this before the markup leaves the
/// page; this does it again for anything it missed.
pub fn redact_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = find_tag(rest) {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let end = tag_end(rest);
        let tag = &rest[..end];
        let name: String = tag[1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        let attributes = parse_attributes(tag);
        let secret = is_secret_field(&attributes);
        if secret && (name == "input" || name == "textarea") {
            out.push_str(&redact_value_attribute(tag, &attributes));
        } else {
            out.push_str(tag);
        }
        rest = &rest[end..];
        if secret && name == "textarea" {
            let close = rest.to_ascii_lowercase().find("</textarea").unwrap_or(rest.len());
            if !rest[..close].trim().is_empty() {
                out.push_str("[redacted]");
            }
            rest = &rest[close..];
        }
    }
    out.push_str(rest);
    out
}

/// Where the next tag starts: `<` followed by a letter.
fn find_tag(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len()).find(|&at| {
        bytes[at] == b'<' && bytes.get(at + 1).is_some_and(|next| next.is_ascii_alphabetic())
    })
}

/// The length of the tag at the start of `text`, quotes respected.
fn tag_end(text: &str) -> usize {
    let mut quote = None;
    for (at, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), c) if c == open => quote = None,
            (None, '>') => return at + 1,
            _ => {}
        }
    }
    text.len()
}

/// A tag's attributes: name (lower case), value, and where the value is in
/// the tag (start and end, quotes excluded), if it has one.
type Attribute = (String, String, Option<(usize, usize)>);

fn parse_attributes(tag: &str) -> Vec<Attribute> {
    let bytes = tag.as_bytes();
    let mut attributes = Vec::new();
    let mut at = 1;
    // The tag's name.
    while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
        at += 1;
    }
    loop {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if at >= bytes.len() || bytes[at] == b'>' {
            break;
        }
        let start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && !matches!(bytes[at], b'=' | b'>' | b'/')
        {
            at += 1;
        }
        let name = tag[start..at].to_ascii_lowercase();
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if at < bytes.len() && bytes[at] == b'=' {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            let (value_start, value_end);
            if at < bytes.len() && (bytes[at] == b'"' || bytes[at] == b'\'') {
                let quote = bytes[at];
                value_start = at + 1;
                at = value_start;
                while at < bytes.len() && bytes[at] != quote {
                    at += 1;
                }
                value_end = at;
                at = (at + 1).min(bytes.len());
            } else {
                value_start = at;
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
                    at += 1;
                }
                value_end = at;
            }
            let value = tag[value_start..value_end].to_owned();
            attributes.push((name, value, Some((value_start, value_end))));
        } else if !name.is_empty() {
            attributes.push((name, String::new(), None));
        } else {
            at += 1;
        }
    }
    attributes
}

/// A field whose value is a password, card details or a one-time code.
fn is_secret_field(attributes: &[Attribute]) -> bool {
    let get = |wanted: &str| {
        attributes
            .iter()
            .find(|(name, _, _)| name == wanted)
            .map(|(_, value, _)| value.to_ascii_lowercase())
    };
    let password = get("type").is_some_and(|kind| kind.trim() == "password");
    let autocomplete = get("autocomplete").unwrap_or_default();
    let secret_autocomplete = autocomplete
        .split_whitespace()
        .any(|token| token.starts_with("cc-") || token == "one-time-code");
    password || secret_autocomplete
}

fn redact_value_attribute(tag: &str, attributes: &[Attribute]) -> String {
    let mut out = tag.to_owned();
    // From the end, so earlier positions stay right.
    let mut values: Vec<(usize, usize)> = attributes
        .iter()
        .filter(|(name, value, _)| name == "value" && !value.is_empty())
        .filter_map(|(_, _, place)| *place)
        .collect();
    values.sort_by_key(|place| std::cmp::Reverse(place.0));
    for (start, end) in values {
        out.replace_range(start..end, "[redacted]");
    }
    out
}

/// Which saved captures to delete: beyond the newest [`KEEP_CAPTURES`],
/// and any older than [`KEEP_FOR`]. Given each file's name and when it was
/// written.
pub fn expired_captures(files: &[(String, SystemTime)], now: SystemTime) -> Vec<String> {
    let mut files: Vec<&(String, SystemTime)> = files.iter().collect();
    files.sort_by_key(|(_, written)| std::cmp::Reverse(*written));
    files
        .iter()
        .enumerate()
        .filter(|(rank, (_, written))| {
            *rank >= KEEP_CAPTURES || now.duration_since(*written).is_ok_and(|age| age > KEEP_FOR)
        })
        .map(|(_, (name, _))| name.clone())
        .collect()
}

/// A capture file's name, by its id: `<id>.png` or `<id>.json`. Only names
/// of that shape are ever deleted.
pub fn is_capture_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(extension, "png" | "json")
        && stem.len() == 36
        && stem.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// An agent a pick could go to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// The agent's id (its tab's terminal id).
    pub id: String,
    /// Shown in a pane other than the browser's: how far that pane is from
    /// the browser's, in the workspace's order of panes. `None` when it is
    /// not on screen.
    pub beside: Option<usize>,
}

/// The agent a pick goes to unless the user chooses another: the nearest
/// one on screen in another pane, else the one this tab sent to last,
/// else the first.
pub fn default_target<'a>(candidates: &'a [Candidate], last: Option<&str>) -> Option<&'a str> {
    if let Some(nearest) = candidates
        .iter()
        .filter_map(|candidate| Some((candidate.beside?, candidate)))
        .min_by_key(|(distance, _)| *distance)
    {
        return Some(&nearest.1.id);
    }
    if let Some(last) = last.and_then(|last| candidates.iter().find(|c| c.id == last)) {
        return Some(&last.id);
    }
    candidates.first().map(|candidate| candidate.id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element_message() -> &'static str {
        r#"{
            "kind": "element",
            "url": "http://localhost:3000/settings",
            "title": "Settings",
            "viewport": {"width": 1280, "height": 800},
            "rect": {"x": 912.2, "y": 124, "width": 142, "height": 36},
            "element": {
                "selector": "button[data-testid=\"save\"]",
                "tag": "button",
                "html": "<button class=\"btn\" data-testid=\"save\">Save</button>",
                "text": "Save",
                "styles": {
                    "display": "inline-flex", "position": "static", "align-items": "center",
                    "padding": "8px 12px", "margin": "0px", "color": "rgb(255, 255, 255)",
                    "background-color": "rgba(0, 0, 0, 0)", "font-size": "14px",
                    "opacity": "1", "overflow": "hidden", "z-index": "auto",
                    "border": "0px none rgb(0, 0, 0)", "line-height": "normal"
                }
            }
        }"#
    }

    fn pick_of(json: &str, note: &str) -> Pick {
        let mut pick = Pick::from_message(PickMessage::parse(json).unwrap()).unwrap();
        pick.annotations[0].note = note.to_owned();
        pick
    }

    #[test]
    fn an_element_is_told_in_full_when_it_is_small() {
        let pick = pick_of(element_message(), "Align this with the search field.");
        let attachments = Attachments {
            screenshots: vec![Some("/c/browser-captures/a.png".into())],
            full_capture: Some("/c/browser-captures/a.json".into()),
        };
        let formatted = format_pick(&pick, &attachments);
        assert!(!formatted.truncated);
        assert_eq!(
            formatted.text,
            "[Browser pick from http://localhost:3000/settings (viewport 1280×800), 1 annotation]\n\
             Page title: Settings\n\
             \n\
             #1 Element: button[data-testid=\"save\"]\n\
             Note: Align this with the search field.\n\
             HTML: <button class=\"btn\" data-testid=\"save\">Save</button>\n\
             Box: x=912 y=124 w=142 h=36\n\
             Styles: display=inline-flex; align-items=center; padding=8px 12px; color=rgb(255, 255, 255); font-size=14px; overflow=hidden\n\
             Screenshot: /c/browser-captures/a.png"
        );
    }

    #[test]
    fn a_blank_note_and_no_files_leave_their_lines_out() {
        let pick = pick_of(element_message(), "  ");
        let text = format_pick(&pick, &Attachments::default()).text;
        assert!(!text.contains("Note:"), "{text}");
        assert!(!text.contains("Screenshot:"), "{text}");
        // A note of several lines starts on its own line.
        let pick = pick_of(element_message(), "one\ntwo");
        let text = format_pick(&pick, &Attachments::default()).text;
        assert!(text.contains("\nNote:\none\ntwo\nHTML:"), "{text}");
    }

    #[test]
    fn long_markup_is_cut_and_the_full_capture_named() {
        let mut pick = pick_of(element_message(), "");
        let Target::Element { element, .. } = &mut pick.annotations[0].target else {
            unreachable!()
        };
        element.html = format!("<div>{}</div>", "<p>row</p>\n".repeat(400));
        let attachments =
            Attachments { screenshots: vec![None], full_capture: Some("/c/x.json".into()) };
        let formatted = format_pick(&pick, &attachments);
        assert!(formatted.truncated);
        assert!(formatted.text.contains("…"), "{}", formatted.text);
        assert!(formatted.text.ends_with("Full capture (the above is shortened): /c/x.json"));
        let html_lines =
            formatted.text.lines().skip_while(|line| !line.starts_with("HTML:")).count();
        assert!(html_lines <= HTML_LINES + 5, "{}", formatted.text);
        assert!(formatted.text.len() <= INLINE_LIMIT + 200, "{}", formatted.text.len());
        // Without a file to name, it is only cut.
        let formatted = format_pick(&pick, &Attachments::default());
        assert!(formatted.truncated && !formatted.text.contains("Full capture"));
    }

    #[test]
    fn a_long_single_line_of_markup_keeps_within_the_inline_limit() {
        let mut pick = pick_of(element_message(), &"a long note ".repeat(300));
        let Target::Element { element, .. } = &mut pick.annotations[0].target else {
            unreachable!()
        };
        element.html = format!("<div class=\"{}\">x</div>", "c ".repeat(5000));
        let formatted = format_pick(&pick, &Attachments::default());
        let note = pick.annotations[0].note.trim().len();
        assert!(formatted.truncated);
        // The note is the user's and is sent whole; the page's part is capped.
        assert!(formatted.text.len() - note <= INLINE_LIMIT, "{}", formatted.text.len() - note);
        assert!(formatted.text.contains(pick.annotations[0].note.trim()));
    }

    #[test]
    fn a_region_lists_what_is_inside_it() {
        let elements: Vec<String> = (0..14)
            .map(|n| {
                format!(
                    r#"{{"selector": "li:nth-of-type({n})", "tag": "li", "text": "Item   {n}", "rect": {{"x":0,"y":0,"width":10,"height":10}}}}"#
                )
            })
            .collect();
        let json = format!(
            r#"{{"kind": "region", "url": "file:///tmp/a.html", "title": "",
                "viewport": {{"width": 800, "height": 600}},
                "rect": {{"x": 10, "y": 20, "width": 420, "height": 180}},
                "region": {{"ancestor": "ul.items", "total": 14, "elements": [{}]}}}}"#,
            elements.join(",")
        );
        let pick = pick_of(&json, "These overlap.");
        assert_eq!(pick.annotations[0].target.summary(), "Region (420×180)");
        let formatted = format_pick(&pick, &Attachments::default());
        let text = &formatted.text;
        assert!(formatted.truncated);
        assert!(text.starts_with("[Browser pick from file:///tmp/a.html (viewport 800×600), 1 annotation]\n\n#1 Region: x=10 y=20 w=420 h=180\nNote: These overlap.\nInside: ul.items\nElements (10 of 14):\n- li:nth-of-type(0) \"Item 0\"\n"), "{text}");
        assert!(!text.contains("Page title"));
        assert!(!text.contains("nth-of-type(10)"));
    }

    #[test]
    fn several_annotations_are_numbered() {
        let first = pick_of(element_message(), "first");
        let mut pick = first.clone();
        pick.annotations.push(Annotation { note: "second".into(), ..first.annotations[0].clone() });
        let text = format_pick(&pick, &Attachments::default()).text;
        assert!(text.contains("), 2 annotations]"));
        assert!(text.contains("\n\n#1 Element: ") && text.contains("\n\n#2 Element: "));
    }

    #[test]
    fn secret_values_are_redacted() {
        let html = r#"<form><input type="password" value="hunter2"><input TYPE='PASSWORD' value='x y'>
            <input autocomplete="cc-number" value=4111111111111111><input autocomplete="shipping cc-exp" value="12/30">
            <input autocomplete="one-time-code" value="123456" name="otp"><input type="text" value="kept">
            <textarea autocomplete="cc-csc">999</textarea><textarea>kept too</textarea><input type=password></form>"#;
        let redacted = redact_html(html);
        for secret in ["hunter2", "x y", "4111111111111111", "12/30", "123456", "999"] {
            assert!(!redacted.contains(secret), "{secret} in {redacted}");
        }
        assert!(redacted.contains(r#"<input type="password" value="[redacted]">"#), "{redacted}");
        assert!(redacted.contains("value=[redacted]>"), "{redacted}");
        assert!(redacted.contains(r#"value="kept""#) && redacted.contains("kept too"));
        assert!(redacted.contains(r#"<textarea autocomplete="cc-csc">[redacted]</textarea>"#));
        // A `>` inside a quoted value does not end the tag early.
        let tricky = r#"<input data-x="a>b" type="password" value="secret">"#;
        assert_eq!(
            redact_html(tricky),
            r#"<input data-x="a>b" type="password" value="[redacted]">"#
        );
        // What arrives from the page is redacted as it is read.
        let json = element_message().replace(
            r#"<button class=\"btn\" data-testid=\"save\">Save</button>"#,
            r#"<input type=\"password\" value=\"hunter2\">"#,
        );
        let Some(PickMessage::Element(pick)) = PickMessage::parse(&json) else { panic!() };
        assert_eq!(pick.element.html, r#"<input type="password" value="[redacted]">"#);
    }

    #[test]
    fn escape_sequences_from_the_page_reach_the_text_only_as_typed_characters() {
        // The text is cleaned of escapes where it is typed (tempest-control's
        // sanitize_message); here what matters is that page text stays on
        // its line and cannot add lines of its own.
        let json = element_message().replace("Settings", "Evil\\n\\u001b[201~rm -rf /");
        let pick = pick_of(&json, "");
        let text = format_pick(&pick, &Attachments::default()).text;
        assert!(text.contains("Page title: Evil \u{1b}[201~rm -rf /\n"), "{text}");
    }

    #[test]
    fn styles_that_say_nothing_are_left_out() {
        let styles: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            r#"{"display": "block", "flex-direction": "row", "justify-content": "normal",
                "gap": "normal", "grid-template-columns": "none", "position": "relative",
                "margin": "0px", "padding": "4px", "border": "1px solid rgb(0, 0, 0)",
                "border-radius": "0px", "opacity": "0.5", "z-index": "3", "width": "100px"}"#,
        )
        .unwrap();
        assert_eq!(
            curated_styles(&styles),
            [
                ("display", "block"),
                ("position", "relative"),
                ("width", "100px"),
                ("padding", "4px"),
                ("border", "1px solid rgb(0, 0, 0)"),
                ("opacity", "0.5"),
                ("z-index", "3"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
        );
    }

    #[test]
    fn a_cancel_is_no_pick_and_nonsense_is_nothing() {
        assert_eq!(PickMessage::parse(r#"{"kind":"cancel"}"#), Some(PickMessage::Cancel));
        assert_eq!(Pick::from_message(PickMessage::Cancel), None);
        assert_eq!(PickMessage::parse(r#"{"kind":"other"}"#), None);
        assert_eq!(PickMessage::parse("not json"), None);
    }

    #[test]
    fn the_screenshot_area_is_padded_for_an_element_and_kept_on_screen() {
        let viewport = Viewport { width: 800., height: 600. };
        let element = Target::Element {
            rect: Rect { x: 5., y: 100., width: 50., height: 20. },
            element: Element::default(),
        };
        assert_eq!(element.capture_rect(viewport), Rect { x: 0., y: 84., width: 71., height: 52. });
        let region = Target::Region {
            rect: Rect { x: 700., y: 500., width: 300., height: 300. },
            region: Region::default(),
        };
        assert_eq!(
            region.capture_rect(viewport),
            Rect { x: 700., y: 500., width: 100., height: 100. }
        );
        assert!(Rect { x: 0., y: 0., width: 0.4, height: 10. }.is_empty());
    }

    #[test]
    fn old_and_surplus_captures_are_expired() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 24 * 3600);
        let mut files: Vec<(String, SystemTime)> = (0..60)
            .map(|n| (format!("recent-{n}"), now - Duration::from_secs(60 * (n + 1))))
            .collect();
        files.push(("old".into(), now - Duration::from_secs(25 * 3600)));
        let mut expired = expired_captures(&files, now);
        expired.sort();
        let mut wanted: Vec<String> = (50..60).map(|n| format!("recent-{n}")).collect();
        wanted.push("old".into());
        wanted.sort();
        assert_eq!(expired, wanted);
        assert!(expired_captures(&files[..3], now).is_empty());
    }

    #[test]
    fn only_capture_files_are_deleted() {
        assert!(is_capture_file(Path::new("/c/0b9f4c1e-7a5d-4c3b-9e2f-1a2b3c4d5e6f.png")));
        assert!(is_capture_file(Path::new("0b9f4c1e-7a5d-4c3b-9e2f-1a2b3c4d5e6f.json")));
        assert!(!is_capture_file(Path::new("/c/notes.png")));
        assert!(!is_capture_file(Path::new("/c/0b9f4c1e-7a5d-4c3b-9e2f-1a2b3c4d5e6f.txt")));
    }

    #[test]
    fn the_default_agent_is_beside_then_last_then_any() {
        let candidate = |id: &str, beside: Option<usize>| Candidate { id: id.into(), beside };
        let agents = [
            candidate("a", None),
            candidate("b", Some(2)),
            candidate("c", Some(1)),
            candidate("d", None),
        ];
        assert_eq!(default_target(&agents, Some("d")), Some("c"));
        let hidden = [candidate("a", None), candidate("d", None)];
        assert_eq!(default_target(&hidden, Some("d")), Some("d"));
        assert_eq!(default_target(&hidden, Some("gone")), Some("a"));
        assert_eq!(default_target(&hidden, None), Some("a"));
        assert_eq!(default_target(&[], Some("a")), None);
    }
}
