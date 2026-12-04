//! The browser pane: a web page in a tab, with a toolbar to move about.
//!
//! The page is a WKWebView composited into the pane by GPUI's
//! `NativeView`, which hides it whenever it is not painted (so a tab that
//! is not in front keeps its page and its state) and draws GPUI popups
//! above it. macOS only for now.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use futures::StreamExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Entity, EventEmitter, Focusable, KeyBinding, KeyDownEvent, Subscription, Window,
    actions, div, px,
};
use tempest_core::browser::pick::{
    Attachments, PICKER_SCRIPT, Pick, PickMessage, STOP_PICKER_SCRIPT, expired_captures,
    format_pick, is_capture_file,
};
use tempest_core::browser::{
    ContextMenuAction, DownloadEntry, DownloadHistory, DownloadPlace, DownloadPlaces,
    DownloadStatus, PaneKind, classify_failure, failure_page, opens_in_pane_confined,
    page_may_go_to_confined, path_for_display,
};
use tempest_core::markdown::{
    CLEAR_MARKDOWN_SELECTION_SCRIPT, MARKDOWN_SCROLL_SCRIPT, MARKDOWN_SELECTION_SCRIPT,
    MarkdownSelection, ScrollAnchor, SelectionMessage, format_selection_prompt,
    is_same_document_url, restore_scroll_script, selection_summary,
};
use tempest_core::url_utils::{host_of, is_navigable, resolve_omnibox_input};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Icon, Selectable, Sizable};
use tempest_core::bookmarks::{Bookmark, Bookmarks, normalize_url};

use crate::theme;
use crate::vcs_view::button;

/// How often the page is asked where it is and what it is called.
const POLL: Duration = Duration::from_millis(500);

actions!(
    browser,
    [
        FindInPage,
        FindNext,
        FindPrevious,
        ZoomIn,
        ZoomOut,
        ActualSize,
        Reload,
        FocusAddress,
        TogglePick
    ]
);

/// Where the browser's keys apply: anywhere inside a browser pane.
const KEY_CONTEXT: &str = "BrowserPane";

/// The keys a browser pane takes for itself. They are kept from the page
/// (see `native::Page::new`), so they work whatever the page does with
/// its keys; every other key is the page's first.
pub fn key_bindings() -> Vec<KeyBinding> {
    let context = Some(KEY_CONTEXT);
    vec![
        KeyBinding::new("cmd-f", FindInPage, context),
        KeyBinding::new("cmd-g", FindNext, context),
        KeyBinding::new("cmd-shift-g", FindPrevious, context),
        KeyBinding::new("cmd-=", ZoomIn, context),
        KeyBinding::new("cmd-+", ZoomIn, context),
        KeyBinding::new("cmd--", ZoomOut, context),
        KeyBinding::new("cmd-0", ActualSize, context),
        KeyBinding::new("cmd-r", Reload, context),
        KeyBinding::new("cmd-l", FocusAddress, context),
        KeyBinding::new("cmd-shift-e", TogglePick, context),
    ]
}

/// What a page tells of without being asked.
// Only the macOS page raises these; the stub elsewhere never does.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum PageEvent {
    /// A navigation failed before any of its page arrived. The error is
    /// the system's: its domain, code and words. `navigation` is how many
    /// navigations the pane had begun when it failed (see
    /// `BrowserView::navigation`).
    Failed {
        url: String,
        domain: String,
        code: i64,
        detail: String,
        navigation: u64,
    },
    /// A page arrived and is being shown.
    Committed,
    /// A page finished loading, at `url`, for `navigation`.
    Finished {
        url: String,
        navigation: u64,
    },
    /// A link in a locked viewer (such as a markdown preview) asked to open
    /// another address; open it in a browser tab instead of replacing the
    /// viewer.
    OpenLink(String),
    /// A link or a script asked for a new window on this address. `from`
    /// is where the frame that asked is, and `request` what WebKit would
    /// have sent for the window.
    NewWindow {
        url: String,
        from: String,
        request: Option<native::Request>,
    },
    /// A download wants to know where it is saved.
    DownloadAsked {
        id: usize,
        suggested: String,
        reply: DownloadReply,
    },
    DownloadFinished(usize),
    DownloadFailed {
        id: usize,
        detail: String,
    },
    /// The picker sent what was picked, or that the user gave up.
    Picked(PickMessage),
    /// Text was selected (or cleared) in a rendered markdown viewer, along
    /// with WebKit's own frame provenance.
    MarkdownSelection {
        message: SelectionMessage,
        url: String,
        is_main_frame: bool,
    },
    /// A rendered markdown viewer was scrolled, and this is where to.
    MarkdownScroll {
        anchor: ScrollAnchor,
        url: String,
        is_main_frame: bool,
    },
    /// Plain Escape in the page, not handled by the page itself or the picker.
    Escape,
    /// A Tempest item chosen from the page's context menu.
    ContextAction(ContextMenuAction),
}

/// The answer a download waits for: where to save, or `None` to give up.
/// A reply that is dropped unanswered gives up, since WebKit must be told.
pub(crate) struct DownloadReply(Option<Answer>);

type Answer = Box<dyn FnOnce(Option<&Path>)>;

impl DownloadReply {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn new(answer: impl FnOnce(Option<&Path>) + 'static) -> Self {
        Self(Some(Box::new(answer)))
    }

    fn save_to(mut self, path: Option<&Path>) {
        if let Some(answer) = self.0.take() {
            answer(path);
        }
    }
}

impl Drop for DownloadReply {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() {
            answer(None);
        }
    }
}

/// A page that could not be gone to, shown as a page saying so.
struct Failure {
    url: String,
    /// The page saying so has arrived; the next page to arrive replaces it.
    shown: bool,
}

pub enum BrowserViewEvent {
    /// The page went somewhere, or its title changed.
    Changed,
    /// Something to tell the user, such as where a download was saved.
    Notice(String),
    /// Show this address in the default browser.
    OpenExternally(String),
    /// Open a link clicked inside a viewer in a new browser tab.
    OpenInTab(String),
    /// Open this address in a new browser tab in the same pane.
    OpenInNewTab(String),
    /// Open a downloaded file inside `root`, or reveal it in Finder when
    /// `reveal` is true.
    OpenDownloadedFile { root: PathBuf, name: String, reveal: bool },
    /// Open the file a viewer shows in the editor.
    EditFile(String),
    /// The Send bar opened: it wants the agents a pick may go to
    /// (`set_pick_agents`).
    PickOpened,
    /// Send a pick to an agent; the answer comes back by `pick_sent`.
    SendPick(PickDelivery),
    /// The markdown Ask bar opened: it wants the agents a passage may go to
    /// (`set_markdown_ask_agents`).
    MarkdownAskOpened,
    /// Ask an agent about a selected markdown passage; the answer comes
    /// back by `markdown_ask_sent`.
    AskAboutMarkdown(MarkdownAskDelivery),
}

/// An agent the Send bar offers, as the app lists them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickAgent {
    pub id: String,
    pub label: String,
    /// It runs on another machine, where this machine's files are not.
    pub remote: bool,
    /// Expected worktree path, agent kind, and concrete hosted terminal address
    /// (`tN` or `machine/tN`) captured at selection time so asynchronous sends
    /// validate exact target identity instead of routing by terminal ID alone.
    pub worktree: Option<String>,
    pub kind: Option<String>,
    pub address: Option<String>,
    /// Pinned SSH machine target and permanent core id for remote hosted agents.
    pub machine_target: Option<String>,
    pub machine_id: Option<String>,
    /// Pinned per-terminal instance nonce and creation timestamp.
    pub instance: Option<String>,
    pub created_ms: Option<u64>,
}

/// What the Send bar asks the app to send.
#[derive(Clone, Debug)]
pub struct PickDelivery {
    pub agent: PickAgent,
    pub pick: Pick,
    /// The screenshot saved for it, if one is to go with it.
    pub screenshot: Option<PathBuf>,
    /// Where the whole capture is written if the text has to be cut.
    pub full_capture: Option<PathBuf>,
    /// Press Enter after it (Enter), or leave it in the prompt (⇧Enter).
    pub submit: bool,
}

/// What the markdown Ask bar asks the app to send.
#[derive(Clone, Debug)]
pub struct MarkdownAskDelivery {
    /// Ties completion and errors to this exact send request.
    pub request_id: u64,
    /// The chosen running agent, or `None` to start a new Claude
    /// (Continue) tab when no agent is running in the worktree.
    pub agent: Option<PickAgent>,
    pub file: PathBuf,
    pub selection: MarkdownSelection,
    /// Optional user question typed in the bar.
    pub question: String,
    /// Press Enter after it (Enter), or leave it in the prompt (⇧Enter).
    pub submit: bool,
}

/// The bar under a markdown viewer's header for asking an agent about the
/// selected passage.
struct MarkdownAskBar {
    selection: MarkdownSelection,
    question: Entity<InputState>,
    agents: Vec<PickAgent>,
    target: Option<String>,
    /// Request id of a send currently in flight, if any.
    in_flight: Option<u64>,
    /// Set when the user deselected text in the page while keeping a draft
    /// question, so the bar explicitly labels the excerpt as pinned.
    pinned: bool,
    notice: Option<String>,
}

/// The bar under the toolbar that sends what was picked to an agent.
struct PickBar {
    pick: Pick,
    /// Names the capture's files: `<id>.png`, `<id>.json`.
    id: String,
    note: Entity<InputState>,
    screenshot: Shot,
    /// Whether the screenshot goes with it.
    attach_screenshot: bool,
    agents: Vec<PickAgent>,
    target: Option<String>,
    sending: bool,
    /// Asked to send while the screenshot was still being saved: whether
    /// to press Enter once it is.
    queued: Option<bool>,
    /// Why the last send did not go, or another word for the user.
    notice: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Shot {
    /// None is taken: no page, or nowhere to keep it.
    None,
    Taking,
    Saved(PathBuf),
    Failed,
}

/// What the page last said about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PageState {
    url: String,
    title: String,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
}

pub struct BrowserView {
    page: Option<native::Page>,
    address: Entity<InputState>,
    state: PageState,
    /// An address that was refused, to say so.
    refused: Option<String>,
    /// The address that could not be reached, while its failure is shown.
    failure: Option<Failure>,
    /// How many navigations the pane has begun, by the user or by the
    /// page. The page's delegate counts in it too. What a navigation has
    /// to say when it fails is heard a moment later, and is only wanted
    /// if no other has begun since.
    navigation: Rc<Cell<u64>>,
    /// Where downloads are saved, and where each one under way is going.
    /// The places are held among all panes until each download ends.
    downloads_dir: PathBuf,
    downloads: HashMap<usize, (u64, DownloadPlace)>,
    /// The downloads list, shared across browser tabs when wired by the app.
    download_history: Entity<DownloadHistory>,
    downloads_observer: Option<Subscription>,
    /// Whether the Downloads list under the toolbar is open.
    downloads_open: bool,
    /// Set when this is a viewer of a file rather than a browser.
    viewer: Option<Viewer>,
    /// How much larger or smaller than life the page is shown.
    zoom: f64,
    /// The find bar, while it is open.
    find: Option<Entity<InputState>>,
    /// The repository's bookmarks, once read, and where they are kept.
    bookmarks: Vec<Bookmark>,
    bookmark_store: Option<(PathBuf, String)>,
    /// Counts the changes made to the bookmarks.
    bookmark_change: u64,
    /// The bookmark being renamed, and where its new name is typed.
    renaming: Option<(String, Entity<InputState>)>,
    /// The picker is running in the page.
    picking: bool,
    /// The Send bar, after a pick.
    pick_bar: Option<PickBar>,
    /// The Ask bar, after text is selected in a markdown viewer.
    markdown_ask: Option<MarkdownAskBar>,
    /// Monotonic id for markdown ask requests so stale callbacks cannot
    /// overwrite or clear a newer selection.
    next_markdown_ask_id: u64,
    /// Expected `file://` URL of a markdown viewer's preview, shared with
    /// the WebKit delegate so external links open in a browser tab instead
    /// of hijacking the viewer.
    markdown_preview_url: Rc<RefCell<Option<String>>>,
    /// When set, this tab renders HTML mirrored from an SSH host under an
    /// opaque origin (`baseURL: nil`) and may never navigate to any other
    /// `file://` URL (in-frame, subframe, or new window).
    confined_file_url: Rc<RefCell<Option<String>>>,
    /// Local mirrored HTML file backing a confined remote MCP page.
    confined_remote_file: Option<PathBuf>,
    /// Where screenshots of picks are kept, once the app has said.
    captures_dir: Option<PathBuf>,
    /// The agent this pane last sent a pick to.
    last_pick_target: Option<String>,
}

/// The zoom steps, as browsers have them.
const ZOOM_STEPS: [f64; 13] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1., 1.1, 1.25, 1.5, 1.75, 2., 3.];

/// A file shown as a page: markdown rendered, or an image as it is.
struct Viewer {
    file: PathBuf,
    markdown: bool,
    /// Where the rendered markdown is kept.
    preview: PathBuf,
    /// The file's modification time and size when it was last shown.
    stamp: Option<(u64, u64)>,
    /// A look at the file is under way.
    checking: bool,
    /// Where the rendered markdown was last scrolled to, to go back to
    /// when the file changes and the page is loaded again.
    scroll: Option<ScrollAnchor>,
}

impl EventEmitter<BrowserViewEvent> for BrowserView {}

