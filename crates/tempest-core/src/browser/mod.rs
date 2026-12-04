//! The browser pane's rules that need no page to be decided: what a
//! failed navigation is called and what is shown for it, where a page may
//! go, what is a download, and what a downloaded file is named. What is
//! sent to an agent about a part of a page is in [`pick`].

pub mod console;
pub mod control;
pub mod pick;
pub mod policy;
pub mod protocol;
pub mod snapshot;

/// Minimal, read-only console and failed-request observer injected at document
/// start into `WKContentWorld.pageWorld`. Posts only to the unprivileged
/// `tempestConsole` handler.
pub const CONSOLE_SHIM_SCRIPT: &str = include_str!("console_shim.js");

/// Isolated-world (`pick::CONTENT_WORLD`) agent overlay, animated cursor,
/// capture-phase `isTrusted` input shield, DOM snapshot + element ref map,
/// and synthetic action helpers. Invisible to page scripts.
pub const AGENT_OVERLAY_SCRIPT: &str = include_str!("agent_overlay.js");

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;

use crate::url_utils::{host_of, is_navigable};

/// Why a page could not be gone to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// No such host: the name could not be looked up.
    HostNotFound,
    /// The host is there and would not take the connection.
    Refused,
    /// This machine has no network.
    Offline,
    TimedOut,
    /// The secure connection could not be made, or its certificate is bad.
    Insecure,
    /// A local file that is not there, or may not be read.
    NoSuchFile,
    Other,
}

/// What a navigation's error means, from its `NSError` domain and code.
/// `None` for the errors that are not failures to tell anyone of: a load
/// that was stopped, or one that turned into a download.
pub fn classify_failure(domain: &str, code: i64) -> Option<FailureKind> {
    match (domain, code) {
        // Stopped, by the user or by another navigation.
        ("NSURLErrorDomain", -999) => None,
        // "Frame load interrupted" (the response became a download), and
        // "plug-in handled load".
        ("WebKitErrorDomain", 102 | 204) => None,
        ("NSURLErrorDomain", -1003 | -1006) => Some(FailureKind::HostNotFound),
        ("NSURLErrorDomain", -1004) => Some(FailureKind::Refused),
        ("NSURLErrorDomain", -1005 | -1009 | -1018 | -1020) => Some(FailureKind::Offline),
        ("NSURLErrorDomain", -1001) => Some(FailureKind::TimedOut),
        ("NSURLErrorDomain", -1206..=-1200) => Some(FailureKind::Insecure),
        ("NSURLErrorDomain", -1102..=-1100) => Some(FailureKind::NoSuchFile),
        ("NSCocoaErrorDomain", 257 | 260) => Some(FailureKind::NoSuchFile),
        _ => Some(FailureKind::Other),
    }
}

/// Text made safe to put in a page, between tags or in a quoted attribute.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// The heading of a failure's page, which is also its tab's name.
pub fn failure_heading(kind: FailureKind, url: &str) -> String {
    let host = host_of(url).unwrap_or(url);
    match kind {
        FailureKind::HostNotFound => format!("Can\u{2019}t find {host}"),
        FailureKind::Refused => format!("Can\u{2019}t connect to {host}"),
        FailureKind::Offline => "No internet connection".to_owned(),
        FailureKind::TimedOut => format!("{host} took too long to answer"),
        FailureKind::Insecure => format!("Can\u{2019}t connect securely to {host}"),
        FailureKind::NoSuchFile => "Can\u{2019}t open the file".to_owned(),
        FailureKind::Other => "Can\u{2019}t open the page".to_owned(),
    }
}

/// The page shown in place of one that could not be gone to: what went
/// wrong, the address, and a link that tries it again. `detail` is the
/// system's own words for the error. Everything from outside is escaped,
/// and only an address the pane would go to becomes a link.
pub fn failure_page(kind: FailureKind, url: &str, detail: &str) -> String {
    let host = escape_html(host_of(url).unwrap_or(url));
    let heading = escape_html(&failure_heading(kind, url));
    let explanation = match kind {
        FailureKind::HostNotFound => format!(
            "The server at <strong>{host}</strong> can\u{2019}t be found because the DNS lookup \
             failed. Check the address for typos, or verify your network connection."
        ),
        FailureKind::Refused => format!(
            "<strong>{host}</strong> refused the connection. Check that the server is running \
             and that the port is right."
        ),
        FailureKind::Offline => {
            "This computer is not connected to the internet, or the connection was lost.".to_owned()
        }
        FailureKind::TimedOut => format!(
            "<strong>{host}</strong> did not answer in time. It may be busy, or unreachable \
             from this network."
        ),
        FailureKind::Insecure => format!(
            "A secure connection to <strong>{host}</strong> could not be made, or its \
             certificate could not be trusted."
        ),
        FailureKind::NoSuchFile => "The file is not there any more, or may not be read.".to_owned(),
        FailureKind::Other => "The page could not be loaded.".to_owned(),
    };
    let retry = if is_navigable(url) {
        format!("<a class=\"retry\" id=\"retry\" href=\"{}\">Try Again</a>", escape_html(url))
    } else {
        String::new()
    };
    let (detail, address) = (escape_html(detail), escape_html(url));
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<title>{heading}</title>
<style>
  * {{ margin: 0; padding: 0; box-sizing: border-box; }}
  body {{
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: #1a1a2e;
    color: #e0e0e0;
    display: flex;
    align-items: center;
    justify-content: center;
    min-height: 100vh;
    padding: 2rem;
  }}
  .container {{ max-width: 480px; text-align: center; }}
  h1 {{ font-size: 1.25rem; font-weight: 600; margin-bottom: 0.75rem; color: #ffffff; }}
  .detail {{ color: #999; font-size: 0.85rem; line-height: 1.5; margin-bottom: 1.5rem; }}
  .retry {{
    display: inline-block;
    padding: 0.4rem 1rem;
    border-radius: 6px;
    background: rgba(255,255,255,0.1);
    color: #ffffff;
    font-size: 0.85rem;
    text-decoration: none;
  }}
  .retry:hover {{ background: rgba(255,255,255,0.18); }}
  .error-code {{
    font-family: ui-monospace, SFMono-Regular, "SF Mono", Menlo, monospace;
    color: #777;
    font-size: 0.75rem;
    margin-top: 1.5rem;
    overflow-wrap: anywhere;
  }}
</style>
</head>
<body>
  <div class="container">
    <h1>{heading}</h1>
    <p class="detail">{explanation}</p>
    {retry}
    <p class="error-code">{detail}<br>{address}</p>
  </div>
</body>
</html>"#
    )
}

/// The scheme of an address, in lower case.
fn scheme_of(url: &str) -> Option<String> {
    let (scheme, _) = url.trim().split_once(':')?;
    let valid = scheme.chars().next().is_some_and(|first| first.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then(|| scheme.to_ascii_lowercase())
}

/// Whether a page, or a frame in it, may go to an address by itself:
/// web pages, files, and what pages make for their own frames. An address
/// for another program (`mailto:`, an app's own scheme) goes nowhere.
pub fn page_may_go_to(url: &str) -> bool {
    matches!(scheme_of(url).as_deref(), Some("http" | "https" | "file" | "about" | "data" | "blob"))
}

/// Whether a link that asks for a new window is followed in the pane it
/// is in: to a web page always, to a file only when a file asks (`from`
/// is the address of the frame that asked, not of the page around it),
/// and never to a script or another program's address.
pub fn opens_in_pane(target: &str, from: &str) -> bool {
    opens_in_pane_confined(target, from, None)
}

/// Like [`opens_in_pane`], except when `confined_file_url` is set (for HTML
/// mirrored from an SSH host), no `file:` new-window target is ever allowed —
/// only `http:` / `https:` links may open.
pub fn opens_in_pane_confined(target: &str, from: &str, confined_file_url: Option<&str>) -> bool {
    match scheme_of(target).as_deref() {
        Some("http" | "https") => true,
        Some("file") => confined_file_url.is_none() && scheme_of(from).as_deref() == Some("file"),
        _ => false,
    }
}

/// Whether a navigation inside a browser pane (main frame or subframe) may
/// proceed. When `confined_file_url` is set (for HTML mirrored from an SSH
/// host), any `file:` address other than that exact document is refused so
/// host-authored HTML cannot navigate to or embed arbitrary local Mac files.
pub fn page_may_go_to_confined(target: &str, confined_file_url: Option<&str>) -> bool {
    if !page_may_go_to(target) {
        return false;
    }
    if let Some(own) = confined_file_url
        && scheme_of(target).as_deref() == Some("file")
    {
        return crate::markdown::is_same_document_url(target, own);
    }
    true
}

/// Whether a response is saved rather than shown: one its server says is
/// an attachment, or one for the whole page that the page cannot show.
pub fn is_download(
    can_be_shown: bool,
    for_main_frame: bool,
    content_disposition: Option<&str>,
) -> bool {
    let attachment = content_disposition
        .is_some_and(|value| value.trim_start().to_ascii_lowercase().starts_with("attachment"));
    attachment || (for_main_frame && !can_be_shown)
}

/// The longest name a download is given, in bytes of UTF-8. A file's name
/// may be 255 bytes (or, on older volumes, 255 UTF-16 units, which a name
/// never has more of than bytes); this leaves room for the ` (12)` of a
/// name in use.
const NAME_BYTES: usize = 200;
/// How much of that an extension may take.
const EXTENSION_BYTES: usize = 40;

/// The start of `text` that fits in `bytes` bytes, cut between characters.
fn within_bytes(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A name for a downloaded file that is only ever a name: the last part
/// of what was suggested, without separators or control characters, never
/// hidden, never empty, and never longer than a file's name may be.
pub fn download_file_name(suggested: &str) -> String {
    let last = suggested.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|character| if character == ':' || character.is_control() { '_' } else { character })
        .collect();
    // Dots and spaces are taken from the front together, so that taking
    // one never leaves the other in front.
    let leading = |character: char| character == '.' || character.is_whitespace();
    let cleaned = cleaned.trim_start_matches(leading).trim_end();
    // Long names are cut, keeping what is after the last dot.
    let cleaned = if cleaned.len() > NAME_BYTES {
        let (stem, extension) = split_extension(cleaned);
        let extension = within_bytes(extension, EXTENSION_BYTES);
        let stem = within_bytes(stem, NAME_BYTES - extension.len()).trim_end();
        format!("{stem}{extension}")
    } else {
        cleaned.to_owned()
    };
    if cleaned.is_empty() { "download".to_owned() } else { cleaned }
}

/// A name as what comes before its extension, and the extension with its
/// dot (`.tar.gz` counts as one).
fn split_extension(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.').filter(|dot| *dot > 0) else {
        return (name, "");
    };
    let stem = &name[..dot];
    match stem.rfind('.').filter(|inner| *inner > 0 && stem[*inner..] == *".tar") {
        Some(inner) => (&name[..inner], &name[inner..]),
        None => (stem, &name[dot..]),
    }
}

/// Where a download is saved in `dir`: under the name suggested, or with
/// ` (1)`, ` (2)`… before its extension when that name is taken, so that
/// nothing is ever written over.
pub fn unique_download_path(dir: &Path, suggested: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let name = download_file_name(suggested);
    let first = dir.join(&name);
    if !taken(&first) {
        return first;
    }
    let (stem, extension) = split_extension(&name);
    (1u32..)
        .map(|number| dir.join(format!("{stem} ({number}){extension}")))
        .find(|path| !taken(path))
        .unwrap_or(first)
}

/// A path as it is compared with others: without regard to case, since
/// the volumes downloads go to mostly have none (`Report.pdf` is
/// `report.pdf` on APFS as it comes).
fn folded(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// The places downloads under way are being saved to. WebKit will not
/// write to a file that is there, so a place cannot be held by putting a
/// file in it: it is held here instead, by every pane together, from when
/// it is chosen until the download ends.
#[derive(Clone, Default)]
pub struct DownloadPlaces {
    held: Arc<Mutex<HashSet<String>>>,
}

impl DownloadPlaces {
    /// The places held by the whole program.
    pub fn shared() -> &'static Self {
        static SHARED: OnceLock<DownloadPlaces> = OnceLock::new();
        SHARED.get_or_init(Self::default)
    }

    /// Choose where a download is saved in `dir` and hold the place: a
    /// name no file there has and no other download holds, whatever its case.
    /// Reads the disk through `exists` outside the lock so releasing a place
    /// on the main thread can never stall behind filesystem I/O, then claims
    /// the chosen name atomically under the lock (retrying if another caller
    /// claimed it in the meantime).
    pub fn hold(
        &self,
        dir: &Path,
        suggested: &str,
        exists: impl Fn(&Path) -> bool,
    ) -> DownloadPlace {
        loop {
            let snapshot: HashSet<String> = {
                let held = self.held.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                held.clone()
            };
            let path = unique_download_path(dir, suggested, |path| {
                snapshot.contains(&folded(path)) || exists(path)
            });
            let key = folded(&path);
            let mut held = self.held.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if held.insert(key) {
                return DownloadPlace { path, held: self.held.clone() };
            }
        }
    }
}

/// Where one download is being saved. The place is held until this is
/// dropped: when the download has ended, one way or the other.
pub struct DownloadPlace {
    path: PathBuf,
    held: Arc<Mutex<HashSet<String>>>,
}

impl DownloadPlace {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DownloadPlace {
    fn drop(&mut self) {
        let mut held = self.held.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        held.remove(&folded(&self.path));
    }
}

/// The path with the home directory written as `~`, for telling the user.
pub fn path_for_display(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// How many finished or failed downloads the list keeps in memory.
pub const MAX_DOWNLOAD_HISTORY: usize = 50;

/// Maximum byte length accepted for a JSON message from the pane's content world.
pub const MAX_BRIDGE_MESSAGE_BYTES: usize = 256 * 1024;
const MAX_CONTEXT_URL_BYTES: usize = 4096;

/// Whether `name` is a single normal file name (no directory separators,
/// traversal, or NUL bytes).
pub fn is_single_file_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

/// Verify that `name` refers to an existing regular file strictly inside `root`
/// (with neither `root` nor the file itself being a symbolic link), and return
/// its canonical path. Runs filesystem I/O — call off the main thread.
pub fn verify_download_in_root(root: &Path, name: &str, home: &Path) -> Result<PathBuf, String> {
    if !is_single_file_name(name) {
        return Err(format!("Refusing to open “{name}”: invalid download file name."));
    }
    let folder = path_for_display(root, home);
    let root_meta = std::fs::symlink_metadata(root)
        .map_err(|_| format!("Downloads folder {folder} is no longer available."))?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(format!(
            "Refusing to open “{name}”: downloads folder {folder} is not a real directory."
        ));
    }
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|_| format!("Downloads folder {folder} is no longer available."))?;
    let candidate = canonical_root.join(name);
    let file_meta = match std::fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("“{name}” is no longer at {folder}."));
        }
        Err(error) => return Err(format!("Could not inspect “{name}”: {error}")),
    };
    if file_meta.file_type().is_symlink() {
        return Err(format!("Refusing to open “{name}”: it is a symbolic link."));
    }
    if !file_meta.file_type().is_file() {
        return Err(format!("Refusing to open “{name}”: it is not a regular file."));
    }
    let canonical_file = std::fs::canonicalize(&candidate)
        .map_err(|_| format!("“{name}” is no longer at {folder}."))?;
    if canonical_file.parent() != Some(canonical_root.as_path()) {
        return Err(format!("Refusing to open “{name}”: path is outside {folder}."));
    }
    Ok(canonical_file)
}