impl BrowserView {
    pub fn new(url: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Enter URL…").default_value(url.to_owned())
        });
        cx.subscribe_in(&address, window, |this, input, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                let typed = input.read(cx).value().to_string();
                this.navigate(&resolve_omnibox_input(&typed), window, cx);
            }
        })
        .detach();
        // The page says nothing when it moves; it is asked.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.update_in(cx, |this, window, cx| this.poll(window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let navigation = Rc::new(Cell::new(0));
        let markdown_preview_url = Rc::new(RefCell::new(None));
        let confined_file_url = Rc::new(RefCell::new(None));
        let page = native::Page::new(
            navigation.clone(),
            markdown_preview_url.clone(),
            confined_file_url.clone(),
            window,
            cx,
        )
        .map(|(page, mut events)| {
            // What the page tells of is acted on as it comes.
            cx.spawn_in(window, async move |this, cx| {
                while let Some(event) = events.next().await {
                    let acted =
                        this.update_in(cx, |this, window, cx| this.page_event(event, window, cx));
                    if acted.is_err() {
                        break;
                    }
                }
            })
            .detach();
            page
        });
        // TEMPEST_DOWNLOADS_DIR is for smoke runs, to keep out of ~/Downloads.
        let downloads_dir = std::env::var_os("TEMPEST_DOWNLOADS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| tempest_core::config::home_dir().join("Downloads"));
        let download_history = cx.new(|_| DownloadHistory::default());
        let downloads_observer = Some(cx.observe(&download_history, |_, _, cx| cx.notify()));
        let mut view = Self {
            page,
            address,
            state: PageState::default(),
            refused: None,
            failure: None,
            navigation,
            downloads_dir,
            downloads: HashMap::new(),
            download_history,
            downloads_observer,
            downloads_open: false,
            viewer: None,
            zoom: 1.,
            find: None,
            bookmarks: Vec::new(),
            bookmark_store: None,
            bookmark_change: 0,
            renaming: None,
            picking: false,
            pick_bar: None,
            markdown_ask: None,
            next_markdown_ask_id: 0,
            markdown_preview_url,
            confined_file_url,
            confined_remote_file: None,
            captures_dir: None,
            last_pick_target: None,
        };
        if !url.is_empty() {
            view.navigate(url, window, cx);
        }
        view
    }

    /// A viewer of a markdown file (rendered) or an image, which follows
    /// the file as it changes. Rendered markdown is kept in `previews`.
    pub fn viewer(
        file: PathBuf,
        markdown: bool,
        previews: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::new("", window, cx);
        if let Some(page) = &view.page {
            page.set_pane_kind(if markdown {
                PaneKind::MarkdownViewer
            } else {
                PaneKind::ImageViewer
            });
        }
        let name = tempest_core::worktree::stable_id(&file.to_string_lossy());
        let preview = previews.join(format!("{name}.html"));
        if markdown {
            *view.markdown_preview_url.borrow_mut() =
                Some(tempest_core::url_utils::file_url(&preview.to_string_lossy()));
        }
        view.viewer =
            Some(Viewer { file, markdown, preview, stamp: None, checking: false, scroll: None });
        view.check_viewer(window, cx);
        view
    }

    /// A browser tab rendering HTML mirrored from an SSH host: loaded under an
    /// opaque origin (`baseURL: nil`) with all `file://` navigations disabled
    /// so host-authored HTML cannot read or navigate to arbitrary Mac files.
    pub fn new_confined_remote(
        url: &str,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::new("", window, cx);
        *view.confined_file_url.borrow_mut() = Some(url.to_owned());
        view.confined_remote_file = Some(file);
        view.navigate(url, window, cx);
        view
    }

    /// Update a confined remote MCP page tab to a newer immutable mirrored HTML
    /// snapshot while keeping opaque-origin confinement intact.
    pub fn update_confined_remote(
        &mut self,
        url: &str,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        *self.confined_file_url.borrow_mut() = Some(url.to_owned());
        self.confined_remote_file = Some(file);
        self.navigate(url, window, cx);
    }

    fn load_confined_remote_html(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.confined_remote_file.clone() else {
            return;
        };
        let expected_nav = self.navigation.get();
        cx.spawn_in(window, async move |this, cx| {
            let html =
                cx.background_executor().spawn(async move { std::fs::read_to_string(&file) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.navigation.get() != expected_nav {
                    return;
                }
                match html {
                    Ok(html) => {
                        if let Some(page) = &this.page {
                            page.show_html_opaque(&html);
                        }
                    }
                    Err(error) => {
                        this.failure = Some(Failure { url: this.state.url.clone(), shown: true });
                        if let Some(page) = &this.page {
                            page.show_html_opaque(&failure_page(
                                tempest_core::browser::FailureKind::Other,
                                &this.state.url,
                                &error.to_string(),
                            ));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Look at the viewer's file, off the main thread, and show it again
    /// if it has changed.
    fn check_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewer) = self.viewer.as_mut().filter(|viewer| !viewer.checking) else {
            return;
        };
        viewer.checking = true;
        let (file, markdown, preview, known) =
            (viewer.file.clone(), viewer.markdown, viewer.preview.clone(), viewer.stamp);
        cx.spawn_in(window, async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move {
                    let metadata = std::fs::metadata(&file).ok()?;
                    let modified =
                        metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
                    let stamp = (modified.as_millis() as u64, metadata.len());
                    if known == Some(stamp) {
                        return None;
                    }
                    std::fs::create_dir_all(preview.parent()?).ok()?;
                    if !markdown {
                        // A page around the image: on the app's background,
                        // centred, and no larger than the pane. The stamp
                        // in the address makes a changed image load afresh.
                        let address = tempest_core::url_utils::file_url(&file.to_string_lossy());
                        let html = format!(
                            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>\
                             html,body{{margin:0;height:100%;background:#2e2e2e}}\
                             body{{display:flex;align-items:center;justify-content:center}}\
                             img{{max-width:100%;max-height:100%;object-fit:contain}}\
                             </style></head><body><img src=\"{address}?{}\"></body></html>",
                            stamp.0
                        );
                        std::fs::write(&preview, html).ok()?;
                        return Some((stamp, preview));
                    }
                    let text = String::from_utf8_lossy(&std::fs::read(&file).ok()?).into_owned();
                    let title = file.file_name()?.to_string_lossy().into_owned();
                    let html = tempest_core::markdown::build_markdown_html_in(
                        &text,
                        &title,
                        file.parent(),
                    );
                    std::fs::write(&preview, html).ok()?;
                    Some((stamp, preview))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(viewer) = &mut this.viewer else {
                    return;
                };
                viewer.checking = false;
                if let Some((stamp, page)) = shown {
                    viewer.stamp = Some(stamp);
                    this.navigate(
                        &tempest_core::url_utils::file_url(&page.to_string_lossy()),
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Where the page is.
    pub fn url(&self) -> &str {
        &self.state.url
    }

    /// What the tab should be called: the page's title, else its host.
    pub fn label(&self) -> String {
        let title = self.state.title.trim();
        if !title.is_empty() {
            return title.chars().take(40).collect();
        }
        host_of(&self.state.url).unwrap_or("Browser").to_owned()
    }

    pub fn navigate(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.go(url, None, window, cx);
    }

    /// Go to an address: with the request WebKit made for it when there
    /// is one (a form's fields go with it, and where it was asked from),
    /// else with a plain one.
    fn go(
        &mut self,
        url: &str,
        request: Option<&native::Request>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        // Pages and files only: never a script typed or pasted into the field.
        let confined = self.confined_file_url.borrow().clone();
        if !is_navigable(url) || !page_may_go_to_confined(url, confined.as_deref()) {
            self.refused = Some(url.to_owned());
            cx.notify();
            return;
        }
        self.refused = None;
        self.failure = None;
        self.state.url = url.to_owned();
        // Whatever an earlier navigation has yet to say is not about this one.
        self.navigation.set(self.navigation.get() + 1);
        if let Some(own) = confined.as_deref()
            && self.confined_remote_file.is_some()
            && is_same_document_url(url, own)
        {
            self.load_confined_remote_html(window, cx);
        } else {
            match (&self.page, request) {
                (Some(page), Some(request)) => page.load_request(request),
                (Some(page), None) => page.load(url),
                (None, _) => {}
            }
        }
        self.address.update(cx, |input, cx| input.set_value(url.to_owned(), window, cx));
        cx.emit(BrowserViewEvent::Changed);
        cx.notify();
    }

    /// Run a script in the page, as a smoke run asks.
    pub(crate) fn run_script_for_testing(&self, script: &str) {
        if let Some(page) = &self.page {
            page.run_script(script);
        }
    }

    /// Load the page again; one that could not be reached is tried again.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confined_remote_file.is_some()
            && self
                .confined_file_url
                .borrow()
                .as_deref()
                .is_some_and(|own| is_same_document_url(&self.state.url, own))
        {
            self.navigation.set(self.navigation.get() + 1);
            self.load_confined_remote_html(window, cx);
            return;
        }
        match self.failure.as_ref().map(|failure| failure.url.clone()) {
            Some(url) => self.navigate(&url, window, cx),
            None => {
                if let Some(page) = &self.page {
                    page.reload();
                }
            }
        }
    }

    /// Give the pane the keyboard: the page when there is one showing,
    /// else the address field.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.page {
            Some(page) if !self.state.url.is_empty() && self.refused.is_none() => {
                page.focus(window, cx)
            }
            _ => self.focus_address(window, cx),
        }
    }

    /// Put the keyboard in the address field. A viewer has none.
    fn focus_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewer.is_none() {
            self.address.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Act on what the page told of.
    pub(crate) fn page_event(
        &mut self,
        event: PageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PageEvent::Failed { url, domain, code, detail, navigation } => {
                let Some(kind) = classify_failure(&domain, code) else {
                    return;
                };
                // Another navigation began while this was on its way here:
                // the pane is no longer trying to show what failed.
                if navigation != self.navigation.get() {
                    return;
                }
                let url = if url.is_empty() { self.state.url.clone() } else { url };
                if let Some(page) = &self.page {
                    page.show_html(&failure_page(kind, &url, &detail), &url);
                }
                self.failure = Some(Failure { url: url.clone(), shown: false });
                self.state.url = url.clone();
                if !self.address.read(cx).focus_handle(cx).is_focused(window) {
                    self.address.update(cx, |input, cx| input.set_value(url, window, cx));
                }
                cx.emit(BrowserViewEvent::Changed);
                cx.notify();
            }
            PageEvent::Committed => {
                match &mut self.failure {
                    Some(failure) if !failure.shown => failure.shown = true,
                    _ => self.failure = None,
                }
                // The picker and any markdown selection went with the page they were in.
                let mut changed = false;
                if self.picking {
                    self.picking = false;
                    changed = true;
                }
                if self.markdown_ask.take().is_some() {
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }
            PageEvent::Finished { url, navigation } => {
                if navigation == self.navigation.get()
                    && self.is_expected_markdown_preview(&url)
                    && let Some(page) = &self.page
                {
                    page.run_tempest_script(MARKDOWN_SELECTION_SCRIPT);
                    page.run_tempest_script(MARKDOWN_SCROLL_SCRIPT);
                    // A page loaded again after its file changed goes back
                    // to where it was read.
                    if let Some(anchor) = self.viewer.as_ref().and_then(|v| v.scroll.as_ref()) {
                        page.run_tempest_script(&restore_scroll_script(anchor));
                    }
                    // Development aid for smoke runs: TEMPEST_MARKDOWN_SELECT=<css-selector>
                    // selects that element's text inside the isolated content world and
                    // reports it through the real selection watcher.
                    if let Ok(selector) = std::env::var("TEMPEST_MARKDOWN_SELECT")
                        && let Ok(encoded) = serde_json::to_string(&selector)
                    {
                        let script = format!(
                            "(() => {{ const el = document.querySelector({encoded}); if (!el) return; const r = document.createRange(); r.selectNodeContents(el); const s = window.getSelection(); s.removeAllRanges(); s.addRange(r); window.__tempestMdSelection && window.__tempestMdSelection.report(); }})();"
                        );
                        page.run_tempest_script(&script);
                    }
                }
            }
            PageEvent::OpenLink(url) => {
                if is_navigable(&url) {
                    cx.emit(BrowserViewEvent::OpenInTab(url));
                }
            }
            PageEvent::Picked(message) => {
                self.picking = false;
                match Pick::from_message(message) {
                    Some(pick) => self.open_pick_bar(pick, window, cx),
                    None => self.focus(window, cx),
                }
                cx.notify();
            }
            PageEvent::MarkdownSelection { message, url, is_main_frame } => {
                if is_main_frame && self.is_expected_markdown_preview(&url) {
                    self.on_markdown_selection(message, window, cx);
                }
            }
            PageEvent::MarkdownScroll { anchor, url, is_main_frame } => {
                if is_main_frame
                    && self.is_expected_markdown_preview(&url)
                    && let Some(viewer) = &mut self.viewer
                {
                    viewer.scroll = Some(anchor);
                }
            }
            PageEvent::Escape => {
                if self.find.is_some() {
                    self.close_find(window, cx);
                }
            }
            PageEvent::ContextAction(action) => match action {
                ContextMenuAction::OpenLinkInNewTab(url) => {
                    if is_navigable(&url) {
                        cx.emit(BrowserViewEvent::OpenInNewTab(url));
                    }
                }
                ContextMenuAction::OpenLinkInDefaultBrowser(url) => {
                    if is_navigable(&url) {
                        cx.emit(BrowserViewEvent::OpenExternally(url));
                    }
                }
                ContextMenuAction::FindInPage => {
                    if self.can_find() {
                        self.open_find(window, cx);
                    }
                }
                ContextMenuAction::PickElement => {
                    if self.viewer.is_none() && !self.picking {
                        self.toggle_pick(window, cx);
                    }
                }
                ContextMenuAction::CopyPageUrl(url) => {
                    let address = if url.is_empty() { self.state.url.clone() } else { url };
                    if !address.is_empty() {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(address));
                        cx.emit(BrowserViewEvent::Notice("Copied page address.".to_owned()));
                    }
                }
                ContextMenuAction::OpenInDefaultBrowser(url) => {
                    let address = if url.is_empty() { self.state.url.clone() } else { url };
                    if !address.is_empty() && is_navigable(&address) {
                        cx.emit(BrowserViewEvent::OpenExternally(address));
                    }
                }
                ContextMenuAction::ShowDownloads => {
                    if self.viewer.is_none() {
                        self.downloads_open = true;
                        cx.notify();
                    }
                }
                ContextMenuAction::EditFile => {
                    if let Some(viewer) = self.viewer.as_ref().filter(|viewer| viewer.markdown) {
                        cx.emit(BrowserViewEvent::EditFile(
                            viewer.file.to_string_lossy().into_owned(),
                        ));
                    }
                }
            },
            PageEvent::NewWindow { url, from, request } => {
                // There is no window to give it: it opens where it is.
                let confined = self.confined_file_url.borrow().clone();
                if opens_in_pane_confined(&url, &from, confined.as_deref()) {
                    self.go(&url, request.as_ref(), window, cx);
                }
            }
            PageEvent::DownloadAsked { id, suggested, reply } => {
                self.place_download(id, suggested, reply, cx);
            }
            PageEvent::DownloadFinished(id) => {
                if let Some((entry_id, place)) = self.downloads.remove(&id) {
                    self.download_history.update(cx, |history, cx| {
                        history.finish(entry_id);
                        cx.notify();
                    });
                    let path = place.path();
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let folder = path.parent().unwrap_or(path);
                    let folder = path_for_display(folder, &tempest_core::config::home_dir());
                    cx.emit(BrowserViewEvent::Notice(format!("Saved “{name}” to {folder}.")));
                }
            }
            PageEvent::DownloadFailed { id, detail } => {
                if let Some((entry_id, place)) = self.downloads.remove(&id) {
                    self.download_history.update(cx, |history, cx| {
                        history.fail(entry_id, detail.clone());
                        cx.notify();
                    });
                    let name =
                        place.path().file_name().unwrap_or_default().to_string_lossy().into_owned();
                    cx.emit(BrowserViewEvent::Notice(format!(
                        "Could not download “{name}”: {detail}"
                    )));
                }
            }
        }
    }

    /// Share the app's download list with this browser pane so every tab sees
    /// every download.
    pub fn set_downloads(&mut self, history: Entity<DownloadHistory>, cx: &mut Context<Self>) {
        self.downloads_observer = Some(cx.observe(&history, |_, _, cx| cx.notify()));
        self.download_history = history;
        cx.notify();
    }

    /// Settle any downloads still in progress when this tab is closed so they
    /// are never stranded as permanently in-progress in the shared list.
    pub fn cancel_active_downloads(&mut self, cx: &mut Context<Self>) {
        if self.downloads.is_empty() {
            return;
        }
        let active: Vec<u64> = self.downloads.drain().map(|(_, (entry_id, _))| entry_id).collect();
        self.download_history.update(cx, |history, cx| {
            for entry_id in active {
                history.fail(entry_id, "Tab closed.".to_owned());
            }
            cx.notify();
        });
    }

    /// Re-read a finished download entry by ID and ask the app to open or reveal it.
    fn open_download(&mut self, entry_id: u64, reveal: bool, cx: &mut Context<Self>) {
        let target = self.download_history.read(cx).get(entry_id).and_then(|entry| {
            (entry.status == DownloadStatus::Finished)
                .then(|| Some((entry.root.clone()?, entry.name.clone())))
                .flatten()
        });
        if let Some((root, name)) = target {
            cx.emit(BrowserViewEvent::OpenDownloadedFile { root, name, reveal });
        }
    }

    /// Show or hide the Downloads panel under the toolbar.
    fn toggle_downloads(&mut self, cx: &mut Context<Self>) {
        if self.viewer.is_some() {
            return;
        }
        self.downloads_open = !self.downloads_open;
        cx.notify();
    }

    /// Choose where a download is saved: in the downloads folder, under a
    /// name nothing there has and no other download under way, in this
    /// pane or another, is using. The folder is looked at in the
    /// background; WebKit writes the file, and will not write over one.
    fn place_download(
        &mut self,
        id: usize,
        suggested: String,
        reply: DownloadReply,
        cx: &mut Context<Self>,
    ) {
        let dir = self.downloads_dir.clone();
        cx.spawn(async move |this, cx| {
            let (folder, name) = (dir.clone(), suggested.clone());
            let place = cx
                .background_executor()
                .spawn(async move {
                    std::fs::create_dir_all(&folder).ok()?;
                    // Asked of the disk as the place is chosen, so a file
                    // that has just arrived is seen, in whatever case the
                    // volume takes its name to be.
                    let exists = |path: &Path| path.symlink_metadata().is_ok();
                    Some(DownloadPlaces::shared().hold(&folder, &name, exists))
                })
                .await;
            let placed = this.update(cx, |this, cx| {
                let Some(place) = place else {
                    let detail = format!("{} cannot be written to.", dir.display());
                    this.download_history.update(cx, |history, cx| {
                        history.record_failed(&suggested, detail.clone());
                        cx.notify();
                    });
                    cx.emit(BrowserViewEvent::Notice(format!(
                        "Could not download “{suggested}”: {detail}"
                    )));
                    return None;
                };
                let path = place.path().to_owned();
                let entry_id = this.download_history.update(cx, |history, cx| {
                    let entry_id = history.start(dir.clone(), &path);
                    cx.notify();
                    entry_id
                });
                let entry_id = entry_id?;
                this.downloads.insert(id, (entry_id, place));
                Some(path)
            });
            // Dropped unanswered when the pane has gone, which gives up
            // (and the place, dropped with it, is free again).
            reply.save_to(placed.ok().flatten().as_deref());
        })
        .detach();
    }

    /// Keep bookmarks for a repository, in a directory. They are read now,
    /// in the background.
    pub fn set_bookmark_store(&mut self, dir: PathBuf, repo_path: String, cx: &mut Context<Self>) {
        self.bookmark_store = Some((dir, repo_path));
        self.with_bookmarks(|_| {}, cx);
    }

    /// Change the bookmarks on disk and show them as they then are.
    fn with_bookmarks(
        &mut self,
        change: impl FnOnce(&mut Bookmarks) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some((dir, repo_path)) = self.bookmark_store.clone() else {
            return;
        };
        // Two changes may finish in either order; the list shown is the
        // one read after the later of them.
        self.bookmark_change += 1;
        let number = self.bookmark_change;
        cx.spawn(async move |this, cx| {
            let bookmarks = cx
                .background_executor()
                .spawn(async move { tempest_core::bookmarks::change(&dir, &repo_path, change) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.bookmark_change == number {
                    this.bookmarks = bookmarks;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The bookmark for the page showing, if it has one.
    fn bookmark_here(&self) -> Option<&Bookmark> {
        let here = normalize_url(&self.state.url);
        self.bookmarks.iter().find(|bookmark| normalize_url(&bookmark.url) == here)
    }

    /// Bookmark the page showing, or take its bookmark away.
    fn toggle_bookmark(&mut self, cx: &mut Context<Self>) {
        if self.state.url.is_empty() {
            return;
        }
        match self.bookmark_here().map(|bookmark| bookmark.id.clone()) {
            Some(id) => self.with_bookmarks(move |bookmarks| bookmarks.remove(&id), cx),
            None => {
                let (url, label) = (self.state.url.clone(), self.label());
                self.with_bookmarks(move |bookmarks| bookmarks.add(&url, &label), cx);
            }
        }
    }

    /// Open the bar that renames the bookmark of the page showing.
    fn open_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bookmark) = self.bookmark_here().cloned() else {
            return;
        };
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Bookmark name");
            input.set_value(bookmark.label.clone(), window, cx);
            input
        });
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.finish_rename(cx);
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.renaming = Some((bookmark.id, input));
        cx.notify();
    }

    /// Give the bookmark the name typed, unless it is empty.
    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let Some((id, input)) = self.renaming.take() else {
            return;
        };
        let label = input.read(cx).value().trim().to_owned();
        if !label.is_empty() {
            self.with_bookmarks(move |bookmarks| bookmarks.update(&id, &label, None), cx);
        }
        cx.notify();
    }

    /// Show the page a step larger or smaller, or at its own size.
    fn step_zoom(&mut self, step: i32, cx: &mut Context<Self>) {
        let at = ZOOM_STEPS.iter().position(|level| *level >= self.zoom - 0.001).unwrap_or(6);
        self.zoom = match step {
            0 => 1.,
            step => ZOOM_STEPS[(at as i32 + step).clamp(0, ZOOM_STEPS.len() as i32 - 1) as usize],
        };
        if let Some(page) = &self.page {
            page.set_zoom(self.zoom);
        }
        cx.notify();
    }

    /// Open the find bar, or go back to it.
    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = match &self.find {
            Some(input) => input.clone(),
            None => {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in page"));
                cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
                    InputEvent::PressEnter { shift, .. } => this.find_again(&input, !*shift, cx),
                    InputEvent::Change => this.find_again(&input, true, cx),
                    _ => {}
                })
                .detach();
                self.find = Some(input.clone());
                input
            }
        };
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Ask the page to find the text again, onwards or backwards. The
    /// text is handed over as a JSON string, so it is only ever text.
    fn find_again(&mut self, input: &Entity<InputState>, forward: bool, cx: &mut Context<Self>) {
        let text = input.read(cx).value().to_string();
        let (Some(page), Ok(text)) = (&self.page, serde_json::to_string(&text)) else {
            return;
        };
        page.run_script(&format!("window.find({text}, false, {}, true)", !forward));
    }

    /// Find the text in the find bar again, opening the bar if it is shut.
    fn find_step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.find.clone() {
            Some(input) => self.find_again(&input, forward, cx),
            None => self.open_find(window, cx),
        }
    }

    /// Whether Find means anything here: not in a picture.
    fn can_find(&self) -> bool {
        self.viewer.as_ref().is_none_or(|viewer| viewer.markdown)
    }

    /// Put the find bar away. The keyboard goes back to the page, so the
    /// pane's keys go on working.
    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        if let Some(page) = &self.page {
            page.run_script("window.getSelection().removeAllRanges()");
        }
        self.focus(window, cx);
        cx.notify();
    }

    /// Keep screenshots of picks in this directory.
    pub fn set_captures_dir(&mut self, dir: PathBuf) {
        self.captures_dir = Some(dir);
    }

    /// Start picking an element or region in the page, or stop.
    fn toggle_pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewer.is_some() {
            return;
        }
        if self.picking {
            self.stop_pick(window, cx);
            return;
        }
        if self.state.url.is_empty() || self.refused.is_some() {
            return;
        }
        self.picking = true;
        if let Some(page) = &self.page {
            page.run_tempest_script(PICKER_SCRIPT);
        }
        // The page has the keyboard, so Escape reaches the picker there.
        self.focus(window, cx);
        cx.notify();
    }

    fn stop_pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picking = false;
        if let Some(page) = &self.page {
            page.run_tempest_script(STOP_PICKER_SCRIPT);
        }
        self.focus(window, cx);
        cx.notify();
    }

    /// Open the Send bar for what was picked, and take its screenshot.
    fn open_pick_bar(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        let note = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Describe the change or bug… (Enter sends, ⇧Enter pastes)")
        });
        cx.subscribe(&note, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { shift, .. } = event {
                this.send_pick(!*shift, cx);
            }
        })
        .detach();
        note.update(cx, |input, cx| input.focus(window, cx));
        let id = uuid::Uuid::new_v4().to_string();
        let screenshot = self.take_screenshot(&pick, &id, cx);
        // An earlier bar's agents stand until the app has listed them again.
        let (agents, target) = match self.pick_bar.take() {
            Some(bar) => (bar.agents, bar.target),
            None => (Vec::new(), None),
        };
        self.pick_bar = Some(PickBar {
            pick,
            id,
            note,
            screenshot,
            attach_screenshot: true,
            agents,
            target,
            sending: false,
            queued: None,
            notice: None,
        });
        cx.emit(BrowserViewEvent::PickOpened);
        cx.notify();
    }

    /// Ask the page for a picture of what was picked and save it, off the
    /// main thread, as `<id>.png` among the captures.
    fn take_screenshot(&mut self, pick: &Pick, id: &str, cx: &mut Context<Self>) -> Shot {
        let (Some(page), Some(dir)) = (&self.page, self.captures_dir.clone()) else {
            return Shot::None;
        };
        let Some(annotation) = pick.annotations.first() else {
            return Shot::None;
        };
        // The picker measures in CSS pixels; the view, in points.
        let css = annotation.target.capture_rect(pick.page.viewport);
        if css.is_empty() {
            return Shot::None;
        }
        let zoom = self.zoom;
        let rect = tempest_core::browser::pick::Rect {
            x: css.x * zoom,
            y: css.y * zoom,
            width: css.width * zoom,
            height: css.height * zoom,
        };
        let (taken, tiff) = futures::channel::oneshot::channel();
        page.snapshot(rect, move |image| {
            let _ = taken.send(image);
        });
        let path = dir.join(format!("{id}.png"));
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let tiff = tiff.await.ok().flatten();
            let saved = match tiff {
                Some(tiff) => {
                    let path = path.clone();
                    cx.background_executor()
                        .spawn(async move { save_capture(&tiff, &path).then_some(path) })
                        .await
                }
                None => None,
            };
            let _ = this.update(cx, |this, cx| {
                let Some(bar) = this.pick_bar.as_mut().filter(|bar| bar.id == id) else {
                    return;
                };
                bar.screenshot = match saved {
                    Some(path) => Shot::Saved(path),
                    None => Shot::Failed,
                };
                if let Some(submit) = bar.queued.take() {
                    this.send_pick(submit, cx);
                }
                cx.notify();
            });
        })
        .detach();
        Shot::Taking
    }

    /// The agents a pick may go to, and the one to choose unless the user
    /// already has.
    pub fn set_pick_agents(
        &mut self,
        agents: Vec<PickAgent>,
        default: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(bar) = &mut self.pick_bar else {
            return;
        };
        let kept = bar.target.clone().filter(|target| agents.iter().any(|a| &a.id == target));
        bar.target = kept.or(default);
        bar.agents = agents;
        cx.notify();
    }

    /// The agent this pane last sent a pick to.
    pub fn last_pick_target(&self) -> Option<&str> {
        self.last_pick_target.as_deref()
    }

    /// The pick as it is to be sent: with the note typed.
    fn pick_with_note(&self, bar: &PickBar, cx: &gpui_kit::App) -> Pick {
        let mut pick = bar.pick.clone();
        let note = bar.note.read(cx).value().to_string();
        if let Some(annotation) = pick.annotations.first_mut() {
            annotation.note = note;
        }
        pick
    }

    /// Send the pick to the chosen agent: Enter after it if `submit`, else
    /// left in its prompt.
    fn send_pick(&mut self, submit: bool, cx: &mut Context<Self>) {
        let Some(bar) = &self.pick_bar else {
            return;
        };
        if bar.sending {
            return;
        }
        let agent =
            bar.target.as_ref().and_then(|target| bar.agents.iter().find(|a| &a.id == target));
        let Some(agent) = agent.cloned() else {
            let bar = self.pick_bar.as_mut().unwrap();
            bar.notice =
                Some("No agent is running in this worktree. Copy the pick instead.".into());
            cx.notify();
            return;
        };
        if bar.screenshot == Shot::Taking && bar.attach_screenshot {
            self.pick_bar.as_mut().unwrap().queued = Some(submit);
            return;
        }
        let pick = self.pick_with_note(bar, cx);
        let screenshot = match &bar.screenshot {
            Shot::Saved(path) if bar.attach_screenshot => Some(path.clone()),
            _ => None,
        };
        let full_capture =
            self.captures_dir.as_ref().map(|dir| dir.join(format!("{}.json", bar.id)));
        let bar = self.pick_bar.as_mut().unwrap();
        bar.sending = true;
        bar.notice = None;
        cx.emit(BrowserViewEvent::SendPick(PickDelivery {
            agent,
            pick,
            screenshot,
            full_capture,
            submit,
        }));
        cx.notify();
    }

    /// How a send went: the bar closes when it went, and says why when it
    /// did not, keeping the note so it can be sent again.
    pub fn pick_sent(
        &mut self,
        agent: &str,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bar) = &mut self.pick_bar else {
            return;
        };
        bar.sending = false;
        match result {
            Ok(()) => {
                self.last_pick_target = Some(agent.to_owned());
                self.pick_bar = None;
                self.focus(window, cx);
            }
            Err(why) => bar.notice = Some(why),
        }
        cx.notify();
    }

    /// Copy the pick's text, as it would be sent here, to the clipboard.
    fn copy_pick(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &self.pick_bar else {
            return;
        };
        let pick = self.pick_with_note(bar, cx);
        let screenshot = match &bar.screenshot {
            Shot::Saved(path) if bar.attach_screenshot => Some(path.clone()),
            _ => None,
        };
        let full = self.captures_dir.as_ref().map(|dir| dir.join(format!("{}.json", bar.id)));
        cx.spawn(async move |this, cx| {
            let text = cx
                .background_executor()
                .spawn(async move { pick_text(&pick, screenshot.as_deref(), full.as_deref()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                if let Some(bar) = &mut this.pick_bar {
                    bar.notice = Some("Copied.".into());
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_pick_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_bar = None;
        self.focus(window, cx);
        cx.notify();
    }

    fn is_markdown_viewer(&self) -> bool {
        self.viewer.as_ref().is_some_and(|viewer| viewer.markdown)
    }

    /// Whether `url` matches this markdown viewer's generated preview file
    /// (ignoring any `#fragment`).
    fn is_expected_markdown_preview(&self, url: &str) -> bool {
        if !self.is_markdown_viewer() {
            return false;
        }
        let expected = self.markdown_preview_url.borrow();
        expected.as_deref().is_some_and(|expected| is_same_document_url(url, expected))
    }

    /// Update the markdown Ask bar when the user selects or clears text in
    /// a rendered markdown document. Does not steal keyboard focus so ⌘C
    /// still copies the selection.
    fn on_markdown_selection(
        &mut self,
        message: SelectionMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_markdown_viewer() {
            return;
        }
        match message {
            SelectionMessage::Selected(selection) => {
                if let Some(bar) = &mut self.markdown_ask {
                    bar.selection = selection;
                    bar.in_flight = None;
                    bar.pinned = false;
                    bar.notice = None;
                } else {
                    let question = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder("Ask about this passage… (Enter sends, ⇧Enter pastes)")
                    });
                    cx.subscribe(&question, |this, _, event: &InputEvent, cx| {
                        if let InputEvent::PressEnter { shift, .. } = event {
                            this.send_markdown_ask(!*shift, cx);
                        }
                    })
                    .detach();
                    self.markdown_ask = Some(MarkdownAskBar {
                        selection,
                        question,
                        agents: Vec::new(),
                        target: None,
                        in_flight: None,
                        pinned: false,
                        notice: None,
                    });
                }
                cx.emit(BrowserViewEvent::MarkdownAskOpened);
                cx.notify();
            }
            SelectionMessage::Cleared => {
                let clear = self.markdown_ask.as_ref().is_some_and(|bar| {
                    bar.in_flight.is_none() && bar.question.read(cx).value().trim().is_empty()
                });
                if clear {
                    self.markdown_ask = None;
                    cx.notify();
                } else if let Some(bar) = &mut self.markdown_ask
                    && !bar.pinned
                {
                    bar.pinned = true;
                    cx.notify();
                }
            }
        }
    }

    /// The agents a markdown passage may go to, and the one to choose
    /// unless the user already has.
    pub fn set_markdown_ask_agents(
        &mut self,
        agents: Vec<PickAgent>,
        default: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(bar) = &mut self.markdown_ask else {
            return;
        };
        let kept = bar.target.clone().filter(|target| agents.iter().any(|a| &a.id == target));
        bar.target = kept.or(default);
        bar.agents = agents;
        cx.notify();
    }

    /// Send the selected markdown passage to the chosen agent, or start a
    /// new Claude (Continue) tab when no agent is running.
    fn send_markdown_ask(&mut self, submit: bool, cx: &mut Context<Self>) {
        let Some(file) = self.viewer.as_ref().filter(|v| v.markdown).map(|v| v.file.clone()) else {
            return;
        };
        let Some(bar) = &self.markdown_ask else {
            return;
        };
        if bar.in_flight.is_some() {
            return;
        }
        let agent = bar
            .target
            .as_ref()
            .and_then(|target| bar.agents.iter().find(|a| &a.id == target))
            .cloned();
        if agent.is_none() && !submit {
            let bar = self.markdown_ask.as_mut().unwrap();
            bar.notice = Some(
                "No agent is running to paste into. Press Enter to start Claude, or Copy.".into(),
            );
            cx.notify();
            return;
        }
        self.next_markdown_ask_id += 1;
        let request_id = self.next_markdown_ask_id;
        let selection = bar.selection.clone();
        let question = bar.question.read(cx).value().to_string();
        let bar = self.markdown_ask.as_mut().unwrap();
        bar.in_flight = Some(request_id);
        bar.notice = None;
        cx.emit(BrowserViewEvent::AskAboutMarkdown(MarkdownAskDelivery {
            request_id,
            agent,
            file,
            selection,
            question,
            submit,
        }));
        cx.notify();
    }

    /// Whether `request_id` is still the markdown ask request in flight.
    pub fn is_markdown_ask_in_flight(&self, request_id: u64) -> bool {
        self.markdown_ask.as_ref().is_some_and(|bar| bar.in_flight == Some(request_id))
    }

    /// How a markdown ask went: ignores stale callbacks whose `request_id`
    /// no longer matches the current bar; otherwise closes the bar and
    /// clears the page selection on success, or keeps the bar open with the
    /// reason on failure.
    pub fn markdown_ask_sent(
        &mut self,
        request_id: u64,
        agent: Option<&str>,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        let Some(bar) = &mut self.markdown_ask else {
            return;
        };
        if bar.in_flight != Some(request_id) {
            return;
        }
        bar.in_flight = None;
        match result {
            Ok(()) => {
                if let Some(agent) = agent {
                    self.last_pick_target = Some(agent.to_owned());
                }
                self.markdown_ask = None;
                if let Some(page) = &self.page {
                    page.run_tempest_script(CLEAR_MARKDOWN_SELECTION_SCRIPT);
                }
            }
            Err(why) => bar.notice = Some(why),
        }
        cx.notify();
    }

    /// Copy the formatted markdown excerpt prompt to the clipboard.
    fn copy_markdown_ask(&mut self, cx: &mut Context<Self>) {
        let Some(file) = self.viewer.as_ref().filter(|v| v.markdown).map(|v| v.file.clone()) else {
            return;
        };
        let Some(bar) = &mut self.markdown_ask else {
            return;
        };
        let question = bar.question.read(cx).value().to_string();
        let text =
            format_selection_prompt(&file.to_string_lossy(), &bar.selection, Some(&question));
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
        bar.notice = Some("Copied.".into());
        cx.notify();
    }

    fn close_markdown_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.markdown_ask = None;
        if let Some(page) = &self.page {
            page.run_tempest_script(CLEAR_MARKDOWN_SELECTION_SCRIPT);
        }
        self.focus(window, cx);
        cx.notify();
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.check_viewer(window, cx);
        let Some(page) = &self.page else {
            return;
        };
        let mut now = page.state();
        if self.confined_remote_file.is_some()
            && (now.url.is_empty() || now.url == "about:blank")
            && !self.state.url.is_empty()
        {
            now.url = self.state.url.clone();
        }
        if now == self.state {
            return;
        }
        let moved = now.url != self.state.url;
        self.state = now;
        // Follow the page in the address field, unless it is being typed in.
        if moved && !self.address.read(cx).focus_handle(cx).is_focused(window) {
            let url = self.state.url.clone();
            self.address.update(cx, |input, cx| input.set_value(url, window, cx));
        }
        cx.emit(BrowserViewEvent::Changed);
        cx.notify();
    }
}

/// Save a page's picture (TIFF, as WebKit gives it) as PNG, and let go of
/// captures that are old or too many. Off the main thread.
fn save_capture(tiff: &[u8], path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let saved = image::load_from_memory_with_format(tiff, image::ImageFormat::Tiff)
        .and_then(|image| image.save_with_format(path, image::ImageFormat::Png))
        .is_ok();
    expire_captures(dir);
    saved
}

/// Delete the captures beyond those kept (see `expired_captures`).
pub(crate) fn expire_captures(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let files: Vec<(String, std::time::SystemTime)> = entries
        .flatten()
        .filter(|entry| is_capture_file(&entry.path()))
        .filter_map(|entry| {
            let written = entry.metadata().ok()?.modified().ok()?;
            Some((entry.file_name().to_string_lossy().into_owned(), written))
        })
        .collect();
    for name in expired_captures(&files, std::time::SystemTime::now()) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// The text for a pick, naming the files given; the whole capture is
/// written to `full_capture` when the text had to be cut. Off the main
/// thread. For an agent on another machine, pass no files.
pub(crate) fn pick_text(
    pick: &Pick,
    screenshot: Option<&Path>,
    full_capture: Option<&Path>,
) -> String {
    let show = |path: &Path| path.to_string_lossy().into_owned();
    let mut attachments = Attachments {
        screenshots: vec![screenshot.map(show)],
        full_capture: full_capture.map(show),
    };
    let formatted = format_pick(pick, &attachments);
    let Some(full) = full_capture.filter(|_| formatted.truncated) else {
        return formatted.text;
    };
    let written = serde_json::to_vec_pretty(pick).ok().is_some_and(|json| {
        full.parent().is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
            && std::fs::write(full, json).is_ok()
    });
    if written {
        return formatted.text;
    }
    attachments.full_capture = None;
    format_pick(pick, &attachments).text
}

impl Render for BrowserView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tool = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(tip)
        };
        let bookmarked = self.bookmark_here().is_some();
        let view = cx.entity().downgrade();
        let bookmarks = self.bookmarks.clone();
        let (list_view, more_view) = (view.clone(), view.clone());
        let zoom = self.zoom;
        let (downloads_entries, downloads_active, downloads_completed) = {
            let history = self.download_history.read(cx);
            (history.entries().to_vec(), history.has_in_progress(), history.has_completed())
        };
        let show_downloads_button = !downloads_entries.is_empty() || self.downloads_open;
        let toolbar = div()
            .h(px(34.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                tool("browser-back", IconName::ArrowLeft, "Back")
                    .disabled(!self.state.can_go_back)
                    .on_click(cx.listener(|this, _, _, _| {
                        if let Some(page) = &this.page {
                            page.go_back();
                        }
                    })),
            )
            .child(
                tool("browser-forward", IconName::ArrowRight, "Forward")
                    .disabled(!self.state.can_go_forward)
                    .on_click(cx.listener(|this, _, _, _| {
                        if let Some(page) = &this.page {
                            page.go_forward();
                        }
                    })),
            )
            .child(
                if self.state.loading {
                    tool("browser-reload", IconName::X, "Stop")
                } else {
                    tool("browser-reload", IconName::RotateCw, "Reload")
                }
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.state.loading {
                        if let Some(page) = &this.page {
                            page.stop();
                        }
                    } else {
                        this.reload(window, cx);
                    }
                })),
            )
            .child(
                div()
                    .flex_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .child(Input::new(&self.address).appearance(false)),
            )
            .when(self.bookmark_store.is_some(), |toolbar| {
                toolbar
                    .child(
                        tool(
                            "browser-bookmark",
                            if bookmarked { IconName::StarFill } else { IconName::Star },
                            if bookmarked { "Remove Bookmark" } else { "Bookmark This Page" },
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_bookmark(cx))),
                    )
                    .child(
                        tool("browser-bookmarks", IconName::BookOpen, "Bookmarks").dropdown_menu(
                            move |mut menu, _, _| {
                                if bookmarks.is_empty() {
                                    menu = menu.label("No bookmarks in this repository");
                                }
                                for bookmark in &bookmarks {
                                    let (view, url) = (list_view.clone(), bookmark.url.clone());
                                    menu = menu.item(
                                        PopupMenuItem::new(bookmark.label.clone()).on_click(
                                            move |_, window, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.navigate(&url, window, cx)
                                                });
                                            },
                                        ),
                                    );
                                }
                                menu
                            },
                        ),
                    )
            })
            .child(
                tool("browser-pick", IconName::Crosshair, "Pick an Element or Region (⌘⇧E)")
                    .selected(self.picking)
                    .disabled(self.state.url.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_pick(window, cx))),
            )
            .when(show_downloads_button, |toolbar| {
                toolbar.child(
                    tool("browser-downloads", IconName::Download, "Downloads")
                        .selected(self.downloads_open || downloads_active)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_downloads(cx))),
                )
            })
            .child(tool("browser-more", IconName::Ellipsis, "More").dropdown_menu(
                move |menu, _, _| {
                    let act = |label: String,
                               act: fn(
                        &mut BrowserView,
                        &mut Window,
                        &mut Context<BrowserView>,
                    )| {
                        let view = more_view.clone();
                        PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            let view = view.clone();
                            // After the menu has closed and given focus back.
                            window.defer(cx, move |window, cx| {
                                let _ = view.update(cx, |this, cx| act(this, window, cx));
                            });
                        })
                    };
                    menu.item(act("Find in Page…".to_owned(), |this, window, cx| {
                        this.open_find(window, cx)
                    }))
                    .item(act("Downloads".to_owned(), |this, _, cx| this.toggle_downloads(cx)))
                    .when(bookmarked, |menu| {
                        menu.item(act("Rename Bookmark…".to_owned(), |this, window, cx| {
                            this.open_rename(window, cx)
                        }))
                    })
                    .separator()
                    .item(act("Zoom In".to_owned(), |this, _, cx| this.step_zoom(1, cx)))
                    .item(act("Zoom Out".to_owned(), |this, _, cx| this.step_zoom(-1, cx)))
                    .item(act(format!("Actual Size ({:.0}%)", zoom * 100.), |this, _, cx| {
                        this.step_zoom(0, cx)
                    }))
                    .separator()
                    .item(act(
                        "Open in Default Browser".to_owned(),
                        |this, _, cx| {
                            if !this.state.url.is_empty() {
                                cx.emit(BrowserViewEvent::OpenExternally(this.state.url.clone()));
                            }
                        },
                    ))
                },
            ));
        // The find bar sits under the toolbar while it is open.
        let find_bar = self.find.as_ref().map(|input| {
            let (previous, next) = (input.clone(), input.clone());
            div()
                .h(px(32.))
                .flex_none()
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .border_b_1()
                .border_color(theme::surface0())
                // Escape in the bar puts it away.
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_find(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .w(px(280.))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(input).appearance(false)),
                )
                .child(tool("browser-find-previous", IconName::ChevronUp, "Previous").on_click(
                    cx.listener(move |this, _, _, cx| this.find_again(&previous, false, cx)),
                ))
                .child(
                    tool("browser-find-next", IconName::ChevronDown, "Next").on_click(
                        cx.listener(move |this, _, _, cx| this.find_again(&next, true, cx)),
                    ),
                )
                .child(div().flex_1())
                .child(
                    tool("browser-find-close", IconName::X, "Close")
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                )
        });
        // And so does the bar that renames a bookmark.
        let rename_bar = self.renaming.as_ref().map(|(_, input)| {
            div()
                .h(px(32.))
                .flex_none()
                .px_2()
                .flex()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(theme::surface0())
                .text_size(px(12.))
                .child(div().text_color(theme::overlay()).child("Bookmark name"))
                .child(
                    div()
                        .w(px(320.))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(input).appearance(false)),
                )
                .child(
                    button("browser-rename-save", "Save")
                        .on_click(cx.listener(|this, _, _, cx| this.finish_rename(cx))),
                )
                .child(div().flex_1())
                .child(tool("browser-rename-close", IconName::X, "Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.renaming = None;
                        cx.notify();
                    },
                )))
        });
        let pick_bar = self.pick_bar.as_ref().map(|bar| self.render_pick_bar(bar, cx));
        let markdown_ask_bar = self
            .markdown_ask
            .as_ref()
            .zip(self.viewer.as_ref().filter(|v| v.markdown))
            .map(|(bar, viewer)| self.render_markdown_ask_bar(bar, &viewer.file, cx));
        let downloads_panel = (self.viewer.is_none() && self.downloads_open)
            .then(|| self.render_downloads_panel(&downloads_entries, downloads_completed, cx));
        // A viewer has the file's name where a browser has its toolbar.
        let toolbar = match &self.viewer {
            None => toolbar,
            Some(viewer) => {
                let path = viewer.file.to_string_lossy().into_owned();
                let name = viewer.file.file_name().map(|name| name.to_string_lossy().into_owned());
                div()
                    .h(px(30.))
                    .flex_none()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .text_size(px(12.))
                    .child(div().flex_none().child(name.unwrap_or_default()))
                    .child(
                        div().flex_1().truncate().text_color(theme::overlay()).child(path.clone()),
                    )
                    // Larger and smaller, for a document or a picture.
                    .child(
                        tool("viewer-zoom-out", IconName::Minus, "Zoom Out")
                            .on_click(cx.listener(|this, _, _, cx| this.step_zoom(-1, cx))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(36.))
                            .text_center()
                            .text_color(theme::overlay())
                            .child(format!("{}%", (self.zoom * 100.).round() as i64)),
                    )
                    .child(
                        tool("viewer-zoom-in", IconName::Plus, "Zoom In")
                            .on_click(cx.listener(|this, _, _, cx| this.step_zoom(1, cx))),
                    )
                    .when(viewer.markdown, |bar| {
                        bar.child(
                            tool("viewer-find", IconName::Search, "Find in Document").on_click(
                                cx.listener(|this, _, window, cx| this.open_find(window, cx)),
                            ),
                        )
                    })
                    .when(viewer.markdown, |bar| {
                        bar.child(button("viewer-edit", "Edit").on_click(cx.listener(
                            move |_, _, _, cx| cx.emit(BrowserViewEvent::EditFile(path.clone())),
                        )))
                    })
            }
        };
        let note = |text: String| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child(text)
        };
        let body = match (&self.page, &self.refused) {
            (_, Some(refused)) => {
                note(format!("Tempest only opens web pages and files, not “{refused}”."))
                    .into_any_element()
            }
            (None, _) => note("The browser pane is not available on this platform yet.".into())
                .into_any_element(),
            (Some(_), None) if self.state.url.is_empty() => {
                note("Enter an address above.".into()).into_any_element()
            }
            (Some(page), None) => page.element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &FindInPage, window, cx| {
                if this.can_find() {
                    this.open_find(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindNext, window, cx| {
                if this.can_find() {
                    this.find_step(true, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindPrevious, window, cx| {
                if this.can_find() {
                    this.find_step(false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.step_zoom(1, cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.step_zoom(-1, cx)))
            .on_action(cx.listener(|this, _: &ActualSize, _, cx| this.step_zoom(0, cx)))
            .on_action(cx.listener(|this, _: &Reload, window, cx| this.reload(window, cx)))
            .on_action(
                cx.listener(|this, _: &FocusAddress, window, cx| this.focus_address(window, cx)),
            )
            .on_action(cx.listener(|this, _: &TogglePick, window, cx| this.toggle_pick(window, cx)))
            // Escape puts away whichever bar or mode is active when the pane
            // has the keyboard; in the page, `PageEvent::Escape` handles find
            // and the picker hears Escape itself.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let plain = !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.platform
                    && !event.keystroke.modifiers.shift;
                if plain && event.keystroke.key == "escape" {
                    if this.picking {
                        this.stop_pick(window, cx);
                        cx.stop_propagation();
                    } else if this.pick_bar.is_some() {
                        this.close_pick_bar(window, cx);
                        cx.stop_propagation();
                    } else if this.renaming.is_some() {
                        this.renaming = None;
                        this.focus(window, cx);
                        cx.notify();
                        cx.stop_propagation();
                    } else if this.find.is_some() {
                        this.close_find(window, cx);
                        cx.stop_propagation();
                    } else if this.downloads_open {
                        this.downloads_open = false;
                        this.focus(window, cx);
                        cx.notify();
                        cx.stop_propagation();
                    }
                }
            }))
            .child(toolbar)
            .children(find_bar)
            .children(rename_bar)
            .children(pick_bar)
            .children(markdown_ask_bar)
            .children(downloads_panel)
            .child(div().flex_1().overflow_hidden().child(body))
    }
}

impl BrowserView {
    /// The Send bar: what was picked, the screenshot's toggle, the note,
    /// the agent, and Send, Copy and Cancel.
    fn render_pick_bar(&self, bar: &PickBar, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let tool = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(tip)
        };
        let summary = bar.pick.annotations.first().map(|a| a.target.summary()).unwrap_or_default();
        let chosen = bar.target.as_ref().and_then(|id| bar.agents.iter().find(|a| &a.id == id));
        let remote = chosen.is_some_and(|agent| agent.remote);
        let (shot_tip, shot_on) = match (&bar.screenshot, remote) {
            (Shot::None | Shot::Failed, _) => ("No screenshot", false),
            (_, true) => ("Screenshot left out: the agent is on another machine", false),
            (Shot::Taking, _) => ("Taking the screenshot…", bar.attach_screenshot),
            (Shot::Saved(_), _) if bar.attach_screenshot => {
                ("Screenshot attached (click to leave it out)", true)
            }
            (Shot::Saved(_), _) => ("Screenshot left out (click to attach it)", false),
        };
        let can_toggle = !remote && matches!(bar.screenshot, Shot::Taking | Shot::Saved(_));
        let view = cx.entity().downgrade();
        let agents = bar.agents.clone();
        let target = bar.target.clone();
        let agent_label = match chosen {
            Some(agent) => agent.label.clone(),
            None if bar.agents.is_empty() => "No agent running".to_owned(),
            None => "Choose an agent".to_owned(),
        };
        let row = div()
            .h(px(32.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(12.))
            .child(
                div()
                    .flex_none()
                    .max_w(px(220.))
                    .truncate()
                    .px_2()
                    .rounded_md()
                    .bg(theme::surface0())
                    .child(summary),
            )
            .child(
                tool("browser-pick-shot", IconName::Image, shot_tip)
                    .selected(shot_on)
                    .disabled(!can_toggle)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(bar) = &mut this.pick_bar {
                            bar.attach_screenshot = !bar.attach_screenshot;
                            cx.notify();
                        }
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(120.))
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .child(Input::new(&bar.note).appearance(false)),
            )
            .child(
                Button::new("browser-pick-agent")
                    .ghost()
                    .small()
                    .label(agent_label)
                    .disabled(bar.agents.is_empty())
                    .dropdown_menu(move |mut menu, _, _| {
                        for agent in &agents {
                            let (view, id) = (view.clone(), agent.id.clone());
                            let checked = target.as_deref() == Some(agent.id.as_str());
                            menu = menu.item(
                                PopupMenuItem::new(agent.label.clone()).checked(checked).on_click(
                                    move |_, _, cx| {
                                        let id = id.clone();
                                        let _ = view.update(cx, |this, cx| {
                                            if let Some(bar) = &mut this.pick_bar {
                                                bar.target = Some(id);
                                                bar.notice = None;
                                                cx.notify();
                                            }
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .child(
                tool(
                    "browser-pick-send",
                    IconName::Send,
                    "Send (Enter) · Paste without sending (⇧Enter)",
                )
                .disabled(chosen.is_none() || bar.sending)
                .on_click(cx.listener(
                    |this, event: &gpui_kit::ClickEvent, _, cx| {
                        this.send_pick(!event.modifiers().shift, cx)
                    },
                )),
            )
            .child(
                tool("browser-pick-copy", IconName::Copy, "Copy")
                    .on_click(cx.listener(|this, _, _, cx| this.copy_pick(cx))),
            )
            .child(
                tool("browser-pick-close", IconName::X, "Cancel (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| this.close_pick_bar(window, cx))),
            );
        let notice = bar.notice.clone().or_else(|| {
            bar.sending.then(|| "Sending… (it waits while you are typing to the agent)".to_owned())
        });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::surface0())
            // Escape in the bar puts it away.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_pick_bar(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(row)
            .children(notice.map(|notice| {
                div().px_3().pb_1().text_size(px(11.)).text_color(theme::overlay()).child(notice)
            }))
            .into_any_element()
    }

    /// The Ask bar for a rendered markdown selection: file and source line,
    /// optional question, target agent (or Start Claude), Ask, Copy, Cancel.
    fn render_markdown_ask_bar(
        &self,
        bar: &MarkdownAskBar,
        file: &Path,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let tool = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(tip)
        };
        let raw_summary = selection_summary(&file.to_string_lossy(), &bar.selection);
        let summary = if bar.pinned { format!("Pinned · {raw_summary}") } else { raw_summary };
        let sending = bar.in_flight.is_some();
        let chosen = bar.target.as_ref().and_then(|id| bar.agents.iter().find(|a| &a.id == id));
        let view = cx.entity().downgrade();
        let agents = bar.agents.clone();
        let target = bar.target.clone();
        let agent_label = match chosen {
            Some(agent) => agent.label.clone(),
            None if bar.agents.is_empty() => "Start Claude".to_owned(),
            None => "Choose an agent".to_owned(),
        };
        let send_tip = if chosen.is_some() {
            "Ask agent (Enter) · Paste without sending (⇧Enter)"
        } else {
            "Start Claude with this passage (Enter)"
        };
        let row = div()
            .h(px(32.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(12.))
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.))
                    .truncate()
                    .px_2()
                    .rounded_md()
                    .bg(theme::surface0())
                    .child(summary),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(120.))
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .child(Input::new(&bar.question).appearance(false)),
            )
            .child(
                Button::new("markdown-ask-agent")
                    .ghost()
                    .small()
                    .label(agent_label)
                    .disabled(bar.agents.is_empty())
                    .dropdown_menu(move |mut menu, _, _| {
                        for agent in &agents {
                            let (view, id) = (view.clone(), agent.id.clone());
                            let checked = target.as_deref() == Some(agent.id.as_str());
                            menu = menu.item(
                                PopupMenuItem::new(agent.label.clone()).checked(checked).on_click(
                                    move |_, _, cx| {
                                        let id = id.clone();
                                        let _ = view.update(cx, |this, cx| {
                                            if let Some(bar) = &mut this.markdown_ask {
                                                bar.target = Some(id);
                                                bar.notice = None;
                                                cx.notify();
                                            }
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .child(tool("markdown-ask-send", IconName::Send, send_tip).disabled(sending).on_click(
                cx.listener(|this, event: &gpui_kit::ClickEvent, _, cx| {
                    this.send_markdown_ask(!event.modifiers().shift, cx)
                }),
            ))
            .child(
                tool("markdown-ask-copy", IconName::Copy, "Copy excerpt")
                    .on_click(cx.listener(|this, _, _, cx| this.copy_markdown_ask(cx))),
            )
            .child(
                tool("markdown-ask-close", IconName::X, "Cancel (Esc)").on_click(
                    cx.listener(|this, _, window, cx| this.close_markdown_ask(window, cx)),
                ),
            );
        let notice = bar.notice.clone().or_else(|| {
            sending.then(|| "Sending… (it waits while you are typing to the agent)".to_owned())
        });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::surface0())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_markdown_ask(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(row)
            .children(notice.map(|notice| {
                div().px_3().pb_1().text_size(px(11.)).text_color(theme::overlay()).child(notice)
            }))
            .into_any_element()
    }

    /// The Downloads list under the toolbar: what was saved (or is being saved,
    /// or failed), where it went, and Open / Reveal in Finder for finished files.
    fn render_downloads_panel(
        &self,
        entries: &[DownloadEntry],
        has_completed: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let home = tempest_core::config::home_dir();
        let heading = if entries.is_empty() {
            "Downloads".to_owned()
        } else {
            format!("Downloads ({})", entries.len())
        };
        let header = div()
            .h(px(28.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(theme::surface0())
            .text_size(px(11.))
            .child(div().text_color(theme::subtext()).child(heading))
            .child(div().flex_1())
            .when(has_completed, |bar| {
                bar.child(
                    Button::new("browser-downloads-clear")
                        .ghost()
                        .xsmall()
                        .label("Clear")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.download_history.update(cx, |history, cx| {
                                history.clear_completed();
                                cx.notify();
                            });
                        })),
                )
            })
            .child(
                Button::new("browser-downloads-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .tooltip("Close")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.downloads_open = false;
                        this.focus(window, cx);
                        cx.notify();
                    })),
            );
        let body = if entries.is_empty() {
            div()
                .py_3()
                .px_3()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("No downloads yet.")
                .into_any_element()
        } else {
            let mut list = div()
                .id("browser-downloads-list")
                .overflow_y_scroll()
                .max_h(px(184.))
                .flex()
                .flex_col();
            for entry in entries {
                let (icon, icon_color) = match &entry.status {
                    DownloadStatus::InProgress => (IconName::Download, theme::blue()),
                    DownloadStatus::Finished => (IconName::Check, theme::green()),
                    DownloadStatus::Failed(_) => (IconName::CircleAlert, theme::red()),
                };
                let folder = entry.folder_for_display(&home);
                let (subtitle, subtitle_color) = match &entry.status {
                    DownloadStatus::InProgress => (
                        match &folder {
                            Some(folder) => format!("Downloading to {folder}\u{2026}"),
                            None => "Downloading\u{2026}".to_owned(),
                        },
                        theme::overlay(),
                    ),
                    DownloadStatus::Finished => (folder.unwrap_or_default(), theme::overlay()),
                    DownloadStatus::Failed(detail) => (format!("Failed: {detail}"), theme::red()),
                };
                let is_finished = entry.status == DownloadStatus::Finished && entry.root.is_some();
                let removable = entry.status != DownloadStatus::InProgress;
                let entry_id = entry.id;
                let row = div()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .child(Icon::new(icon).with_size(px(13.)).text_color(icon_color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(theme::text())
                                    .child(entry.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(subtitle_color)
                                    .child(subtitle),
                            ),
                    )
                    .when(is_finished, |row| {
                        row.child(
                            Button::new(("browser-download-open", entry_id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::ExternalLink)
                                .tooltip("Open")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_download(entry_id, false, cx);
                                })),
                        )
                        .child(
                            Button::new(("browser-download-reveal", entry_id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::FolderOpen)
                                .tooltip("Reveal in Finder")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_download(entry_id, true, cx);
                                })),
                        )
                    })
                    .when(removable, |row| {
                        row.child(
                            Button::new(("browser-download-remove", entry_id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip("Remove")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.download_history.update(cx, |history, cx| {
                                        history.remove(entry_id);
                                        cx.notify();
                                    });
                                })),
                        )
                    });
                list = list.child(row);
            }
            list.into_any_element()
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .child(header)
            .child(body)
            .into_any_element()
    }
}

#[cfg(test)]
impl BrowserView {
    pub(crate) fn downloads_is_open(&self) -> bool {
        self.downloads_open
    }

    pub(crate) fn download_entries(&self, cx: &gpui_kit::App) -> Vec<DownloadEntry> {
        self.download_history.read(cx).entries().to_vec()
    }

    pub(crate) fn open_download_for_test(
        &mut self,
        entry_id: u64,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        self.open_download(entry_id, reveal, cx);
    }

    pub(crate) fn is_picking(&self) -> bool {
        self.picking
    }

    /// The Send bar's agents and chosen agent, if it is open.
    pub(crate) fn pick_bar_agents(&self) -> Option<(Vec<PickAgent>, Option<String>)> {
        self.pick_bar.as_ref().map(|bar| (bar.agents.clone(), bar.target.clone()))
    }

    pub(crate) fn pick_bar_notice(&self) -> Option<String> {
        self.pick_bar.as_ref().and_then(|bar| bar.notice.clone())
    }

    pub(crate) fn pick_note_is_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.pick_bar
            .as_ref()
            .is_some_and(|bar| bar.note.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(crate) fn choose_pick_agent(&mut self, id: &str) {
        if let Some(bar) = &mut self.pick_bar {
            bar.target = Some(id.to_owned());
        }
    }

    pub(crate) fn markdown_ask_state(
        &self,
    ) -> Option<(MarkdownSelection, Vec<PickAgent>, Option<String>)> {
        self.markdown_ask
            .as_ref()
            .map(|bar| (bar.selection.clone(), bar.agents.clone(), bar.target.clone()))
    }

    /// Where a markdown viewer will put its page back to when it is loaded again.
    pub(crate) fn markdown_scroll(&self) -> Option<ScrollAnchor> {
        self.viewer.as_ref().and_then(|viewer| viewer.scroll.clone())
    }

    pub(crate) fn markdown_ask_notice(&self) -> Option<String> {
        self.markdown_ask.as_ref().and_then(|bar| bar.notice.clone())
    }

    pub(crate) fn markdown_question_is_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.markdown_ask
            .as_ref()
            .is_some_and(|bar| bar.question.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(crate) fn focus_markdown_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = &self.markdown_ask {
            bar.question.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub(crate) fn choose_markdown_ask_agent(&mut self, id: &str) {
        if let Some(bar) = &mut self.markdown_ask {
            bar.target = Some(id.to_owned());
        }
    }

    pub(crate) fn trigger_markdown_ask(&mut self, submit: bool, cx: &mut Context<Self>) {
        self.send_markdown_ask(submit, cx);
    }

    pub(crate) fn trigger_markdown_copy(&mut self, cx: &mut Context<Self>) {
        self.copy_markdown_ask(cx);
    }

    pub(crate) fn markdown_ask_is_pinned(&self) -> bool {
        self.markdown_ask.as_ref().is_some_and(|bar| bar.pinned)
    }

    pub(crate) fn markdown_preview_url(&self) -> Option<String> {
        self.markdown_preview_url.borrow().clone()
    }

    pub(crate) fn find_is_open(&self) -> bool {
        self.find.is_some()
    }

    pub(crate) fn zoom(&self) -> f64 {
        self.zoom
    }

    /// The address whose failure is being shown.
    pub(crate) fn failed_address(&self) -> Option<&str> {
        self.failure.as_ref().map(|failure| failure.url.as_str())
    }

    pub(crate) fn address_is_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.address.read(cx).focus_handle(cx).is_focused(window)
    }

    pub(crate) fn set_downloads_dir(&mut self, dir: PathBuf) {
        self.downloads_dir = dir;
    }

    /// How many navigations have begun: what a failure is sent with.
    pub(crate) fn navigation(&self) -> u64 {
        self.navigation.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pane_takes_these_keys_and_no_others() {
        let mut taken: Vec<String> = key_bindings()
            .iter()
            .map(|binding| {
                let keys: Vec<String> = binding
                    .keystrokes()
                    .iter()
                    .map(|key| key.unparse(gpui_kit::OperatingSystem::Mac))
                    .collect();
                keys.join(" ")
            })
            .collect();
        taken.sort();
        // Find, find again, zoom, reload, the address field and picking.
        // Copy, paste, undo, select all and the rest stay the page's.
        assert_eq!(
            taken,
            [
                "cmd-+",
                "cmd--",
                "cmd-0",
                "cmd-=",
                "cmd-f",
                "cmd-g",
                "cmd-l",
                "cmd-r",
                "cmd-shift-e",
                "cmd-shift-g"
            ]
        );
    }

    #[test]
    fn an_unanswered_download_is_given_up() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let heard: Rc<RefCell<Vec<Option<PathBuf>>>> = Rc::default();
        let reply = |heard: &Rc<RefCell<Vec<Option<PathBuf>>>>| {
            let heard = heard.clone();
            DownloadReply::new(move |path| heard.borrow_mut().push(path.map(Path::to_owned)))
        };
        drop(reply(&heard));
        reply(&heard).save_to(Some(Path::new("/d/a.txt")));
        // Each is answered once: the dropped one with nothing.
        assert_eq!(*heard.borrow(), [None, Some(PathBuf::from("/d/a.txt"))]);
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::ffi::{CStr, CString, c_char};
    use std::path::Path;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use block2::Block;
    use block2::RcBlock;
    use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
    use gpui_kit::prelude::*;
    use gpui_kit::{AnyElement, App, Focusable as _, NativeView, Window};
    use objc2::encode::{Encode, Encoding};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, NSObject, Sel};
    use objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, msg_send, sel,
    };
    use tempest_core::browser::pick::{CONTENT_WORLD, MESSAGE_HANDLER, Rect};
    use tempest_core::browser::{
        ContextHit, ContextMenuAction, ContextMenuInput, ContextMenuItem, MAX_BRIDGE_MESSAGE_BYTES,
        PAGE_BRIDGE_SCRIPT, PageScriptMessage, PaneKind, WK_COPY_IMAGE, WK_OPEN_IMAGE_NEW_WINDOW,
        WK_OPEN_LINK, WK_OPEN_LINK_NEW_WINDOW, is_download, page_may_go_to,
        page_may_go_to_confined, plan_context_menu,
    };
    use tempest_core::markdown::{ScrollAnchor, SelectionMessage, is_same_document_url};

    use super::{DownloadReply, PageEvent, PageState};
    use crate::theme;

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    pub(super) struct Page {
        view: NativeView,
        web_view: Retained<AnyObject>,
        /// The web view holds its delegates weakly; this keeps the one
        /// object that is all three of them.
        delegate: Retained<Delegate>,
        /// The content world of Tempest's own scripts (the picker), which
        /// the page's scripts cannot see into. Its message handler is
        /// registered in it alone.
        world: Retained<AnyObject>,
    }

    /// `CGRect`, as WebKit takes it.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    // SAFETY: the layout and encoding of CGRect on a 64-bit Mac: a point
    // and a size, each two doubles.
    unsafe impl Encode for CgRect {
        const ENCODING: Encoding = Encoding::Struct(
            "CGRect",
            &[
                Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
                Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
            ],
        );
    }

    /// A request as WebKit made it for a new window: its address, its
    /// method, the headers that say where it was asked from, and the
    /// body of a form that posts to the window. (WebKit hands the body
    /// over as bytes; one it kept to itself as a stream, as it may a
    /// file being sent, would go without.)
    pub(crate) struct Request(Retained<AnyObject>);

    fn ns_string(text: &str) -> Option<Retained<AnyObject>> {
        let text = CString::new(text).ok()?;
        // SAFETY: `text` is nul-terminated UTF-8 that outlives the call.
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    }

    /// The text of an NSString, or of nil (empty).
    fn text_of(string: *mut AnyObject) -> String {
        if string.is_null() {
            return String::new();
        }
        // SAFETY: `string` is a live NSString; UTF8String is valid until
        // the autorelease pool drains, and is copied here.
        unsafe {
            let utf8: *const c_char = msg_send![string, UTF8String];
            if utf8.is_null() {
                String::new()
            } else {
                CStr::from_ptr(utf8).to_string_lossy().into_owned()
            }
        }
    }

    /// The address of an NSURL, or of nil (empty).
    ///
    /// # Safety
    /// `url` is nil or a live NSURL.
    unsafe fn address_of(url: *mut AnyObject) -> String {
        if url.is_null() {
            return String::new();
        }
        // SAFETY: a property read of a live NSURL.
        let absolute: *mut AnyObject = unsafe { msg_send![url, absoluteString] };
        text_of(absolute)
    }

    /// What a navigation's policy may be: the values of
    /// `WKNavigationActionPolicy` and `WKNavigationResponsePolicy`, which
    /// agree.
    const CANCEL: isize = 0;
    const ALLOW: isize = 1;
    const DOWNLOAD: isize = 2;

    /// Maximum age of a right-click DOM hit accepted when WebKit opens a menu.
    const CONTEXT_HIT_MAX_AGE: Duration = Duration::from_millis(500);

    struct Ivars {
        events: UnboundedSender<PageEvent>,
        /// How many navigations have begun; the pane counts in it too.
        navigations: Rc<Cell<u64>>,
        /// Expected `file://` URL when this pane is a markdown viewer.
        markdown_preview_url: Rc<RefCell<Option<String>>>,
        /// When set, restricts this pane so no `file://` navigation is allowed.
        confined_file_url: Rc<RefCell<Option<String>>>,
        /// The navigation that began last. It is kept, so that no other
        /// can be mistaken for it by being put where it was.
        latest: RefCell<Option<Retained<AnyObject>>>,
        /// Non-owning identity of the owning `WKWebView`, used only for
        /// pointer-equality checks on incoming `WKScriptMessage`s.
        web_view_id: Cell<*const AnyObject>,
        /// Whether this page is a browser tab, a markdown viewer, or an image viewer.
        pane_kind: Cell<PaneKind>,
        /// What the last trusted right-click landed on, with its arrival time.
        last_context: RefCell<Option<(ContextHit, Instant)>>,
        /// Monotonic tag counter for custom `NSMenuItem`s so an item retained
        /// across a later menu customization can never dispatch a newer action.
        next_menu_tag: Cell<isize>,
        /// Actions of the Tempest items currently in the open context menu,
        /// keyed by each `NSMenuItem`'s unique `tag`.
        menu_actions: RefCell<HashMap<isize, ContextMenuAction>>,
    }

    /// A `WKWebView` subclass whose `willOpenMenu:withEvent:` lets our delegate
    /// tailor WebKit's native context menu before it opens.
    fn web_view_class() -> &'static AnyClass {
        static CLASS: std::sync::OnceLock<&'static AnyClass> = std::sync::OnceLock::new();
        CLASS.get_or_init(|| {
            if let Some(existing) = AnyClass::get(c"TempestWebView") {
                return existing;
            }
            let mut builder = ClassBuilder::new(c"TempestWebView", class!(WKWebView))
                .expect("TempestWebView class can be allocated");
            extern "C-unwind" fn will_open_menu(
                this: &AnyObject,
                _cmd: Sel,
                menu: *mut AnyObject,
                event: *mut AnyObject,
            ) {
                // SAFETY: `this` is a live TempestWebView (subclass of WKWebView),
                // `menu` is a live NSMenu, and `event` is a live NSEvent.
                // Any Rust panic is caught here so we never unwind across AppKit.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                    let _: () = msg_send![
                        super(this, class!(WKWebView)),
                        willOpenMenu: menu,
                        withEvent: event
                    ];
                    let delegate: *mut AnyObject = msg_send![this, UIDelegate];
                    if !delegate.is_null() {
                        let responds: Bool = msg_send![
                            delegate,
                            respondsToSelector: sel!(tempestWebView:customizeMenu:withEvent:)
                        ];
                        if responds.as_bool() {
                            let _: () = msg_send![
                                delegate,
                                tempestWebView: this,
                                customizeMenu: menu,
                                withEvent: event
                            ];
                        }
                    }
                }));
            }
            // SAFETY: `willOpenMenu:withEvent:` has signature `void(id, id)` on NSView.
            unsafe {
                builder.add_method(
                    sel!(willOpenMenu:withEvent:),
                    will_open_menu as extern "C-unwind" fn(_, Sel, *mut AnyObject, *mut AnyObject),
                );
            }
            builder.register()
        })
    }

    /// Remove any leading, consecutive, or trailing separator items from an `NSMenu`.
    ///
    /// # Safety
    /// `menu` must be a live `NSMenu` on the main thread.
    unsafe fn clean_menu_separators(menu: *mut AnyObject) {
        unsafe {
            let mut index: isize = 0;
            let mut prev_was_separator = true;
            loop {
                let count: isize = msg_send![menu, numberOfItems];
                if index >= count {
                    break;
                }
                let item: *mut AnyObject = msg_send![menu, itemAtIndex: index];
                let is_sep: Bool =
                    if item.is_null() { Bool::NO } else { msg_send![item, isSeparatorItem] };
                if is_sep.as_bool() && prev_was_separator {
                    let _: () = msg_send![menu, removeItemAtIndex: index];
                    continue;
                }
                prev_was_separator = is_sep.as_bool();
                index += 1;
            }
            loop {
                let count: isize = msg_send![menu, numberOfItems];
                if count <= 0 {
                    break;
                }
                let last: *mut AnyObject = msg_send![menu, itemAtIndex: count - 1];
                let is_sep: Bool =
                    if last.is_null() { Bool::NO } else { msg_send![last, isSeparatorItem] };
                if is_sep.as_bool() {
                    let _: () = msg_send![menu, removeItemAtIndex: count - 1];
                } else {
                    break;
                }
            }
        }
    }

    define_class!(
        // The web view's navigation delegate, its UI delegate, and the
        // delegate of each download it starts. WebKit asks an object what
        // it responds to rather than what it conforms to, so the methods
        // are enough without the protocols' declarations.
        //
        // SAFETY: NSObject has no subclassing requirements, and `Delegate`
        // does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TempestBrowserDelegate"]
        #[ivars = Ivars]
        struct Delegate;

        impl Delegate {
            /// A navigation failed before its page began to arrive: no
            /// such host, a refused connection, no network.
            #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
            fn failed(
                &self,
                _: *mut AnyObject,
                navigation: *mut AnyObject,
                error: *mut AnyObject,
            ) {
                // A navigation that another took the place of has nothing
                // to say about what the pane is showing.
                if error.is_null() || !self.is_latest(navigation) {
                    return;
                }
                // SAFETY: `error` is a live NSError, whose `userInfo` is a
                // dictionary that may hold the failing address as a string.
                let event = unsafe {
                    let domain: *mut AnyObject = msg_send![error, domain];
                    let code: isize = msg_send![error, code];
                    let detail: *mut AnyObject = msg_send![error, localizedDescription];
                    let info: *mut AnyObject = msg_send![error, userInfo];
                    let url: *mut AnyObject = match ns_string("NSErrorFailingURLStringKey") {
                        Some(key) if !info.is_null() => msg_send![info, objectForKey: &*key],
                        _ => std::ptr::null_mut(),
                    };
                    PageEvent::Failed {
                        url: text_of(url),
                        domain: text_of(domain),
                        code: code as i64,
                        detail: text_of(detail),
                        navigation: self.ivars().navigations.get(),
                    }
                };
                self.tell(event);
            }

            /// A navigation of the whole page began, whoever asked for it.
            #[unsafe(method(webView:didStartProvisionalNavigation:))]
            fn started(&self, _: *mut AnyObject, navigation: *mut AnyObject) {
                self.began(navigation);
            }

            #[unsafe(method(webView:didCommitNavigation:))]
            fn committed(&self, _: *mut AnyObject, _: *mut AnyObject) {
                if let Ok(mut context) = self.ivars().last_context.try_borrow_mut() {
                    context.take();
                }
                self.tell(PageEvent::Committed);
            }

            #[unsafe(method(webView:didFinishNavigation:))]
            fn finished(&self, web_view: *mut AnyObject, navigation: *mut AnyObject) {
                if !self.is_latest(navigation) {
                    return;
                }
                // SAFETY: `web_view` is a live WKWebView; `URL` may be nil.
                let url = unsafe {
                    let current: *mut AnyObject =
                        if web_view.is_null() { web_view } else { msg_send![web_view, URL] };
                    address_of(current)
                };
                self.tell(PageEvent::Finished {
                    url,
                    navigation: self.ivars().navigations.get(),
                });
            }

            /// Whether the page may go where it is about to: to pages, not
            /// to other programs; and a link marked as a download is one.
            /// A markdown viewer stays on its own preview file and hands
            /// external links out to open in a browser tab instead.
            #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
            fn decide_action(
                &self,
                _: *mut AnyObject,
                action: *mut AnyObject,
                decide: &Block<dyn Fn(isize)>,
            ) {
                // SAFETY: `action` is a live WKNavigationAction;
                // `shouldPerformDownload` is asked for only where it exists.
                let (policy, open_link) = unsafe {
                    let request: *mut AnyObject = msg_send![action, request];
                    let url: *mut AnyObject =
                        if request.is_null() { request } else { msg_send![request, URL] };
                    let address = address_of(url);
                    let target_frame: *mut AnyObject = msg_send![action, targetFrame];
                    let main_frame = target_frame.is_null() || {
                        let main: Bool = msg_send![target_frame, isMainFrame];
                        main.as_bool()
                    };
                    if main_frame
                        && let Some(expected) = self.ivars().markdown_preview_url.borrow().as_deref()
                        && !is_same_document_url(&address, expected)
                    {
                        let external = (!address.is_empty() && page_may_go_to(&address))
                            .then_some(address);
                        (CANCEL, external)
                    } else {
                        let knows: Bool =
                            msg_send![action, respondsToSelector: sel!(shouldPerformDownload)];
                        let download: Bool = if knows.as_bool() {
                            msg_send![action, shouldPerformDownload]
                        } else {
                            Bool::NO
                        };
                        let confined = self.ivars().confined_file_url.borrow();
                        let policy = if !address.is_empty()
                            && !page_may_go_to_confined(&address, confined.as_deref())
                        {
                            CANCEL
                        } else if download.as_bool() {
                            DOWNLOAD
                        } else {
                            ALLOW
                        };
                        (policy, None)
                    }
                };
                if let Some(url) = open_link {
                    self.tell(PageEvent::OpenLink(url));
                }
                decide.call((policy,));
            }

            /// Whether what came back is shown or saved.
            #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
            fn decide_response(
                &self,
                _: *mut AnyObject,
                response: *mut AnyObject,
                decide: &Block<dyn Fn(isize)>,
            ) {
                // SAFETY: `response` is a live WKNavigationResponse; only an
                // HTTP response is asked for a header.
                let download = unsafe {
                    let can_show: Bool = msg_send![response, canShowMIMEType];
                    let main_frame: Bool = msg_send![response, isForMainFrame];
                    let answer: *mut AnyObject = msg_send![response, response];
                    let http: Bool = if answer.is_null() {
                        Bool::NO
                    } else {
                        msg_send![answer, isKindOfClass: class!(NSHTTPURLResponse)]
                    };
                    let disposition = match ns_string("Content-Disposition") {
                        Some(name) if http.as_bool() => {
                            let value: *mut AnyObject =
                                msg_send![answer, valueForHTTPHeaderField: &*name];
                            (!value.is_null()).then(|| text_of(value))
                        }
                        _ => None,
                    };
                    is_download(can_show.as_bool(), main_frame.as_bool(), disposition.as_deref())
                };
                decide.call((if download { DOWNLOAD } else { ALLOW },));
            }

            #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
            fn action_became_download(
                &self,
                _: *mut AnyObject,
                _: *mut AnyObject,
                download: *mut AnyObject,
            ) {
                self.follow(download);
            }

            #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
            fn response_became_download(
                &self,
                _: *mut AnyObject,
                _: *mut AnyObject,
                download: *mut AnyObject,
            ) {
                self.follow(download);
            }

            /// A link (`target="_blank"`) or a script (`window.open`) asked
            /// for a new window. There is none to give: no web view is
            /// returned, and the pane is told where the window would have
            /// gone.
            #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
            fn create_web_view(
                &self,
                _: *mut AnyObject,
                _: *mut AnyObject,
                action: *mut AnyObject,
                _: *mut AnyObject,
            ) -> *mut AnyObject {
                // SAFETY: `action` is a live WKNavigationAction, whose
                // request is kept for as long as the event; its source
                // frame is the one that asked.
                let (url, from, request) = unsafe {
                    let request: *mut AnyObject = msg_send![action, request];
                    let url: *mut AnyObject =
                        if request.is_null() { request } else { msg_send![request, URL] };
                    let frame: *mut AnyObject = msg_send![action, sourceFrame];
                    let asked: *mut AnyObject =
                        if frame.is_null() { frame } else { msg_send![frame, request] };
                    let from: *mut AnyObject =
                        if asked.is_null() { asked } else { msg_send![asked, URL] };
                    (address_of(url), address_of(from), Retained::retain(request).map(Request))
                };
                if !url.is_empty() {
                    self.tell(PageEvent::NewWindow { url, from, request });
                }
                std::ptr::null_mut()
            }

            /// A download asks where it is saved. The pane answers later,
            /// once it has looked at the downloads folder off this thread.
            #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
            fn decide_destination(
                &self,
                download: *mut AnyObject,
                _: *mut AnyObject,
                suggested: *mut AnyObject,
                answer: &Block<dyn Fn(*mut AnyObject)>,
            ) {
                let answer = answer.copy();
                let reply = DownloadReply::new(move |path: Option<&Path>| {
                    let url: *mut AnyObject =
                        match path.and_then(|path| ns_string(&path.to_string_lossy())) {
                            // SAFETY: a class method given a live NSString.
                            Some(text) => unsafe {
                                msg_send![class!(NSURL), fileURLWithPath: &*text]
                            },
                            // No destination: the download is given up.
                            None => std::ptr::null_mut(),
                        };
                    answer.call((url,));
                });
                self.tell(PageEvent::DownloadAsked {
                    id: download as usize,
                    suggested: text_of(suggested),
                    reply,
                });
            }

            #[unsafe(method(downloadDidFinish:))]
            fn download_finished(&self, download: *mut AnyObject) {
                self.tell(PageEvent::DownloadFinished(download as usize));
            }

            /// Scripts in the pane's own content world post JSON here: picks,
            /// markdown selection updates, trusted plain Escape for closing
            /// the find bar, and trusted right-click hit info. Page scripts
            /// cannot reach this handler.
            #[unsafe(method(userContentController:didReceiveScriptMessage:))]
            fn script_message(&self, _: *mut AnyObject, message: *mut AnyObject) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if message.is_null() {
                        return;
                    }
                    // SAFETY: `message` is a live WKScriptMessage; verify its
                    // originating web view, bound the NSString length before
                    // copying, and read WebKit's own frame provenance.
                    let (text, is_main_frame, frame_url) = unsafe {
                        let expected = self.ivars().web_view_id.get();
                        let sender_view: *mut AnyObject = msg_send![message, webView];
                        if expected.is_null() || !std::ptr::eq(sender_view.cast_const(), expected) {
                            return;
                        }
                        let body: *mut AnyObject = msg_send![message, body];
                        let string: Bool = if body.is_null() {
                            Bool::NO
                        } else {
                            msg_send![body, isKindOfClass: class!(NSString)]
                        };
                        if !string.as_bool() {
                            return;
                        }
                        let utf16_len: usize = msg_send![body, length];
                        if utf16_len > MAX_BRIDGE_MESSAGE_BYTES {
                            return;
                        }
                        let frame_info: *mut AnyObject = msg_send![message, frameInfo];
                        let (is_main_frame, frame_url) = if frame_info.is_null() {
                            (false, String::new())
                        } else {
                            let main: Bool = msg_send![frame_info, isMainFrame];
                            let request: *mut AnyObject = msg_send![frame_info, request];
                            let url: *mut AnyObject = if request.is_null() {
                                std::ptr::null_mut()
                            } else {
                                msg_send![request, URL]
                            };
                            (main.as_bool(), address_of(url))
                        };
                        (text_of(body), is_main_frame, frame_url)
                    };
                    match PageScriptMessage::parse(&text) {
                        Some(PageScriptMessage::Pick(pick)) => self.tell(PageEvent::Picked(pick)),
                        Some(PageScriptMessage::Escape) => self.tell(PageEvent::Escape),
                        Some(PageScriptMessage::Context(mut hit)) => {
                            hit.frame_url = frame_url;
                            if let Ok(mut slot) = self.ivars().last_context.try_borrow_mut() {
                                *slot = Some((hit, Instant::now()));
                            }
                        }
                        None => {
                            if let Some(selection) = SelectionMessage::parse(&text) {
                                self.tell(PageEvent::MarkdownSelection {
                                    message: selection,
                                    url: frame_url,
                                    is_main_frame,
                                });
                            } else if let Some(anchor) = ScrollAnchor::parse(&text) {
                                self.tell(PageEvent::MarkdownScroll {
                                    anchor,
                                    url: frame_url,
                                    is_main_frame,
                                });
                            }
                        }
                    }
                }));
            }

            /// Called from `TempestWebView`'s `willOpenMenu:withEvent:` to
            /// tailor WebKit's native context menu before it opens.
            #[unsafe(method(tempestWebView:customizeMenu:withEvent:))]
            fn customize_menu(
                &self,
                web_view: *mut AnyObject,
                menu: *mut AnyObject,
                _: *mut AnyObject,
            ) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if web_view.is_null() || menu.is_null() {
                        return;
                    }
                    // SAFETY: `web_view` is a live WKWebView and `menu` is a live
                    // NSMenu on the main thread.
                    unsafe {
                        let count: isize = msg_send![menu, numberOfItems];
                        let mut ids = Vec::with_capacity(count.max(0) as usize);
                        for index in 0..count {
                            let item: *mut AnyObject = msg_send![menu, itemAtIndex: index];
                            let id: *mut AnyObject = if item.is_null() {
                                std::ptr::null_mut()
                            } else {
                                msg_send![item, identifier]
                            };
                            ids.push(text_of(id));
                        }
                        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                        let url_obj: *mut AnyObject = msg_send![web_view, URL];
                        let page_url = address_of(url_obj);
                        let hit = self
                            .ivars()
                            .last_context
                            .try_borrow_mut()
                            .ok()
                            .and_then(|mut slot| slot.take())
                            .filter(|(_, at)| at.elapsed() <= CONTEXT_HIT_MAX_AGE)
                            .map(|(hit, _)| hit)
                            .unwrap_or_default();
                        let plan = plan_context_menu(&ContextMenuInput {
                            kind: self.ivars().pane_kind.get(),
                            page_url: &page_url,
                            webkit_identifiers: &id_refs,
                            hit: &hit,
                        });

                        if let Ok(mut actions) = self.ivars().menu_actions.try_borrow_mut() {
                            actions.clear();
                        }

                        if !plan.link_items.is_empty() {
                            let anchor = ids
                                .iter()
                                .position(|id| id == WK_OPEN_LINK_NEW_WINDOW)
                                .or_else(|| {
                                    ids.iter().position(|id| id == WK_OPEN_LINK).map(|i| i + 1)
                                })
                                .unwrap_or(0);
                            for (offset, item) in plan.link_items.into_iter().enumerate() {
                                if let Some(menu_item) = self.make_menu_item(item) {
                                    let at = (anchor + offset) as isize;
                                    let _: () =
                                        msg_send![menu, insertItem: &*menu_item, atIndex: at];
                                }
                            }
                        }

                        if !plan.image_items.is_empty() {
                            let cur_count: isize = msg_send![menu, numberOfItems];
                            let mut anchor = 0isize;
                            for index in 0..cur_count {
                                let item: *mut AnyObject = msg_send![menu, itemAtIndex: index];
                                let id: *mut AnyObject = msg_send![item, identifier];
                                let text = text_of(id);
                                if text == WK_OPEN_IMAGE_NEW_WINDOW || text == WK_COPY_IMAGE {
                                    anchor = index;
                                    break;
                                }
                            }
                            for (offset, item) in plan.image_items.into_iter().enumerate() {
                                if let Some(menu_item) = self.make_menu_item(item) {
                                    let at = anchor + offset as isize;
                                    let _: () =
                                        msg_send![menu, insertItem: &*menu_item, atIndex: at];
                                }
                            }
                        }

                        // Remove WebKit items that do not apply (walk backwards so
                        // earlier indices stay valid).
                        let cur_count: isize = msg_send![menu, numberOfItems];
                        for index in (0..cur_count).rev() {
                            let item: *mut AnyObject = msg_send![menu, itemAtIndex: index];
                            if item.is_null() {
                                continue;
                            }
                            let id: *mut AnyObject = msg_send![item, identifier];
                            let text = text_of(id);
                            if plan.remove_identifiers.iter().any(|remove| *remove == text) {
                                let _: () = msg_send![menu, removeItemAtIndex: index];
                            }
                        }

                        if !plan.tail_items.is_empty() {
                            let cur_count: isize = msg_send![menu, numberOfItems];
                            if cur_count > 0 {
                                let sep: *mut AnyObject =
                                    msg_send![class!(NSMenuItem), separatorItem];
                                let _: () = msg_send![menu, addItem: sep];
                            }
                            for item in plan.tail_items {
                                if let Some(menu_item) = self.make_menu_item(item) {
                                    let _: () = msg_send![menu, addItem: &*menu_item];
                                }
                            }
                        }

                        clean_menu_separators(menu);
                    }
                }));
            }

            /// Invoked when the user picks one of Tempest's items from the
            /// web view's context menu.
            #[unsafe(method(tempestContextAction:))]
            fn context_action(&self, sender: *mut AnyObject) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if sender.is_null() {
                        return;
                    }
                    // SAFETY: `sender` is a live NSMenuItem whose tag keys `menu_actions`.
                    let tag: isize = unsafe { msg_send![sender, tag] };
                    let action = self
                        .ivars()
                        .menu_actions
                        .try_borrow()
                        .ok()
                        .and_then(|actions| actions.get(&tag).cloned());
                    if let Some(action) = action {
                        self.tell(PageEvent::ContextAction(action));
                    }
                }));
            }

            #[unsafe(method(download:didFailWithError:resumeData:))]
            fn download_failed(
                &self,
                download: *mut AnyObject,
                error: *mut AnyObject,
                _: *mut AnyObject,
            ) {
                let detail: *mut AnyObject = if error.is_null() {
                    error
                } else {
                    // SAFETY: `error` is a live NSError.
                    unsafe { msg_send![error, localizedDescription] }
                };
                self.tell(PageEvent::DownloadFailed {
                    id: download as usize,
                    detail: text_of(detail),
                });
            }
        }
    );

    impl Delegate {
        fn new(
            events: UnboundedSender<PageEvent>,
            navigations: Rc<Cell<u64>>,
            markdown_preview_url: Rc<RefCell<Option<String>>>,
            confined_file_url: Rc<RefCell<Option<String>>>,
            main: MainThreadMarker,
        ) -> Retained<Self> {
            let latest = RefCell::new(None);
            let this = Self::alloc(main).set_ivars(Ivars {
                events,
                navigations,
                markdown_preview_url,
                confined_file_url,
                latest,
                web_view_id: Cell::new(std::ptr::null()),
                pane_kind: Cell::new(PaneKind::Browser),
                last_context: RefCell::new(None),
                next_menu_tag: Cell::new(1),
                menu_actions: RefCell::new(HashMap::new()),
            });
            // SAFETY: NSObject's `init`, on the object just allocated.
            unsafe { msg_send![super(this), init] }
        }

        fn make_menu_item(&self, item: ContextMenuItem) -> Option<Retained<AnyObject>> {
            let title = ns_string(item.title)?;
            let key = ns_string("")?;
            let tag = {
                let mut actions = self.ivars().menu_actions.try_borrow_mut().ok()?;
                let tag = self.ivars().next_menu_tag.get();
                self.ivars().next_menu_tag.set(tag.wrapping_add(1).max(1));
                actions.insert(tag, item.action);
                tag
            };
            // SAFETY: AppKit `NSMenuItem` creation on the main thread; `self`
            // outlives the web view and its menu.
            unsafe {
                let alloc: Allocated<AnyObject> = msg_send![class!(NSMenuItem), alloc];
                let menu_item: Retained<AnyObject> = msg_send![
                    alloc,
                    initWithTitle: &*title,
                    action: sel!(tempestContextAction:),
                    keyEquivalent: &*key
                ];
                let _: () = msg_send![&*menu_item, setTarget: self];
                let _: () = msg_send![&*menu_item, setTag: tag];
                Some(menu_item)
            }
        }

        /// Pass an event to the pane. One that cannot be delivered (the
        /// pane has gone) is dropped, which answers what it had to answer.
        fn tell(&self, event: PageEvent) {
            let _ = self.ivars().events.unbounded_send(event);
        }

        /// Whether a navigation is the one that began last. One that is
        /// not known (nil) is taken to be.
        fn is_latest(&self, navigation: *mut AnyObject) -> bool {
            let latest = self.ivars().latest.borrow();
            match &*latest {
                Some(latest) if !navigation.is_null() => {
                    std::ptr::eq(Retained::as_ptr(latest), navigation)
                }
                _ => true,
            }
        }

        /// A navigation began: WebKit said so, or returned it from what
        /// started it (which is sooner). It is counted once.
        fn began(&self, navigation: *mut AnyObject) {
            if navigation.is_null() {
                return;
            }
            let mut latest = self.ivars().latest.borrow_mut();
            let known =
                |latest: &Retained<AnyObject>| std::ptr::eq(Retained::as_ptr(latest), navigation);
            if latest.as_ref().is_some_and(known) {
                return;
            }
            // SAFETY: `navigation` is a live WKNavigation.
            *latest = unsafe { Retained::retain(navigation) };
            let navigations = &self.ivars().navigations;
            navigations.set(navigations.get() + 1);
        }

        /// Hear how a download that has just begun goes on.
        fn follow(&self, download: *mut AnyObject) {
            if download.is_null() {
                return;
            }
            // SAFETY: `download` is a live WKDownload, which holds its
            // delegate weakly; the page keeps this object.
            let _: () = unsafe { msg_send![download, setDelegate: self] };
        }
    }

    impl Page {
        /// The page and what it will tell of; `None` where GPUI cannot
        /// composite a native view.
        pub fn new(
            navigations: Rc<Cell<u64>>,
            markdown_preview_url: Rc<RefCell<Option<String>>>,
            confined_file_url: Rc<RefCell<Option<String>>>,
            window: &mut Window,
            cx: &mut App,
        ) -> Option<(Self, UnboundedReceiver<PageEvent>)> {
            let main = MainThreadMarker::new()?;
            let (events, heard) = unbounded();
            let delegate =
                Delegate::new(events, navigations, markdown_preview_url, confined_file_url, main);
            let world_name = ns_string(CONTENT_WORLD)?;
            let handler_name = ns_string(MESSAGE_HANDLER)?;
            // SAFETY: WebKit classes from the linked framework, made on the
            // main thread. The content world is a shared object WebKit
            // keeps by name; it is retained here. The user content
            // controller retains its handler, which holds nothing of the
            // web view, so nothing is kept alive in a cycle.
            let (web_view, world): (Retained<AnyObject>, Retained<AnyObject>) = unsafe {
                let configuration: Retained<AnyObject> =
                    msg_send![class!(WKWebViewConfiguration), new];
                let world: *mut AnyObject =
                    msg_send![class!(WKContentWorld), worldWithName: &*world_name];
                let world = Retained::retain(world)?;
                let content: *mut AnyObject = msg_send![&*configuration, userContentController];
                let _: () = msg_send![
                    content,
                    addScriptMessageHandler: &*delegate,
                    contentWorld: &*world,
                    name: &*handler_name
                ];
                if let Some(source) = ns_string(PAGE_BRIDGE_SCRIPT) {
                    let script_alloc: Allocated<AnyObject> = msg_send![class!(WKUserScript), alloc];
                    // 0 = WKUserScriptInjectionTimeAtDocumentStart.
                    let script: Retained<AnyObject> = msg_send![
                        script_alloc,
                        initWithSource: &*source,
                        injectionTime: 0isize,
                        forMainFrameOnly: Bool::NO,
                        inContentWorld: &*world
                    ];
                    let _: () = msg_send![content, addUserScript: &*script];
                }
                let allocated: Allocated<AnyObject> = msg_send![web_view_class(), alloc];
                let zero = CgRect { x: 0., y: 0., width: 0., height: 0. };
                let web_view: Retained<AnyObject> =
                    msg_send![allocated, initWithFrame: zero, configuration: &*configuration];
                (web_view, world)
            };
            // SAFETY: the pointer is to a live NSView, retained by `web_view`
            // for as long as the `NativeView` made from it.
            let view =
                unsafe { NativeView::new(NonNull::from(&*web_view).cast(), window, cx).ok()? };
            view.set_background(theme::base(), cx);
            // The pane's own keys never reach the page, so that no page
            // can keep them; see `key_bindings`.
            view.reserve_action::<super::FindInPage>();
            view.reserve_action::<super::FindNext>();
            view.reserve_action::<super::FindPrevious>();
            view.reserve_action::<super::ZoomIn>();
            view.reserve_action::<super::ZoomOut>();
            view.reserve_action::<super::ActualSize>();
            view.reserve_action::<super::Reload>();
            view.reserve_action::<super::FocusAddress>();
            view.reserve_action::<super::TogglePick>();
            delegate.ivars().web_view_id.set(Retained::as_ptr(&web_view));
            // SAFETY: WebKit calls on the main thread, on the view just
            // made. Both delegates are held weakly; `Page` keeps the
            // object. Two fingers swiped sideways go back and forward, as
            // in Safari.
            unsafe {
                let _: () = msg_send![&*web_view, setNavigationDelegate: &*delegate];
                let _: () = msg_send![&*web_view, setUIDelegate: &*delegate];
                let _: () =
                    msg_send![&*web_view, setAllowsBackForwardNavigationGestures: Bool::YES];
            }
            Some((Self { view, web_view, delegate, world }, heard))
        }

        pub fn element(&self) -> AnyElement {
            self.view.clone().into_any_element()
        }

        pub fn set_pane_kind(&self, kind: PaneKind) {
            self.delegate.ivars().pane_kind.set(kind);
        }

        /// Give the page the keyboard.
        pub fn focus(&self, window: &mut Window, cx: &mut App) {
            self.view.focus_handle(cx).focus(window, cx);
        }

        pub fn load(&self, url: &str) {
            let Some(text) = ns_string(url) else {
                return;
            };
            // SAFETY: plain WebKit calls on the main thread. `URLWithString:`
            // returns nil for text that is not an address, which is checked.
            unsafe {
                let address: *mut AnyObject = msg_send![class!(NSURL), URLWithString: &*text];
                if address.is_null() {
                    return;
                }
                let request: *mut AnyObject =
                    msg_send![class!(NSURLRequest), requestWithURL: address];
                let navigation: *mut AnyObject = msg_send![&*self.web_view, loadRequest: request];
                self.delegate.began(navigation);
            }
        }

        /// Go where a request WebKit made would have gone.
        pub fn load_request(&self, request: &Request) {
            // SAFETY: a WebKit call on the main thread, given a live
            // NSURLRequest.
            let navigation: *mut AnyObject =
                unsafe { msg_send![&*self.web_view, loadRequest: &*request.0] };
            self.delegate.began(navigation);
        }

        /// Show a page made here as though it had come from `url`, so the
        /// page is still where it was going.
        pub fn show_html(&self, html: &str, url: &str) {
            let (Some(html), Some(url)) = (ns_string(html), ns_string(url)) else {
                return;
            };
            // SAFETY: WebKit calls on the main thread; a nil base address
            // is allowed.
            unsafe {
                let base: *mut AnyObject = msg_send![class!(NSURL), URLWithString: &*url];
                let navigation: *mut AnyObject =
                    msg_send![&*self.web_view, loadHTMLString: &*html, baseURL: base];
                self.delegate.began(navigation);
            }
        }

        /// Show HTML under an opaque origin (`baseURL: nil`) so the document
        /// receives no `file://` origin privileges or local file access.
        pub fn show_html_opaque(&self, html: &str) {
            let Some(html) = ns_string(html) else {
                return;
            };
            // SAFETY: WebKit call on the main thread with a nil base URL.
            unsafe {
                let base: *mut AnyObject = std::ptr::null_mut();
                let navigation: *mut AnyObject =
                    msg_send![&*self.web_view, loadHTMLString: &*html, baseURL: base];
                self.delegate.began(navigation);
            }
        }

        pub fn go_back(&self) {
            // SAFETY: a WebKit call on the main thread; it does nothing when
            // there is nowhere to go.
            let navigation: *mut AnyObject = unsafe { msg_send![&*self.web_view, goBack] };
            self.delegate.began(navigation);
        }

        pub fn go_forward(&self) {
            // SAFETY: as `go_back`.
            let navigation: *mut AnyObject = unsafe { msg_send![&*self.web_view, goForward] };
            self.delegate.began(navigation);
        }

        pub fn reload(&self) {
            // SAFETY: as `go_back`.
            let navigation: *mut AnyObject = unsafe { msg_send![&*self.web_view, reload] };
            self.delegate.began(navigation);
        }

        pub fn stop(&self) {
            // SAFETY: as `go_back`.
            let _: () = unsafe { msg_send![&*self.web_view, stopLoading] };
        }

        /// Show the page larger or smaller: 1 is its own size.
        pub fn set_zoom(&self, zoom: f64) {
            // SAFETY: a WebKit property set on the main thread.
            let _: () = unsafe { msg_send![&*self.web_view, setPageZoom: zoom] };
        }

        /// Run a script in the page, wanting nothing back.
        pub fn run_script(&self, script: &str) {
            let Some(text) = ns_string(script) else {
                return;
            };
            // SAFETY: a WebKit call on the main thread; a nil completion
            // handler is allowed and means the result is not wanted.
            unsafe {
                let none: *const AnyObject = std::ptr::null();
                let _: () =
                    msg_send![&*self.web_view, evaluateJavaScript: &*text, completionHandler: none];
            }
        }

        /// Run a script in the pane's own content world, wanting nothing
        /// back: the page's scripts do not see it, nor it them.
        pub fn run_tempest_script(&self, script: &str) {
            let Some(text) = ns_string(script) else {
                return;
            };
            // SAFETY: a WebKit call on the main thread (macOS 11 and
            // later); a nil frame is the main frame, and a nil completion
            // handler means the result is not wanted.
            unsafe {
                let none: *const AnyObject = std::ptr::null();
                let _: () = msg_send![
                    &*self.web_view,
                    evaluateJavaScript: &*text,
                    inFrame: none,
                    inContentWorld: &*self.world,
                    completionHandler: none
                ];
            }
        }

        /// A picture of part of the page, `rect` in the view's points, as
        /// TIFF data; `None` if WebKit could not take one. `done` is
        /// called once, later, on the main thread.
        pub fn snapshot(&self, rect: Rect, done: impl FnOnce(Option<Vec<u8>>) + 'static) {
            let done = RefCell::new(Some(done));
            let block = RcBlock::new(move |image: *mut AnyObject, _error: *mut AnyObject| {
                let Some(done) = done.borrow_mut().take() else {
                    return;
                };
                if image.is_null() {
                    return done(None);
                }
                // SAFETY: `image` is a live NSImage; the TIFF data's bytes
                // are copied out before it can go.
                let tiff = unsafe {
                    let data: *mut AnyObject = msg_send![image, TIFFRepresentation];
                    if data.is_null() {
                        None
                    } else {
                        let length: usize = msg_send![data, length];
                        let bytes: *const u8 = msg_send![data, bytes];
                        (!bytes.is_null())
                            .then(|| std::slice::from_raw_parts(bytes, length).to_vec())
                    }
                };
                done(tiff);
            });
            let area = CgRect { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
            // SAFETY: WebKit calls on the main thread; WebKit copies the
            // block and calls it once.
            unsafe {
                let configuration: Retained<AnyObject> =
                    msg_send![class!(WKSnapshotConfiguration), new];
                let _: () = msg_send![&*configuration, setRect: area];
                let _: () = msg_send![
                    &*self.web_view,
                    takeSnapshotWithConfiguration: &*configuration,
                    completionHandler: &*block
                ];
            }
        }

        pub fn state(&self) -> PageState {
            // SAFETY: property reads on the main thread; `URL` and `title`
            // may be nil, which `text_of` and `address_of` take as empty.
            unsafe {
                let address: *mut AnyObject = msg_send![&*self.web_view, URL];
                let title: *mut AnyObject = msg_send![&*self.web_view, title];
                let loading: Bool = msg_send![&*self.web_view, isLoading];
                let back: Bool = msg_send![&*self.web_view, canGoBack];
                let forward: Bool = msg_send![&*self.web_view, canGoForward];
                PageState {
                    url: address_of(address),
                    title: text_of(title),
                    loading: loading.as_bool(),
                    can_go_back: back.as_bool(),
                    can_go_forward: forward.as_bool(),
                }
            }
        }
    }

    impl Drop for Page {
        /// The handler goes with the page, so that nothing the page posts
        /// after this reaches a pane that has gone.
        fn drop(&mut self) {
            self.delegate.ivars().web_view_id.set(std::ptr::null());
            if let Ok(mut actions) = self.delegate.ivars().menu_actions.try_borrow_mut() {
                actions.clear();
            }
            let Some(name) = ns_string(MESSAGE_HANDLER) else {
                return;
            };
            // SAFETY: WebKit calls on the main thread, on the page's own
            // configuration.
            unsafe {
                let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                if configuration.is_null() {
                    return;
                }
                let content: *mut AnyObject = msg_send![configuration, userContentController];
                let _: () = msg_send![
                    content,
                    removeScriptMessageHandlerForName: &*name,
                    contentWorld: &*self.world
                ];
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod native {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use futures::channel::mpsc::UnboundedReceiver;
    use gpui_kit::{AnyElement, App, IntoElement, Window};

    use super::{PageEvent, PageState};

    pub(super) struct Page;

    /// There are no requests where there are no pages.
    pub(crate) struct Request;

    impl Page {
        pub fn new(
            _: Rc<Cell<u64>>,
            _: Rc<RefCell<Option<String>>>,
            _: Rc<RefCell<Option<String>>>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<(Self, UnboundedReceiver<PageEvent>)> {
            None
        }
        pub fn load_request(&self, _: &Request) {}
        pub fn element(&self) -> AnyElement {
            gpui_kit::div().into_any_element()
        }
        pub fn set_pane_kind(&self, _: tempest_core::browser::PaneKind) {}
        pub fn focus(&self, _: &mut Window, _: &mut App) {}
        pub fn load(&self, _: &str) {}
        pub fn show_html(&self, _: &str, _: &str) {}
        pub fn show_html_opaque(&self, _: &str) {}
        pub fn go_back(&self) {}
        pub fn go_forward(&self) {}
        pub fn reload(&self) {}
        pub fn stop(&self) {}
        pub fn set_zoom(&self, _: f64) {}
        pub fn run_script(&self, _: &str) {}
        pub fn run_tempest_script(&self, _: &str) {}
        pub fn snapshot(
            &self,
            _: tempest_core::browser::pick::Rect,
            done: impl FnOnce(Option<Vec<u8>>) + 'static,
        ) {
            done(None)
        }
        pub fn state(&self) -> PageState {
            PageState::default()
        }
    }
}