/// What happened to a browser download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadStatus {
    /// Being saved now.
    InProgress,
    /// Saved to disk.
    Finished,
    /// Could not be saved, with the reason.
    Failed(String),
}

/// One browser download shown in the Downloads list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadEntry {
    pub id: u64,
    /// A single validated file name (never a path with separators or traversal).
    pub name: String,
    /// The trusted downloads folder where the file is being saved or was saved
    /// (`None` if the downloads folder could not be created).
    pub root: Option<PathBuf>,
    pub status: DownloadStatus,
}

impl DownloadEntry {
    /// The file's expected path within its trusted downloads folder, if any.
    pub fn path(&self) -> Option<PathBuf> {
        let root = self.root.as_deref()?;
        is_single_file_name(&self.name).then(|| root.join(&self.name))
    }

    /// The folder the file is in, written from `home` as `~/…`, if a folder was chosen.
    pub fn folder_for_display(&self, home: &Path) -> Option<String> {
        let root = self.root.as_deref()?;
        Some(path_for_display(root, home))
    }
}

/// The session's browser downloads, newest first.
#[derive(Clone, Debug, Default)]
pub struct DownloadHistory {
    next_id: u64,
    entries: Vec<DownloadEntry>,
}

impl DownloadHistory {
    /// Record a download that has started inside `root` and return its id.
    /// Returns `None` if `path` is not a direct child of `root` with a single
    /// normal file name.
    pub fn start(&mut self, root: PathBuf, path: &Path) -> Option<u64> {
        if path.parent() != Some(root.as_path()) {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        if !is_single_file_name(name) {
            return None;
        }
        Some(self.push(name.to_owned(), Some(root), DownloadStatus::InProgress))
    }

    /// Record a download that failed before a destination could be chosen.
    pub fn record_failed(&mut self, suggested: &str, detail: String) -> u64 {
        let name = download_file_name(suggested);
        self.push(name, None, DownloadStatus::Failed(detail))
    }

    fn push(&mut self, name: String, root: Option<PathBuf>, status: DownloadStatus) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.entries.insert(0, DownloadEntry { id, name, root, status });
        self.trim();
        id
    }

    pub fn get(&self, id: u64) -> Option<&DownloadEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn finish(&mut self, id: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.status = DownloadStatus::Finished;
        }
        self.trim();
    }

    pub fn fail(&mut self, id: u64, detail: String) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.status = DownloadStatus::Failed(detail);
        }
        self.trim();
    }

    /// Remove one entry from the list; in-progress entries are kept.
    pub fn remove(&mut self, id: u64) {
        self.entries.retain(|entry| entry.id != id || entry.status == DownloadStatus::InProgress);
    }

    /// Remove every finished or failed entry, leaving downloads still under way.
    pub fn clear_completed(&mut self) {
        self.entries.retain(|entry| entry.status == DownloadStatus::InProgress);
    }

    pub fn entries(&self) -> &[DownloadEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn has_in_progress(&self) -> bool {
        self.entries.iter().any(|entry| entry.status == DownloadStatus::InProgress)
    }

    pub fn has_completed(&self) -> bool {
        self.entries.iter().any(|entry| entry.status != DownloadStatus::InProgress)
    }

    /// Keep at most `MAX_DOWNLOAD_HISTORY` completed or failed entries,
    /// never dropping one that is still in progress.
    fn trim(&mut self) {
        let mut completed = 0;
        self.entries.retain(|entry| {
            if entry.status == DownloadStatus::InProgress {
                return true;
            }
            completed += 1;
            completed <= MAX_DOWNLOAD_HISTORY
        });
    }
}

/// Script injected at document start in the pane's isolated content world
/// (`pick::CONTENT_WORLD`) so trusted plain Escape closes the find bar and
/// trusted right-clicks report the link or image under the pointer before
/// WebKit opens its menu. Synthetic events from page JavaScript are ignored.
pub const PAGE_BRIDGE_SCRIPT: &str = r#"(() => {
  if (window.__tempestPageInstalled) {
    return;
  }
  window.__tempestPageInstalled = true;
  const MAX_URL = 4096;
  const post = (message) => {
    try {
      const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.tempestPicker;
      if (handler) {
        handler.postMessage(JSON.stringify(message));
      }
    } catch (_) {}
  };
  const hrefOf = (anchor) => {
    if (!anchor) {
      return "";
    }
    if (typeof anchor.href === "string") {
      return anchor.href.slice(0, MAX_URL);
    }
    const raw = (anchor.href && typeof anchor.href.baseVal === "string")
      ? anchor.href.baseVal
      : (anchor.getAttribute("href") || anchor.getAttribute("xlink:href") || "");
    if (!raw) {
      return "";
    }
    try {
      return new URL(raw, document.baseURI).href.slice(0, MAX_URL);
    } catch (_) {
      return "";
    }
  };
  window.addEventListener("keydown", (event) => {
    if (!event.isTrusted || event.key !== "Escape" || event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) {
      return;
    }
    if (window.__tempestPick) {
      return;
    }
    post({ kind: "escape" });
  }, false);
  window.addEventListener("contextmenu", (event) => {
    if (!event.isTrusted || window.__tempestPick) {
      return;
    }
    const raw = event.target;
    const target = raw instanceof Element ? raw : (raw && raw.parentElement) || null;
    const link = target ? target.closest("a[href], a[*|href]") : null;
    const img = target ? target.closest("img[src]") : null;
    const imageUrl = img ? String(img.currentSrc || img.src || "").slice(0, MAX_URL) : "";
    post({
      kind: "context",
      linkUrl: hrefOf(link),
      imageUrl,
    });
  }, true);
})();"#;

/// What a right-click in the page landed on, reported from the pane's own
/// content world right before WebKit builds its context menu. `frame_url` is
/// populated natively from `WKFrameInfo.request.URL` rather than trusted from JS.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextHit {
    #[serde(default)]
    pub link_url: String,
    #[serde(default)]
    pub image_url: String,
    #[serde(skip)]
    pub frame_url: String,
}

/// Messages posted from the pane's isolated content world (`pick::CONTENT_WORLD`)
/// to its script message handler (`pick::MESSAGE_HANDLER`).
#[derive(Clone, Debug, PartialEq)]
pub enum PageScriptMessage {
    Pick(pick::PickMessage),
    /// Trusted plain Escape in the page, not handled by the page itself or the picker.
    Escape,
    /// What a trusted right-click landed on, sent before WebKit opens its context menu.
    Context(ContextHit),
}

impl PageScriptMessage {
    /// Parse a JSON message from the pane's content world; anything unknown,
    /// malformed, or oversized is ignored.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_BRIDGE_MESSAGE_BYTES {
            return None;
        }
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        match value.get("kind")?.as_str()? {
            "escape" => Some(Self::Escape),
            "context" => {
                let hit: ContextHit = serde_json::from_value(value).ok()?;
                if hit.link_url.len() > MAX_CONTEXT_URL_BYTES
                    || hit.image_url.len() > MAX_CONTEXT_URL_BYTES
                {
                    return None;
                }
                Some(Self::Context(hit))
            }
            _ => pick::PickMessage::parse(text).map(Self::Pick),
        }
    }
}

/// What kind of content a browser pane is showing, for deciding which
/// context menu items belong there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaneKind {
    #[default]
    Browser,
    MarkdownViewer,
    ImageViewer,
}

/// An action added by Tempest to the browser pane's context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuAction {
    OpenLinkInNewTab(String),
    OpenLinkInDefaultBrowser(String),
    FindInPage,
    PickElement,
    CopyPageUrl(String),
    OpenInDefaultBrowser(String),
    ShowDownloads,
    EditFile,
}

/// One item Tempest inserts into WebKit's native context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub title: &'static str,
    pub action: ContextMenuAction,
}

/// Inputs to [`plan_context_menu`].
pub struct ContextMenuInput<'a> {
    pub kind: PaneKind,
    pub page_url: &'a str,
    /// WebKit `NSMenuItem.identifier` values already in the menu.
    pub webkit_identifiers: &'a [&'a str],
    pub hit: &'a ContextHit,
}

/// How Tempest adjusts WebKit's default context menu before it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextMenuPlan {
    /// WebKit item identifiers to remove (such as "Open Link in New Window"
    /// when Tempest replaces it with tab actions, or browser navigation items
    /// inside file viewers).
    pub remove_identifiers: Vec<&'static str>,
    /// Items to insert where `WKMenuItemIdentifierOpenLinkInNewWindow` sat.
    pub link_items: Vec<ContextMenuItem>,
    /// Items to insert where `WKMenuItemIdentifierOpenImageInNewWindow` sat.
    pub image_items: Vec<ContextMenuItem>,
    /// Items to append at the end of the menu, after a separator.
    pub tail_items: Vec<ContextMenuItem>,
}

/// WebKit's built-in context menu item identifiers that we inspect or replace.
pub const WK_OPEN_LINK: &str = "WKMenuItemIdentifierOpenLink";
pub const WK_OPEN_LINK_NEW_WINDOW: &str = "WKMenuItemIdentifierOpenLinkInNewWindow";
pub const WK_COPY_LINK: &str = "WKMenuItemIdentifierCopyLink";
pub const WK_OPEN_IMAGE_NEW_WINDOW: &str = "WKMenuItemIdentifierOpenImageInNewWindow";
pub const WK_COPY_IMAGE: &str = "WKMenuItemIdentifierCopyImage";
pub const WK_OPEN_FRAME_NEW_WINDOW: &str = "WKMenuItemIdentifierOpenFrameInNewWindow";
pub const WK_OPEN_MEDIA_NEW_WINDOW: &str = "WKMenuItemIdentifierOpenMediaInNewWindow";
pub const WK_RELOAD: &str = "WKMenuItemIdentifierReload";
pub const WK_GO_BACK: &str = "WKMenuItemIdentifierGoBack";
pub const WK_GO_FORWARD: &str = "WKMenuItemIdentifierGoForward";

fn is_http(url: &str) -> bool {
    matches!(scheme_of(url).as_deref(), Some("http" | "https"))
}

/// Decide how to tailor WebKit's default context menu for a browser pane or
/// viewer: replace WebKit's "New Window" items when Tempest has a verified
/// replacement, strip browser navigation items from file viewers, and append
/// Tempest's pane actions.
pub fn plan_context_menu(input: &ContextMenuInput<'_>) -> ContextMenuPlan {
    let mut plan = ContextMenuPlan::default();
    if input.kind != PaneKind::Browser {
        plan.remove_identifiers.extend([
            WK_RELOAD,
            WK_GO_BACK,
            WK_GO_FORWARD,
            WK_OPEN_LINK_NEW_WINDOW,
            WK_OPEN_IMAGE_NEW_WINDOW,
            WK_OPEN_FRAME_NEW_WINDOW,
            WK_OPEN_MEDIA_NEW_WINDOW,
        ]);
    }

    let has = |id: &str| input.webkit_identifiers.contains(&id);
    // Use only the authoritative frame URL from WebKit's WKFrameInfo — never
    // fall back to the top-level page URL, or a subframe could inherit `file://`.
    let from = input.hit.frame_url.as_str();

    if (has(WK_OPEN_LINK) || has(WK_OPEN_LINK_NEW_WINDOW) || has(WK_COPY_LINK))
        && !input.hit.link_url.is_empty()
    {
        if opens_in_pane(&input.hit.link_url, from) {
            plan.link_items.push(ContextMenuItem {
                title: "Open Link in New Tab",
                action: ContextMenuAction::OpenLinkInNewTab(input.hit.link_url.clone()),
            });
        }
        if is_http(&input.hit.link_url) {
            plan.link_items.push(ContextMenuItem {
                title: "Open Link in Default Browser",
                action: ContextMenuAction::OpenLinkInDefaultBrowser(input.hit.link_url.clone()),
            });
        }
    }
    if !plan.link_items.is_empty() && !plan.remove_identifiers.contains(&WK_OPEN_LINK_NEW_WINDOW) {
        plan.remove_identifiers.push(WK_OPEN_LINK_NEW_WINDOW);
    }

    if input.kind == PaneKind::Browser
        && (has(WK_OPEN_IMAGE_NEW_WINDOW) || has(WK_COPY_IMAGE))
        && !input.hit.image_url.is_empty()
        && opens_in_pane(&input.hit.image_url, from)
    {
        plan.image_items.push(ContextMenuItem {
            title: "Open Image in New Tab",
            action: ContextMenuAction::OpenLinkInNewTab(input.hit.image_url.clone()),
        });
    }
    if !plan.image_items.is_empty() && !plan.remove_identifiers.contains(&WK_OPEN_IMAGE_NEW_WINDOW)
    {
        plan.remove_identifiers.push(WK_OPEN_IMAGE_NEW_WINDOW);
    }

    match input.kind {
        PaneKind::Browser => {
            plan.tail_items.push(ContextMenuItem {
                title: "Find in Page\u{2026}",
                action: ContextMenuAction::FindInPage,
            });
            if !input.page_url.is_empty() {
                plan.tail_items.push(ContextMenuItem {
                    title: "Pick Element\u{2026}",
                    action: ContextMenuAction::PickElement,
                });
                plan.tail_items.push(ContextMenuItem {
                    title: "Copy Page Address",
                    action: ContextMenuAction::CopyPageUrl(input.page_url.to_owned()),
                });
            }
            if is_navigable(input.page_url) {
                plan.tail_items.push(ContextMenuItem {
                    title: "Open in Default Browser",
                    action: ContextMenuAction::OpenInDefaultBrowser(input.page_url.to_owned()),
                });
            }
            plan.tail_items.push(ContextMenuItem {
                title: "Downloads",
                action: ContextMenuAction::ShowDownloads,
            });
        }
        PaneKind::MarkdownViewer => {
            plan.tail_items.push(ContextMenuItem {
                title: "Find in Document\u{2026}",
                action: ContextMenuAction::FindInPage,
            });
            plan.tail_items
                .push(ContextMenuItem { title: "Edit File", action: ContextMenuAction::EditFile });
        }
        PaneKind::ImageViewer => {}
    }

    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_sorted_into_what_went_wrong() {
        let url = "NSURLErrorDomain";
        assert_eq!(classify_failure(url, -1003), Some(FailureKind::HostNotFound));
        assert_eq!(classify_failure(url, -1006), Some(FailureKind::HostNotFound));
        assert_eq!(classify_failure(url, -1004), Some(FailureKind::Refused));
        assert_eq!(classify_failure(url, -1009), Some(FailureKind::Offline));
        assert_eq!(classify_failure(url, -1005), Some(FailureKind::Offline));
        assert_eq!(classify_failure(url, -1001), Some(FailureKind::TimedOut));
        assert_eq!(classify_failure(url, -1202), Some(FailureKind::Insecure));
        assert_eq!(classify_failure(url, -1200), Some(FailureKind::Insecure));
        assert_eq!(classify_failure(url, -1100), Some(FailureKind::NoSuchFile));
        assert_eq!(classify_failure(url, -1002), Some(FailureKind::Other));
        assert_eq!(classify_failure("SomethingElse", 7), Some(FailureKind::Other));
    }

    #[test]
    fn a_stopped_load_and_a_download_are_not_failures() {
        assert_eq!(classify_failure("NSURLErrorDomain", -999), None);
        assert_eq!(classify_failure("WebKitErrorDomain", 102), None);
        // The same numbers elsewhere mean something else.
        assert_eq!(classify_failure("WebKitErrorDomain", -999), Some(FailureKind::Other));
    }

    #[test]
    fn the_failure_page_names_the_host_and_links_back_to_the_address() {
        let page = failure_page(
            FailureKind::HostNotFound,
            "http://no-such-host.invalid/a?b=1&c=2",
            "A server with the specified hostname could not be found.",
        );
        assert!(page.contains("<h1>Can\u{2019}t find no-such-host.invalid</h1>"));
        assert!(page.contains("<title>Can\u{2019}t find no-such-host.invalid</title>"));
        assert!(page.contains("href=\"http://no-such-host.invalid/a?b=1&amp;c=2\""));
        assert!(page.contains("A server with the specified hostname could not be found."));
        let refused = failure_page(FailureKind::Refused, "http://127.0.0.1:9/", "refused");
        assert!(refused.contains("Can\u{2019}t connect to 127.0.0.1"));
    }

    #[test]
    fn nothing_in_the_address_or_the_error_becomes_markup() {
        let url = "http://x.invalid/\"><script>alert(1)</script>";
        let page = failure_page(FailureKind::Other, url, "<img src=x onerror='boom()'>");
        assert!(!page.contains("<script>"));
        assert!(!page.contains("<img"));
        assert!(!page.contains("onerror='"));
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(page.contains("href=\"http://x.invalid/&quot;&gt;&lt;script&gt;"));
        // A host that is markup is escaped where it is named, too.
        let page = failure_page(FailureKind::HostNotFound, "http://<b>/", "");
        assert!(!page.contains("<b>"));
    }

    #[test]
    fn only_an_address_the_pane_goes_to_is_offered_again() {
        let page = failure_page(FailureKind::Other, "javascript:alert(1)", "");
        assert!(!page.contains("href="));
        assert!(!page.contains("Try Again"));
        assert!(
            failure_page(FailureKind::NoSuchFile, "file:///tmp/gone.html", "")
                .contains("href=\"file:///tmp/gone.html\"")
        );
    }

    #[test]
    fn a_page_goes_to_pages_and_not_to_other_programs() {
        for url in ["https://example.com", "HTTP://example.com", "about:blank", "blob:x", "data:,"]
        {
            assert!(page_may_go_to(url), "{url}");
        }
        for url in ["mailto:a@example.com", "javascript:alert(1)", "zoommtg://x", "no scheme", ""] {
            assert!(!page_may_go_to(url), "{url}");
        }
    }

    #[test]
    fn a_new_window_is_followed_only_to_a_page() {
        assert!(opens_in_pane("https://example.com/a", "https://example.com/"));
        assert!(opens_in_pane("http://127.0.0.1:8000/", "file:///tmp/a.html"));
        assert!(opens_in_pane("file:///tmp/b.html", "file:///tmp/a.html"));
        assert!(!opens_in_pane("file:///etc/passwd", "https://example.com/"));
        assert!(!opens_in_pane("javascript:alert(1)", "https://example.com/"));
        assert!(!opens_in_pane("about:blank", "https://example.com/"));
        assert!(!opens_in_pane("", "https://example.com/"));
    }

    #[test]
    fn what_cannot_be_shown_or_is_an_attachment_is_a_download() {
        assert!(!is_download(true, true, None));
        assert!(!is_download(true, true, Some("inline; filename=a.pdf")));
        assert!(is_download(true, true, Some("attachment; filename=a.pdf")));
        assert!(is_download(true, false, Some(" Attachment")));
        assert!(is_download(false, true, None));
        // A frame that cannot show what it was given is left as it is.
        assert!(!is_download(false, false, None));
    }

    #[test]
    fn a_download_is_named_by_a_name_alone() {
        assert_eq!(download_file_name("report.pdf"), "report.pdf");
        assert_eq!(download_file_name("../../etc/passwd"), "passwd");
        assert_eq!(download_file_name("C:\\Users\\x\\a.txt"), "a.txt");
        assert_eq!(download_file_name(".zshrc"), "zshrc");
        assert_eq!(download_file_name("a:b\n.txt"), "a_b_.txt");
        assert_eq!(download_file_name(""), "download");
        assert_eq!(download_file_name(".."), "download");
        assert_eq!(download_file_name("dir/"), "download");
        let long = format!("{}.pdf", "a".repeat(400));
        let name = download_file_name(&long);
        assert!(name.len() <= 200 && name.ends_with(".pdf"));
    }

    #[test]
    fn a_download_is_never_hidden_however_its_name_begins() {
        assert_eq!(download_file_name(". .report.pdf"), "report.pdf");
        assert_eq!(download_file_name(" . . ..  .report.pdf "), "report.pdf");
        assert_eq!(download_file_name("x/. ."), "download");
        assert_eq!(download_file_name(". \u{a0}.a"), "a");
    }

    #[test]
    fn a_long_name_fits_in_a_file_name_whatever_it_is_written_in() {
        // 130 characters, 520 bytes, 260 UTF-16 units.
        let name = download_file_name(&format!("{}.pdf", "\u{1f600}".repeat(130)));
        assert!(name.len() <= 200, "{}", name.len());
        assert!(name.encode_utf16().count() <= 200);
        assert!(name.ends_with(".pdf") && name.starts_with('\u{1f600}'));
        // With room for the number of a name in use.
        let numbered = unique_download_path(Path::new("/d"), &name, |path| {
            !path.to_string_lossy().contains("(12)")
        });
        assert!(numbered.to_string_lossy().ends_with(" (12).pdf"));
        assert!(numbered.file_name().unwrap().len() <= 255);
        // A long extension is cut too, between characters.
        let name = download_file_name(&format!("{}.{}", "a".repeat(300), "\u{e9}".repeat(100)));
        assert!(name.len() <= 200 && name.contains('.') && name.ends_with('\u{e9}'));
        // Nothing is cut from a name that fits.
        let fits = format!("{}.pdf", "\u{1f600}".repeat(49));
        assert_eq!(download_file_name(&fits), fits);
    }

    #[test]
    fn two_downloads_never_share_a_place() {
        let places = DownloadPlaces::default();
        let (dir, none) = (Path::new("/d"), |_: &Path| false);
        // Two panes, each with its own handle on the same places.
        let (one_pane, another) = (places.clone(), places.clone());
        let first = one_pane.hold(dir, "report.pdf", none);
        let second = another.hold(dir, "report.pdf", none);
        assert_eq!(first.path(), Path::new("/d/report.pdf"));
        assert_eq!(second.path(), Path::new("/d/report (1).pdf"));
        // Nor a name that differs only in its case.
        let third = places.hold(dir, "Report.PDF", none);
        assert_eq!(third.path(), Path::new("/d/Report (2).PDF"));
        // What is on disk counts as well.
        let on_disk = |path: &Path| path == Path::new("/d/report (3).pdf");
        let fourth = places.hold(dir, "report.pdf", on_disk);
        assert_eq!(fourth.path(), Path::new("/d/report (4).pdf"));
        // A place is free again when its download has ended.
        drop(second);
        let again = places.hold(dir, "REPORT (1).pdf", none);
        assert_eq!(again.path(), Path::new("/d/REPORT (1).pdf"));
        // Another folder is another matter.
        let elsewhere = places.hold(Path::new("/e"), "report.pdf", none);
        assert_eq!(elsewhere.path(), Path::new("/e/report.pdf"));
    }

    #[test]
    fn downloads_choosing_at_once_each_get_a_place() {
        let places = DownloadPlaces::default();
        let held: Vec<DownloadPlace> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| places.hold(Path::new("/d"), "a.txt", |_| false)))
                .collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        let distinct: HashSet<&Path> = held.iter().map(DownloadPlace::path).collect();
        assert_eq!(distinct.len(), 16);
    }

    #[test]
    fn a_download_never_takes_a_name_in_use() {
        let dir = Path::new("/d");
        let none = |_: &Path| false;
        assert_eq!(unique_download_path(dir, "a.txt", none), Path::new("/d/a.txt"));
        let taken = |path: &Path| {
            ["/d/a.txt", "/d/a (1).txt", "/d/b.tar.gz", "/d/README"]
                .contains(&path.to_str().unwrap())
        };
        assert_eq!(unique_download_path(dir, "a.txt", taken), Path::new("/d/a (2).txt"));
        assert_eq!(unique_download_path(dir, "b.tar.gz", taken), Path::new("/d/b (1).tar.gz"));
        assert_eq!(unique_download_path(dir, "README", taken), Path::new("/d/README (1)"));
        assert_eq!(unique_download_path(dir, "x/../a.txt", taken), Path::new("/d/a (2).txt"));
    }

    #[test]
    fn a_saved_file_is_told_of_from_home() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            path_for_display(Path::new("/Users/someone/Downloads/a.txt"), home),
            "~/Downloads/a.txt"
        );
        assert_eq!(path_for_display(Path::new("/tmp/a.txt"), home), "/tmp/a.txt");
    }

    #[test]
    fn download_history_tracks_order_status_and_clearing() {
        let mut history = DownloadHistory::default();
        assert!(history.is_empty());
        assert!(!history.has_in_progress());
        assert!(!history.has_completed());

        let root = PathBuf::from("/Users/a/Downloads");
        // Paths outside `root` or with traversal are refused.
        assert_eq!(history.start(root.clone(), Path::new("/etc/passwd")), None);
        assert_eq!(history.start(root.clone(), Path::new("/Users/a/Downloads/sub/a.txt")), None);

        let first = history.start(root.clone(), &root.join("one.pdf")).unwrap();
        let second = history.start(root.clone(), &root.join("two.zip")).unwrap();
        assert!(history.has_in_progress());
        assert!(!history.has_completed());
        // Newest first.
        assert_eq!(
            history.entries().iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
            ["two.zip", "one.pdf"]
        );
        assert_eq!(
            history.entries()[0].folder_for_display(Path::new("/Users/a")).as_deref(),
            Some("~/Downloads")
        );
        assert_eq!(history.get(first).and_then(DownloadEntry::path), Some(root.join("one.pdf")));

        history.finish(first);
        assert!(history.has_in_progress());
        assert!(history.has_completed());
        assert_eq!(history.entries()[1].status, DownloadStatus::Finished);

        // Removing an in-progress download leaves it alone; removing a finished one removes it.
        history.remove(second);
        assert_eq!(history.entries().len(), 2);
        history.remove(first);
        assert_eq!(history.entries().len(), 1);
        assert_eq!(history.entries()[0].id, second);

        // Failing before a path was chosen still records the cleaned file name.
        let failed = history.record_failed("../../bad.txt", "disk full".into());
        assert_eq!(history.entries()[0].id, failed);
        assert_eq!(history.entries()[0].name, "bad.txt");
        assert_eq!(history.entries()[0].root, None);
        assert_eq!(history.entries()[0].path(), None);
        assert_eq!(history.entries()[0].status, DownloadStatus::Failed("disk full".into()));

        // Clearing removes finished and failed entries, keeping downloads still under way.
        history.clear_completed();
        assert_eq!(history.entries().len(), 1);
        assert_eq!(history.entries()[0].id, second);
        history.fail(second, "network lost".into());
        assert!(!history.has_in_progress());
        assert_eq!(history.entries()[0].status, DownloadStatus::Failed("network lost".into()));
    }

    #[test]
    fn download_history_caps_completed_entries_without_dropping_in_progress() {
        let mut history = DownloadHistory::default();
        let root = PathBuf::from("/tmp");
        let active = history.start(root.clone(), &root.join("slow.iso")).unwrap();
        for index in 0..(MAX_DOWNLOAD_HISTORY + 10) {
            let id = history.start(root.clone(), &root.join(format!("file-{index}.txt"))).unwrap();
            history.finish(id);
        }
        assert_eq!(history.entries().len(), MAX_DOWNLOAD_HISTORY + 1);
        assert!(history.entries().iter().any(|entry| entry.id == active));
    }

    #[test]
    fn verify_download_in_root_blocks_symlinks_traversal_and_outside_paths() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("downloads");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let saved = downloads.join("report.pdf");
        let secret = outside.join("secret.txt");
        std::fs::write(&saved, "ok").unwrap();
        std::fs::write(&secret, "secret").unwrap();
        let home = dir.path();

        // A regular file inside downloads is accepted.
        let verified = verify_download_in_root(&downloads, "report.pdf", home).unwrap();
        assert_eq!(verified, std::fs::canonicalize(&saved).unwrap());

        // Missing file reports a clear error.
        let missing = verify_download_in_root(&downloads, "gone.pdf", home).unwrap_err();
        assert!(missing.contains("is no longer at"), "{missing}");

        // Path traversal / separators / subdirectories are refused.
        for bad in ["../outside/secret.txt", "/etc/passwd", "sub/a.txt", "..", ".", ""] {
            assert!(verify_download_in_root(&downloads, bad, home).is_err(), "should refuse {bad}");
        }
        std::fs::create_dir_all(downloads.join("subdir")).unwrap();
        assert!(verify_download_in_root(&downloads, "subdir", home).is_err());

        // Symlinked file inside downloads pointing outside is refused.
        #[cfg(unix)]
        {
            let link = downloads.join("escape.txt");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            let err = verify_download_in_root(&downloads, "escape.txt", home).unwrap_err();
            assert!(err.contains("symbolic link"), "{err}");

            // A downloads root that is itself a symlink is refused.
            let linked_root = dir.path().join("downloads-link");
            std::os::unix::fs::symlink(&downloads, &linked_root).unwrap();
            let err = verify_download_in_root(&linked_root, "report.pdf", home).unwrap_err();
            assert!(err.contains("not a real directory"), "{err}");
        }
    }

    #[test]
    fn page_script_messages_parse_escape_context_and_picks() {
        assert_eq!(
            PageScriptMessage::parse(r#"{"kind":"escape"}"#),
            Some(PageScriptMessage::Escape)
        );
        // `frameUrl` from JS is ignored (must come from native WKFrameInfo).
        assert_eq!(
            PageScriptMessage::parse(
                r#"{"kind":"context","linkUrl":"https://example.com/a","imageUrl":"","frameUrl":"file:///etc/passwd"}"#
            ),
            Some(PageScriptMessage::Context(ContextHit {
                link_url: "https://example.com/a".into(),
                image_url: String::new(),
                frame_url: String::new(),
            }))
        );
        assert_eq!(
            PageScriptMessage::parse(r#"{"kind":"cancel"}"#),
            Some(PageScriptMessage::Pick(pick::PickMessage::Cancel))
        );
        assert_eq!(PageScriptMessage::parse(r#"{"kind":"unknown"}"#), None);
        assert_eq!(PageScriptMessage::parse("not json"), None);
        // Oversized payloads and URLs are dropped.
        let huge = "a".repeat(MAX_BRIDGE_MESSAGE_BYTES + 1);
        assert_eq!(PageScriptMessage::parse(&huge), None);
        let long_url = format!(
            r#"{{"kind":"context","linkUrl":"https://example.com/{}"}}"#,
            "x".repeat(MAX_CONTEXT_URL_BYTES)
        );
        assert_eq!(PageScriptMessage::parse(&long_url), None);
    }

    #[test]
    fn context_menu_plan_tailors_browser_links_images_and_viewers() {
        // Blank browser page: keeps Reload, appends pane actions with captured page URL.
        let plan = plan_context_menu(&ContextMenuInput {
            kind: PaneKind::Browser,
            page_url: "https://example.com/docs",
            webkit_identifiers: &[WK_RELOAD],
            hit: &ContextHit::default(),
        });
        assert!(!plan.remove_identifiers.contains(&WK_OPEN_LINK_NEW_WINDOW));
        assert!(!plan.remove_identifiers.contains(&WK_RELOAD));
        assert!(plan.link_items.is_empty());
        assert_eq!(
            plan.tail_items.iter().map(|item| item.action.clone()).collect::<Vec<_>>(),
            [
                ContextMenuAction::FindInPage,
                ContextMenuAction::PickElement,
                ContextMenuAction::CopyPageUrl("https://example.com/docs".into()),
                ContextMenuAction::OpenInDefaultBrowser("https://example.com/docs".into()),
                ContextMenuAction::ShowDownloads,
            ]
        );

        // Link on an http page: replaces Open Link in New Window with tab + default browser.
        let plan = plan_context_menu(&ContextMenuInput {
            kind: PaneKind::Browser,
            page_url: "https://example.com/",
            webkit_identifiers: &[WK_OPEN_LINK, WK_OPEN_LINK_NEW_WINDOW, WK_COPY_LINK],
            hit: &ContextHit {
                link_url: "https://rust-lang.org/".into(),
                image_url: String::new(),
                frame_url: "https://example.com/".into(),
            },
        });
        assert!(plan.remove_identifiers.contains(&WK_OPEN_LINK_NEW_WINDOW));
        assert_eq!(
            plan.link_items.iter().map(|item| item.action.clone()).collect::<Vec<_>>(),
            [
                ContextMenuAction::OpenLinkInNewTab("https://rust-lang.org/".into()),
                ContextMenuAction::OpenLinkInDefaultBrowser("https://rust-lang.org/".into()),
            ]
        );

        // Without a verified hit, WebKit's native Open Link in New Window is preserved.
        let plan = plan_context_menu(&ContextMenuInput {
            kind: PaneKind::Browser,
            page_url: "https://example.com/",
            webkit_identifiers: &[WK_OPEN_LINK, WK_OPEN_LINK_NEW_WINDOW],
            hit: &ContextHit::default(),
        });
        assert!(plan.link_items.is_empty());
        assert!(!plan.remove_identifiers.contains(&WK_OPEN_LINK_NEW_WINDOW));

        // A web page linking to file:// or javascript: gets neither action, and an empty
        // frame_url cannot inherit a file:// top-level page_url.
        for (page, frame, bad) in [
            ("https://example.com/", "https://example.com/", "file:///etc/passwd"),
            ("https://example.com/", "https://example.com/", "javascript:alert(1)"),
            ("file:///tmp/page.html", "", "file:///etc/passwd"),
        ] {
            let plan = plan_context_menu(&ContextMenuInput {
                kind: PaneKind::Browser,
                page_url: page,
                webkit_identifiers: &[WK_OPEN_LINK, WK_OPEN_LINK_NEW_WINDOW],
                hit: &ContextHit {
                    link_url: bad.into(),
                    image_url: String::new(),
                    frame_url: frame.into(),
                },
            });
            assert!(plan.link_items.is_empty(), "should refuse {bad} from {frame:?}");
        }

        // Image on a browser page: replaces Open Image in New Window with Open Image in New Tab.
        let plan = plan_context_menu(&ContextMenuInput {
            kind: PaneKind::Browser,
            page_url: "https://example.com/",
            webkit_identifiers: &[WK_OPEN_IMAGE_NEW_WINDOW, WK_COPY_IMAGE],
            hit: &ContextHit {
                link_url: String::new(),
                image_url: "https://example.com/pic.png".into(),
                frame_url: "https://example.com/".into(),
            },
        });
        assert!(plan.remove_identifiers.contains(&WK_OPEN_IMAGE_NEW_WINDOW));
        assert_eq!(
            plan.image_items.iter().map(|item| item.action.clone()).collect::<Vec<_>>(),
            [ContextMenuAction::OpenLinkInNewTab("https://example.com/pic.png".into())]
        );

        // Markdown viewer: strips browser nav items, keeps link actions, offers Find and Edit.
        let plan = plan_context_menu(&ContextMenuInput {
            kind: PaneKind::MarkdownViewer,
            page_url: "file:///tmp/preview.html",
            webkit_identifiers: &[WK_RELOAD, WK_OPEN_LINK, WK_OPEN_LINK_NEW_WINDOW],
            hit: &ContextHit {
                link_url: "https://example.com/".into(),
                image_url: String::new(),
                frame_url: "file:///tmp/preview.html".into(),
            },
        });
        assert!(plan.remove_identifiers.contains(&WK_RELOAD));
        assert!(plan.remove_identifiers.contains(&WK_GO_BACK));
        assert_eq!(plan.link_items.len(), 2);
        assert_eq!(
            plan.tail_items.iter().map(|item| item.action.clone()).collect::<Vec<_>>(),
            [ContextMenuAction::FindInPage, ContextMenuAction::EditFile]
        );

        // Image viewer: strips browser nav items and adds no browser tail actions.
        let plan = plan_context_menu(&ContextMenuInput {
            kind: PaneKind::ImageViewer,
            page_url: "file:///tmp/image.html",
            webkit_identifiers: &[WK_RELOAD, WK_COPY_IMAGE],
            hit: &ContextHit {
                link_url: String::new(),
                image_url: "file:///tmp/pic.png".into(),
                frame_url: "file:///tmp/image.html".into(),
            },
        });
        assert!(plan.remove_identifiers.contains(&WK_RELOAD));
        assert!(plan.image_items.is_empty());
        assert!(plan.tail_items.is_empty());
    }

    #[test]
    fn confined_remote_pages_cannot_navigate_or_open_other_local_files() {
        let own = "file:///Users/me/.config/tempest/mcp-pages/remote/devbox/11111111-2222-3333-4444-555555555555.html";
        let other = "file:///etc/passwd";
        // Same-document (and fragment) allowed; any other file:// blocked.
        assert!(page_may_go_to_confined(own, Some(own)));
        assert!(page_may_go_to_confined(&format!("{own}#section"), Some(own)));
        assert!(!page_may_go_to_confined(other, Some(own)));
        assert!(page_may_go_to_confined("https://example.com/", Some(own)));
        // New-window requests from a confined remote page never open file:// URLs.
        assert!(!opens_in_pane_confined(other, own, Some(own)));
        assert!(!opens_in_pane_confined(own, own, Some(own)));
        assert!(opens_in_pane_confined("https://example.com/", own, Some(own)));
        // Unconfined local file pages preserve existing behaviour.
        assert!(opens_in_pane_confined(other, own, None));
    }
}
