//! The browser pane: a web page in a tab, with a toolbar to move about.
//!
//! The page is a WKWebView composited into the pane by GPUI's
//! `NativeView`, which hides it whenever it is not painted (so a tab that
//! is not in front keeps its page and its state) and draws GPUI popups
//! above it. macOS only for now.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use futures::StreamExt as _;
use futures::channel::oneshot;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Entity, EventEmitter, Focusable, Hsla, KeyBinding, KeyDownEvent, Subscription, Window,
    actions, div, px, rgb,
};
#[cfg(target_os = "macos")]
use tempest_core::browser::console::MAX_MESSAGES_PER_SECOND;
use tempest_core::browser::console::{ConsoleBuffer, ConsoleFilter, ConsoleLevel};
use tempest_core::browser::control::{ControlState, worktree_store_uuid};
use tempest_core::browser::pick::{
    Attachments, PICKER_SCRIPT, Pick, PickMessage, Rect, STOP_PICKER_SCRIPT, expired_captures,
    format_pick, is_capture_file,
};
use tempest_core::browser::policy::{
    AllowedLoopbackEndpoint, Origin, check_agent_origin_with_loopback_scope, check_eval_allowed,
};
use tempest_core::browser::protocol::{
    ActionResponse, BrowserError, CaptureRect, ConsoleResponse, DEFAULT_HANDOFF_TIMEOUT_SECS,
    DEFAULT_WAIT_TIMEOUT_MS, EvalResponse, HandoffOutcome, MAX_HANDOFF_TIMEOUT_SECS,
    MAX_WAIT_TIMEOUT_MS, NavigateResponse, NavigateTarget, RequestUserResponse, ScreenshotResponse,
    SnapshotResponse, WaitResponse, base64_encode,
};
use tempest_core::browser::snapshot::{
    MAX_EVAL_RESULT_BYTES, RawDomSnapshot, clamp_snapshot_tree, is_valid_ref, quote_untrusted_error,
};
use tempest_core::browser::{
    ContextMenuAction, DownloadEntry, DownloadHistory, DownloadPlace, DownloadPlaces,
    DownloadStatus, PaneKind, classify_failure, failure_page, opens_in_pane_confined,
    page_may_go_to_confined, path_for_display,
};
use tempest_core::config::{BrowserAutomationConfig, McpToolConfig, write_atomic_private_under};
use tempest_core::markdown::{
    CLEAR_MARKDOWN_SELECTION_SCRIPT, MARKDOWN_SCROLL_SCRIPT, MARKDOWN_SELECTION_SCRIPT,
    MarkdownSelection, ScrollAnchor, SelectionMessage, format_selection_prompt,
    is_same_document_url, restore_scroll_script, selection_summary,
};
use tempest_core::port_forward::{
    ForwardState, local_base_url, parse_loopback_url, rewrite_to_logical_remote_url,
};
use tempest_core::url_utils::{host_of, is_navigable, resolve_omnibox_input};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Icon, Selectable, Sizable};
use tempest_core::bookmarks::{Bookmark, Bookmarks, normalize_url};

use tempest_ui::theme;
use tempest_ui::widgets::button;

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
        TogglePick,
        CopyUrl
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
        KeyBinding::new("cmd-shift-c", CopyUrl, context),
    ]
}

/// What a page tells of without being asked.
// Only the macOS page raises these; the stub elsewhere never does.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum PageEvent {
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
    /// A main-frame provisional navigation started (with its navigation generation).
    ProvisionalStarted {
        navigation: u64,
    },
    /// A main-frame navigation committed (with its navigation generation).
    Committed {
        navigation: u64,
    },
    /// WebKit navigation delegate blocked an unapproved origin during `AgentDriving`.
    OriginBlocked {
        url: String,
        reason: String,
        navigation: u64,
    },
    /// Compiling a `WKContentRuleList` failed on a confined host tab; when
    /// `dispose_page` is true (cached `DENY_ALL_RULE_LIST` unavailable), the
    /// owner synchronously detaches and disposes of the live `WKWebView`.
    ConfinementCompileFailed {
        url: String,
        reason: String,
        navigation: u64,
        dispose_page: bool,
    },
    /// A JS `alert`/`confirm`/`prompt` was auto-dismissed on an agent tab.
    JsDialog {
        kind: &'static str,
        message: String,
    },
    /// The WebKit web content process terminated unexpectedly.
    ProcessTerminated,
}

/// Which `WKWebsiteDataStore` a browser tab uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataStoreKind {
    Default,
    Persistent(uuid::Uuid),
    Ephemeral,
}

/// Navigation origin policy state shared between `BrowserView` and `native::Delegate`.
#[derive(Clone, Debug, Default)]
pub struct NavigationGate {
    pub agent_driving: bool,
    pub allowed_origins: BTreeSet<String>,
    pub automation: Option<BrowserAutomationConfig>,
    /// When `Some`, confines ALL network requests (main-frame, subframe,
    /// redirects, and subresources via `WKContentRuleList`) strictly to these
    /// confirmed active forwarded `(family, port)` endpoints plus explicitly
    /// approved non-loopback origins.
    pub allowed_loopback_endpoints: Option<Vec<AllowedLoopbackEndpoint>>,
}

impl NavigationGate {
    /// Combined set of explicitly approved non-loopback origins from both the
    /// active agent session (`allowed_origins`) and settings
    /// (`browserAutomation.allowedOrigins`).
    pub fn combined_extra_allowed_origins(&self) -> BTreeSet<String> {
        let mut combined = self.allowed_origins.clone();
        let resolved = BrowserAutomationConfig::resolve(self.automation.as_ref());
        for raw in resolved.allowed_origins {
            if let Some(origin) = Origin::parse(&raw) {
                combined.insert(origin.canonical());
            }
        }
        combined
    }
}

/// Options controlling how a `native::Page` is initialized.
pub struct PageOptions {
    pub data_store: DataStoreKind,
    pub agent_tab: bool,
    pub nav_gate: Rc<RefCell<NavigationGate>>,
    pub console_paused: Rc<Cell<bool>>,
    pub console_dropped_native: Rc<Cell<usize>>,
}

/// Wipe all isolated agent website data (cookies, localStorage, caches) for `worktree_path`,
/// invoking `on_done` on the main thread once WebKit finishes removal.
///
/// Pass `remove_identifier: false` when open tabs still reference the store (e.g. "Forget
/// Agent Logins"), and `remove_identifier: true` only after all views using the store have
/// been dropped (e.g. archiving a worktree).
pub fn clear_worktree_agent_logins(
    worktree_path: &str,
    remove_identifier: bool,
    on_done: impl FnOnce(Result<(), String>) + 'static,
) {
    native::clear_worktree_data_store(
        worktree_store_uuid(worktree_path),
        remove_identifier,
        on_done,
    );
}

/// Headless test seam allowing GPUI harness tests to drive `BrowserView` agent
/// operations when `NativeView` / `WKWebView` is unavailable in `TestWindow`.
#[cfg(any(test, feature = "test-support"))]
pub trait AgentPageDriver: Send + Sync {
    fn snapshot(
        &self,
        selector: Option<&str>,
        interactive_only: bool,
    ) -> Result<RawDomSnapshot, BrowserError>;
    fn click(
        &self,
        element_ref: Option<&str>,
        selector: Option<&str>,
        x: Option<f64>,
        y: Option<f64>,
    ) -> Result<String, BrowserError>;
    fn type_text(
        &self,
        element_ref: Option<&str>,
        selector: Option<&str>,
        text: &str,
        clear: bool,
        submit: bool,
    ) -> Result<String, BrowserError>;
    fn press(&self, key: &str, element_ref: Option<&str>) -> Result<String, BrowserError>;
    fn wait(
        &self,
        selector: Option<&str>,
        text: Option<&str>,
        network_idle: bool,
    ) -> Result<String, BrowserError>;
    fn eval(&self, expression: &str) -> Result<String, BrowserError>;
    fn screenshot_png(&self) -> Result<(Vec<u8>, u32, u32), BrowserError>;
}

/// The answer a download waits for: where to save, or `None` to give up.
/// A reply that is dropped unanswered gives up, since WebKit must be told.
pub struct DownloadReply(Option<Answer>);

type Answer = Box<dyn FnOnce(Option<&Path>)>;

impl DownloadReply {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn new(answer: impl FnOnce(Option<&Path>) + 'static) -> Self {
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
    /// The tab's agent-driving control state changed (updates tab badges/attention).
    ControlStateChanged,
    /// User asked to wipe isolated agent browser logins for this worktree.
    ForgetAgentLogins(String),
    /// In a host worktree's browser tab, the user asked to open a loopback URL.
    HostLoopbackRequested { url: String, remote_port: u16 },
    /// The user accepted the offer to forward `remote_port` from the worktree's
    /// SSH host and load `url`.
    AcceptForwardOffer { url: String, remote_port: u16 },
    /// The user clicked Stop on an active or disconnected port forward badge.
    StopForward(String),
    /// The tab navigated to a non-forwarded address and no longer needs its forward.
    NavigatedAwayFromForward,
}

/// Toolbar marker showing that a browser tab is displaying a page forwarded
/// from an SSH host's loopback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardBadge {
    pub forward_id: String,
    pub host: String,
    pub remote_port: u16,
    pub local_port: u16,
    pub state: ForwardState,
    pub warning: Option<String>,
}

impl ForwardBadge {
    pub fn label(&self) -> String {
        if self.local_port != self.remote_port {
            format!("{}:{} → :{}", self.host, self.remote_port, self.local_port)
        } else {
            format!("{}:{}", self.host, self.remote_port)
        }
    }
}

/// Inline offer / progress / error bar when a user opens `localhost:PORT` in a
/// host worktree's browser tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardOffer {
    pub host: String,
    pub remote_port: u16,
    pub requested_url: String,
    pub status: ForwardOfferStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardOfferStatus {
    Prompt,
    Starting,
    Failed(String),
}

/// An agent the Send bar offers, as the app lists them.
pub use tempest_ui::widgets::PickAgent;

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
    attached_window: gpui_kit::AnyWindowHandle,
    pending_reattach: bool,
    address: Entity<InputState>,
    _address_sub: Subscription,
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
    /// True while the tab's current navigation is displaying `confined_remote_file`
    /// (loaded under an opaque `about:blank` origin) rather than an explicit navigation away.
    confined_remote_showing: bool,
    /// Where screenshots of picks are kept, once the app has said.
    captures_dir: Option<PathBuf>,
    /// The agent this pane last sent a pick to.
    last_pick_target: Option<String>,
    /// Ownership and agent-driving state of this tab.
    control: ControlState,
    /// Monotonic epoch incremented on ownership changes, navigation starts,
    /// and tab close so in-flight async operations discard stale work.
    control_epoch: u64,
    /// Monotonic tab-lifetime element ref counter so refs never alias across
    /// snapshots, reloads, or cross-document navigations.
    next_ref_id: u64,
    /// True once `browser_eval` has submitted page-world JavaScript to the current
    /// committed document. Disposed by synchronously detaching & replacing the
    /// `WKWebView` on Take over / Stop / handoff so no pending eval continuation
    /// or timer can mutate the human's document.
    eval_tainted_document: bool,
    /// Pending destination URL when an eval-tainted `WKWebView` was synchronously
    /// destroyed without a `Window` (or if replacement creation failed); recreated
    /// on the next `render` (fail closed until replaced).
    pending_disposed_reload: Option<String>,
    #[cfg(any(test, feature = "test-support"))]
    last_disposed_eval_target: Option<String>,
    /// True while a screenshot capture (and possible off-screen host reparent)
    /// is running on this tab; serializes concurrent screenshots.
    capture_in_flight: bool,
    /// Last committed main-frame URL reported by WebKit (updated only on
    /// `Committed` / `Finished`, never by provisional `go()`).
    committed_url: String,
    /// Shared origin gate checked inside `WKNavigationDelegate` & `TempestWebView`.
    nav_gate: Rc<RefCell<NavigationGate>>,
    /// Shared pause flag checked directly inside native `TempestConsoleDelegate`.
    console_paused: Rc<Cell<bool>>,
    /// Count of console messages dropped at native ingress (rate-limit / backpressure).
    console_dropped_native: Rc<Cell<usize>>,
    /// Per-tab console & failed-request ring buffer (paused during `UserDriving`).
    console: ConsoleBuffer,
    /// True between `didStartProvisionalNavigation` and `didCommitNavigation` / finish / fail.
    provisional_loading: bool,
    /// Whether an agent is using this tab: its page is kept running while
    /// one is, drawn or not (see [`Self::keep_live`]).
    use_by_agent: Rc<AgentUse>,
    /// How often the page went to the off-screen window, and the last of
    /// those times it was seen to paint after.
    parks: u64,
    painted_park: u64,
    /// Whether the task that moves the page between its pane and the
    /// off-screen window is running.
    keeper_running: bool,
    /// Waiters keyed by navigation generation (`(nav_gen, tx)`).
    load_waiters: Vec<(u64, oneshot::Sender<Result<(), String>>)>,
    /// Active `browser_request_user` handoff waiter resolved on Hand back / Cancel / Stop / Close.
    pending_handoff: Option<oneshot::Sender<RequestUserResponse>>,
    /// Current `browserAutomation` settings snapshot.
    automation_config: Option<BrowserAutomationConfig>,
    /// Worktree owning this tab (used for "Forget Agent Logins for Workspace…").
    worktree_path: Option<String>,
    /// Whether this isolated tab uses an ephemeral (non-persistent) data store.
    is_ephemeral_store: bool,
    /// Whether the user dismissed the "Agent control stopped" strip.
    revoked_notice_dismissed: bool,
    /// SSH host name when this browser tab belongs to a host worktree
    /// (`ssh://<machine>/...`); `None` for local worktrees.
    host_machine: Option<String>,
    /// True once this tab has been confined to its SSH host worktree's active
    /// forwarded endpoints (always true for host isolated agent tabs, and set
    /// for ordinary host tabs displaying a forwarded page until the user
    /// explicitly leaves the forwarded page or clicks "Open on This Mac").
    confined_to_worktree: bool,
    /// Active/pending SSH port forward currently feeding this tab.
    forward_badge: Option<ForwardBadge>,
    /// Inline prompt/progress/error bar offering to forward a host loopback port.
    forward_offer: Option<ForwardOffer>,
    /// Logical remote URL saved while a forwarded tab is suspended during
    /// disconnect/reconnect so recovery navigates to the replacement endpoint
    /// preserving path/query/fragment without letting a refresh hit the old port.
    suspended_remote_url: Option<String>,
    #[cfg(any(test, feature = "test-support"))]
    pub test_driver: Option<Arc<dyn AgentPageDriver>>,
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
        Self::new_inner(url, ControlState::UserOwned, None, None, window, cx)
    }

    /// Create an isolated agent-driven browser tab with per-worktree persistent
    /// (or ephemeral) `WKWebsiteDataStore`, isolated overlay/input shield, and
    /// unprivileged `pageWorld` console shim.
    pub fn new_agent(
        url: &str,
        control: ControlState,
        automation: Option<BrowserAutomationConfig>,
        worktree_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(url, control, automation, Some(worktree_path), window, cx)
    }

    fn new_inner(
        url: &str,
        control: ControlState,
        automation_config: Option<BrowserAutomationConfig>,
        worktree_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let attached_window = window.window_handle();
        let address = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Enter URL…").default_value(url.to_owned())
        });
        let address_sub =
            cx.subscribe_in(&address, window, |this, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let typed = input.read(cx).value().to_string();
                    this.navigate_from_address_bar(&resolve_omnibox_input(&typed), window, cx);
                }
            });
        // The page says nothing when it moves; it is asked. Dispatch through
        // `attached_window` so moving a tab survives the original window closing.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let Ok(target) = this.read_with(cx, |this, _| this.attached_window) else {
                    break;
                };
                let alive = target
                    .update(cx, |_, window, cx| this.update(cx, |this, cx| this.poll(window, cx)));
                if matches!(alive, Ok(Err(_))) {
                    break;
                }
            }
        })
        .detach();
        let navigation = Rc::new(Cell::new(0));
        let markdown_preview_url = Rc::new(RefCell::new(None));
        let confined_file_url = Rc::new(RefCell::new(None));
        let agent_tab = control.is_isolated_agent_tab();
        let is_ephemeral_store =
            matches!(&control, ControlState::AgentDriving(session) if session.ephemeral);
        let host_machine = worktree_path
            .as_deref()
            .and_then(tempest_core::hosts::parse_host_path)
            .map(|(m, _)| m.to_owned());
        let nav_gate = Rc::new(RefCell::new(NavigationGate {
            agent_driving: control.is_agent_driving(),
            allowed_origins: control.allowed_origins().cloned().unwrap_or_default(),
            automation: automation_config.clone(),
            allowed_loopback_endpoints: (agent_tab && host_machine.is_some()).then(Vec::new),
        }));
        let console_paused = Rc::new(Cell::new(control.is_user_driving()));
        let console_dropped_native = Rc::new(Cell::new(0));
        // TEMPEST_DOWNLOADS_DIR is for smoke runs, to keep out of ~/Downloads.
        let downloads_dir = std::env::var_os("TEMPEST_DOWNLOADS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| tempest_core::config::home_dir().join("Downloads"));
        let download_history = cx.new(|_| DownloadHistory::default());
        let downloads_observer = Some(cx.observe(&download_history, |_, _, cx| cx.notify()));
        let mut view = Self {
            page: None,
            attached_window,
            pending_reattach: false,
            address,
            _address_sub: address_sub,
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
            confined_remote_showing: false,
            captures_dir: None,
            last_pick_target: None,
            control,
            control_epoch: 1,
            next_ref_id: 1,
            eval_tainted_document: false,
            pending_disposed_reload: None,
            #[cfg(any(test, feature = "test-support"))]
            last_disposed_eval_target: None,
            capture_in_flight: false,
            committed_url: String::new(),
            nav_gate,
            console_paused,
            console_dropped_native,
            console: ConsoleBuffer::new(),
            provisional_loading: false,
            use_by_agent: Rc::new(AgentUse::new(agent_tab)),
            parks: 0,
            painted_park: 0,
            keeper_running: false,
            load_waiters: Vec::new(),
            pending_handoff: None,
            automation_config,
            worktree_path,
            is_ephemeral_store,
            revoked_notice_dismissed: false,
            confined_to_worktree: agent_tab && host_machine.is_some(),
            host_machine,
            forward_badge: None,
            forward_offer: None,
            suspended_remote_url: None,
            #[cfg(any(test, feature = "test-support"))]
            test_driver: None,
        };
        view.page = view.spawn_page(window, cx);
        if view.page.is_none() {
            view.committed_url = url.to_owned();
        }
        if !url.is_empty() {
            // Agent tabs already receive rewritten forwarded URLs; user tabs on
            // host worktrees check for loopback offers once wired in `sync_browsers`.
            view.navigate_direct(url, window, cx);
        }
        view.start_keeper(cx);
        view
    }

    /// Construct a fresh native `WKWebView` wired to this tab's isolated store,
    /// navigation gate, and console channel. Used both on initial open and when
    /// synchronously replacing an eval-tainted `WKWebView` before human input.
    fn spawn_page(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<native::Page> {
        let agent_tab = self.control.is_isolated_agent_tab();
        let data_store = match (&self.control, self.worktree_path.as_deref()) {
            _ if self.is_ephemeral_store => DataStoreKind::Ephemeral,
            (ControlState::AgentDriving(session), _) => {
                DataStoreKind::Persistent(worktree_store_uuid(&session.worktree))
            }
            (_, Some(wt)) if agent_tab => DataStoreKind::Persistent(worktree_store_uuid(wt)),
            _ => DataStoreKind::Default,
        };
        let options = PageOptions {
            data_store,
            agent_tab,
            nav_gate: self.nav_gate.clone(),
            console_paused: self.console_paused.clone(),
            console_dropped_native: self.console_dropped_native.clone(),
        };
        native::Page::new(
            self.navigation.clone(),
            self.markdown_preview_url.clone(),
            self.confined_file_url.clone(),
            options,
            window,
            cx,
        )
        .map(|(page, mut events, console_rx)| {
            // What the page tells of is acted on as it comes, routed to
            // whichever window currently owns this tab.
            cx.spawn(async move |this, cx| {
                while let Some(event) = events.next().await {
                    let Ok(target) = this.read_with(cx, |this, _| this.attached_window) else {
                        break;
                    };
                    let acted = target.update(cx, |_, window, cx| {
                        this.update(cx, |this, cx| this.page_event(event, window, cx))
                    });
                    if matches!(acted, Ok(Err(_))) {
                        break;
                    }
                }
            })
            .detach();
            // Separate bounded channel for passive console messages so floods
            // can never starve navigation, pick, or download events.
            if let Some(mut console_rx) = console_rx {
                cx.spawn(async move |this, cx| {
                    while let Some(raw) = console_rx.next().await {
                        let acted = this.update(cx, |this, _| {
                            this.console.ingest_json(&raw);
                        });
                        if acted.is_err() {
                            break;
                        }
                    }
                })
                .detach();
            }
            page
        })
    }

    /// Reparent this browser tab's live `WKWebView` and window-scoped
    /// subscriptions onto `window` without reloading or losing page state.
    pub fn rebind_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        let window_changed = self.attached_window != handle;
        if !window_changed && !self.pending_reattach {
            return;
        }
        self.attached_window = handle;
        if window_changed {
            let address = self.address.clone();
            self._address_sub =
                cx.subscribe_in(&address, window, |this, input, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        let typed = input.read(cx).value().to_string();
                        this.navigate_from_address_bar(&resolve_omnibox_input(&typed), window, cx);
                    }
                });
        }
        if self.capture_in_flight {
            self.pending_reattach = true;
            return;
        }
        if let Some(page) = &mut self.page {
            // Keep `pending_reattach` set if reattaching to the destination window
            // fails so the next render retries rather than leaving the view blank.
            self.pending_reattach = !page.reattach(window, cx);
        } else {
            self.pending_reattach = false;
        }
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
        self.go_inner(url, None, false, window, cx);
    }

    /// Navigate directly without triggering the SSH host loopback offer prompt
    /// (used once a forward is established or when the user chooses "Open on This Mac").
    pub fn navigate_direct(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.go_inner(url, None, true, window, cx);
    }

    /// Associate this browser tab with an SSH host worktree (`Some(machine)`)
    /// or a local worktree (`None`).
    pub fn set_host_machine(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        if machine.is_none() {
            self.confined_to_worktree = false;
            self.set_allowed_loopback_endpoints(None);
        } else if self.control.is_isolated_agent_tab() {
            self.confined_to_worktree = true;
        }
        self.host_machine = machine;
        cx.notify();
    }

    /// Whether this tab is confined to its SSH host worktree's active forwarded
    /// loopback endpoints (and must be synchronously revoked/updated whenever
    /// forwards in that worktree change).
    pub fn is_confined_to_worktree(&self) -> bool {
        self.confined_to_worktree
            || (self.control.is_isolated_agent_tab() && self.host_machine.is_some())
    }

    /// Explicitly mark or clear worktree loopback confinement for this tab
    /// (isolated host agent tabs remain confined regardless).
    pub fn set_confined_to_worktree(&mut self, confined: bool) {
        if self.control.is_isolated_agent_tab() && self.host_machine.is_some() {
            self.confined_to_worktree = true;
        } else {
            self.confined_to_worktree = confined;
            if !confined {
                self.set_allowed_loopback_endpoints(None);
            }
        }
    }

    /// Update the confirmed active forwarded loopback endpoints allowed for this
    /// tab's `NavigationGate` and WebKit `WKContentRuleList`.
    pub fn set_allowed_loopback_endpoints(
        &mut self,
        endpoints: Option<Vec<AllowedLoopbackEndpoint>>,
    ) {
        let (changed, extra) = {
            let mut gate = self.nav_gate.borrow_mut();
            let changed = gate.allowed_loopback_endpoints != endpoints;
            gate.allowed_loopback_endpoints = endpoints.clone();
            (changed, gate.combined_extra_allowed_origins())
        };
        if let Some(page) = &self.page
            && (changed || endpoints.is_some())
        {
            page.set_loopback_rule_list(endpoints.as_deref(), &extra);
        }
    }

    /// Explicit human navigation submitted via the address bar (`Enter`).
    ///
    /// Unlike page-originated navigations (such as `target="_blank"` or
    /// `window.open` routed through `go()`), typing a valid, navigable
    /// non-loopback URL into an ordinary host tab explicitly releases worktree
    /// loopback confinement AFTER validating the destination and synchronously
    /// disposing of the old confined `WKWebView` so the old forwarded document
    /// never executes unrestricted.
    pub fn navigate_from_address_bar(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = url.trim();
        let confined_file = self.confined_file_url.borrow().clone();
        let valid_unrestricted_dest = !trimmed.is_empty()
            && is_navigable(trimmed)
            && page_may_go_to_confined(trimmed, confined_file.as_deref())
            && !trimmed.eq_ignore_ascii_case("about:blank")
            && parse_loopback_url(trimmed).is_none();
        if !self.control.is_isolated_agent_tab()
            && self.confined_to_worktree
            && valid_unrestricted_dest
        {
            self.release_confinement_with_fresh_page(window, cx);
        }
        self.go_inner(url, None, false, window, cx);
    }

    /// Synchronously dispose of the old confined `WKWebView` BEFORE lifting
    /// worktree confinement and spawning a fresh unrestricted `WKWebView`, so
    /// an already-loaded forwarded document never runs without confinement.
    fn release_confinement_with_fresh_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.control.is_isolated_agent_tab() && self.host_machine.is_some() {
            return;
        }
        let had_page = self.page.take().is_some();
        self.confined_to_worktree = false;
        self.nav_gate.borrow_mut().allowed_loopback_endpoints = None;
        if had_page {
            self.navigation.set(self.navigation.get().wrapping_add(1));
            self.provisional_loading = false;
            self.state.loading = false;
            self.committed_url.clear();
            self.page = self.spawn_page(window, cx);
            if self.page.is_some() {
                self.pending_disposed_reload = None;
                self.sync_overlay_and_gate();
            } else {
                self.pending_disposed_reload = Some("about:blank".to_owned());
            }
        }
    }

    /// Fail closed when `WKContentRuleList` compilation fails on a confined
    /// host tab: if `dispose_page` is true (cached `DENY_ALL_RULE_LIST` was
    /// unavailable), synchronously detach and dispose of the live `WKWebView`
    /// while preserving `confined_to_worktree = true`.
    pub fn handle_confinement_compile_failure(
        &mut self,
        url: String,
        reason: String,
        navigation: u64,
        dispose_page: bool,
        cx: &mut Context<Self>,
    ) {
        self.provisional_loading = false;
        self.state.loading = false;
        if dispose_page {
            self.navigation.set(self.navigation.get().wrapping_add(1));
            self.state.url = "about:blank".to_owned();
            self.committed_url.clear();
            // Dropped now: on macOS that takes the WKWebView down.
            self.page = None;
            self.pending_disposed_reload = Some("about:blank".to_owned());
        }
        self.console.push_system_entry(
            ConsoleLevel::Error,
            format!("Confinement rule compile failed for {url}: {reason}"),
        );
        self.resolve_load_waiters_for(navigation, Err(format!("origin_not_allowed:{reason}")));
        cx.notify();
    }

    /// Synchronously revoke live network access on this tab BEFORE tearing down
    /// an SSH listener: installs the pre-compiled default-deny rule list, stops
    /// any in-flight loads, and (when `blank_page` is true) navigates to
    /// `about:blank` while preserving `suspended_remote_url` for recovery.
    ///
    /// If the cached `DENY_ALL_RULE_LIST` is unavailable, fails closed by
    /// synchronously detaching and disposing of the live `WKWebView` instead of
    /// removing its existing rules.
    pub fn revoke_and_suspend_now(&mut self, blank_page: bool) {
        if blank_page {
            if let Some(badge) = &self.forward_badge {
                let cur = self.url();
                if !cur.is_empty() && !cur.eq_ignore_ascii_case("about:blank") {
                    let logical = rewrite_to_logical_remote_url(cur, badge.remote_port)
                        .unwrap_or_else(|| format!("http://localhost:{}", badge.remote_port));
                    self.suspended_remote_url = Some(logical);
                } else if self.suspended_remote_url.is_none() {
                    self.suspended_remote_url =
                        Some(format!("http://localhost:{}", badge.remote_port));
                }
            }
            self.state.loading = false;
            self.provisional_loading = false;
            self.state.url = "about:blank".to_owned();
            if self.page.is_none() {
                self.committed_url = "about:blank".to_owned();
            }
            self.navigation.set(self.navigation.get() + 1);
        }
        let installed_deny_all =
            self.page.as_ref().is_none_or(|page| page.revoke_and_stop_now(blank_page));
        if !installed_deny_all {
            // Pre-compiled deny-all rule list was unavailable: fail closed by
            // synchronously detaching and dropping the live WKWebView so the
            // old document cannot keep executing while SSH releases the port.
            self.navigation.set(self.navigation.get().wrapping_add(1));
            self.provisional_loading = false;
            self.state.loading = false;
            self.state.url = "about:blank".to_owned();
            self.committed_url.clear();
            // Dropped now: on macOS that takes the WKWebView down.
            self.page = None;
            self.pending_disposed_reload = Some("about:blank".to_owned());
        }
    }

    /// URL suitable for session persistence: converts any active or suspended
    /// forwarded local endpoint back into its logical remote loopback URL
    /// (`http(s)://localhost:<remote_port><path>`) so a remapped Mac local port
    /// is never persisted as if it were the host's port.
    pub fn persisted_url(&self) -> String {
        if let Some(badge) = &self.forward_badge {
            let cur = self.url();
            if let Some(logical) = rewrite_to_logical_remote_url(cur, badge.remote_port) {
                return logical;
            }
            if let Some(saved) = &self.suspended_remote_url {
                return saved.clone();
            }
            return format!("http://localhost:{}", badge.remote_port);
        }
        if let Some(offer) = &self.forward_offer {
            return offer.requested_url.clone();
        }
        self.url().to_owned()
    }

    /// Suspend an open forwarded tab when its tunnel drops or enters reconnect:
    /// captures its logical remote URL (preserving path/query/fragment) and
    /// navigates the webview to `about:blank` so a refresh can never reach a
    /// reassigned occupant of the old local port.
    pub fn suspend_for_forward_drop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(badge) = self.forward_badge.clone() else {
            return;
        };
        let cur = self.url();
        if !cur.is_empty() && !cur.eq_ignore_ascii_case("about:blank") {
            let logical = rewrite_to_logical_remote_url(cur, badge.remote_port)
                .unwrap_or_else(|| format!("http://localhost:{}", badge.remote_port));
            self.suspended_remote_url = Some(logical);
        } else if self.suspended_remote_url.is_none() {
            self.suspended_remote_url = Some(format!("http://localhost:{}", badge.remote_port));
        }
        // Clear the live webview onto `about:blank` without dropping `forward_badge`.
        self.state.loading = false;
        self.provisional_loading = false;
        self.state.url = "about:blank".to_owned();
        if self.page.is_none() {
            self.committed_url = "about:blank".to_owned();
        }
        self.navigation.set(self.navigation.get() + 1);
        if let Some(page) = &self.page {
            page.load("about:blank");
        }
        if let Some(logical) = &self.suspended_remote_url {
            self.address.update(cx, |input, cx| input.set_value(logical.clone(), window, cx));
        }
        cx.notify();
    }

    /// Navigate an attached forwarded tab to a confirmed replacement local
    /// endpoint, preserving its logical path/query/fragment.
    pub fn navigate_to_forward_endpoint(
        &mut self,
        remote_port: u16,
        local_port: u16,
        ipv6_bound: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = self.suspended_remote_url.take().or_else(|| {
            let cur = self.url();
            (!cur.is_empty() && !cur.eq_ignore_ascii_case("about:blank")).then_some(cur.to_owned())
        });
        let target_url = source
            .as_deref()
            .and_then(parse_loopback_url)
            .map(|parsed| parsed.rewrite_for_forward(local_port, ipv6_bound))
            .unwrap_or_else(|| {
                let _ = remote_port;
                local_base_url(local_port, ipv6_bound)
            });
        self.navigate_direct(&target_url, window, cx);
    }

    /// Reconcile `forward_badge` against a committed WebKit navigation (such as
    /// clicking a link inside the page to an external domain or another port)
    /// so the grace-period timer starts when the user navigates away.
    fn reconcile_forward_attachment_for_url(&mut self, url: &str, cx: &mut Context<Self>) -> bool {
        let Some(badge) = &self.forward_badge else {
            return false;
        };
        let trimmed = url.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank") {
            return false;
        }
        let still_same_forward =
            parse_loopback_url(trimmed).is_some_and(|u| u.port == badge.local_port);
        if !still_same_forward {
            self.forward_badge = None;
            self.suspended_remote_url = None;
            cx.emit(BrowserViewEvent::NavigatedAwayFromForward);
            return true;
        }
        false
    }

    pub fn set_forward_badge(&mut self, badge: Option<ForwardBadge>, cx: &mut Context<Self>) {
        if badge.is_some() && self.host_machine.is_some() {
            self.confined_to_worktree = true;
        }
        if self.forward_badge != badge {
            self.forward_badge = badge;
            cx.notify();
        }
    }

    pub fn forward_badge(&self) -> Option<&ForwardBadge> {
        self.forward_badge.as_ref()
    }

    pub fn show_forward_offer(
        &mut self,
        host: String,
        remote_port: u16,
        requested_url: String,
        cx: &mut Context<Self>,
    ) {
        self.forward_offer = Some(ForwardOffer {
            host,
            remote_port,
            requested_url,
            status: ForwardOfferStatus::Prompt,
        });
        cx.notify();
    }

    pub fn set_forward_offer_starting(&mut self, cx: &mut Context<Self>) {
        if let Some(offer) = &mut self.forward_offer {
            offer.status = ForwardOfferStatus::Starting;
            cx.notify();
        }
    }

    pub fn set_forward_offer_failed(&mut self, error: String, cx: &mut Context<Self>) {
        if let Some(offer) = &mut self.forward_offer {
            offer.status = ForwardOfferStatus::Failed(error);
            cx.notify();
        }
    }

    pub fn clear_forward_offer(&mut self, cx: &mut Context<Self>) {
        if self.forward_offer.take().is_some() {
            cx.notify();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn forward_offer(&self) -> Option<&ForwardOffer> {
        self.forward_offer.as_ref()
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
        self.go_inner(url, request, false, window, cx);
    }

    fn go_inner(
        &mut self,
        url: &str,
        request: Option<&native::Request>,
        bypass_host_forward: bool,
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
        if self.host_machine.is_some()
            && !self.control.is_isolated_agent_tab()
            && self.viewer.is_none()
            && self.confined_remote_file.is_none()
            && !bypass_host_forward
            && let Some(parsed) = parse_loopback_url(url)
        {
            self.refused = None;
            self.address.update(cx, |input, cx| input.set_value(url.to_owned(), window, cx));
            cx.emit(BrowserViewEvent::HostLoopbackRequested {
                url: url.to_owned(),
                remote_port: parsed.port,
            });
            cx.notify();
            return;
        }
        self.forward_offer = None;
        if let Some(badge) = &self.forward_badge
            && !url.eq_ignore_ascii_case("about:blank")
            && parse_loopback_url(url).map(|u| u.port) != Some(badge.local_port)
        {
            self.forward_badge = None;
            self.suspended_remote_url = None;
            cx.emit(BrowserViewEvent::NavigatedAwayFromForward);
        }
        // If the previous WKWebView was synchronously disposed during revocation
        // fallback, recreate a fresh confined WKWebView before loading `url`.
        if self.page.is_none() && self.pending_disposed_reload.is_some() {
            self.page = self.spawn_page(window, cx);
            if self.page.is_some() {
                self.pending_disposed_reload = None;
                self.sync_overlay_and_gate();
            }
        }
        self.refused = None;
        self.failure = None;
        self.state.url = url.to_owned();
        if self.page.is_none() {
            self.committed_url = url.to_owned();
        }
        if self.page.is_some() && !url.eq_ignore_ascii_case("about:blank") {
            self.state.loading = true;
            self.provisional_loading = true;
        }
        // Whatever an earlier navigation has yet to say is not about this one.
        self.navigation.set(self.navigation.get() + 1);
        self.next_ref_id = self.next_ref_id.saturating_add(1);
        self.bump_control_epoch();
        self.fail_superseded_load_waiters(self.navigation.get());
        if let Some(own) = confined.as_deref()
            && self.confined_remote_file.is_some()
            && is_same_document_url(url, own)
        {
            self.confined_remote_showing = true;
            self.load_confined_remote_html(window, cx);
        } else {
            self.confined_remote_showing = false;
            let has_loopback_scope = self.nav_gate.borrow().allowed_loopback_endpoints.is_some();
            match (&self.page, request) {
                (Some(page), Some(request)) if !has_loopback_scope => page.load_request(request),
                (Some(page), _) => page.load(url),
                (None, _) => {}
            }
        }
        self.address.update(cx, |input, cx| input.set_value(url.to_owned(), window, cx));
        cx.emit(BrowserViewEvent::Changed);
        cx.notify();
    }

    /// Run a script in the page, as a smoke run asks.
    pub fn run_script_for_testing(&self, script: &str) {
        if let Some(page) = &self.page {
            page.run_script(script);
        }
    }

    /// Load the page again; one that could not be reached is tried again.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
    /// else the address field. While an agent is driving, keep keyboard focus
    /// off the `WKWebView` so stray keystrokes never reach a loading document.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.control.is_agent_driving() {
            return;
        }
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

    /// The current page URL to copy, preferring WebKit's live URL when not mid-load
    /// and falling back to the logical remote URL when a forward is suspended
    /// or waiting on an offer.
    fn url_to_copy(&self) -> String {
        if let Some(offer) = self.forward_offer.as_ref() {
            return offer.requested_url.clone();
        }
        if self.forward_badge.is_some()
            && (self.state.url.is_empty() || self.state.url.eq_ignore_ascii_case("about:blank"))
            && let Some(saved) = self.suspended_remote_url.as_ref()
        {
            return saved.clone();
        }
        if self.confined_remote_showing {
            if !self.state.url.is_empty() && !self.state.url.eq_ignore_ascii_case("about:blank") {
                return self.state.url.clone();
            }
            if let Some(confined) = self.confined_file_url.borrow().as_ref() {
                return confined.clone();
            }
        }
        let live = self
            .page
            .as_ref()
            .filter(|_| {
                !self.confined_remote_showing && self.failure.is_none() && !self.provisional_loading
            })
            .map(|page| page.state().url)
            .filter(|url| !url.is_empty());
        live.unwrap_or_else(|| self.state.url.clone())
    }

    /// Copy the current page's URL to the clipboard. A file viewer has no web URL.
    fn copy_url(&self, cx: &mut Context<Self>) {
        if self.viewer.is_some() || self.refused.is_some() {
            return;
        }
        let address = self.url_to_copy();
        if !address.is_empty() {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(address));
            cx.emit(BrowserViewEvent::Notice("Copied page address.".to_owned()));
        }
    }

    /// Act on what the page told of.
    pub fn page_event(&mut self, event: PageEvent, window: &mut Window, cx: &mut Context<Self>) {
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
                self.provisional_loading = false;
                self.state.loading = false;
                let url = if url.is_empty() { self.state.url.clone() } else { url };
                if self.control.is_isolated_agent_tab() {
                    self.console.push_system_entry(
                        ConsoleLevel::Error,
                        format!("Navigation failed for {url}: {detail}"),
                    );
                }
                self.resolve_load_waiters_for(
                    navigation,
                    Err(quote_untrusted_error("navigation_failed", &format!("{url}: {detail}"))),
                );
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
            PageEvent::ProvisionalStarted { navigation } => {
                if navigation < self.navigation.get() {
                    return;
                }
                self.next_ref_id = self.next_ref_id.saturating_add(1);
                self.bump_control_epoch();
                self.fail_superseded_load_waiters(navigation);
                if !self.provisional_loading {
                    self.provisional_loading = true;
                    cx.notify();
                }
            }
            PageEvent::Committed { navigation } => {
                if navigation < self.navigation.get() {
                    return;
                }
                let mut changed = false;
                if self.provisional_loading {
                    self.provisional_loading = false;
                    changed = true;
                }
                self.next_ref_id = self.next_ref_id.saturating_add(1);
                self.eval_tainted_document = false;
                if let Some(page) = &self.page {
                    let now = page.state();
                    if !now.url.is_empty() {
                        self.committed_url = now.url.clone();
                        self.state.url = now.url;
                        changed = true;
                    }
                }
                if self.reconcile_forward_attachment_for_url(&self.committed_url.clone(), cx) {
                    changed = true;
                }
                match &mut self.failure {
                    Some(failure) if !failure.shown => failure.shown = true,
                    _ => self.failure = None,
                }
                // The picker and any markdown selection went with the page they were in.
                if self.picking {
                    self.picking = false;
                    changed = true;
                }
                if self.markdown_ask.take().is_some() {
                    changed = true;
                }
                if self.control.is_isolated_agent_tab() {
                    self.sync_overlay_and_gate();
                }
                if changed {
                    cx.notify();
                }
            }
            PageEvent::Finished { url, navigation } => {
                if navigation != self.navigation.get() {
                    return;
                }
                if self.provisional_loading {
                    self.provisional_loading = false;
                }
                if let Some(page) = &self.page {
                    let now = page.state();
                    if !now.url.is_empty() {
                        self.committed_url = now.url.clone();
                        self.state = now;
                    } else if !url.is_empty() {
                        self.committed_url = url.clone();
                        self.state.url = url.clone();
                    }
                } else if !url.is_empty() {
                    self.committed_url = url.clone();
                    self.state.url = url.clone();
                }
                self.state.loading = false;
                self.reconcile_forward_attachment_for_url(&self.committed_url.clone(), cx);
                if self.control.is_isolated_agent_tab() {
                    self.sync_overlay_and_gate();
                }
                self.resolve_load_waiters_for(navigation, Ok(()));
                cx.emit(BrowserViewEvent::Changed);
                cx.notify();
                if self.is_expected_markdown_preview(&url)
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
            PageEvent::OriginBlocked { url, reason, navigation } => {
                self.provisional_loading = false;
                self.state.loading = false;
                self.console.push_system_entry(
                    ConsoleLevel::Warn,
                    format!("Blocked navigation to {url}: {reason}"),
                );
                self.resolve_load_waiters_for(
                    navigation,
                    Err(format!("origin_not_allowed:{reason}")),
                );
                cx.notify();
            }
            PageEvent::ConfinementCompileFailed { url, reason, navigation, dispose_page } => {
                self.handle_confinement_compile_failure(url, reason, navigation, dispose_page, cx);
            }
            PageEvent::JsDialog { kind, message } => {
                self.console.push_system_entry(
                    ConsoleLevel::Info,
                    format!("Auto-dismissed JS {kind}(): {message}"),
                );
            }
            PageEvent::ProcessTerminated => {
                self.provisional_loading = false;
                self.console.push_system_entry(
                    ConsoleLevel::Error,
                    "WebKit web content process terminated.",
                );
                self.resolve_all_load_waiters(Err("WebKit web content process terminated.".into()));
                cx.notify();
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
                    let address = if url.is_empty() { self.url_to_copy() } else { url };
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
pub fn expire_captures(dir: &Path) {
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
pub fn pick_text(pick: &Pick, screenshot: Option<&Path>, full_capture: Option<&Path>) -> String {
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

/// How long after an agent's last action its page is kept running. A page
/// kept running costs what a visible one does, so not for ever.
const AGENT_IDLE: Duration = Duration::from_secs(30);
/// How long a page may take to paint once it is off screen.
const WAKE_TIMEOUT: Duration = Duration::from_millis(500);
/// How often a page an agent uses is checked for being drawn.
const KEEPER_INTERVAL: Duration = Duration::from_millis(100);

/// An agent's use of a page: actions under way, and a while after the last.
#[derive(Debug)]
struct AgentUse {
    under_way: Cell<usize>,
    idle_from: Cell<Option<Instant>>,
}

impl AgentUse {
    fn new(in_use: bool) -> Self {
        Self { under_way: Cell::new(0), idle_from: Cell::new(in_use.then(Instant::now)) }
    }

    fn touch(&self, now: Instant) {
        self.idle_from.set(Some(now));
    }

    fn is_current(&self, now: Instant) -> bool {
        self.under_way.get() > 0
            || self.idle_from.get().is_some_and(|from| now.duration_since(from) < AGENT_IDLE)
    }

    fn hold(this: &Rc<Self>) -> AgentUseGuard {
        this.under_way.set(this.under_way.get() + 1);
        AgentUseGuard(this.clone())
    }
}

/// An agent's action under way on a page; see [`BrowserView::hold_live`].
#[derive(Debug)]
#[must_use]
pub struct AgentUseGuard(Rc<AgentUse>);

impl Drop for AgentUseGuard {
    fn drop(&mut self) {
        self.0.under_way.set(self.0.under_way.get().saturating_sub(1));
        self.0.touch(Instant::now());
    }
}

/// Where an agent's page goes next, between its pane and the off-screen window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageMove {
    Stay,
    /// To the off-screen window, where WebKit keeps it running.
    Park,
    /// Back to its pane.
    Return,
}

/// `parked`: the page is in the off-screen window. `drawn`: its pane is on
/// screen. `live`: an agent is using it. `capturing`: a screenshot is being
/// taken, which moves the page itself.
fn page_move(parked: bool, drawn: bool, live: bool, capturing: bool) -> PageMove {
    match (parked, live && !drawn) {
        _ if capturing => PageMove::Stay,
        (false, true) => PageMove::Park,
        (true, false) => PageMove::Return,
        _ => PageMove::Stay,
    }
}

impl Render for BrowserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.capture_in_flight && self.page.as_ref().is_some_and(native::Page::is_parked) {
            // The pane is shown again. After this draw, as moving the page
            // calls back into the window; the keeper would do it too, later.
            cx.defer_in(window, |this, _, _| {
                if let Some(page) = &this.page
                    && !this.capture_in_flight
                    && page.is_home_window_on_screen()
                {
                    page.return_home();
                }
            });
        }
        if self.attached_window != window.window_handle()
            || (self.pending_reattach && !self.capture_in_flight)
        {
            self.rebind_window(window, cx);
        }
        if self.page.is_none()
            && let Some(dest) = self.pending_disposed_reload.take()
        {
            self.page = self.spawn_page(window, cx);
            if self.page.is_some() {
                self.sync_overlay_and_gate();
                self.navigate(&dest, window, cx);
            } else {
                self.pending_disposed_reload = Some(dest);
            }
        }
        let tool = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(tip)
        };
        let bookmarked = self.bookmark_here().is_some();
        let view = cx.entity().downgrade();
        let bookmarks = self.bookmarks.clone();
        let (list_view, more_view) = (view.clone(), view.clone());
        let zoom = self.zoom;
        let can_forget_logins =
            self.worktree_path.is_some() && self.control.is_isolated_agent_tab();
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
            .when_some(self.forward_badge.clone(), |toolbar, badge| {
                let dot_color = match badge.state {
                    ForwardState::Active if badge.warning.is_none() => theme::green(),
                    ForwardState::Starting
                    | ForwardState::Reconnecting { .. }
                    | ForwardState::HostDisconnected
                    | ForwardState::Active => theme::yellow(),
                    ForwardState::Broken { .. } => theme::red(),
                };
                let tip = if badge.local_port != badge.remote_port {
                    format!(
                        "Forwarded from SSH host {} (127.0.0.1:{} → local 127.0.0.1:{})",
                        badge.host, badge.remote_port, badge.local_port
                    )
                } else {
                    format!(
                        "Forwarded from SSH host {} (127.0.0.1:{})",
                        badge.host, badge.remote_port
                    )
                };
                let fid = badge.forward_id.clone();
                toolbar.child(
                    div()
                        .id("browser-host-forward-badge")
                        .flex_none()
                        .h(px(22.))
                        .px_2()
                        .rounded_md()
                        .bg(theme::surface0())
                        .border_1()
                        .border_color(theme::surface1())
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(theme::subtext())
                        .child(div().size(px(6.)).rounded_full().bg(dot_color))
                        .child(Icon::new(IconName::Globe).with_size(px(11.)))
                        .child(badge.label())
                        .child(
                            Button::new("browser-host-forward-stop")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip(format!("{tip} — click to stop forward"))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(BrowserViewEvent::StopForward(fid.clone()));
                                })),
                        ),
                )
            })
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
                tool(
                    "browser-pick",
                    IconName::Crosshair,
                    tempest_core::keystroke::shortcut_label("Pick an Element or Region (⌘⇧E)"),
                )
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
                    .item(act("Copy Page Address".to_owned(), |this, _, cx| this.copy_url(cx)))
                    .item(act("Open in Default Browser".to_owned(), |this, _, cx| {
                        if !this.state.url.is_empty() {
                            cx.emit(BrowserViewEvent::OpenExternally(this.state.url.clone()));
                        }
                    }))
                    .when(can_forget_logins, |menu| {
                        menu.separator().item(act(
                            "Forget Agent Logins for Workspace…".to_owned(),
                            |this, _, cx| {
                                if let Some(wt) = this.worktree_path.clone() {
                                    cx.emit(BrowserViewEvent::ForgetAgentLogins(wt));
                                }
                            },
                        ))
                    })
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
        let agent_bar = self.render_agent_control_bar(cx);
        let forward_bar = self.render_forward_bar(cx);
        let is_agent_driving = self.control.is_agent_driving();
        let accent_color = self.overlay_accent_hsla();
        let provisional_shield = is_agent_driving && self.provisional_loading;
        let content_area = div()
            .relative()
            .flex_1()
            .overflow_hidden()
            .when(is_agent_driving, |el| el.border_2().border_color(accent_color))
            .child(body)
            .when(provisional_shield, |el| {
                // Covers the brief window between `didStartProvisionalNavigation`
                // and `didCommitNavigation` before the new document's isolated
                // `isTrusted` input shield mounts (§3.4).
                el.child(div().absolute().inset_0().occlude())
            });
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
            .on_action(cx.listener(|this, _: &CopyUrl, _, cx| this.copy_url(cx)))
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
            .children(forward_bar)
            .children(agent_bar)
            .children(find_bar)
            .children(rename_bar)
            .children(pick_bar)
            .children(markdown_ask_bar)
            .children(downloads_panel)
            .child(content_area)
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
                                .tooltip(tempest_ui::native::REVEAL_LABEL)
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

    // ---- Agent-driven browser control, overlay sync, and handoff ------------

    pub fn control_state(&self) -> &ControlState {
        &self.control
    }

    pub fn set_automation_config(&mut self, config: Option<BrowserAutomationConfig>) {
        self.automation_config = config;
        self.sync_overlay_and_gate();
    }

    pub fn is_loading(&self) -> bool {
        self.state.loading
    }

    /// True while an agent tab should remain painted behind GPUI's content in its
    /// pane when unselected so background screenshots stay live (`docs/phase0-spikes.md`).
    /// Whether the tab should be painted behind the one in front of it, so
    /// that its page keeps running. Not while the page is in the off-screen
    /// window, where it runs already.
    pub fn should_paint_behind(&self) -> bool {
        self.is_live() && !self.page.as_ref().is_some_and(native::Page::is_parked)
    }

    /// Whether an agent is using the page, or was a moment ago.
    fn is_live(&self) -> bool {
        self.control.is_agent_driving() && self.use_by_agent.is_current(Instant::now())
    }

    /// Keep the page running for an agent's action and a while after. WebKit
    /// pauses a page that is not drawn (no animation frames, timers at 1 Hz),
    /// and the pane of a worktree that is not in front is not drawn at all,
    /// so the page then moves to the off-screen window.
    fn keep_live(&mut self, cx: &mut Context<Self>) {
        self.use_by_agent.touch(Instant::now());
        cx.notify();
        self.place_page(self.is_live());
        self.start_keeper(cx);
    }

    /// [`Self::keep_live`] for an action that may take long: the page runs
    /// until the guard is dropped, and a while after.
    pub fn hold_live(&mut self, cx: &mut Context<Self>) -> AgentUseGuard {
        let guard = AgentUse::hold(&self.use_by_agent);
        self.keep_live(cx);
        guard
    }

    /// Put the page where it runs, or back.
    fn place_page(&mut self, live: bool) {
        let Some(page) = &self.page else {
            return;
        };
        match page_move(page.is_parked(), page.is_home_drawn(), live, self.capture_in_flight) {
            PageMove::Park => {
                if page.park() {
                    self.parks += 1;
                }
            }
            PageMove::Return => page.return_home(),
            PageMove::Stay => {}
        }
    }

    /// Follow the pane while an agent uses the page: the user may switch
    /// worktrees or minimise the window in the middle of an action, and
    /// nothing tells the tab. Ends once the agent has left the page alone.
    fn start_keeper(&mut self, cx: &mut Context<Self>) {
        if self.keeper_running || self.page.is_none() || !self.is_live() {
            return;
        }
        self.keeper_running = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(KEEPER_INTERVAL).await;
                let going = this.update(cx, |this, _| {
                    // Read once: were the time to run out in between, the
                    // page would be left off screen with no keeper.
                    let live = this.is_live();
                    this.place_page(live);
                    this.keeper_running = live || this.capture_in_flight;
                    this.keeper_running
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn overlay_accent_hex(&self) -> String {
        let resolved = BrowserAutomationConfig::resolve(self.automation_config.as_ref());
        if let Some(hex) = resolved.overlay_color {
            return hex;
        }
        if theme::is_light() { "#8839ef".to_owned() } else { "#c4a7e7".to_owned() }
    }

    fn overlay_accent_hsla(&self) -> Hsla {
        let hex = self.overlay_accent_hex();
        hex.strip_prefix('#')
            .and_then(|digits| u32::from_str_radix(digits, 16).ok())
            .map(|val| rgb(val).into())
            .unwrap_or_else(theme::mauve)
    }

    /// Sync the shared navigation origin gate and isolated-world overlay/input shield.
    pub fn sync_overlay_and_gate(&self) {
        let (scope, extra) = {
            let mut gate = self.nav_gate.borrow_mut();
            gate.agent_driving = self.control.is_agent_driving();
            gate.allowed_origins = self.control.allowed_origins().cloned().unwrap_or_default();
            gate.automation = self.automation_config.clone();
            (gate.allowed_loopback_endpoints.clone(), gate.combined_extra_allowed_origins())
        };

        if let Some(page) = &self.page {
            page.keep_from_keyboard(self.control.is_agent_driving());
            if !self.control.is_agent_driving() {
                // The user's page belongs in its pane.
                page.return_home();
            }
            if let Some(scope) = scope.as_deref() {
                page.set_loopback_rule_list(Some(scope), &extra);
            }
            if self.control.is_isolated_agent_tab() {
                let active = self.control.is_agent_driving();
                let resolved = BrowserAutomationConfig::resolve(self.automation_config.as_ref());
                let opts = serde_json::json!({
                    "color": self.overlay_accent_hex(),
                    "label": self.control.agent_label().unwrap_or("Agent"),
                    "animations": resolved.overlay_animations,
                });
                let script = format!(
                    "window.__tempestAgent && window.__tempestAgent.setDriving({}, {});",
                    if active { "true" } else { "false" },
                    opts
                );
                page.run_tempest_script(&script);
            }
        }
    }

    fn bump_control_epoch(&mut self) {
        self.control_epoch = self.control_epoch.wrapping_add(1).max(1);
    }

    pub fn control_epoch(&self) -> u64 {
        self.control_epoch
    }

    pub fn is_ephemeral_store(&self) -> bool {
        self.is_ephemeral_store
    }

    pub fn committed_url(&self) -> &str {
        if self.committed_url.is_empty() && self.page.is_none() {
            &self.state.url
        } else {
            &self.committed_url
        }
    }

    /// Clear website data on this tab's own ephemeral `WKWebsiteDataStore`,
    /// invoking `on_done` on the main thread when WebKit finishes.
    pub fn clear_own_data_store(&self, on_done: impl FnOnce(Result<(), String>) + 'static) {
        if let Some(page) = &self.page {
            page.clear_own_data_store(on_done);
        } else {
            on_done(Ok(()));
        }
    }

    fn set_console_paused(&mut self, paused: bool) {
        self.console.set_paused(paused);
        self.console_paused.set(paused);
    }

    fn resolve_all_load_waiters(&mut self, outcome: Result<(), String>) {
        let waiters = std::mem::take(&mut self.load_waiters);
        for (_, waiter) in waiters {
            let _ = waiter.send(outcome.clone());
        }
    }

    fn resolve_load_waiters_for(&mut self, nav_gen: u64, outcome: Result<(), String>) {
        let mut remaining = Vec::new();
        for (waiter_gen, waiter) in std::mem::take(&mut self.load_waiters) {
            if waiter_gen <= nav_gen {
                let _ = waiter.send(outcome.clone());
            } else {
                remaining.push((waiter_gen, waiter));
            }
        }
        self.load_waiters = remaining;
    }

    fn fail_superseded_load_waiters(&mut self, current_nav_gen: u64) {
        let mut remaining = Vec::new();
        for (waiter_gen, waiter) in std::mem::take(&mut self.load_waiters) {
            if waiter_gen < current_nav_gen {
                let _ = waiter.send(Err("navigation_superseded".into()));
            } else {
                remaining.push((waiter_gen, waiter));
            }
        }
        self.load_waiters = remaining;
    }

    /// Synchronously dispose of the evaluated `WKWebView` if `browser_eval`
    /// previously ran on the current document, detaching and dropping the old
    /// view BEFORE enabling human input so pending JS timers/promises can never
    /// run during a slow reload or same-document fragment navigation.
    fn dispose_eval_tainted_document(
        &mut self,
        target_url: Option<&str>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.eval_tainted_document {
            return;
        }
        self.eval_tainted_document = false;
        let dest = target_url.filter(|u| !u.is_empty()).map(str::to_owned).unwrap_or_else(|| {
            let cur = self.committed_url().to_owned();
            if !cur.is_empty() && !cur.eq_ignore_ascii_case("about:blank") {
                cur
            } else {
                "about:blank".to_owned()
            }
        });
        // Bump navigation generation & clear document state so late callbacks
        // from the disposed view are ignored.
        self.navigation.set(self.navigation.get().wrapping_add(1));
        self.provisional_loading = false;
        self.committed_url.clear();
        self.state.loading = false;
        self.next_ref_id = self.next_ref_id.saturating_add(1);

        // Synchronously detach and drop the old WKWebView before enabling input.
        let had_page = self.page.is_some();
        self.page = None;

        #[cfg(any(test, feature = "test-support"))]
        {
            self.last_disposed_eval_target = Some(dest.clone());
        }
        if had_page {
            if let Some(window) = window {
                self.page = self.spawn_page(window, cx);
                if self.page.is_some() {
                    self.pending_disposed_reload = None;
                    self.sync_overlay_and_gate();
                    self.navigate(&dest, window, cx);
                } else {
                    // Fail closed if the replacement WebView could not be created.
                    self.pending_disposed_reload = Some(dest);
                }
            } else {
                // Old WebView is already detached & dropped; spawn clean replacement on next render.
                self.pending_disposed_reload = Some(dest);
            }
        } else if let Some(window) = window {
            // Headless test without a native WKWebView: clear committed state and navigate.
            self.navigate(&dest, window, cx);
        }
        cx.emit(BrowserViewEvent::Notice(
            "Replaced browser view to clear agent script state before human control.".into(),
        ));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn last_disposed_eval_target(&self) -> Option<&str> {
        self.last_disposed_eval_target.as_deref()
    }

    /// Unilateral user takeover: synchronously disposes of any eval-tainted
    /// `WKWebView` before lifting the input lock or focusing, pauses console
    /// capture, cancels in-flight waits/operations, and gives focus to the clean view.
    pub fn take_over(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.control.take_over() {
            return;
        }
        self.bump_control_epoch();
        self.provisional_loading = false;
        self.set_console_paused(true);
        self.resolve_all_load_waiters(Err("user_driving".into()));
        self.dispose_eval_tainted_document(None, Some(window), cx);
        self.sync_overlay_and_gate();
        if self.page.is_some() {
            self.focus(window, cx);
        }
        cx.emit(BrowserViewEvent::ControlStateChanged);
        cx.notify();
    }

    /// User clicks **Hand back to agent**: requires a settled, committed HTTP(S)
    /// (or `about:blank`) main-frame document, promotes ONLY the final landing origin
    /// (never intermediate OAuth origins), resumes console capture, re-engages
    /// overlay/input lock, and resolves any waiting `browser_request_user`.
    pub fn hand_back(&mut self, cx: &mut Context<Self>) {
        if self.provisional_loading || self.pending_disposed_reload.is_some() {
            cx.emit(BrowserViewEvent::Notice(
                "Wait for the page to finish loading before handing control back.".into(),
            ));
            return;
        }
        let landing_url = self.committed_url().to_owned();
        let title = self.state.title.clone();
        let Some((_, added)) = self.control.hand_back(&landing_url) else {
            cx.emit(BrowserViewEvent::Notice(
                "Cannot hand control back to the agent on a non-HTTP(S) page.".into(),
            ));
            return;
        };
        self.bump_control_epoch();
        self.set_console_paused(false);
        self.keep_live(cx);
        self.sync_overlay_and_gate();
        if let Some(waiter) = self.pending_handoff.take() {
            let _ = waiter.send(RequestUserResponse {
                outcome: HandoffOutcome::HandedBack,
                tab_id: String::new(),
                url: landing_url,
                title,
                allowed_origins_added: added.into_iter().collect(),
            });
        }
        cx.emit(BrowserViewEvent::ControlStateChanged);
        cx.notify();
    }

    /// User clicks **Cancel** on an active `browser_request_user` handoff.
    ///
    /// Stops any in-flight navigation and evaluates approval strictly against
    /// the settled committed document (revoking conservatively if a provisional
    /// navigation was still in flight).
    pub fn cancel_handoff(&mut self, cx: &mut Context<Self>) {
        let was_provisional = self.provisional_loading;
        if let Some(page) = &self.page {
            page.stop();
        }
        self.provisional_loading = false;
        self.state.loading = false;
        let current_url = self.committed_url().to_owned();
        let check_url = if was_provisional { "" } else { current_url.as_str() };
        if !self.control.cancel_handoff(check_url, self.automation_config.as_ref()) {
            return;
        }
        self.bump_control_epoch();
        self.set_console_paused(false);
        self.sync_overlay_and_gate();
        if let Some(waiter) = self.pending_handoff.take() {
            // Never disclose private page URL/title on Cancel (only on explicit Hand back).
            let _ = waiter.send(RequestUserResponse {
                outcome: HandoffOutcome::Cancelled,
                tab_id: String::new(),
                url: String::new(),
                title: String::new(),
                allowed_origins_added: Vec::new(),
            });
        }
        cx.emit(BrowserViewEvent::ControlStateChanged);
        cx.notify();
    }

    /// User clicks **Stop**: permanently revokes agent control on this tab.
    pub fn stop_agent(&mut self, cx: &mut Context<Self>) {
        if !self.control.stop() {
            return;
        }
        self.bump_control_epoch();
        self.provisional_loading = false;
        self.revoked_notice_dismissed = false;
        self.set_console_paused(false);
        self.resolve_all_load_waiters(Err("tab_revoked".into()));
        self.dispose_eval_tainted_document(None, None, cx);
        self.sync_overlay_and_gate();
        if let Some(waiter) = self.pending_handoff.take() {
            // Never disclose private page URL/title on Stop.
            let _ = waiter.send(RequestUserResponse {
                outcome: HandoffOutcome::Cancelled,
                tab_id: String::new(),
                url: String::new(),
                title: String::new(),
                allowed_origins_added: Vec::new(),
            });
        }
        cx.emit(BrowserViewEvent::ControlStateChanged);
        cx.notify();
    }

    /// Called when the tab is closed: cancels downloads, waits, and any pending handoff.
    pub fn on_tab_closed(&mut self, cx: &mut Context<Self>) {
        self.bump_control_epoch();
        self.cancel_active_downloads(cx);
        self.resolve_all_load_waiters(Err("tab_closed".into()));
        if let Some(waiter) = self.pending_handoff.take() {
            let _ = waiter.send(RequestUserResponse {
                outcome: HandoffOutcome::TabClosed,
                tab_id: String::new(),
                url: String::new(),
                title: String::new(),
                allowed_origins_added: Vec::new(),
            });
        }
    }

    /// Begin a `browser_request_user` handoff: lift overlay/input lock, pause
    /// console capture, optionally navigate to an HTTP(S) `url`, show the inline banner,
    /// and return a receiver that resolves when the user acts.
    pub fn begin_user_handoff(
        &mut self,
        reason: String,
        url: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<RequestUserResponse>, BrowserError> {
        if let Some(ref target) = url
            && Origin::parse(target).is_none()
        {
            return Err(BrowserError::bad_request(format!(
                "Handoff URL must use http:// or https:// (got {target:?})."
            )));
        }
        if !self.control.request_user(reason) {
            return Err(BrowserError::conflict(
                "user_driving",
                "Tab is not currently in agent_driving state.",
            ));
        }
        self.bump_control_epoch();
        self.provisional_loading = false;
        self.set_console_paused(true);
        self.resolve_all_load_waiters(Err("user_driving".into()));
        if self.eval_tainted_document {
            // Even for an explicit URL (including a same-document #fragment),
            // synchronously replace the evaluated WKWebView before enabling input.
            self.dispose_eval_tainted_document(url.as_deref(), Some(window), cx);
        } else if let Some(target) = url {
            self.navigate(&target, window, cx);
        }
        self.sync_overlay_and_gate();
        if self.page.is_some() {
            self.focus(window, cx);
        }
        let (tx, rx) = oneshot::channel();
        if let Some(prev) = self.pending_handoff.replace(tx) {
            let _ = prev.send(RequestUserResponse {
                outcome: HandoffOutcome::Cancelled,
                tab_id: String::new(),
                url: String::new(),
                title: String::new(),
                allowed_origins_added: Vec::new(),
            });
        }
        cx.emit(BrowserViewEvent::ControlStateChanged);
        cx.notify();
        Ok(rx)
    }

    /// Clear `pending_handoff` after a timeout (keeping `UserDriving` active so
    /// we never yank focus mid-password!).
    pub fn expire_user_handoff(&mut self) {
        self.pending_handoff = None;
    }

    /// Navigate an `AgentDriving` tab (validating origin policy) and return a
    /// load-completion receiver keyed to this navigation generation.
    pub fn start_agent_navigation(
        &mut self,
        target: NavigateTarget,
        expected_epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<oneshot::Receiver<Result<(), String>>>, BrowserError> {
        if self.control_epoch != expected_epoch || !self.control.is_agent_driving() {
            return Err(self.state_changed_error());
        }
        self.keep_live(cx);
        match target {
            NavigateTarget::Url { url } => {
                let allowed = self.control.allowed_origins().cloned().unwrap_or_default();
                let loopback_scope = self.nav_gate.borrow().allowed_loopback_endpoints.clone();
                if let tempest_core::browser::policy::OriginDecision::Denied { reason } =
                    check_agent_origin_with_loopback_scope(
                        &url,
                        &allowed,
                        self.automation_config.as_ref(),
                        loopback_scope.as_deref(),
                    )
                {
                    return Err(BrowserError::forbidden("origin_not_allowed", reason));
                }
                self.navigate_direct(&url, window, cx);
            }
            NavigateTarget::Back => {
                let can_back =
                    self.page.as_ref().map_or(self.state.can_go_back, |p| p.state().can_go_back);
                if !can_back {
                    return Ok(None);
                }
                self.navigation.set(self.navigation.get() + 1);
                self.bump_control_epoch();
                self.fail_superseded_load_waiters(self.navigation.get());
                if let Some(page) = &self.page {
                    page.go_back();
                }
            }
            NavigateTarget::Forward => {
                let can_forward = self
                    .page
                    .as_ref()
                    .map_or(self.state.can_go_forward, |p| p.state().can_go_forward);
                if !can_forward {
                    return Ok(None);
                }
                self.navigation.set(self.navigation.get() + 1);
                self.bump_control_epoch();
                self.fail_superseded_load_waiters(self.navigation.get());
                if let Some(page) = &self.page {
                    page.go_forward();
                }
            }
            NavigateTarget::Reload => {
                self.navigation.set(self.navigation.get() + 1);
                self.bump_control_epoch();
                self.fail_superseded_load_waiters(self.navigation.get());
                self.reload(window, cx);
            }
        }
        if self.page.is_none() {
            return Ok(None);
        }
        let nav_gen = self.navigation.get();
        let (tx, rx) = oneshot::channel();
        self.load_waiters.push((nav_gen, tx));
        Ok(Some(rx))
    }

    /// Register a waiter for the current page load (or resolve immediately if idle).
    pub fn wait_for_load_receiver(&mut self) -> Option<oneshot::Receiver<Result<(), String>>> {
        if self.page.is_none() || !self.state.loading {
            return None;
        }
        let nav_gen = self.navigation.get();
        let (tx, rx) = oneshot::channel();
        self.load_waiters.push((nav_gen, tx));
        Some(rx)
    }

    /// Query the tab's bounded console and failed-request ring buffer.
    #[cfg(any(test, feature = "test-support"))]
    pub fn ingest_console_json(&mut self, raw: &str) {
        self.console.ingest_json(raw);
    }

    pub fn query_console(
        &mut self,
        tab_id: String,
        filter: ConsoleFilter,
        since: Option<u64>,
        clear: bool,
        cx: &mut Context<Self>,
    ) -> ConsoleResponse {
        self.keep_live(cx);
        let (entries, failed_requests, last_seq) = self.console.query(filter, since, clear);
        ConsoleResponse {
            tab_id,
            url: self.committed_url().to_owned(),
            last_seq,
            dropped_rate_limited: self.console.dropped_rate_limited()
                + self.console_dropped_native.get() as u64,
            entries,
            failed_requests,
        }
    }

    /// Run an isolated-world `window.__tempestAgent.<method>(args)` helper via `callAsyncJavaScript`.
    pub fn call_agent_helper(
        &mut self,
        method: &'static str,
        args: serde_json::Value,
        action_verb: Option<String>,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Result<serde_json::Value, BrowserError>> {
        self.keep_live(cx);
        self.control.set_action(action_verb);
        let (tx, rx) = oneshot::channel();
        let Some(page) = &self.page else {
            let _ = tx.send(Err(BrowserError::new(
                503,
                "no_page",
                "Browser view has no WebKit page attached.",
            )));
            return rx;
        };
        let body = format!(
            "const args = JSON.parse(argsJson);\n\
             if (!window.__tempestAgent || typeof window.__tempestAgent.{method} !== 'function') {{\n\
               return JSON.stringify({{ ok: false, code: 'agent_helper_missing', message: 'Tempest agent helper is not ready on this document.' }});\n\
             }}\n\
             const res = await window.__tempestAgent.{method}(args);\n\
             return JSON.stringify(res ?? {{ ok: true }});"
        );
        let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_owned());
        page.call_async_js(&body, &args_json, false, move |res| {
            let out = match res {
                Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(val) if val.get("ok").and_then(|v| v.as_bool()) == Some(false) => {
                        let code =
                            val.get("code").and_then(|v| v.as_str()).unwrap_or("action_failed");
                        let msg = val
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Browser action failed.");
                        let status = match code {
                            "stale_ref" | "element_not_found" => 404,
                            "timeout" => 408,
                            "user_driving" => 409,
                            "invalid_request" => 400,
                            _ => 500,
                        };
                        Err(BrowserError::new(status, code, msg))
                    }
                    Ok(val) => Ok(val),
                    Err(err) => Err(BrowserError::new(
                        500,
                        "invalid_js_result",
                        format!("Could not parse helper JSON: {err}"),
                    )),
                },
                Err(err) => {
                    Err(BrowserError::new(500, "js_error", quote_untrusted_error("js_error", &err)))
                }
            };
            let _ = tx.send(out);
        });
        rx
    }

    pub fn clear_action_verb(&mut self, cx: &mut Context<Self>) {
        self.control.set_action(None);
        cx.notify();
    }

    fn state_changed_error(&self) -> BrowserError {
        match &self.control {
            ControlState::Revoked { .. } => BrowserError::forbidden(
                "tab_revoked",
                "The user stopped agent control on this tab.",
            ),
            ControlState::UserDriving { .. } => BrowserError::conflict(
                "user_driving",
                "The user took control of this tab before the operation completed.",
            ),
            _ => BrowserError::conflict(
                "operation_superseded",
                "Tab state or navigation changed before the operation completed.",
            ),
        }
    }

    /// Evaluate an arbitrary async JavaScript expression in `pageWorld` (gated
    /// by localhost default / `browserAutomation.evalOnRemoteOrigins`), bound
    /// strictly to the currently committed document origin and dispatch epoch.
    pub fn call_agent_eval(
        &mut self,
        expression: &str,
        expected_epoch: u64,
        mcp_config: Option<&McpToolConfig>,
        cx: &mut Context<Self>,
    ) -> Result<oneshot::Receiver<Result<String, BrowserError>>, BrowserError> {
        if self.control_epoch != expected_epoch || !self.control.is_agent_driving() {
            return Err(self.state_changed_error());
        }
        if self.provisional_loading {
            return Err(BrowserError::conflict(
                "provisional_navigation",
                "Cannot evaluate JavaScript while a navigation is still provisional; wait for the page to commit.",
            ));
        }
        let committed = self.committed_url().to_owned();
        if committed.is_empty() {
            return Err(BrowserError::conflict(
                "no_committed_document",
                "No committed document is loaded yet.",
            ));
        }
        check_eval_allowed(&committed, mcp_config, self.automation_config.as_ref())
            .map_err(|msg| BrowserError::forbidden("eval_not_allowed", msg))?;
        let expected_origin = Origin::parse(&committed).map(|o| o.canonical());
        self.keep_live(cx);
        self.eval_tainted_document = true;
        self.control.set_action(Some("Evaluating script…".into()));
        let (tx, rx) = oneshot::channel();
        #[cfg(any(test, feature = "test-support"))]
        if self.page.is_none()
            && let Some(driver) = self.test_driver.clone()
        {
            let res = driver.eval(expression);
            let _ = tx.send(res);
            return Ok(rx);
        }
        let Some(page) = &self.page else {
            return Err(BrowserError::new(
                503,
                "no_page",
                "Browser view has no WebKit page attached.",
            ));
        };
        let body = "const parsed = JSON.parse(argsJson);\n\
            const expectedOrigin = parsed.expectedOrigin;\n\
            if (expectedOrigin && window.location.origin !== expectedOrigin) {\n\
              throw new Error('__TEMPEST_ORIGIN_MISMATCH__');\n\
            }\n\
            const expr = parsed.expression;\n\
            const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;\n\
            let val;\n\
            try {\n\
              val = await (new AsyncFunction('return (' + expr + ')'))();\n\
            } catch (syntaxErr) {\n\
              if (syntaxErr instanceof SyntaxError) {\n\
                val = await (new AsyncFunction(expr))();\n\
              } else {\n\
                throw syntaxErr;\n\
              }\n\
            }\n\
            try {\n\
              return JSON.stringify(val === undefined ? null : val);\n\
            } catch (_) {\n\
              return JSON.stringify(String(val));\n\
            }";
        let args_json = serde_json::json!({
            "expression": expression,
            "expectedOrigin": expected_origin,
        })
        .to_string();
        page.call_async_js(body, &args_json, true, move |res| {
            let out = res.map_err(|err| {
                if err.contains("__TEMPEST_ORIGIN_MISMATCH__") {
                    BrowserError::forbidden(
                        "eval_not_allowed",
                        "Document origin changed before eval could execute.",
                    )
                } else {
                    BrowserError::new(500, "eval_error", quote_untrusted_error("eval_error", &err))
                }
            });
            let _ = tx.send(out);
        });
        Ok(rx)
    }

    /// Hide or restore the in-page agent cursor/highlight shadow root around a screenshot.
    pub fn set_overlay_hidden_for_snapshot(&self, hidden: bool) {
        if let Some(page) = &self.page {
            page.run_tempest_script(&format!(
                "window.__tempestAgent && window.__tempestAgent.hideForSnapshot({});",
                if hidden { "true" } else { "false" }
            ));
        }
    }

    pub fn snapshot_tiff_receiver(
        &self,
        rect: Option<Rect>,
        max_width: Option<f64>,
    ) -> oneshot::Receiver<Result<Vec<u8>, String>> {
        let (tx, rx) = oneshot::channel();
        match &self.page {
            Some(page) => page.snapshot_tiff(rect, max_width, move |res| {
                let _ = tx.send(res);
            }),
            None => {
                let _ = tx.send(Err("No WebKit page attached.".into()));
            }
        }
        rx
    }

    pub fn create_pdf_tiff_receiver(
        &self,
        rect: Option<Rect>,
    ) -> oneshot::Receiver<Result<Vec<u8>, String>> {
        let (tx, rx) = oneshot::channel();
        match &self.page {
            Some(page) => page.create_pdf_tiff(rect, move |res| {
                let _ = tx.send(res);
            }),
            None => {
                let _ = tx.send(Err("No WebKit page attached.".into()));
            }
        }
        rx
    }

    pub fn snapshot_unread_counts(&self) -> (usize, usize) {
        (self.console.unread_error_count(), self.console.unread_failed_request_count())
    }

    pub fn current_title(&self) -> &str {
        &self.state.title
    }

    pub fn current_url(&self) -> &str {
        &self.state.url
    }

    pub fn current_zoom(&self) -> f64 {
        self.zoom
    }

    /// Render the tamper-proof GPUI status/handoff strip directly under the browser toolbar.
    fn render_forward_bar(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        if let Some(offer) = self.forward_offer.clone() {
            let mut row = div()
                .id("browser-forward-offer-bar")
                .min_h(px(34.))
                .flex_none()
                .px_2()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .bg(theme::mantle())
                .border_b_1()
                .border_color(match &offer.status {
                    ForwardOfferStatus::Failed(_) => theme::red(),
                    _ => theme::surface1(),
                })
                .child(Icon::new(IconName::Globe).with_size(px(13.)));
            match offer.status {
                ForwardOfferStatus::Prompt => {
                    let accept_url = offer.requested_url.clone();
                    let local_url = offer.requested_url.clone();
                    let remote_port = offer.remote_port;
                    row = row
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::text())
                                .child(format!(
                                    "Forward port {} from SSH host {}?",
                                    offer.remote_port, offer.host
                                )),
                        )
                        .child(
                            Button::new("browser-forward-accept")
                                .primary()
                                .xsmall()
                                .label("Forward & Open")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_forward_offer_starting(cx);
                                    cx.emit(BrowserViewEvent::AcceptForwardOffer {
                                        url: accept_url.clone(),
                                        remote_port,
                                    });
                                })),
                        )
                        .when(!self.control.is_isolated_agent_tab(), |row| {
                            row.child(
                                Button::new("browser-forward-local")
                                    .ghost()
                                    .xsmall()
                                    .label("Open on This Mac")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.clear_forward_offer(cx);
                                        if this.confined_to_worktree {
                                            this.release_confinement_with_fresh_page(window, cx);
                                        }
                                        this.navigate_direct(&local_url, window, cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("browser-forward-dismiss")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_forward_offer(cx);
                                })),
                        );
                }
                ForwardOfferStatus::Starting => {
                    row = row
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::subtext())
                                .child(format!(
                                    "Forwarding port {} from {}…",
                                    offer.remote_port, offer.host
                                )),
                        )
                        .child(
                            Button::new("browser-forward-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_forward_offer(cx);
                                })),
                        );
                }
                ForwardOfferStatus::Failed(err) => {
                    let retry_url = offer.requested_url.clone();
                    let remote_port = offer.remote_port;
                    row = row
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::red())
                                .child(err),
                        )
                        .child(
                            Button::new("browser-forward-retry")
                                .outline()
                                .xsmall()
                                .label("Retry")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_forward_offer_starting(cx);
                                    cx.emit(BrowserViewEvent::AcceptForwardOffer {
                                        url: retry_url.clone(),
                                        remote_port,
                                    });
                                })),
                        )
                        .child(
                            Button::new("browser-forward-dismiss")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_forward_offer(cx);
                                })),
                        );
                }
            }
            return Some(row.into_any_element());
        }

        if let Some(badge) = self.forward_badge.clone() {
            let (border, color, text, show_retry) = match &badge.state {
                ForwardState::HostDisconnected => (
                    theme::yellow(),
                    theme::yellow(),
                    format!(
                        "{} disconnected — port {} will reconnect automatically when the host is back.",
                        badge.host, badge.remote_port
                    ),
                    false,
                ),
                ForwardState::Reconnecting { attempt } => (
                    theme::yellow(),
                    theme::yellow(),
                    format!(
                        "Reconnecting port {} on {} (attempt {attempt})…",
                        badge.remote_port, badge.host
                    ),
                    false,
                ),
                ForwardState::Broken { error } => {
                    (theme::red(), theme::red(), error.to_string(), true)
                }
                ForwardState::Active if badge.warning.is_some() => (
                    theme::yellow(),
                    theme::yellow(),
                    badge.warning.clone().unwrap_or_default(),
                    false,
                ),
                _ => return None,
            };
            let fid = badge.forward_id.clone();
            let retry_url = self.state.url.clone();
            let remote_port = badge.remote_port;
            return Some(
                div()
                    .id("browser-forward-status-bar")
                    .min_h(px(32.))
                    .flex_none()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(theme::mantle())
                    .border_b_1()
                    .border_color(border)
                    .child(div().size(px(7.)).rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(color)
                            .child(text),
                    )
                    .when(show_retry, |el| {
                        el.child(
                            Button::new("browser-forward-status-retry")
                                .outline()
                                .xsmall()
                                .label("Retry")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(BrowserViewEvent::AcceptForwardOffer {
                                        url: retry_url.clone(),
                                        remote_port,
                                    });
                                })),
                        )
                    })
                    .child(
                        Button::new("browser-forward-status-stop")
                            .ghost()
                            .xsmall()
                            .label("Stop")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(BrowserViewEvent::StopForward(fid.clone()));
                            })),
                    )
                    .into_any_element(),
            );
        }
        None
    }

    /// Render the tamper-proof GPUI status/handoff strip directly under the browser toolbar.
    fn render_agent_control_bar(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let accent = self.overlay_accent_hsla();
        match &self.control {
            ControlState::UserOwned => None,
            ControlState::AgentDriving(session) => {
                let verb = session
                    .current_action
                    .as_deref()
                    .map(|a| format!(" · {a}"))
                    .unwrap_or_default();
                let label = format!("{} is driving{verb}", session.agent_label);
                Some(
                    div()
                        .id("browser-agent-driving-bar")
                        .h(px(34.))
                        .flex_none()
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .bg(theme::mantle())
                        .border_b_1()
                        .border_color(accent)
                        .child(div().size(px(8.)).rounded_full().bg(accent))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.))
                                .text_color(theme::text())
                                .child(label),
                        )
                        .child(
                            Button::new("browser-agent-take-over")
                                .outline()
                                .xsmall()
                                .label("Take over")
                                .tooltip("Take temporary control of this tab (agent is locked out while you drive)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.take_over(window, cx);
                                })),
                        )
                        .child(
                            Button::new("browser-agent-stop")
                                .ghost()
                                .xsmall()
                                .label("Stop")
                                .tooltip("Permanently stop agent control on this tab")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.stop_agent(cx);
                                })),
                        )
                        .into_any_element(),
                )
            }
            ControlState::UserDriving { session, reason, pending_handoff } => {
                let headline = match reason {
                    Some(reason) => format!("{} needs you: {}", session.agent_label, reason),
                    None => format!("You took over from {}", session.agent_label),
                };
                let hand_back_label =
                    match self.control.pending_origin_grant_display(&self.state.url) {
                        Some(host) => format!("Hand back to agent (allows {host})"),
                        None => "Hand back to agent".to_owned(),
                    };
                let show_cancel = *pending_handoff;
                Some(
                    div()
                        .id("browser-user-driving-bar")
                        .min_h(px(36.))
                        .flex_none()
                        .px_2()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .bg(theme::surface0())
                        .border_b_1()
                        .border_color(theme::yellow())
                        .child(div().size(px(8.)).rounded_full().bg(theme::yellow()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.))
                                .text_color(theme::text())
                                .child(headline),
                        )
                        .child(
                            Button::new("browser-agent-hand-back")
                                .primary()
                                .xsmall()
                                .label(hand_back_label)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.hand_back(cx);
                                })),
                        )
                        .when(show_cancel, |bar| {
                            bar.child(
                                Button::new("browser-agent-cancel-handoff")
                                    .ghost()
                                    .xsmall()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_handoff(cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("browser-agent-stop-from-handoff")
                                .ghost()
                                .xsmall()
                                .label("Stop")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.stop_agent(cx);
                                })),
                        )
                        .into_any_element(),
                )
            }
            ControlState::Revoked { .. } if !self.revoked_notice_dismissed => Some(
                div()
                    .id("browser-agent-revoked-bar")
                    .h(px(30.))
                    .flex_none()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(theme::mantle())
                    .border_b_1()
                    .border_color(theme::surface0())
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .child("Agent control stopped on this tab."),
                    )
                    .child(
                        Button::new("browser-agent-revoked-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.revoked_notice_dismissed = true;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            ),
            ControlState::Revoked { .. } => None,
        }
    }
}

/// Convert raw TIFF bytes from `takeSnapshotWithConfiguration:` (or PDF fallback)
/// into PNG bytes off the main thread, optionally scaling down to `max_width`,
/// and reporting `(png_bytes, width, height, single_color)`.
pub fn encode_snapshot_tiff_to_png(
    tiff: &[u8],
    max_width: Option<u32>,
) -> Result<(Vec<u8>, u32, u32, bool), String> {
    let mut decoded = image::load_from_memory_with_format(tiff, image::ImageFormat::Tiff)
        .map_err(|err| format!("Could not decode snapshot image: {err}"))?;
    if let Some(limit) = max_width
        && limit > 0
        && decoded.width() > limit
    {
        let new_h = ((decoded.height() as f64) * (limit as f64 / decoded.width() as f64))
            .round()
            .max(1.0) as u32;
        decoded = decoded.resize_exact(limit, new_h, image::imageops::FilterType::Triangle);
    }
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err("Snapshot image had zero dimensions.".into());
    }
    let raw = rgba.as_raw();
    let mut distinct = std::collections::HashSet::new();
    for pixel in raw.as_chunks::<4>().0.iter().step_by(11) {
        distinct.insert([pixel[0] >> 4, pixel[1] >> 4, pixel[2] >> 4, pixel[3] >> 4]);
        if distinct.len() > 2 {
            break;
        }
    }
    let single_color = distinct.len() <= 1;
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|err| format!("Could not encode PNG: {err}"))?;
    Ok((png, width, height, single_color))
}

/// Save a captured PNG exclusively inside Tempest's private `browser-captures/<uuid>.png`
/// directory (`0600`). External export (`--save`) is handled safely on the CLI side.
pub fn save_agent_screenshot_png(config_root: &Path, png: &[u8]) -> Result<PathBuf, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let file_name = format!("{id}.png");
    let saved = write_atomic_private_under(config_root, &["browser-captures"], &file_name, png)
        .map_err(|err| format!("Could not write screenshot: {err}"))?;
    let captures_dir = config_root.join("browser-captures");
    expire_captures(&captures_dir);
    Ok(saved)
}

fn verify_still_agent_driving(
    browser: &Entity<BrowserView>,
    expected_epoch: u64,
    cancelled: &AtomicBool,
    cx: &gpui_kit::AsyncWindowContext,
) -> Result<(), BrowserError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(BrowserError::new(499, "cancelled", "Client disconnected."));
    }
    browser.read_with(cx, |b, _| {
        if b.control_epoch() != expected_epoch || !b.control_state().is_agent_driving() {
            let (status, code, msg) = match b.control_state() {
                ControlState::Revoked { .. } => {
                    (403, "tab_revoked", "The user stopped agent control on this tab.")
                }
                ControlState::UserDriving { .. } => (
                    409,
                    "user_driving",
                    "The user took control of this tab before the operation completed.",
                ),
                _ => (
                    409,
                    "operation_superseded",
                    "Tab state or navigation changed before the operation completed.",
                ),
            };
            Err(BrowserError::new(status, code, msg))
        } else {
            Ok(())
        }
    })
}

/// Maximum CSS dimension (width or height) accepted for a screenshot capture.
const MAX_CAPTURE_DIM_CSS: f64 = 4096.0;
/// Maximum CSS pixel area accepted for a screenshot capture (16 MP).
const MAX_CAPTURE_PIXELS: f64 = 16_000_000.0;
/// Maximum raw TIFF byte size copied from native WebKit `NSData` (64 MiB).
#[cfg(target_os = "macos")]
const MAX_NATIVE_TIFF_BYTES: usize = 64 * 1024 * 1024;

/// Validate and bound a caller-supplied screenshot rectangle.
fn validate_caller_capture_rect(r: CaptureRect) -> Result<Rect, BrowserError> {
    if !r.x.is_finite() || !r.y.is_finite() || !r.width.is_finite() || !r.height.is_finite() {
        return Err(BrowserError::bad_request("Screenshot rect coordinates must be finite."));
    }
    if r.x < 0.0 || r.y < 0.0 || r.width <= 0.0 || r.height <= 0.0 {
        return Err(BrowserError::bad_request(
            "Screenshot rect must have non-negative origin and positive width/height.",
        ));
    }
    if r.width > MAX_CAPTURE_DIM_CSS
        || r.height > MAX_CAPTURE_DIM_CSS
        || (r.width * r.height) > MAX_CAPTURE_PIXELS
    {
        return Err(BrowserError::bad_request(
            "Screenshot rect exceeds maximum capture budget (4096px side / 16MP area).",
        ));
    }
    Ok(Rect { x: r.x, y: r.y, width: r.width, height: r.height })
}

/// Clamp an element's bounding box to stay within the native capture pixel budget.
fn clamp_element_capture_rect(x: f64, y: f64, w: f64, h: f64) -> Result<Rect, BrowserError> {
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return Err(BrowserError::bad_request("Target element has zero or non-finite size."));
    }
    let width = w.min(MAX_CAPTURE_DIM_CSS);
    let max_h_by_area = (MAX_CAPTURE_PIXELS / width.max(1.0)).floor().max(1.0);
    let height = h.min(MAX_CAPTURE_DIM_CSS).min(max_h_by_area);
    Ok(Rect { x: x.max(0.0), y: y.max(0.0), width, height })
}

/// Before an agent acts on a page: if it was paused, get it running and let it
/// catch up (animation frames, `IntersectionObserver`, transitions that were
/// waiting), so that the action finds the page a visible one would be.
/// Takes `limit` at most.
async fn wake_page(
    browser: &Entity<BrowserView>,
    limit: Duration,
    cx: &mut gpui_kit::AsyncWindowContext,
) {
    // Whoever moved the page off screen, and whether or not another action
    // is waiting for it too.
    let (park, painted) = browser.update(cx, |b, cx| {
        b.keep_live(cx);
        (b.parks, b.painted_park)
    });
    if park == painted {
        return;
    }
    let ready = browser.update(cx, |b, cx| {
        b.call_agent_helper("awaitPaintReady", serde_json::json!({}), None, cx)
    });
    let painted = await_with_timeout(cx, limit.min(WAKE_TIMEOUT), ready).await.is_ok();
    // A page that cannot be woken is acted on as it is, from now on without
    // this wait. One that was only given less time may still be waking.
    if painted || limit >= WAKE_TIMEOUT {
        browser.update(cx, |b, _| b.painted_park = b.painted_park.max(park));
    }
}

/// Helper to execute a full `BrowserRequest` against an entity `Entity<BrowserView>`
/// asynchronously from `AppView` without ever blocking the main thread.
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_snapshot(
    browser: Entity<BrowserView>,
    tab_id: String,
    selector: Option<String>,
    max_depth: Option<u32>,
    interactive_only: bool,
    dispatch_epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<SnapshotResponse, BrowserError> {
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(driver) =
        browser.read_with(cx, |b, _| b.page.is_none().then(|| b.test_driver.clone()).flatten())
    {
        let raw = driver.snapshot(selector.as_deref(), interactive_only)?;
        verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
        let (tree, clamped) = clamp_snapshot_tree(&raw.tree);
        return Ok(browser.read_with(cx, |b, _| {
            let (unread_err, unread_req) = b.snapshot_unread_counts();
            SnapshotResponse {
                tab_id,
                url: b.committed_url().to_owned(),
                title: b.current_title().to_owned(),
                viewport_width: raw.viewport_width,
                viewport_height: raw.viewport_height,
                ref_count: raw.ref_count,
                truncated: raw.truncated || clamped,
                unread_console_errors: unread_err,
                unread_failed_requests: unread_req,
                tree,
            }
        }));
    }

    wake_page(&browser, WAKE_TIMEOUT, cx).await;
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let rx = browser.update(cx, |b, cx| {
        let ref_start = b.next_ref_id;
        b.call_agent_helper(
            "snapshot",
            serde_json::json!({
                "selector": selector,
                "maxDepth": max_depth,
                "interactiveOnly": interactive_only,
                "refStart": ref_start,
            }),
            Some("Reading page snapshot…".into()),
            cx,
        )
    });
    let val = match await_with_timeout(cx, Duration::from_secs(15), rx).await {
        Ok(val) => val,
        Err(err) => {
            browser.update(cx, |b, cx| b.clear_action_verb(cx));
            verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
            return Err(err);
        }
    };
    browser.update(cx, |b, cx| b.clear_action_verb(cx));
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let raw: RawDomSnapshot = serde_json::from_value(val)
        .map_err(|err| BrowserError::new(500, "invalid_snapshot", format!("{err}")))?;
    browser.update(cx, |b, _| {
        let floor = b.next_ref_id.saturating_add(raw.ref_count as u64).max(b.next_ref_id + 1);
        b.next_ref_id = b.next_ref_id.max(raw.next_ref_id.unwrap_or(floor)).max(floor);
    });
    let (tree, clamped) = clamp_snapshot_tree(&raw.tree);
    Ok(browser.read_with(cx, |b, _| {
        let (unread_err, unread_req) = b.snapshot_unread_counts();
        SnapshotResponse {
            tab_id,
            url: b.committed_url().to_owned(),
            title: b.current_title().to_owned(),
            viewport_width: raw.viewport_width,
            viewport_height: raw.viewport_height,
            ref_count: raw.ref_count,
            truncated: raw.truncated || clamped,
            unread_console_errors: unread_err,
            unread_failed_requests: unread_req,
            tree,
        }
    }))
}

#[allow(clippy::too_many_arguments)]
pub async fn run_agent_action(
    browser: Entity<BrowserView>,
    tab_id: String,
    method: &'static str,
    args: serde_json::Value,
    verb: String,
    dispatch_epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<ActionResponse, BrowserError> {
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(driver) =
        browser.read_with(cx, |b, _| b.page.is_none().then(|| b.test_driver.clone()).flatten())
    {
        let detail = match method {
            "click" => driver.click(
                args.get("ref").and_then(|v| v.as_str()),
                args.get("selector").and_then(|v| v.as_str()),
                args.get("x").and_then(|v| v.as_f64()),
                args.get("y").and_then(|v| v.as_f64()),
            )?,
            "type" => driver.type_text(
                args.get("ref").and_then(|v| v.as_str()),
                args.get("selector").and_then(|v| v.as_str()),
                args.get("text").and_then(|v| v.as_str()).unwrap_or_default(),
                args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false),
                args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false),
            )?,
            "press" => driver.press(
                args.get("key").and_then(|v| v.as_str()).unwrap_or_default(),
                args.get("ref").and_then(|v| v.as_str()),
            )?,
            _ => "ok".into(),
        };
        verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
        return Ok(browser.read_with(cx, |b, _| ActionResponse {
            tab_id,
            url: b.committed_url().to_owned(),
            title: b.current_title().to_owned(),
            detail: Some(detail),
        }));
    }

    native::note_agent_input();
    wake_page(&browser, WAKE_TIMEOUT, cx).await;
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let rx = browser.update(cx, |b, cx| b.call_agent_helper(method, args, Some(verb), cx));
    let val = match await_with_timeout(cx, Duration::from_secs(15), rx).await {
        Ok(val) => val,
        Err(err) => {
            browser.update(cx, |b, cx| b.clear_action_verb(cx));
            verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
            return Err(err);
        }
    };
    if let Some((x, y)) = val.get("native").and_then(|at| {
        Some((at.get("x").and_then(|v| v.as_f64())?, at.get("y").and_then(|v| v.as_f64())?))
    }) {
        let still = verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx);
        let sent = still.is_ok()
            && browser.read_with(cx, |b, _| b.page.as_ref().is_some_and(|p| p.click_at(x, y)));
        if still.is_ok() {
            let rx = browser.update(cx, |b, cx| {
                b.call_agent_helper("finishClick", serde_json::json!({ "sent": sent }), None, cx)
            });
            match await_with_timeout(cx, Duration::from_secs(5), rx).await {
                // The click was made. That its page is gone, or too busy with
                // it to answer, does not make it fail.
                Err(err)
                    if sent
                        && matches!(
                            err.code.as_str(),
                            "timeout" | "js_error" | "agent_helper_missing"
                        ) => {}
                Err(err) => {
                    browser.update(cx, |b, cx| b.clear_action_verb(cx));
                    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
                    return Err(err);
                }
                Ok(_) => {}
            }
        }
    }
    browser.update(cx, |b, cx| b.clear_action_verb(cx));
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let detail = val.get("detail").and_then(|v| v.as_str()).map(str::to_owned);
    Ok(browser.read_with(cx, |b, _| ActionResponse {
        tab_id,
        url: b.committed_url().to_owned(),
        title: b.current_title().to_owned(),
        detail,
    }))
}

pub struct AgentWaitOptions {
    pub selector: Option<String>,
    pub text: Option<String>,
    pub load: bool,
    pub network_idle: bool,
    pub timeout_ms: Option<u64>,
}

pub async fn run_agent_wait(
    browser: Entity<BrowserView>,
    tab_id: String,
    opts: AgentWaitOptions,
    dispatch_epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<WaitResponse, BrowserError> {
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let AgentWaitOptions { selector, text, load, network_idle, timeout_ms } = opts;
    let limit_ms = timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS).clamp(100, MAX_WAIT_TIMEOUT_MS);
    let started = Instant::now();
    // Runs the page for as long as the wait does.
    let _live = browser.update(cx, |b, cx| b.hold_live(cx));

    if load {
        let rx = browser.update(cx, |b, cx| {
            b.control.set_action(Some("Waiting for page load…".into()));
            cx.notify();
            b.wait_for_load_receiver()
        });
        if let Some(rx) = rx {
            await_load_or_cancel(cx, Duration::from_millis(limit_ms), rx, &cancelled).await?;
        }
        browser.update(cx, |b, cx| b.clear_action_verb(cx));
        if cancelled.load(Ordering::Acquire)
            || !browser.read_with(cx, |b, _| b.control_state().is_agent_driving())
        {
            return Err(browser.read_with(cx, |b, _| b.state_changed_error()));
        }
        if selector.is_none() && text.is_none() && !network_idle {
            return Ok(browser.read_with(cx, |b, _| WaitResponse {
                tab_id,
                url: b.committed_url().to_owned(),
                title: b.current_title().to_owned(),
                matched: "load".into(),
                elapsed_ms: started.elapsed().as_millis() as u64,
            }));
        }
    }

    let post_load_epoch = browser.read_with(cx, |b, _| b.control_epoch());
    #[cfg(any(test, feature = "test-support"))]
    if let Some(driver) =
        browser.read_with(cx, |b, _| b.page.is_none().then(|| b.test_driver.clone()).flatten())
    {
        let matched = driver.wait(selector.as_deref(), text.as_deref(), network_idle)?;
        verify_still_agent_driving(&browser, post_load_epoch, &cancelled, cx)?;
        return Ok(browser.read_with(cx, |b, _| WaitResponse {
            tab_id,
            url: b.committed_url().to_owned(),
            title: b.current_title().to_owned(),
            matched,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }));
    }

    let remaining = limit_ms.saturating_sub(started.elapsed().as_millis() as u64).max(100);
    // A page that was paused may still show what its next frame replaces, so
    // it paints before the first look, in the time the wait has.
    let waking = Instant::now();
    wake_page(&browser, Duration::from_millis(remaining), cx).await;
    verify_still_agent_driving(&browser, post_load_epoch, &cancelled, cx)?;
    let remaining = remaining.saturating_sub(waking.elapsed().as_millis() as u64);
    if remaining == 0 {
        return Err(BrowserError::timeout(format!(
            "Timed out after {limit_ms} ms waiting for condition."
        )));
    }
    let rx = browser.update(cx, |b, cx| {
        b.call_agent_helper(
            "wait",
            serde_json::json!({
                "selector": selector,
                "text": text,
                "networkIdle": network_idle,
                "timeoutMs": remaining,
            }),
            Some("Waiting for page condition…".into()),
            cx,
        )
    });
    let val =
        match await_value_or_cancel(cx, Duration::from_millis(remaining + 1000), rx, &cancelled)
            .await
        {
            Ok(val) => val,
            Err(err) => {
                browser.update(cx, |b, cx| {
                    if let Some(page) = &b.page {
                        page.run_tempest_script(
                            "window.__tempestAgent && window.__tempestAgent.cancelWaits();",
                        );
                    }
                    b.clear_action_verb(cx);
                });
                verify_still_agent_driving(&browser, post_load_epoch, &cancelled, cx)?;
                return Err(err);
            }
        };
    browser.update(cx, |b, cx| b.clear_action_verb(cx));
    verify_still_agent_driving(&browser, post_load_epoch, &cancelled, cx)?;
    let matched = val.get("matched").and_then(|v| v.as_str()).unwrap_or("condition").to_owned();
    // The page's own count starts only once it was woken.
    let elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(browser.read_with(cx, |b, _| WaitResponse {
        tab_id,
        url: b.committed_url().to_owned(),
        title: b.current_title().to_owned(),
        matched,
        elapsed_ms,
    }))
}

pub async fn run_agent_eval(
    browser: Entity<BrowserView>,
    tab_id: String,
    expression: String,
    mcp_config: Option<McpToolConfig>,
    dispatch_epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<EvalResponse, BrowserError> {
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    native::note_agent_input();
    wake_page(&browser, WAKE_TIMEOUT, cx).await;
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let rx = browser.update(cx, |b, cx| {
        b.call_agent_eval(&expression, dispatch_epoch, mcp_config.as_ref(), cx)
    })?;
    let raw = match await_with_timeout(cx, Duration::from_secs(15), rx).await {
        Ok(raw) => raw,
        Err(err) => {
            browser.update(cx, |b, cx| b.clear_action_verb(cx));
            verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
            return Err(err);
        }
    };
    browser.update(cx, |b, cx| b.clear_action_verb(cx));
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let truncated = raw.len() > MAX_EVAL_RESULT_BYTES;
    let value_json = if truncated {
        let mut end = MAX_EVAL_RESULT_BYTES;
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &raw[..end])
    } else {
        raw
    };
    Ok(browser.read_with(cx, |b, _| EvalResponse {
        tab_id,
        url: b.committed_url().to_owned(),
        value_json,
        truncated,
    }))
}

pub struct AgentScreenshotOptions {
    pub element_ref: Option<String>,
    pub selector: Option<String>,
    pub rect: Option<CaptureRect>,
}

pub async fn run_agent_screenshot(
    browser: Entity<BrowserView>,
    tab_id: String,
    opts: AgentScreenshotOptions,
    config_root: PathBuf,
    dispatch_epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<ScreenshotResponse, BrowserError> {
    let AgentScreenshotOptions { element_ref, selector, rect } = opts;
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let epoch = dispatch_epoch;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(driver) =
        browser.read_with(cx, |b, _| b.page.is_none().then(|| b.test_driver.clone()).flatten())
    {
        if let Some(r) = rect {
            validate_caller_capture_rect(r)?;
        }
        let (png, width, height) = driver.screenshot_png()?;
        verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
        let data_base64 = base64_encode(&png);
        let saved = cx
            .background_executor()
            .spawn(async move { save_agent_screenshot_png(&config_root, &png) })
            .await
            .map_err(|e| BrowserError::new(500, "screenshot_failed", e))?;
        verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
        return Ok(browser.read_with(cx, |b, _| ScreenshotResponse {
            tab_id,
            url: b.committed_url().to_owned(),
            path: saved.to_string_lossy().into_owned(),
            mime_type: "image/png".into(),
            width,
            height,
            data_base64,
            page_paused: false,
            pdf_fallback: false,
        }));
    }

    wake_page(&browser, WAKE_TIMEOUT, cx).await;
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    // Serialize screenshot captures per tab so reparenting / overlay hiding never overlap.
    let acquired = browser.update(cx, |b, _| {
        if b.capture_in_flight {
            false
        } else {
            b.capture_in_flight = true;
            true
        }
    });
    if !acquired {
        return Err(BrowserError::conflict(
            "capture_in_progress",
            "A screenshot capture is already in progress on this tab.",
        ));
    }

    let result = run_agent_screenshot_serialized(
        browser.clone(),
        tab_id,
        element_ref,
        selector,
        rect,
        config_root,
        epoch,
        cancelled,
        cx,
    )
    .await;

    browser.update(cx, |b, cx| {
        b.capture_in_flight = false;
        b.place_page(b.is_live());
        b.set_overlay_hidden_for_snapshot(false);
        b.clear_action_verb(cx);
    });
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_agent_screenshot_serialized(
    browser: Entity<BrowserView>,
    tab_id: String,
    element_ref: Option<String>,
    selector: Option<String>,
    rect: Option<CaptureRect>,
    config_root: PathBuf,
    epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<ScreenshotResponse, BrowserError> {
    // 1. Validate caller rect or resolve element/selector rect within pixel budget.
    let zoom = browser.read_with(cx, |b, _| b.current_zoom()).max(0.01);
    let mut capture_rect: Option<Rect> = match rect {
        Some(r) => Some(validate_caller_capture_rect(r)?),
        None => None,
    };
    let mut css_rect: Option<Rect> = capture_rect;
    let mut doc_rect: Option<Rect> = None;
    if capture_rect.is_none() && (element_ref.is_some() || selector.is_some()) {
        if let Some(ref r) = element_ref
            && !is_valid_ref(r)
        {
            return Err(BrowserError::bad_request(format!("Invalid element ref '{r}'.")));
        }
        let rx = browser.update(cx, |b, cx| {
            b.call_agent_helper(
                "rectFor",
                serde_json::json!({ "ref": element_ref, "selector": selector }),
                Some("Measuring screenshot region…".into()),
                cx,
            )
        });
        let val = await_with_timeout(cx, Duration::from_secs(10), rx).await?;
        verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
        let raw_x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let raw_y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let raw_doc_x = val.get("docX").and_then(|v| v.as_f64()).unwrap_or(raw_x);
        let raw_doc_y = val.get("docY").and_then(|v| v.as_f64()).unwrap_or(raw_y);
        let raw_w = val.get("width").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let raw_h = val.get("height").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let bounded_css = clamp_element_capture_rect(raw_x, raw_y, raw_w, raw_h)?;
        let bounded_doc = clamp_element_capture_rect(raw_doc_x, raw_doc_y, raw_w, raw_h)?;
        css_rect = Some(bounded_css);
        doc_rect = Some(bounded_doc);
        capture_rect = Some(clamp_element_capture_rect(
            bounded_css.x * zoom,
            bounded_css.y * zoom,
            bounded_css.width * zoom,
            bounded_css.height * zoom,
        )?);
    }

    verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;

    // 2. The page is running: `wake_page` moved it to the off-screen window if
    // its pane is not drawn, and it stays put while `capture_in_flight`.
    browser.update(cx, |b, cx| {
        b.use_by_agent.touch(Instant::now());
        b.set_overlay_hidden_for_snapshot(true);
        cx.notify();
    });

    // Read synchronous viewport metrics first (never blocks on rAF, so even paused
    // tabs know exact scrollX/scrollY/innerWidth/innerHeight for PDF cropping).
    let mut page_paused = true;
    let mut has_content = true;
    let mut viewport_metrics: Option<(f64, f64, f64, f64)> = None;
    let metrics_rx = browser.update(cx, |b, cx| {
        b.call_agent_helper("viewportMetrics", serde_json::json!({}), None, cx)
    });
    if let Ok(val) = await_with_timeout(cx, Duration::from_secs(2), metrics_rx).await {
        has_content = val.get("hasVisibleContent").and_then(|v| v.as_bool()).unwrap_or(true);
        if let (Some(sx), Some(sy), Some(iw), Some(ih)) = (
            val.get("scrollX").and_then(|v| v.as_f64()),
            val.get("scrollY").and_then(|v| v.as_f64()),
            val.get("innerWidth").and_then(|v| v.as_f64()),
            val.get("innerHeight").and_then(|v| v.as_f64()),
        ) {
            viewport_metrics = Some((sx, sy, iw, ih));
        }
    }

    // Wait briefly for two rAFs so hidden/moved tabs settle before snapshotting.
    // Default `page_paused = true` so a timeout or failure is reported honestly as paused.
    let paint_rx = browser.update(cx, |b, cx| {
        b.call_agent_helper("awaitPaintReady", serde_json::json!({}), None, cx)
    });
    if let Ok(val) = await_with_timeout(cx, Duration::from_secs(2), paint_rx).await {
        page_paused = val.get("visibilityState").and_then(|v| v.as_str()) != Some("visible");
        has_content = val.get("hasVisibleContent").and_then(|v| v.as_bool()).unwrap_or(has_content);
        if let (Some(sx), Some(sy), Some(iw), Some(ih)) = (
            val.get("scrollX").and_then(|v| v.as_f64()),
            val.get("scrollY").and_then(|v| v.as_f64()),
            val.get("innerWidth").and_then(|v| v.as_f64()),
            val.get("innerHeight").and_then(|v| v.as_f64()),
        ) {
            viewport_metrics = Some((sx, sy, iw, ih));
        }
    }

    verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;

    // 3. Take snapshot (with retry in off-screen host + PDF fallback on failure or blank).
    let attempt_shot = |browser: &Entity<BrowserView>, cx: &mut gpui_kit::AsyncWindowContext| {
        browser.read_with(cx, |b, _| b.snapshot_tiff_receiver(capture_rect, Some(1280.0)))
    };

    // Intentional element/rect crops may legitimately be a uniform solid color
    // (e.g. a colored swatch or button); only reject whole-viewport blank captures.
    let reject_blank = capture_rect.is_none() && has_content;
    let force_pdf = std::env::var_os("TEMPEST_FORCE_PDF_FALLBACK").is_some();
    let mut pdf_fallback = false;
    let mut encoded: Option<(Vec<u8>, u32, u32)> = None;

    if !force_pdf {
        let rx = attempt_shot(&browser, cx);
        if let Ok(Ok(tiff)) = await_raw_timeout(cx, Duration::from_secs(5), rx).await {
            verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
            if let Ok((png, w, h, blank)) = cx
                .background_executor()
                .spawn(async move { encode_snapshot_tiff_to_png(&tiff, None) })
                .await
                && !(blank && reject_blank)
            {
                encoded = Some((png, w, h));
            }
        }
    }

    // Retry in off-screen host window if first snapshot failed or looked blank.
    // `run_agent_screenshot` puts the page back.
    if !force_pdf && encoded.is_none() {
        verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
        let moved = browser.read_with(cx, |b, _| {
            b.page.as_ref().is_some_and(|page| !page.is_parked() && page.park())
        });
        if moved {
            cx.background_executor().timer(Duration::from_millis(80)).await;
            verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
            let rx = attempt_shot(&browser, cx);
            if let Ok(Ok(tiff)) = await_raw_timeout(cx, Duration::from_secs(5), rx).await
                && let Ok((png, w, h, blank)) = cx
                    .background_executor()
                    .spawn(async move { encode_snapshot_tiff_to_png(&tiff, None) })
                    .await
                && !(blank && reject_blank)
            {
                encoded = Some((png, w, h));
            }
        }
    }

    // Last-resort fallback: `createPDF` cropped to the requested rect (or viewport)
    // and rasterized/scaled to PNG (`docs/phase0-spikes.md`). Fails closed if
    // document/viewport bounds are unknown so we never capture an unbounded full document.
    if encoded.is_none() {
        verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
        let pdf_rect = match (doc_rect, css_rect, viewport_metrics) {
            (Some(r), _, _) => Some(r),
            (None, Some(r), Some((sx, sy, _, _))) => {
                clamp_element_capture_rect(sx + r.x, sy + r.y, r.width, r.height).ok()
            }
            (None, None, Some((sx, sy, iw, ih))) => {
                // If an unactivated window had not laid out a viewport yet (`<= 2px`),
                // capture a standard 1280x800 viewport slice rather than a 1x1 corner.
                let w = if iw > 2.0 { iw } else { 1280.0 };
                let h = if ih > 2.0 { ih } else { 800.0 };
                clamp_element_capture_rect(sx, sy, w, h).ok()
            }
            // Fail closed rather than rasterizing an unbounded full scrollable document
            // or misplacing a scrolled rect.
            _ => None,
        };
        if let Some(bounded_pdf_rect) = pdf_rect {
            let pdf_rx =
                browser.read_with(cx, |b, _| b.create_pdf_tiff_receiver(Some(bounded_pdf_rect)));
            if let Ok(Ok(tiff)) = await_raw_timeout(cx, Duration::from_secs(5), pdf_rx).await {
                verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;
                if let Ok((png, w, h, blank)) = cx
                    .background_executor()
                    .spawn(async move { encode_snapshot_tiff_to_png(&tiff, Some(1280)) })
                    .await
                    && !(blank && reject_blank)
                {
                    pdf_fallback = true;
                    encoded = Some((png, w, h));
                }
            }
        }
    }

    // Final ownership check before persisting pixels to disk or returning them.
    verify_still_agent_driving(&browser, epoch, &cancelled, cx)?;

    let (png, width, height) = encoded.ok_or_else(|| {
        BrowserError::new(
            500,
            "screenshot_failed",
            "Could not capture a non-blank screenshot of the browser tab.",
        )
    })?;
    let data_base64 = base64_encode(&png);
    let saved = cx
        .background_executor()
        .spawn(async move { save_agent_screenshot_png(&config_root, &png) })
        .await
        .map_err(|err| BrowserError::new(500, "screenshot_failed", err))?;

    // Check one last time before replying; remove file if user took over during disk write.
    if let Err(err) = verify_still_agent_driving(&browser, epoch, &cancelled, cx) {
        let _ = std::fs::remove_file(&saved);
        return Err(err);
    }

    Ok(browser.read_with(cx, |b, _| ScreenshotResponse {
        tab_id,
        url: b.committed_url().to_owned(),
        path: saved.to_string_lossy().into_owned(),
        mime_type: "image/png".into(),
        width,
        height,
        data_base64,
        page_paused,
        pdf_fallback,
    }))
}

pub async fn run_agent_request_user(
    browser: Entity<BrowserView>,
    tab_id: String,
    reason: String,
    url: Option<String>,
    timeout_secs: Option<u64>,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<RequestUserResponse, BrowserError> {
    let limit =
        timeout_secs.unwrap_or(DEFAULT_HANDOFF_TIMEOUT_SECS).clamp(1, MAX_HANDOFF_TIMEOUT_SECS);
    let rx = browser
        .update_in(cx, |b, window, cx| b.begin_user_handoff(reason, url, window, cx))
        .map_err(|_| BrowserError::not_found("tab_not_found", "Browser tab closed."))??;

    let deadline = Instant::now() + Duration::from_secs(limit);
    let mut rx = rx.fuse();
    loop {
        if cancelled.load(Ordering::Acquire) {
            browser.update(cx, |b, _| b.expire_user_handoff());
            return Err(BrowserError::new(499, "cancelled", "Client disconnected during handoff."));
        }
        let now = Instant::now();
        if now >= deadline {
            browser.update(cx, |b, _| b.expire_user_handoff());
            // Never disclose the live login URL/title on timeout while user is still driving.
            return Ok(RequestUserResponse {
                outcome: HandoffOutcome::Timeout,
                tab_id,
                url: String::new(),
                title: String::new(),
                allowed_origins_added: Vec::new(),
            });
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        let timer = cx.background_executor().timer(step).fuse();
        futures::pin_mut!(timer);
        futures::select! {
            res = rx => {
                return match res {
                    Ok(mut resp) => {
                        resp.tab_id = tab_id;
                        Ok(resp)
                    }
                    Err(_) => Ok(RequestUserResponse {
                        outcome: HandoffOutcome::TabClosed,
                        tab_id,
                        url: String::new(),
                        title: String::new(),
                        allowed_origins_added: Vec::new(),
                    }),
                };
            }
            () = timer => {}
        }
    }
}

pub async fn run_agent_navigate(
    browser: Entity<BrowserView>,
    tab_id: String,
    target: NavigateTarget,
    dispatch_epoch: u64,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncWindowContext,
) -> Result<NavigateResponse, BrowserError> {
    verify_still_agent_driving(&browser, dispatch_epoch, &cancelled, cx)?;
    let _live = browser.update(cx, |b, cx| b.hold_live(cx));
    let rx = browser
        .update_in(cx, |b, window, cx| b.start_agent_navigation(target, dispatch_epoch, window, cx))
        .map_err(|_| BrowserError::not_found("tab_not_found", "Browser tab closed."))??;
    if let Some(rx) = rx {
        await_load_or_cancel(cx, Duration::from_secs(30), rx, &cancelled).await?;
    }
    if cancelled.load(Ordering::Acquire)
        || !browser.read_with(cx, |b, _| b.control_state().is_agent_driving())
    {
        return Err(browser.read_with(cx, |b, _| b.state_changed_error()));
    }
    Ok(browser.read_with(cx, |b, _| NavigateResponse {
        tab_id,
        url: b.committed_url().to_owned(),
        title: b.current_title().to_owned(),
        forwarded: None,
    }))
}

async fn await_with_timeout<T>(
    cx: &gpui_kit::AsyncWindowContext,
    limit: Duration,
    rx: oneshot::Receiver<Result<T, BrowserError>>,
) -> Result<T, BrowserError> {
    let timer = cx.background_executor().timer(limit).fuse();
    let rx = rx.fuse();
    futures::pin_mut!(timer, rx);
    futures::select! {
        res = rx => res.unwrap_or_else(|_| Err(BrowserError::new(500, "cancelled", "Browser tab closed."))),
        () = timer => Err(BrowserError::timeout("Timed out waiting for browser operation.")),
    }
}

async fn await_raw_timeout<T>(
    cx: &gpui_kit::AsyncWindowContext,
    limit: Duration,
    rx: oneshot::Receiver<T>,
) -> Result<T, ()> {
    let timer = cx.background_executor().timer(limit).fuse();
    let rx = rx.fuse();
    futures::pin_mut!(timer, rx);
    futures::select! {
        res = rx => res.map_err(|_| ()),
        () = timer => Err(()),
    }
}

async fn await_value_or_cancel(
    cx: &gpui_kit::AsyncWindowContext,
    limit: Duration,
    rx: oneshot::Receiver<Result<serde_json::Value, BrowserError>>,
    cancelled: &AtomicBool,
) -> Result<serde_json::Value, BrowserError> {
    let deadline = Instant::now() + limit;
    let mut rx = rx.fuse();
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(BrowserError::new(499, "cancelled", "Client disconnected."));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(BrowserError::timeout("Timed out waiting for browser condition."));
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        let timer = cx.background_executor().timer(step).fuse();
        futures::pin_mut!(timer);
        futures::select! {
            res = rx => return res.unwrap_or_else(|_| Err(BrowserError::new(500, "cancelled", "Browser tab closed."))),
            () = timer => {}
        }
    }
}

pub async fn await_load_or_cancel(
    cx: &gpui_kit::AsyncWindowContext,
    limit: Duration,
    rx: oneshot::Receiver<Result<(), String>>,
    cancelled: &AtomicBool,
) -> Result<(), BrowserError> {
    let deadline = Instant::now() + limit;
    let mut rx = rx.fuse();
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(BrowserError::new(499, "cancelled", "Client disconnected."));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(BrowserError::timeout("Timed out waiting for page load."));
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        let timer = cx.background_executor().timer(step).fuse();
        futures::pin_mut!(timer);
        futures::select! {
            res = rx => {
                return match res {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) => {
                        if let Some(reason) = err.strip_prefix("origin_not_allowed:") {
                            Err(BrowserError::forbidden("origin_not_allowed", reason))
                        } else if err == "user_driving" {
                            Err(BrowserError::conflict("user_driving", "The user took over this tab."))
                        } else if err == "navigation_superseded" {
                            Err(BrowserError::conflict(
                                "navigation_superseded",
                                "Navigation was superseded by a newer navigation.",
                            ))
                        } else if err == "tab_revoked" {
                            Err(BrowserError::forbidden("tab_revoked", "The user stopped agent control."))
                        } else {
                            Err(BrowserError::new(502, "navigation_failed", err))
                        }
                    }
                    Err(_) => Err(BrowserError::new(500, "cancelled", "Browser tab closed.")),
                };
            }
            () = timer => {}
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl BrowserView {
    pub fn downloads_is_open(&self) -> bool {
        self.downloads_open
    }

    pub fn download_entries(&self, cx: &gpui_kit::App) -> Vec<DownloadEntry> {
        self.download_history.read(cx).entries().to_vec()
    }

    pub fn open_download_for_test(&mut self, entry_id: u64, reveal: bool, cx: &mut Context<Self>) {
        self.open_download(entry_id, reveal, cx);
    }

    pub fn is_picking(&self) -> bool {
        self.picking
    }

    /// The Send bar's agents and chosen agent, if it is open.
    pub fn pick_bar_agents(&self) -> Option<(Vec<PickAgent>, Option<String>)> {
        self.pick_bar.as_ref().map(|bar| (bar.agents.clone(), bar.target.clone()))
    }

    pub fn pick_bar_notice(&self) -> Option<String> {
        self.pick_bar.as_ref().and_then(|bar| bar.notice.clone())
    }

    pub fn pick_note_is_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.pick_bar
            .as_ref()
            .is_some_and(|bar| bar.note.read(cx).focus_handle(cx).is_focused(window))
    }

    pub fn choose_pick_agent(&mut self, id: &str) {
        if let Some(bar) = &mut self.pick_bar {
            bar.target = Some(id.to_owned());
        }
    }

    pub fn markdown_ask_state(
        &self,
    ) -> Option<(MarkdownSelection, Vec<PickAgent>, Option<String>)> {
        self.markdown_ask
            .as_ref()
            .map(|bar| (bar.selection.clone(), bar.agents.clone(), bar.target.clone()))
    }

    /// Where a markdown viewer will put its page back to when it is loaded again.
    pub fn markdown_scroll(&self) -> Option<ScrollAnchor> {
        self.viewer.as_ref().and_then(|viewer| viewer.scroll.clone())
    }

    pub fn markdown_ask_notice(&self) -> Option<String> {
        self.markdown_ask.as_ref().and_then(|bar| bar.notice.clone())
    }

    pub fn markdown_question_is_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.markdown_ask
            .as_ref()
            .is_some_and(|bar| bar.question.read(cx).focus_handle(cx).is_focused(window))
    }

    pub fn focus_markdown_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = &self.markdown_ask {
            bar.question.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub fn choose_markdown_ask_agent(&mut self, id: &str) {
        if let Some(bar) = &mut self.markdown_ask {
            bar.target = Some(id.to_owned());
        }
    }

    pub fn trigger_markdown_ask(&mut self, submit: bool, cx: &mut Context<Self>) {
        self.send_markdown_ask(submit, cx);
    }

    pub fn trigger_markdown_copy(&mut self, cx: &mut Context<Self>) {
        self.copy_markdown_ask(cx);
    }

    pub fn markdown_ask_is_pinned(&self) -> bool {
        self.markdown_ask.as_ref().is_some_and(|bar| bar.pinned)
    }

    pub fn markdown_preview_url(&self) -> Option<String> {
        self.markdown_preview_url.borrow().clone()
    }

    pub fn find_is_open(&self) -> bool {
        self.find.is_some()
    }

    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// The address whose failure is being shown.
    pub fn failed_address(&self) -> Option<&str> {
        self.failure.as_ref().map(|failure| failure.url.as_str())
    }

    pub fn address_is_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.address.read(cx).focus_handle(cx).is_focused(window)
    }

    pub fn set_downloads_dir(&mut self, dir: PathBuf) {
        self.downloads_dir = dir;
    }

    /// How many navigations have begun: what a failure is sent with.
    pub fn navigation(&self) -> u64 {
        self.navigation.get()
    }
}

#[cfg(test)]
mod page_move_tests {
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use super::{AGENT_IDLE, AgentUse, PageMove, page_move};

    #[test]
    fn a_long_action_keeps_the_page_until_it_ends_and_the_idle_time_after() {
        let page = Rc::new(AgentUse::new(true));
        let much_later = Instant::now() + Duration::from_secs(600);
        assert!(!page.is_current(much_later));
        let (wait, load) = (AgentUse::hold(&page), AgentUse::hold(&page));
        drop(wait);
        assert!(page.is_current(much_later), "the other action is under way");
        drop(load);
        // Nothing is left of the time the actions could have taken.
        let ended = Instant::now();
        assert!(page.is_current(ended));
        assert!(!page.is_current(ended + AGENT_IDLE));
    }

    #[test]
    fn a_page_no_agent_opened_is_not_in_use() {
        assert!(!AgentUse::new(false).is_current(Instant::now()));
    }

    #[test]
    fn a_page_in_use_runs_off_screen_only_while_its_pane_is_not_drawn() {
        // (parked, drawn, live)
        assert_eq!(page_move(false, false, true, false), PageMove::Park);
        assert_eq!(page_move(true, false, true, false), PageMove::Stay);
        assert_eq!(page_move(true, true, true, false), PageMove::Return);
        assert_eq!(page_move(false, true, true, false), PageMove::Stay);
    }

    #[test]
    fn a_page_no_agent_uses_goes_back_and_is_left_alone() {
        assert_eq!(page_move(true, false, false, false), PageMove::Return);
        assert_eq!(page_move(true, true, false, false), PageMove::Return);
        assert_eq!(page_move(false, false, false, false), PageMove::Stay);
        assert_eq!(page_move(false, true, false, false), PageMove::Stay);
    }

    #[test]
    fn a_page_stays_put_during_a_screenshot() {
        for (parked, drawn, live) in
            [(false, false, true), (true, true, true), (true, false, false)]
        {
            assert_eq!(page_move(parked, drawn, live, true), PageMove::Stay);
        }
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
        // Find, find again, zoom, reload, the address field, copying the URL and picking.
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
                "cmd-shift-c",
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
    use tempest_core::browser::console::{CONSOLE_MESSAGE_HANDLER, MAX_CONSOLE_MESSAGE_BYTES};
    use tempest_core::browser::pick::{CONTENT_WORLD, MESSAGE_HANDLER, Rect};
    use tempest_core::browser::policy::{
        AllowedLoopbackEndpoint, OriginDecision, WEBKIT_DENY_ALL_RULE_LIST_JSON,
        check_agent_origin_with_loopback_scope, check_host_tab_destination,
        webkit_loopback_rule_list_json,
    };
    use tempest_core::browser::{
        AGENT_OVERLAY_SCRIPT, CONSOLE_SHIM_SCRIPT, ContextHit, ContextMenuAction, ContextMenuInput,
        ContextMenuItem, MAX_BRIDGE_MESSAGE_BYTES, PAGE_BRIDGE_SCRIPT, PageScriptMessage, PaneKind,
        WK_COPY_IMAGE, WK_OPEN_IMAGE_NEW_WINDOW, WK_OPEN_LINK, WK_OPEN_LINK_NEW_WINDOW,
        is_download, page_may_go_to, page_may_go_to_confined, plan_context_menu,
    };
    use tempest_core::markdown::{ScrollAnchor, SelectionMessage, is_same_document_url};

    use super::{
        DataStoreKind, DownloadReply, MAX_MESSAGES_PER_SECOND, NavigationGate, PageEvent,
        PageOptions, PageState,
    };
    use tempest_ui::theme;

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    thread_local! {
        /// Cached per-worktree persistent `WKWebsiteDataStore` instances (macOS 14+).
        static WORKTREE_STORES: RefCell<HashMap<uuid::Uuid, Retained<AnyObject>>> =
            RefCell::new(HashMap::new());
        /// Lazily created off-screen borderless `NSWindow` where the pages agents
        /// use run while their panes are not drawn (`docs/phase0-spikes.md`).
        static HOST_WINDOW: RefCell<Option<Retained<AnyObject>>> =
            const { RefCell::new(None) };
        /// Pre-compiled static default-deny `WKContentRuleList` (`.*` -> `block`)
        /// installed synchronously on revocation before SSH listener teardown.
        static DENY_ALL_RULE_LIST: RefCell<Option<Retained<AnyObject>>> =
            const { RefCell::new(None) };
        static DENY_ALL_COMPILE_IN_FLIGHT: Cell<bool> = const { Cell::new(false) };
    }

    fn ensure_deny_all_rule_list() {
        let already_ready = DENY_ALL_RULE_LIST.with(|slot| slot.borrow().is_some());
        if already_ready {
            return;
        }
        let in_flight = DENY_ALL_COMPILE_IN_FLIGHT.with(|c| {
            let busy = c.get();
            c.set(true);
            busy
        });
        if in_flight {
            return;
        }
        let (Some(ns_id), Some(ns_json)) =
            (ns_string("tempest-loopback-deny-all"), ns_string(WEBKIT_DENY_ALL_RULE_LIST_JSON))
        else {
            DENY_ALL_COMPILE_IN_FLIGHT.with(|c| c.set(false));
            return;
        };
        let block = RcBlock::new(move |rule_list: *mut AnyObject, err: *mut AnyObject| {
            DENY_ALL_COMPILE_IN_FLIGHT.with(|c| c.set(false));
            if !rule_list.is_null() && err.is_null() {
                // SAFETY: WebKit invokes the completion handler on the main thread
                // with a live `WKContentRuleList`.
                if let Some(retained) = unsafe { Retained::retain(rule_list) } {
                    DENY_ALL_RULE_LIST.with(|slot| {
                        *slot.borrow_mut() = Some(retained);
                    });
                }
            } else if !err.is_null() {
                let desc = unsafe {
                    let d: *mut AnyObject = msg_send![err, localizedDescription];
                    text_of(d)
                };
                eprintln!("tempest: failed pre-compiling deny-all WKContentRuleList: {desc}");
            }
        });
        // SAFETY: `WKContentRuleListStore.defaultStore` runs on the main thread.
        unsafe {
            let store: *mut AnyObject = msg_send![class!(WKContentRuleListStore), defaultStore];
            if !store.is_null() {
                let _: () = msg_send![
                    store,
                    compileContentRuleListForIdentifier: &*ns_id,
                    encodedContentRuleList: &*ns_json,
                    completionHandler: &*block
                ];
            } else {
                DENY_ALL_COMPILE_IN_FLIGHT.with(|c| c.set(false));
            }
        }
    }

    struct RuleListState {
        id: String,
        last_json: Option<String>,
        desired_gen: u64,
        applied_gen: u64,
        failed: bool,
        pending_url: Option<String>,
    }

    pub(super) struct Page {
        view: Option<NativeView>,
        web_view: Retained<AnyObject>,
        /// The web view holds its delegates weakly; this keeps the one
        /// object that is all three of them.
        delegate: Retained<Delegate>,
        /// Dedicated unprivileged message handler registered ONLY in
        /// `WKContentWorld.pageWorld` under `tempestConsole`. Page scripts
        /// can never reach `delegate`.
        console_delegate: Option<Retained<ConsoleDelegate>>,
        /// The content world of Tempest's own scripts (picker + agent overlay),
        /// which page scripts cannot see into.
        world: Retained<AnyObject>,
        /// `WKContentRuleList` synchronization state for host loopback confinement
        /// across subresources, redirects, fetch/XHR, WebSockets, and subframes.
        rule_list: Rc<RefCell<RuleListState>>,
        /// Where the page came from while it is in the off-screen window.
        home: RefCell<Option<Home>>,
    }

    /// Where a page in the off-screen window belongs.
    struct Home {
        /// The view GPUI keeps the page in: hidden when the pane is not drawn.
        container: Retained<AnyObject>,
        frame: CgRect,
        /// The page had the keyboard in its window.
        had_keyboard: bool,
    }

    /// Where a page sits in the off-screen window. GPUI lays a page out at or
    /// before its container's origin, never here, so a page found elsewhere
    /// has been given a new frame by GPUI in the meantime.
    const PARKED_ORIGIN: f64 = 16.0;

    /// `CGPoint`, as AppKit takes it.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgPoint {
        x: f64,
        y: f64,
    }

    // SAFETY: the layout and encoding of CGPoint on a 64-bit Mac.
    unsafe impl Encode for CgPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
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
    pub struct Request(Retained<AnyObject>);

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
        /// Agent-driving navigation origin gate, shared with `BrowserView`.
        nav_gate: Rc<RefCell<NavigationGate>>,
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

    thread_local! {
        /// Set while an agent's own click is handed to its page, which the
        /// input gate otherwise keeps from it.
        static AGENT_CLICKING: Cell<bool> = const { Cell::new(false) };
        /// Whether an agent, rather than the user, was the last to act on a
        /// page. Decides whose paste menu [`dismiss_agents_paste_menus`] sees.
        static LAST_INPUT_BY_AGENT: Cell<bool> = const { Cell::new(false) };
    }

    /// Close the "Paste" menu WebKit opens when a page an agent acts on reads
    /// the clipboard. Nobody may see it, and the page stands still until it is
    /// closed. The page is told it may not read the clipboard.
    fn dismiss_agents_paste_menus() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let block = RcBlock::new(|note: *mut AnyObject| {
                if !LAST_INPUT_BY_AGENT.get() {
                    return;
                }
                // SAFETY: AppKit posts this on the main thread, about a live
                // NSMenu.
                unsafe {
                    let menu: *mut AnyObject = msg_send![note, object];
                    let owner: *mut AnyObject = msg_send![menu, delegate];
                    if owner.is_null()
                        || (*owner).class().name().to_bytes() != b"WKDOMPasteMenuDelegate"
                    {
                        return;
                    }
                    // Not at once: a menu still opening ignores it. In the
                    // common modes, which a menu's own loop runs.
                    let Some(modes) = ns_string("kCFRunLoopCommonModes") else { return };
                    let modes: Retained<AnyObject> =
                        msg_send![class!(NSArray), arrayWithObject: &*modes];
                    let _: () = msg_send![
                        menu,
                        performSelector: sel!(cancelTrackingWithoutAnimation),
                        withObject: std::ptr::null_mut::<AnyObject>(),
                        afterDelay: 0f64,
                        inModes: &*modes
                    ];
                }
            });
            // SAFETY: main thread. The centre copies the block, and the
            // observer is kept for as long as the app runs.
            unsafe {
                let center: *mut AnyObject = msg_send![class!(NSNotificationCenter), defaultCenter];
                let Some(name) = ns_string("NSMenuDidBeginTrackingNotification") else { return };
                let observer: Retained<AnyObject> = msg_send![
                    center,
                    addObserverForName: &*name,
                    object: std::ptr::null_mut::<AnyObject>(),
                    queue: std::ptr::null_mut::<AnyObject>(),
                    usingBlock: &*block
                ];
                std::mem::forget(observer);
            }
        });
    }

    /// Note that an agent acts on a page.
    pub fn note_agent_input() {
        dismiss_agents_paste_menus();
        LAST_INPUT_BY_AGENT.set(true);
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
            /// Check whether `this` TempestWebView is currently in `AgentDriving` state.
            unsafe fn is_agent_driving_view(this: &AnyObject) -> bool {
                unsafe {
                    let delegate: *mut AnyObject = msg_send![this, UIDelegate];
                    if delegate.is_null() {
                        return false;
                    }
                    let responds: Bool = msg_send![
                        delegate,
                        respondsToSelector: sel!(tempestWebViewIsAgentDriving:)
                    ];
                    if !responds.as_bool() {
                        return false;
                    }
                    let driving: Bool = msg_send![delegate, tempestWebViewIsAgentDriving: this];
                    driving.as_bool()
                }
            }

            macro_rules! gated_input_event {
                ($fn_name:ident, $sel:ident) => {
                    extern "C-unwind" fn $fn_name(
                        this: &AnyObject,
                        _cmd: Sel,
                        event: *mut AnyObject,
                    ) {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                            if is_agent_driving_view(this) {
                                if !AGENT_CLICKING.get() {
                                    return;
                                }
                            } else {
                                LAST_INPUT_BY_AGENT.set(false);
                            }
                            let _: () = msg_send![super(this, class!(WKWebView)), $sel: event];
                        }));
                    }
                };
            }

            // Native AppKit input gate: swallows trusted mouse/keyboard input across
            // every frame (including cross-origin and dynamic iframes) while
            // `AgentDriving` is active, leaving `scrollWheel:` untouched so the user
            // can always scroll and click GPUI takeover controls.
            gated_input_event!(gated_mouse_down, mouseDown);
            gated_input_event!(gated_mouse_up, mouseUp);
            gated_input_event!(gated_mouse_dragged, mouseDragged);
            gated_input_event!(gated_right_mouse_down, rightMouseDown);
            gated_input_event!(gated_right_mouse_up, rightMouseUp);
            gated_input_event!(gated_other_mouse_down, otherMouseDown);
            gated_input_event!(gated_other_mouse_up, otherMouseUp);
            gated_input_event!(gated_key_down, keyDown);
            gated_input_event!(gated_key_up, keyUp);

            extern "C-unwind" fn gated_perform_key_equivalent(
                this: &AnyObject,
                _cmd: Sel,
                event: *mut AnyObject,
            ) -> Bool {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                    if is_agent_driving_view(this) {
                        return Bool::NO;
                    }
                    LAST_INPUT_BY_AGENT.set(false);
                    msg_send![super(this, class!(WKWebView)), performKeyEquivalent: event]
                }))
                .unwrap_or(Bool::NO)
            }

            extern "C-unwind" fn gated_accepts_first_responder(
                this: &AnyObject,
                _cmd: Sel,
            ) -> Bool {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                    if is_agent_driving_view(this) {
                        return Bool::NO;
                    }
                    msg_send![super(this, class!(WKWebView)), acceptsFirstResponder]
                }))
                .unwrap_or(Bool::NO)
            }

            // SAFETY: selectors match AppKit NSView / NSResponder signatures.
            unsafe {
                builder.add_method(
                    sel!(willOpenMenu:withEvent:),
                    will_open_menu as extern "C-unwind" fn(_, Sel, *mut AnyObject, *mut AnyObject),
                );
                builder.add_method(
                    sel!(mouseDown:),
                    gated_mouse_down as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(mouseUp:),
                    gated_mouse_up as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(mouseDragged:),
                    gated_mouse_dragged as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(rightMouseDown:),
                    gated_right_mouse_down as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(rightMouseUp:),
                    gated_right_mouse_up as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(otherMouseDown:),
                    gated_other_mouse_down as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(otherMouseUp:),
                    gated_other_mouse_up as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(keyDown:),
                    gated_key_down as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(keyUp:),
                    gated_key_up as extern "C-unwind" fn(_, Sel, *mut AnyObject),
                );
                builder.add_method(
                    sel!(performKeyEquivalent:),
                    gated_perform_key_equivalent
                        as extern "C-unwind" fn(_, Sel, *mut AnyObject) -> Bool,
                );
                builder.add_method(
                    sel!(acceptsFirstResponder),
                    gated_accepts_first_responder as extern "C-unwind" fn(_, Sel) -> Bool,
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

    const CONSOLE_CHANNEL_CAPACITY: usize = 256;

    struct ConsoleIvars {
        console_tx: RefCell<futures::channel::mpsc::Sender<String>>,
        web_view_id: Cell<*const AnyObject>,
        paused: Rc<Cell<bool>>,
        dropped: Rc<Cell<usize>>,
        window_start: Cell<Instant>,
        window_count: Cell<usize>,
    }

    define_class!(
        /// Unprivileged `WKScriptMessageHandler` registered ONLY in
        /// `WKContentWorld.pageWorld` under `tempestConsole`. Page JavaScript
        /// can only post passive console/failed-request JSON here; it can never
        /// invoke privileged handlers on `TempestBrowserDelegate`.
        ///
        /// Enforces capture pause, per-second rate limiting, and bounded channel
        /// backpressure BEFORE copying `NSString` contents so a noisy page can
        /// never exhaust memory or starve navigation/UI events.
        // SAFETY: NSObject has no subclassing requirements, and `ConsoleDelegate`
        // does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TempestConsoleDelegate"]
        #[ivars = ConsoleIvars]
        struct ConsoleDelegate;

        impl ConsoleDelegate {
            #[unsafe(method(userContentController:didReceiveScriptMessage:))]
            fn console_message(&self, _: *mut AnyObject, message: *mut AnyObject) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if message.is_null() {
                        return;
                    }
                    // Drop immediately while paused (e.g. UserDriving) before copying any NSString.
                    if self.ivars().paused.get() {
                        return;
                    }
                    // Enforce native per-second budget before copying or queueing.
                    let now = Instant::now();
                    if now.duration_since(self.ivars().window_start.get()) >= Duration::from_secs(1) {
                        self.ivars().window_start.set(now);
                        self.ivars().window_count.set(0);
                    }
                    let count = self.ivars().window_count.get();
                    if count >= MAX_MESSAGES_PER_SECOND as usize {
                        self.ivars().dropped.set(self.ivars().dropped.get().saturating_add(1));
                        return;
                    }
                    self.ivars().window_count.set(count + 1);

                    // SAFETY: `message` is a live WKScriptMessage; verify view identity
                    // and bound NSString length before copying.
                    let text = unsafe {
                        let expected = self.ivars().web_view_id.get();
                        let sender_view: *mut AnyObject = msg_send![message, webView];
                        if expected.is_null() || !std::ptr::eq(sender_view.cast_const(), expected) {
                            return;
                        }
                        let body: *mut AnyObject = msg_send![message, body];
                        let is_str: Bool = if body.is_null() {
                            Bool::NO
                        } else {
                            msg_send![body, isKindOfClass: class!(NSString)]
                        };
                        if !is_str.as_bool() {
                            return;
                        }
                        let utf16_len: usize = msg_send![body, length];
                        if utf16_len > MAX_CONSOLE_MESSAGE_BYTES {
                            return;
                        }
                        text_of(body)
                    };
                    if let Ok(mut tx) = self.ivars().console_tx.try_borrow_mut()
                        && tx.try_send(text).is_err()
                    {
                        self.ivars().dropped.set(self.ivars().dropped.get().saturating_add(1));
                    }
                }));
            }
        }
    );

    impl ConsoleDelegate {
        fn new(
            console_tx: futures::channel::mpsc::Sender<String>,
            paused: Rc<Cell<bool>>,
            dropped: Rc<Cell<usize>>,
            main: MainThreadMarker,
        ) -> Retained<Self> {
            let this = Self::alloc(main).set_ivars(ConsoleIvars {
                console_tx: RefCell::new(console_tx),
                web_view_id: Cell::new(std::ptr::null()),
                paused,
                dropped,
                window_start: Cell::new(Instant::now()),
                window_count: Cell::new(0),
            });
            // SAFETY: NSObject's `init`.
            unsafe { msg_send![super(this), init] }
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
            #[unsafe(method(tempestWebViewIsAgentDriving:))]
            fn is_agent_driving_view(&self, _: *mut AnyObject) -> Bool {
                Bool::new(self.ivars().nav_gate.borrow().agent_driving)
            }

            /// A navigation failed before its page began to arrive: no
            /// such host, a refused connection, no network.
            #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
            fn failed(
                &self,
                _: *mut AnyObject,
                navigation: *mut AnyObject,
                error: *mut AnyObject,
            ) {
                self.report_failed(navigation, error);
            }

            #[unsafe(method(webView:didFailNavigation:withError:))]
            fn failed_committed(
                &self,
                _: *mut AnyObject,
                navigation: *mut AnyObject,
                error: *mut AnyObject,
            ) {
                self.report_failed(navigation, error);
            }

            #[unsafe(method(webViewWebContentProcessDidTerminate:))]
            fn content_process_terminated(&self, _: *mut AnyObject) {
                self.tell(PageEvent::ProcessTerminated);
            }

            /// A navigation of the whole page began, whoever asked for it.
            #[unsafe(method(webView:didStartProvisionalNavigation:))]
            fn started(&self, _: *mut AnyObject, navigation: *mut AnyObject) {
                self.began(navigation);
                self.tell(PageEvent::ProvisionalStarted {
                    navigation: self.ivars().navigations.get(),
                });
            }

            #[unsafe(method(webView:didCommitNavigation:))]
            fn committed(&self, _: *mut AnyObject, navigation: *mut AnyObject) {
                if !self.is_latest(navigation) {
                    return;
                }
                if let Ok(mut context) = self.ivars().last_context.try_borrow_mut() {
                    context.take();
                }
                self.tell(PageEvent::Committed {
                    navigation: self.ivars().navigations.get(),
                });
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
                let (policy, open_link, origin_blocked) = unsafe {
                    let request: *mut AnyObject = msg_send![action, request];
                    let url: *mut AnyObject =
                        if request.is_null() { request } else { msg_send![request, URL] };
                    let address = address_of(url);
                    let target_frame: *mut AnyObject = msg_send![action, targetFrame];
                    let main_frame = target_frame.is_null() || {
                        let main: Bool = msg_send![target_frame, isMainFrame];
                        main.as_bool()
                    };
                    let gate = self.ivars().nav_gate.borrow();
                    if main_frame
                        && let Some(expected) = self.ivars().markdown_preview_url.borrow().as_deref()
                        && !is_same_document_url(&address, expected)
                    {
                        let external = (!address.is_empty() && page_may_go_to(&address))
                            .then_some(address);
                        (CANCEL, external, None)
                    } else if !address.is_empty()
                        && let Some(scope) = gate.allowed_loopback_endpoints.as_deref()
                        && let OriginDecision::Denied { reason } = check_host_tab_destination(
                            &address,
                            scope,
                            &gate.combined_extra_allowed_origins(),
                        )
                    {
                        (CANCEL, None, main_frame.then_some((address, reason)))
                    } else if main_frame && !address.is_empty() && gate.agent_driving {
                        match check_agent_origin_with_loopback_scope(
                            &address,
                            &gate.allowed_origins,
                            gate.automation.as_ref(),
                            gate.allowed_loopback_endpoints.as_deref(),
                        ) {
                            OriginDecision::Allowed => (ALLOW, None, None),
                            OriginDecision::Denied { reason } => (CANCEL, None, Some((address, reason))),
                        }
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
                        (policy, None, None)
                    }
                };
                if let Some(url) = open_link {
                    self.tell(PageEvent::OpenLink(url));
                }
                if let Some((url, reason)) = origin_blocked {
                    self.tell(PageEvent::OriginBlocked {
                        url,
                        reason,
                        navigation: self.ivars().navigations.get(),
                    });
                }
                decide.call((policy,));
            }

            /// Whether what came back is shown or saved.
            ///
            /// Also enforces the final main-frame response URL against the agent
            /// origin gate before ALLOW or DOWNLOAD so a redirect or handoff
            /// transition can never commit an unapproved origin while AgentDriving.
            #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
            fn decide_response(
                &self,
                _: *mut AnyObject,
                response: *mut AnyObject,
                decide: &Block<dyn Fn(isize)>,
            ) {
                // SAFETY: `response` is a live WKNavigationResponse; only an
                // HTTP response is asked for a header.
                let (policy, origin_blocked) = unsafe {
                    let can_show: Bool = msg_send![response, canShowMIMEType];
                    let main_frame: Bool = msg_send![response, isForMainFrame];
                    let answer: *mut AnyObject = msg_send![response, response];
                    let resp_url = if answer.is_null() {
                        String::new()
                    } else {
                        let url_obj: *mut AnyObject = msg_send![answer, URL];
                        address_of(url_obj)
                    };
                    let gate = self.ivars().nav_gate.borrow();
                    if !resp_url.is_empty()
                        && let Some(scope) = gate.allowed_loopback_endpoints.as_deref()
                        && let OriginDecision::Denied { reason } = check_host_tab_destination(
                            &resp_url,
                            scope,
                            &gate.combined_extra_allowed_origins(),
                        )
                    {
                        (CANCEL, main_frame.as_bool().then_some((resp_url, reason)))
                    } else if main_frame.as_bool() && !resp_url.is_empty() && gate.agent_driving {
                        if let OriginDecision::Denied { reason } =
                            check_agent_origin_with_loopback_scope(
                                &resp_url,
                                &gate.allowed_origins,
                                gate.automation.as_ref(),
                                gate.allowed_loopback_endpoints.as_deref(),
                            )
                        {
                            (CANCEL, Some((resp_url, reason)))
                        } else {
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
                            let dl = is_download(
                                can_show.as_bool(),
                                main_frame.as_bool(),
                                disposition.as_deref(),
                            );
                            (if dl { DOWNLOAD } else { ALLOW }, None)
                        }
                    } else {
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
                        let dl = is_download(
                            can_show.as_bool(),
                            main_frame.as_bool(),
                            disposition.as_deref(),
                        );
                        (if dl { DOWNLOAD } else { ALLOW }, None)
                    }
                };
                if let Some((url, reason)) = origin_blocked {
                    self.tell(PageEvent::OriginBlocked {
                        url,
                        reason,
                        navigation: self.ivars().navigations.get(),
                    });
                }
                decide.call((policy,));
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

            #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
            fn js_alert(
                &self,
                web_view: *mut AnyObject,
                message: *mut AnyObject,
                _: *mut AnyObject,
                done: &Block<dyn Fn()>,
            ) {
                let text = text_of(message);
                if self.ivars().nav_gate.borrow().agent_driving {
                    self.tell(PageEvent::JsDialog { kind: "alert", message: text });
                    done.call(());
                    return;
                }
                let done = done.copy();
                // SAFETY: Non-blocking AppKit NSAlert sheet on main thread.
                unsafe {
                    let alert: Retained<AnyObject> = msg_send![class!(NSAlert), new];
                    if let Some(title) = ns_string("Page Alert") {
                        let _: () = msg_send![&*alert, setMessageText: &*title];
                    }
                    if let Some(body) = ns_string(&text) {
                        let _: () = msg_send![&*alert, setInformativeText: &*body];
                    }
                    if let Some(ok) = ns_string("OK") {
                        let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*ok];
                    }
                    let win: *mut AnyObject =
                        if web_view.is_null() { std::ptr::null_mut() } else { msg_send![web_view, window] };
                    if !win.is_null() {
                        let handler = RcBlock::new(move |_resp: isize| {
                            done.call(());
                        });
                        let _: () = msg_send![
                            &*alert,
                            beginSheetModalForWindow: win,
                            completionHandler: &*handler
                        ];
                    } else {
                        // Never block the app with synchronous `runModal` from an
                        // unselected/detached web view.
                        self.tell(PageEvent::JsDialog { kind: "alert", message: text });
                        done.call(());
                    }
                }
            }

            #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
            fn js_confirm(
                &self,
                web_view: *mut AnyObject,
                message: *mut AnyObject,
                _: *mut AnyObject,
                done: &Block<dyn Fn(Bool)>,
            ) {
                let text = text_of(message);
                if self.ivars().nav_gate.borrow().agent_driving {
                    self.tell(PageEvent::JsDialog { kind: "confirm", message: text });
                    done.call((Bool::NO,));
                    return;
                }
                let done = done.copy();
                // NSAlertFirstButtonReturn == 1000.
                const FIRST_BUTTON: isize = 1000;
                // SAFETY: Non-blocking AppKit NSAlert sheet on main thread.
                unsafe {
                    let alert: Retained<AnyObject> = msg_send![class!(NSAlert), new];
                    if let Some(title) = ns_string("Confirm") {
                        let _: () = msg_send![&*alert, setMessageText: &*title];
                    }
                    if let Some(body) = ns_string(&text) {
                        let _: () = msg_send![&*alert, setInformativeText: &*body];
                    }
                    if let Some(ok) = ns_string("OK") {
                        let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*ok];
                    }
                    if let Some(cancel) = ns_string("Cancel") {
                        let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*cancel];
                    }
                    let win: *mut AnyObject =
                        if web_view.is_null() { std::ptr::null_mut() } else { msg_send![web_view, window] };
                    if !win.is_null() {
                        let handler = RcBlock::new(move |resp: isize| {
                            done.call((Bool::new(resp == FIRST_BUTTON),));
                        });
                        let _: () = msg_send![
                            &*alert,
                            beginSheetModalForWindow: win,
                            completionHandler: &*handler
                        ];
                    } else {
                        self.tell(PageEvent::JsDialog { kind: "confirm", message: text });
                        done.call((Bool::NO,));
                    }
                }
            }

            #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
            fn js_prompt(
                &self,
                web_view: *mut AnyObject,
                prompt: *mut AnyObject,
                default_text: *mut AnyObject,
                _: *mut AnyObject,
                done: &Block<dyn Fn(*mut AnyObject)>,
            ) {
                let text = text_of(prompt);
                if self.ivars().nav_gate.borrow().agent_driving {
                    self.tell(PageEvent::JsDialog { kind: "prompt", message: text });
                    done.call((std::ptr::null_mut(),));
                    return;
                }
                let default_str = text_of(default_text);
                let done = done.copy();
                const FIRST_BUTTON: isize = 1000;
                // SAFETY: Non-blocking AppKit NSAlert sheet with NSTextField accessory.
                unsafe {
                    let alert: Retained<AnyObject> = msg_send![class!(NSAlert), new];
                    if let Some(title) = ns_string("Prompt") {
                        let _: () = msg_send![&*alert, setMessageText: &*title];
                    }
                    if let Some(body) = ns_string(&text) {
                        let _: () = msg_send![&*alert, setInformativeText: &*body];
                    }
                    if let Some(ok) = ns_string("OK") {
                        let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*ok];
                    }
                    if let Some(cancel) = ns_string("Cancel") {
                        let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*cancel];
                    }
                    let field_alloc: Allocated<AnyObject> = msg_send![class!(NSTextField), alloc];
                    let frame = CgRect { x: 0., y: 0., width: 260., height: 24. };
                    let field: Retained<AnyObject> = msg_send![field_alloc, initWithFrame: frame];
                    if let Some(def) = ns_string(&default_str) {
                        let _: () = msg_send![&*field, setStringValue: &*def];
                    }
                    let _: () = msg_send![&*alert, setAccessoryView: &*field];
                    let win: *mut AnyObject =
                        if web_view.is_null() { std::ptr::null_mut() } else { msg_send![web_view, window] };
                    if !win.is_null() {
                        let field_cb = field.clone();
                        let handler = RcBlock::new(move |resp: isize| {
                            if resp == FIRST_BUTTON {
                                let val: *mut AnyObject = msg_send![&*field_cb, stringValue];
                                done.call((val,));
                            } else {
                                done.call((std::ptr::null_mut(),));
                            }
                        });
                        let _: () = msg_send![
                            &*alert,
                            beginSheetModalForWindow: win,
                            completionHandler: &*handler
                        ];
                    } else {
                        self.tell(PageEvent::JsDialog { kind: "prompt", message: text });
                        done.call((std::ptr::null_mut(),));
                    }
                }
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
            nav_gate: Rc<RefCell<NavigationGate>>,
            main: MainThreadMarker,
        ) -> Retained<Self> {
            let latest = RefCell::new(None);
            let this = Self::alloc(main).set_ivars(Ivars {
                events,
                navigations,
                markdown_preview_url,
                confined_file_url,
                nav_gate,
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

        fn report_failed(&self, navigation: *mut AnyObject, error: *mut AnyObject) {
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

    fn responds(object: &AnyObject, selector: Sel) -> bool {
        // SAFETY: plain ObjC introspection.
        let answer: Bool = unsafe { msg_send![object, respondsToSelector: selector] };
        answer.as_bool()
    }

    fn ns_uuid(id: uuid::Uuid) -> Option<Retained<AnyObject>> {
        let s = ns_string(&id.to_string())?;
        // SAFETY: NSUUID initWithUUIDString: returns a valid retained object for canonical UUID strings.
        unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(NSUUID), alloc];
            msg_send![alloc, initWithUUIDString: &*s]
        }
    }

    /// Obtain or create a cached isolated `WKWebsiteDataStore` for `id` (macOS 14+),
    /// falling back to `nonPersistentDataStore` on macOS 13.
    fn website_data_store(kind: DataStoreKind) -> Option<Retained<AnyObject>> {
        // SAFETY: WebKit class calls on the main thread; newer selectors checked first.
        unsafe {
            match kind {
                DataStoreKind::Default => None,
                DataStoreKind::Ephemeral => {
                    let store: *mut AnyObject =
                        msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
                    Retained::retain(store)
                }
                DataStoreKind::Persistent(id) => {
                    if let Some(cached) = WORKTREE_STORES.with(|m| m.borrow().get(&id).cloned()) {
                        return Some(cached);
                    }
                    let cls: &AnyClass = class!(WKWebsiteDataStore);
                    let cls_obj: *const AnyObject = (cls as *const AnyClass).cast();
                    let supports_id: Bool = msg_send![
                        cls_obj,
                        respondsToSelector: sel!(dataStoreForIdentifier:)
                    ];
                    let store = if supports_id.as_bool()
                        && let Some(uuid_obj) = ns_uuid(id)
                    {
                        let raw: *mut AnyObject =
                            msg_send![cls, dataStoreForIdentifier: &*uuid_obj];
                        Retained::retain(raw)
                    } else {
                        let raw: *mut AnyObject = msg_send![cls, nonPersistentDataStore];
                        Retained::retain(raw)
                    };
                    if let Some(ref store) = store {
                        WORKTREE_STORES.with(|m| {
                            m.borrow_mut().insert(id, store.clone());
                        });
                    }
                    store
                }
            }
        }
    }

    /// Wipe all cookies/storage for a worktree's isolated agent `WKWebsiteDataStore`
    /// and (only when `remove_identifier` is true, after all views using the store
    /// have been released) remove its persistent identifier on macOS 14+.
    pub fn clear_worktree_data_store(
        id: uuid::Uuid,
        remove_identifier: bool,
        on_done: impl FnOnce(Result<(), String>) + 'static,
    ) {
        if MainThreadMarker::new().is_none() {
            on_done(Err("Not on main thread.".into()));
            return;
        }
        let cached = if remove_identifier {
            WORKTREE_STORES.with(|m| m.borrow_mut().remove(&id))
        } else {
            WORKTREE_STORES.with(|m| m.borrow().get(&id).cloned())
        };
        let finish = Rc::new(RefCell::new(Some(on_done)));
        // SAFETY: WebKit main-thread calls with `respondsToSelector:` guards.
        unsafe {
            let cls = class!(WKWebsiteDataStore);
            let cls_obj: *const AnyObject = (cls as *const AnyClass).cast();
            let supports_id: Bool =
                msg_send![cls_obj, respondsToSelector: sel!(dataStoreForIdentifier:)];
            let supports_remove: Bool = msg_send![
                cls_obj,
                respondsToSelector: sel!(removeDataStoreForIdentifier:completionHandler:)
            ];

            let store = cached.or_else(|| {
                if supports_id.as_bool()
                    && let Some(uuid_obj) = ns_uuid(id)
                {
                    let raw: *mut AnyObject = msg_send![cls, dataStoreForIdentifier: &*uuid_obj];
                    Retained::retain(raw)
                } else {
                    None
                }
            });

            type StoreClearCallback = Rc<RefCell<Option<Box<dyn FnOnce(Result<(), String>)>>>>;
            let run_remove_identifier = move |finish: StoreClearCallback| {
                if remove_identifier
                    && supports_remove.as_bool()
                    && let Some(uuid_obj) = ns_uuid(id)
                {
                    let cb = RcBlock::new(move |err: *mut AnyObject| {
                        let outcome = if err.is_null() {
                            Ok(())
                        } else {
                            let desc: *mut AnyObject = msg_send![err, localizedDescription];
                            Err(text_of(desc))
                        };
                        if let Some(f) = finish.borrow_mut().take() {
                            f(outcome);
                        }
                    });
                    let _: () = msg_send![
                        cls,
                        removeDataStoreForIdentifier: &*uuid_obj,
                        completionHandler: &*cb
                    ];
                } else if let Some(f) = finish.borrow_mut().take() {
                    f(Ok(()));
                }
            };

            let boxed: StoreClearCallback = Rc::new(RefCell::new(
                finish
                    .borrow_mut()
                    .take()
                    .map(|f| Box::new(f) as Box<dyn FnOnce(Result<(), String>)>),
            ));

            if let Some(store) = store {
                let all_types: *mut AnyObject =
                    msg_send![class!(WKWebsiteDataStore), allWebsiteDataTypes];
                let epoch: *mut AnyObject = msg_send![class!(NSDate), distantPast];
                let boxed_cb = boxed.clone();
                let block = RcBlock::new(move || {
                    run_remove_identifier(boxed_cb.clone());
                });
                let _: () = msg_send![
                    &*store,
                    removeDataOfTypes: all_types,
                    modifiedSince: epoch,
                    completionHandler: &*block
                ];
            } else {
                run_remove_identifier(boxed);
            }
        }
    }

    /// Lazily create the off-screen borderless host `NSWindow` where the pages
    /// agents use run while their panes are not drawn (`docs/phase0-spikes.md`).
    fn host_window() -> Option<Retained<AnyObject>> {
        if let Some(existing) = HOST_WINDOW.with(|slot| slot.borrow().clone()) {
            return Some(existing);
        }
        // SAFETY: AppKit window created on main thread, borderless so it can never become key.
        let host = unsafe {
            let alloc: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
            let frame = CgRect { x: -30000., y: -30000., width: 1280., height: 800. };
            // NSWindowStyleMaskBorderless = 0, NSBackingStoreBuffered = 2.
            let win: Retained<AnyObject> = msg_send![
                alloc,
                initWithContentRect: frame,
                styleMask: 0usize,
                backing: 2usize,
                defer: Bool::NO
            ];
            let _: () = msg_send![&*win, setReleasedWhenClosed: Bool::NO];
            let _: () = msg_send![&*win, setIgnoresMouseEvents: Bool::YES];
            let _: () = msg_send![&*win, setCanHide: Bool::NO];
            let _: () = msg_send![&*win, setExcludedFromWindowsMenu: Bool::YES];
            let _: () = msg_send![&*win, orderFrontRegardless];
            win
        };
        HOST_WINDOW.with(|slot| {
            *slot.borrow_mut() = Some(host.clone());
        });
        Some(host)
    }

    impl Page {
        /// The page and what it will tell of; `None` where GPUI cannot
        /// composite a native view.
        pub fn new(
            navigations: Rc<Cell<u64>>,
            markdown_preview_url: Rc<RefCell<Option<String>>>,
            confined_file_url: Rc<RefCell<Option<String>>>,
            options: PageOptions,
            window: &mut Window,
            cx: &mut App,
        ) -> Option<(
            Self,
            UnboundedReceiver<PageEvent>,
            Option<futures::channel::mpsc::Receiver<String>>,
        )> {
            let main = MainThreadMarker::new()?;
            ensure_deny_all_rule_list();
            let (events, heard) = unbounded();
            let (initial_scope, initial_extra) = {
                let gate = options.nav_gate.borrow();
                (gate.allowed_loopback_endpoints.clone(), gate.combined_extra_allowed_origins())
            };
            let delegate = Delegate::new(
                events,
                navigations,
                markdown_preview_url,
                confined_file_url,
                options.nav_gate,
                main,
            );
            let (console_delegate, console_rx) = if options.agent_tab {
                let (c_tx, c_rx) = futures::channel::mpsc::channel(CONSOLE_CHANNEL_CAPACITY);
                (
                    Some(ConsoleDelegate::new(
                        c_tx,
                        options.console_paused,
                        options.console_dropped_native,
                        main,
                    )),
                    Some(c_rx),
                )
            } else {
                (None, None)
            };
            let world_name = ns_string(CONTENT_WORLD)?;
            let handler_name = ns_string(MESSAGE_HANDLER)?;
            // SAFETY: WebKit classes from the linked framework, made on the
            // main thread. The isolated content world holds privileged handlers
            // and scripts; pageWorld holds only the passive console shim and
            // its dedicated unprivileged ConsoleDelegate.
            let (web_view, world): (Retained<AnyObject>, Retained<AnyObject>) = unsafe {
                let configuration: Retained<AnyObject> =
                    msg_send![class!(WKWebViewConfiguration), new];
                if let Some(store) = website_data_store(options.data_store) {
                    let _: () = msg_send![&*configuration, setWebsiteDataStore: &*store];
                }
                if options.agent_tab {
                    let preferences: *mut AnyObject = msg_send![&*configuration, preferences];
                    if !preferences.is_null()
                        && responds(&*preferences, sel!(setInactiveSchedulingPolicy:))
                    {
                        // WKInactiveSchedulingPolicyNone = 2 (prevents background tab suspension).
                        let _: () = msg_send![preferences, setInactiveSchedulingPolicy: 2isize];
                    }
                }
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
                    let script: Retained<AnyObject> = msg_send![
                        script_alloc,
                        initWithSource: &*source,
                        injectionTime: 0isize,
                        forMainFrameOnly: Bool::NO,
                        inContentWorld: &*world
                    ];
                    let _: () = msg_send![content, addUserScript: &*script];
                }
                if options.agent_tab {
                    if let Some(source) = ns_string(AGENT_OVERLAY_SCRIPT) {
                        let script_alloc: Allocated<AnyObject> =
                            msg_send![class!(WKUserScript), alloc];
                        let script: Retained<AnyObject> = msg_send![
                            script_alloc,
                            initWithSource: &*source,
                            injectionTime: 0isize,
                            forMainFrameOnly: Bool::YES,
                            inContentWorld: &*world
                        ];
                        let _: () = msg_send![content, addUserScript: &*script];
                    }
                    let page_world: *mut AnyObject = msg_send![class!(WKContentWorld), pageWorld];
                    if !page_world.is_null() {
                        if let (Some(c_del), Some(c_name)) =
                            (&console_delegate, ns_string(CONSOLE_MESSAGE_HANDLER))
                        {
                            let _: () = msg_send![
                                content,
                                addScriptMessageHandler: &**c_del,
                                contentWorld: page_world,
                                name: &*c_name
                            ];
                        }
                        if let Some(source) = ns_string(CONSOLE_SHIM_SCRIPT) {
                            let script_alloc: Allocated<AnyObject> =
                                msg_send![class!(WKUserScript), alloc];
                            let script: Retained<AnyObject> = msg_send![
                                script_alloc,
                                initWithSource: &*source,
                                injectionTime: 0isize,
                                forMainFrameOnly: Bool::NO,
                                inContentWorld: page_world
                            ];
                            let _: () = msg_send![content, addUserScript: &*script];
                        }
                    }
                }
                let allocated: Allocated<AnyObject> = msg_send![web_view_class(), alloc];
                let initial_frame = if options.agent_tab {
                    // Give isolated agent tabs a desktop-sized initial layout viewport so
                    // background-worktree or unactivated tabs lay out cleanly before GPUI paints.
                    CgRect { x: 0., y: 0., width: 1280., height: 800. }
                } else {
                    CgRect { x: 0., y: 0., width: 0., height: 0. }
                };
                let web_view: Retained<AnyObject> = msg_send![
                    allocated,
                    initWithFrame: initial_frame,
                    configuration: &*configuration
                ];
                if options.agent_tab
                    && responds(&web_view, sel!(_setWindowOcclusionDetectionEnabled:))
                {
                    let _: () =
                        msg_send![&*web_view, _setWindowOcclusionDetectionEnabled: Bool::NO];
                }
                (web_view, world)
            };
            // SAFETY: the pointer is to a live NSView, retained by `web_view`
            // for as long as the `NativeView` made from it.
            let view =
                unsafe { NativeView::new(NonNull::from(&*web_view).cast(), window, cx).ok()? };
            Self::configure_native_view(&view, cx);
            delegate.ivars().web_view_id.set(Retained::as_ptr(&web_view));
            if let Some(ref c_del) = console_delegate {
                c_del.ivars().web_view_id.set(Retained::as_ptr(&web_view));
            }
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
            let rule_list = Rc::new(RefCell::new(RuleListState {
                id: format!("tempest-loopback-{}", uuid::Uuid::new_v4().simple()),
                last_json: None,
                desired_gen: 0,
                applied_gen: 0,
                failed: false,
                pending_url: None,
            }));
            let page = Self {
                view: Some(view),
                web_view,
                delegate,
                console_delegate,
                world,
                rule_list,
                home: RefCell::new(None),
            };
            if let Some(scope) = initial_scope.as_deref() {
                page.set_loopback_rule_list(Some(scope), &initial_extra);
            }
            Some((page, heard, console_rx))
        }

        fn configure_native_view(view: &NativeView, cx: &mut App) {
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
            view.reserve_action::<super::CopyUrl>();
        }

        /// Detach the `WKWebView` from its previous window's `NativeView` and
        /// attach the same live `WKWebView` to `window`, preserving all web state.
        pub fn reattach(&mut self, window: &mut Window, cx: &mut App) -> bool {
            self.return_home();
            // Drop the old NativeView first so GPUI synchronously detaches the
            // NSView from its previous container/superview while `self.web_view`
            // keeps it alive.
            self.view = None;
            // SAFETY: `self.web_view` is a live `WKWebView` (`NSView`) retained
            // by `self`, and dropping `self.view` just removed it from its old
            // view hierarchy on the main thread.
            let Some(view) = (unsafe {
                NativeView::new(NonNull::from(&*self.web_view).cast(), window, cx).ok()
            }) else {
                return false;
            };
            Self::configure_native_view(&view, cx);
            self.view = Some(view);
            true
        }

        /// Wipe all website data in this page's own `WKWebsiteDataStore` (used to
        /// clear active ephemeral agent tabs during "Forget Agent Logins").
        pub fn clear_own_data_store(&self, on_done: impl FnOnce(Result<(), String>) + 'static) {
            let done = RefCell::new(Some(on_done));
            // SAFETY: WebKit calls on main thread on this page's live configuration.
            unsafe {
                let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                if configuration.is_null() {
                    if let Some(f) = done.borrow_mut().take() {
                        f(Ok(()));
                    }
                    return;
                }
                let store: *mut AnyObject = msg_send![configuration, websiteDataStore];
                if store.is_null() {
                    if let Some(f) = done.borrow_mut().take() {
                        f(Ok(()));
                    }
                    return;
                }
                let all_types: *mut AnyObject =
                    msg_send![class!(WKWebsiteDataStore), allWebsiteDataTypes];
                let epoch: *mut AnyObject = msg_send![class!(NSDate), distantPast];
                let block = RcBlock::new(move || {
                    if let Some(f) = done.borrow_mut().take() {
                        f(Ok(()));
                    }
                });
                let _: () = msg_send![
                    store,
                    removeDataOfTypes: all_types,
                    modifiedSince: epoch,
                    completionHandler: &*block
                ];
            }
        }

        pub fn element(&self) -> AnyElement {
            match &self.view {
                Some(view) => view.clone().into_any_element(),
                None => gpui_kit::div().into_any_element(),
            }
        }

        pub fn set_pane_kind(&self, kind: PaneKind) {
            self.delegate.ivars().pane_kind.set(kind);
        }

        /// Give the page the keyboard.
        pub fn focus(&self, window: &mut Window, cx: &mut App) {
            if let Some(view) = &self.view {
                view.focus_handle(cx).focus(window, cx);
            }
        }

        /// Synchronously install the cached default-deny `WKContentRuleList`,
        /// stop any in-flight loads, and (when `blank_page` is true) navigate
        /// to `about:blank`.
        ///
        /// Returns `true` if `DENY_ALL_RULE_LIST` was installed synchronously.
        /// If `DENY_ALL_RULE_LIST` is not yet compiled, leaves existing rules
        /// untouched, triggers a pre-compile retry, stops loading, and returns
        /// `false` so the caller synchronously disposes of the `WKWebView`.
        pub fn revoke_and_stop_now(&self, blank_page: bool) -> bool {
            let Some(deny_all) = DENY_ALL_RULE_LIST.with(|slot| slot.borrow().clone()) else {
                ensure_deny_all_rule_list();
                // SAFETY: WebKit main-thread stopLoading call; do NOT remove
                // existing rule lists when deny-all is unavailable.
                unsafe {
                    let _: () = msg_send![&*self.web_view, stopLoading];
                }
                self.rule_list.borrow_mut().pending_url = None;
                return false;
            };
            // SAFETY: WebKit main-thread calls on a live WKWebView.
            unsafe {
                let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                if !configuration.is_null() {
                    let content: *mut AnyObject = msg_send![configuration, userContentController];
                    if !content.is_null() {
                        let _: () = msg_send![content, removeAllContentRuleLists];
                        let _: () = msg_send![content, addContentRuleList: &*deny_all];
                    }
                }
                let _: () = msg_send![&*self.web_view, stopLoading];
            }
            {
                let mut st = self.rule_list.borrow_mut();
                st.desired_gen = st.desired_gen.saturating_add(1);
                st.applied_gen = st.desired_gen;
                st.pending_url = None;
                st.last_json = Some(WEBKIT_DENY_ALL_RULE_LIST_JSON.to_owned());
            }
            if blank_page {
                Self::load_url_immediate(&self.web_view, &self.delegate, "about:blank");
            }
            true
        }

        /// Install or remove a strict default-deny WebKit `WKContentRuleList`
        /// confining all subresources, redirects, fetch/XHR, WebSockets, and
        /// subframes to `scope` plus explicitly approved `extra_allowed_origins`.
        pub fn set_loopback_rule_list(
            &self,
            scope: Option<&[AllowedLoopbackEndpoint]>,
            extra_allowed_origins: &std::collections::BTreeSet<String>,
        ) {
            let Some(endpoints) = scope else {
                {
                    let mut st = self.rule_list.borrow_mut();
                    st.desired_gen = st.desired_gen.saturating_add(1);
                    st.applied_gen = st.desired_gen;
                    st.last_json = None;
                    st.failed = false;
                }
                // SAFETY: WebKit main-thread userContentController call.
                unsafe {
                    let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                    if !configuration.is_null() {
                        let content: *mut AnyObject =
                            msg_send![configuration, userContentController];
                        if !content.is_null() {
                            let _: () = msg_send![content, removeAllContentRuleLists];
                        }
                    }
                }
                return;
            };

            let json = webkit_loopback_rule_list_json(endpoints, extra_allowed_origins);
            // Fast synchronous path when the rule list is pure deny-all and the
            // static deny-all rule list is already compiled.
            if json == WEBKIT_DENY_ALL_RULE_LIST_JSON
                && let Some(deny_all) = DENY_ALL_RULE_LIST.with(|slot| slot.borrow().clone())
            {
                {
                    let mut st = self.rule_list.borrow_mut();
                    if st.last_json.as_deref() == Some(json.as_str())
                        && st.applied_gen == st.desired_gen
                        && !st.failed
                    {
                        return;
                    }
                    st.desired_gen = st.desired_gen.saturating_add(1);
                    st.applied_gen = st.desired_gen;
                    st.last_json = Some(json);
                    st.failed = false;
                }
                // SAFETY: WebKit main-thread userContentController call.
                unsafe {
                    let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                    if !configuration.is_null() {
                        let content: *mut AnyObject =
                            msg_send![configuration, userContentController];
                        if !content.is_null() {
                            let _: () = msg_send![content, removeAllContentRuleLists];
                            let _: () = msg_send![content, addContentRuleList: &*deny_all];
                        }
                    }
                }
                return;
            }

            let (rule_gen, list_id) = {
                let mut st = self.rule_list.borrow_mut();
                if st.last_json.as_deref() == Some(json.as_str())
                    && st.applied_gen == st.desired_gen
                    && !st.failed
                {
                    return;
                }
                st.desired_gen = st.desired_gen.saturating_add(1);
                st.last_json = Some(json.clone());
                st.failed = false;
                (st.desired_gen, st.id.clone())
            };

            let (Some(ns_id), Some(ns_json)) = (ns_string(&list_id), ns_string(&json)) else {
                self.rule_list.borrow_mut().failed = true;
                return;
            };
            let state = self.rule_list.clone();
            let web_view = self.web_view.clone();
            let delegate = self.delegate.clone();
            let block = RcBlock::new(move |rule_list: *mut AnyObject, err: *mut AnyObject| {
                let pending = {
                    let mut st = state.borrow_mut();
                    if st.desired_gen != rule_gen {
                        return;
                    }
                    if rule_list.is_null() || !err.is_null() {
                        let detail = if !err.is_null() {
                            unsafe {
                                let d: *mut AnyObject = msg_send![err, localizedDescription];
                                text_of(d)
                            }
                        } else {
                            "WebKit returned a nil content rule list.".to_owned()
                        };
                        eprintln!("tempest: WKContentRuleList compile failed: {detail}");
                        // Fail closed: ONLY replace installed lists when the
                        // cached deny-all rule list is ready. When unavailable,
                        // preserve existing rules, stop loading, trigger a
                        // pre-compile retry, and ask the owner to synchronously
                        // dispose of the live WKWebView.
                        let deny_all = DENY_ALL_RULE_LIST.with(|slot| slot.borrow().clone());
                        let dispose_page = if let Some(ref rl) = deny_all {
                            unsafe {
                                let configuration: *mut AnyObject =
                                    msg_send![&*web_view, configuration];
                                if !configuration.is_null() {
                                    let content: *mut AnyObject =
                                        msg_send![configuration, userContentController];
                                    if !content.is_null() {
                                        let _: () = msg_send![content, removeAllContentRuleLists];
                                        let _: () = msg_send![content, addContentRuleList: &**rl];
                                    }
                                }
                                let _: () = msg_send![&*web_view, stopLoading];
                            }
                            false
                        } else {
                            ensure_deny_all_rule_list();
                            unsafe {
                                let _: () = msg_send![&*web_view, stopLoading];
                            }
                            true
                        };
                        st.failed = true;
                        let failed_url = st.pending_url.take().unwrap_or_default();
                        drop(st);
                        delegate.tell(PageEvent::ConfinementCompileFailed {
                            url: failed_url,
                            reason: format!(
                                "Failed to compile browser confinement rules: {detail}"
                            ),
                            navigation: delegate.ivars().navigations.get(),
                            dispose_page,
                        });
                        return;
                    }
                    // SAFETY: WebKit invokes the completion handler on the main
                    // thread with a live `WKContentRuleList`.
                    unsafe {
                        let configuration: *mut AnyObject = msg_send![&*web_view, configuration];
                        if !configuration.is_null() {
                            let content: *mut AnyObject =
                                msg_send![configuration, userContentController];
                            if !content.is_null() {
                                let _: () = msg_send![content, removeAllContentRuleLists];
                                let _: () = msg_send![content, addContentRuleList: rule_list];
                            }
                        }
                    }
                    st.applied_gen = rule_gen;
                    st.failed = false;
                    st.pending_url.take()
                };
                if let Some(url) = pending {
                    Self::load_url_immediate(&web_view, &delegate, &url);
                }
            });
            // SAFETY: WKContentRuleListStore defaultStore runs on main thread.
            unsafe {
                let store: *mut AnyObject = msg_send![class!(WKContentRuleListStore), defaultStore];
                if store.is_null() {
                    self.rule_list.borrow_mut().failed = true;
                    return;
                }
                let _: () = msg_send![
                    store,
                    compileContentRuleListForIdentifier: &*ns_id,
                    encodedContentRuleList: &*ns_json,
                    completionHandler: &*block
                ];
            }
        }

        fn load_url_immediate(web_view: &AnyObject, delegate: &Delegate, url: &str) {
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
                let navigation: *mut AnyObject = msg_send![web_view, loadRequest: request];
                delegate.began(navigation);
            }
        }

        pub fn load(&self, url: &str) {
            if !url.eq_ignore_ascii_case("about:blank") {
                let mut st = self.rule_list.borrow_mut();
                if st.failed {
                    drop(st);
                    // Fail closed and surface error if loopback content rules failed to compile.
                    self.delegate.tell(PageEvent::OriginBlocked {
                        url: url.to_owned(),
                        reason: "Browser confinement rules failed to compile; navigation blocked."
                            .to_owned(),
                        navigation: self.delegate.ivars().navigations.get(),
                    });
                    return;
                }
                if st.desired_gen > st.applied_gen {
                    st.pending_url = Some(url.to_owned());
                    return;
                }
            } else {
                self.rule_list.borrow_mut().pending_url = None;
            }
            Self::load_url_immediate(&self.web_view, &self.delegate, url);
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

        /// Run an async JS body via `callAsyncJavaScript:arguments:inFrame:inContentWorld:completionHandler:`.
        /// Arguments are passed via a typed `NSDictionary` (`argsJson`) rather than interpolated into source.
        pub fn call_async_js(
            &self,
            body: &str,
            args_json: &str,
            in_page_world: bool,
            done: impl FnOnce(Result<String, String>) + 'static,
        ) {
            let (Some(body_ns), Some(args_ns), Some(key_ns)) =
                (ns_string(body), ns_string(args_json), ns_string("argsJson"))
            else {
                done(Err("Script or arguments contained NUL byte.".into()));
                return;
            };
            let done = RefCell::new(Some(done));
            let block = RcBlock::new(move |result: *mut AnyObject, error: *mut AnyObject| {
                let Some(done) = done.borrow_mut().take() else {
                    return;
                };
                if !error.is_null() {
                    // SAFETY: `error` is a live NSError.
                    let msg = unsafe {
                        let desc: *mut AnyObject = msg_send![error, localizedDescription];
                        let info: *mut AnyObject = msg_send![error, userInfo];
                        let js_err = ns_string("WKJavaScriptExceptionMessage").and_then(|k| {
                            if info.is_null() {
                                return None;
                            }
                            let v: *mut AnyObject = msg_send![info, objectForKey: &*k];
                            (!v.is_null()).then(|| text_of(v))
                        });
                        js_err.unwrap_or_else(|| text_of(desc))
                    };
                    done(Err(msg));
                    return;
                }
                if result.is_null() {
                    done(Ok("null".into()));
                    return;
                }
                // SAFETY: `result` is an NSString (or responds to `description`).
                let text = unsafe {
                    let is_str: Bool = msg_send![result, isKindOfClass: class!(NSString)];
                    if is_str.as_bool() {
                        text_of(result)
                    } else {
                        let desc: *mut AnyObject = msg_send![result, description];
                        text_of(desc)
                    }
                };
                done(Ok(text));
            });
            // SAFETY: WebKit macOS 11+ async JS execution on main thread.
            unsafe {
                let dict: Retained<AnyObject> = msg_send![
                    class!(NSDictionary),
                    dictionaryWithObject: &*args_ns,
                    forKey: &*key_ns
                ];
                let target_world: *mut AnyObject = if in_page_world {
                    msg_send![class!(WKContentWorld), pageWorld]
                } else {
                    Retained::as_ptr(&self.world) as *mut AnyObject
                };
                let none: *const AnyObject = std::ptr::null();
                let _: () = msg_send![
                    &*self.web_view,
                    callAsyncJavaScript: &*body_ns,
                    arguments: &*dict,
                    inFrame: none,
                    inContentWorld: target_world,
                    completionHandler: &*block
                ];
            }
        }

        /// Whether the page is in the off-screen window.
        pub fn is_parked(&self) -> bool {
            self.home.borrow().is_some()
        }

        /// The view GPUI keeps the page in, whether or not the page is there.
        fn container(&self) -> Option<Retained<AnyObject>> {
            if let Some(home) = &*self.home.borrow() {
                return Some(home.container.clone());
            }
            // SAFETY: AppKit property read on the main thread.
            unsafe {
                let superview: *mut AnyObject = msg_send![&*self.web_view, superview];
                Retained::retain(superview)
            }
        }

        /// Whether the window the page belongs to can be seen: not minimised,
        /// and the app not hidden. A covered window counts, as agents' pages
        /// do not mind being covered (`_setWindowOcclusionDetectionEnabled:`).
        pub fn is_home_window_on_screen(&self) -> bool {
            let Some(container) = self.container() else {
                return false;
            };
            // SAFETY: AppKit property reads on the main thread.
            unsafe {
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                let app_hidden: Bool =
                    if app.is_null() { Bool::NO } else { msg_send![app, isHidden] };
                let win: *mut AnyObject = msg_send![&*container, window];
                if app_hidden.as_bool() || win.is_null() {
                    return false;
                }
                let mini: Bool = msg_send![win, isMiniaturized];
                let visible: Bool = msg_send![win, isVisible];
                visible.as_bool() && !mini.as_bool()
            }
        }

        /// Whether the page's pane is drawn. GPUI hides the container of a view
        /// it did not paint: a tab behind another, or any pane of a worktree
        /// that is not in front.
        pub fn is_home_drawn(&self) -> bool {
            if !self.is_home_window_on_screen() {
                return false;
            }
            let Some(container) = self.container() else {
                return false;
            };
            // SAFETY: AppKit property reads on the main thread.
            unsafe {
                let hidden: Bool = msg_send![&*container, isHiddenOrHasHiddenAncestor];
                let bounds: CgRect = msg_send![&*container, bounds];
                !hidden.as_bool() && bounds.width > 1.0 && bounds.height > 1.0
            }
        }

        /// Capture viewport or `rect` as TIFF bytes with `afterScreenUpdates: YES`
        /// and optional `snapshotWidth` cap.
        pub fn snapshot_tiff(
            &self,
            rect: Option<Rect>,
            max_width: Option<f64>,
            done: impl FnOnce(Result<Vec<u8>, String>) + 'static,
        ) {
            let done = RefCell::new(Some(done));
            let block = RcBlock::new(move |image: *mut AnyObject, error: *mut AnyObject| {
                let Some(done) = done.borrow_mut().take() else {
                    return;
                };
                if image.is_null() {
                    let msg = if error.is_null() {
                        "WebKit returned no snapshot image.".into()
                    } else {
                        // SAFETY: live NSError.
                        unsafe {
                            let desc: *mut AnyObject = msg_send![error, localizedDescription];
                            text_of(desc)
                        }
                    };
                    return done(Err(msg));
                }
                // SAFETY: `image` is a live NSImage.
                let tiff = unsafe {
                    let data: *mut AnyObject = msg_send![image, TIFFRepresentation];
                    if data.is_null() {
                        None
                    } else {
                        let length: usize = msg_send![data, length];
                        if length > super::MAX_NATIVE_TIFF_BYTES {
                            return done(Err(
                                "Snapshot image exceeded 64 MiB memory budget.".into()
                            ));
                        }
                        let bytes: *const std::ffi::c_void = msg_send![data, bytes];
                        (!bytes.is_null()).then(|| {
                            std::slice::from_raw_parts(bytes.cast::<u8>(), length).to_vec()
                        })
                    }
                };
                match tiff {
                    Some(bytes) => done(Ok(bytes)),
                    None => done(Err("Could not encode snapshot image.".into())),
                }
            });
            // SAFETY: WebKit calls on the main thread.
            unsafe {
                let configuration: Retained<AnyObject> =
                    msg_send![class!(WKSnapshotConfiguration), new];
                let _: () = msg_send![&*configuration, setAfterScreenUpdates: Bool::YES];
                if let Some(rect) = rect {
                    let area =
                        CgRect { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
                    let _: () = msg_send![&*configuration, setRect: area];
                }
                if let Some(width) = max_width {
                    let bounds: CgRect = msg_send![&*self.web_view, bounds];
                    let target_w = rect.map_or(bounds.width, |r| r.width);
                    if target_w > width && width > 0.0 {
                        let num: Retained<AnyObject> =
                            msg_send![class!(NSNumber), numberWithDouble: width];
                        let _: () = msg_send![&*configuration, setSnapshotWidth: &*num];
                    }
                }
                let _: () = msg_send![
                    &*self.web_view,
                    takeSnapshotWithConfiguration: &*configuration,
                    completionHandler: &*block
                ];
            }
        }

        /// Keep a page an agent clicks in from taking the keyboard from what
        /// the user is typing in: WebKit makes the page first responder when
        /// a click focuses a field.
        pub fn keep_from_keyboard(&self, keep: bool) {
            if responds(&self.web_view, sel!(_setShouldSuppressFirstResponderChanges:)) {
                // SAFETY: WebKit private API (macOS 10.13), just checked for.
                unsafe {
                    let _: () = msg_send![
                        &*self.web_view,
                        _setShouldSuppressFirstResponderChanges: Bool::new(keep)
                    ];
                }
            }
        }

        /// Click at a point of the page, in CSS pixels, as a mouse would: the
        /// page gets trusted events. The user's pointer stays where it is.
        /// False if the click could not be made.
        pub fn click_at(&self, x: f64, y: f64) -> bool {
            // Without it the click could take the user's keyboard.
            if !responds(&self.web_view, sel!(_setShouldSuppressFirstResponderChanges:)) {
                return false;
            }
            const MOVED: usize = 5;
            const DOWN: usize = 1;
            const UP: usize = 2;
            let view = &*self.web_view;
            // SAFETY: AppKit and WebKit on the main thread, with live objects.
            unsafe {
                let win: *mut AnyObject = msg_send![view, window];
                if win.is_null() {
                    return false;
                }
                let number: isize = msg_send![win, windowNumber];
                let zoom: f64 = msg_send![view, pageZoom];
                // WKWebView counts from the top, as the page does.
                let at = CgPoint { x: x * zoom, y: y * zoom };
                let at: CgPoint = msg_send![
                    view,
                    convertPoint: at,
                    toView: std::ptr::null_mut::<AnyObject>()
                ];
                let info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
                let now: f64 = msg_send![info, systemUptime];
                let event = |kind: usize| -> Option<Retained<AnyObject>> {
                    msg_send![
                        class!(NSEvent),
                        mouseEventWithType: kind,
                        location: at,
                        modifierFlags: 0usize,
                        timestamp: now,
                        windowNumber: number,
                        context: std::ptr::null_mut::<AnyObject>(),
                        eventNumber: 0isize,
                        clickCount: isize::from(kind != MOVED),
                        pressure: if kind == DOWN { 1f32 } else { 0f32 }
                    ]
                };
                let (Some(moved), Some(down), Some(up)) = (event(MOVED), event(DOWN), event(UP))
                else {
                    return false;
                };
                AGENT_CLICKING.set(true);
                let _: () = msg_send![view, mouseMoved: &*moved];
                let _: () = msg_send![view, mouseDown: &*down];
                let _: () = msg_send![view, mouseUp: &*up];
                AGENT_CLICKING.set(false);
            }
            true
        }

        /// Move the page to the off-screen window (approach 4 in
        /// `docs/phase0-spikes.md`), where WebKit keeps it running. False if it
        /// could not be moved. [`Self::return_home`] undoes it.
        pub fn park(&self) -> bool {
            if self.is_parked() {
                return true;
            }
            let (Some(host), Some(container)) = (host_window(), self.container()) else {
                return false;
            };
            let view = &*self.web_view;
            // SAFETY: AppKit view hierarchy manipulation on the main thread.
            // `addSubview:` takes the view out of its old superview.
            unsafe {
                let frame: CgRect = msg_send![view, frame];
                let win: *mut AnyObject = msg_send![view, window];
                let had_keyboard = !win.is_null() && {
                    let responder: *mut AnyObject = msg_send![win, firstResponder];
                    std::ptr::eq(responder, view)
                };
                let width = if frame.width > 1.0 { frame.width } else { 1280.0 };
                let height = if frame.height > 1.0 { frame.height } else { 800.0 };
                let mut host_frame: CgRect = msg_send![&*host, frame];
                let needed = (width + PARKED_ORIGIN, height + PARKED_ORIGIN);
                if host_frame.width < needed.0 || host_frame.height < needed.1 {
                    host_frame.width = host_frame.width.max(needed.0);
                    host_frame.height = host_frame.height.max(needed.1);
                    let _: () = msg_send![&*host, setFrame: host_frame, display: Bool::NO];
                }
                let content: *mut AnyObject = msg_send![&*host, contentView];
                let _: () = msg_send![content, addSubview: view];
                let parked = CgRect { x: PARKED_ORIGIN, y: PARKED_ORIGIN, width, height };
                let _: () = msg_send![view, setFrame: parked];
                *self.home.borrow_mut() = Some(Home { container, frame, had_keyboard });
            }
            true
        }

        /// Put the page back in its pane, if it is in the off-screen window.
        pub fn return_home(&self) {
            let Some(Home { container, frame, had_keyboard }) = self.home.borrow_mut().take()
            else {
                return;
            };
            let view = &*self.web_view;
            // SAFETY: AppKit view hierarchy manipulation on the main thread.
            unsafe {
                let now: CgRect = msg_send![view, frame];
                let _: () = msg_send![&*container, addSubview: view];
                if now.x == PARKED_ORIGIN && now.y == PARKED_ORIGIN {
                    let _: () = msg_send![view, setFrame: frame];
                }
                // Only if nothing else has taken the keyboard since.
                let win: *mut AnyObject = msg_send![view, window];
                if had_keyboard && !win.is_null() {
                    let responder: *mut AnyObject = msg_send![win, firstResponder];
                    if std::ptr::eq(responder, win) {
                        let _: Bool = msg_send![win, makeFirstResponder: view];
                    }
                }
            }
        }

        /// Last-resort fallback from `docs/phase0-spikes.md`: render PDF cropped to
        /// `rect` (or viewport) and convert to TIFF via `NSImage`.
        pub fn create_pdf_tiff(
            &self,
            rect: Option<Rect>,
            done: impl FnOnce(Result<Vec<u8>, String>) + 'static,
        ) {
            let done = RefCell::new(Some(done));
            let block = RcBlock::new(move |data: *mut AnyObject, error: *mut AnyObject| {
                let Some(done) = done.borrow_mut().take() else {
                    return;
                };
                if data.is_null() {
                    let msg = if error.is_null() {
                        "createPDF returned no data.".into()
                    } else {
                        // SAFETY: live NSError.
                        unsafe {
                            let desc: *mut AnyObject = msg_send![error, localizedDescription];
                            text_of(desc)
                        }
                    };
                    return done(Err(msg));
                }
                // SAFETY: NSImage reads PDF NSData and exports TIFF on main thread.
                let tiff = unsafe {
                    let alloc: Allocated<AnyObject> = msg_send![class!(NSImage), alloc];
                    let img: Option<Retained<AnyObject>> = msg_send![alloc, initWithData: data];
                    img.and_then(|img| {
                        let raw: *mut AnyObject = msg_send![&*img, TIFFRepresentation];
                        if raw.is_null() {
                            return None;
                        }
                        let len: usize = msg_send![raw, length];
                        if len > super::MAX_NATIVE_TIFF_BYTES {
                            return None;
                        }
                        let ptr: *const std::ffi::c_void = msg_send![raw, bytes];
                        (!ptr.is_null())
                            .then(|| std::slice::from_raw_parts(ptr.cast::<u8>(), len).to_vec())
                    })
                };
                match tiff {
                    Some(bytes) => done(Ok(bytes)),
                    None => done(Err("Could not rasterize PDF fallback.".into())),
                }
            });
            // SAFETY: WebKit macOS 11+ PDF capture on main thread.
            unsafe {
                let config: Retained<AnyObject> = msg_send![class!(WKPDFConfiguration), new];
                if let Some(r) = rect {
                    let area = CgRect { x: r.x, y: r.y, width: r.width, height: r.height };
                    let _: () = msg_send![&*config, setRect: area];
                }
                let _: () = msg_send![
                    &*self.web_view,
                    createPDFWithConfiguration: &*config,
                    completionHandler: &*block
                ];
            }
        }

        /// A picture of part of the page, `rect` in the view's points, as
        /// TIFF data; `None` if WebKit could not take one. `done` is
        /// called once, later, on the main thread.
        pub fn snapshot(&self, rect: Rect, done: impl FnOnce(Option<Vec<u8>>) + 'static) {
            self.snapshot_tiff(Some(rect), None, move |res| done(res.ok()));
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
            if let Some(ref c_del) = self.console_delegate {
                c_del.ivars().web_view_id.set(std::ptr::null());
            }
            if let Ok(mut actions) = self.delegate.ivars().menu_actions.try_borrow_mut() {
                actions.clear();
            }
            // SAFETY: WebKit calls on the main thread, on the page's own
            // configuration and web view. Disconnect delegates, remove from
            // superview, stop loading, clear the document, and close the view
            // synchronously so pending JS timers/promises cannot outlive drop.
            unsafe {
                let nil: *mut AnyObject = std::ptr::null_mut();
                let _: () = msg_send![&*self.web_view, setNavigationDelegate: nil];
                let _: () = msg_send![&*self.web_view, setUIDelegate: nil];
                let _: () = msg_send![&*self.web_view, stopLoading];
                let _: () = msg_send![&*self.web_view, removeFromSuperview];
                let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                if !configuration.is_null() {
                    let content: *mut AnyObject = msg_send![configuration, userContentController];
                    if let Some(name) = ns_string(MESSAGE_HANDLER) {
                        let _: () = msg_send![
                            content,
                            removeScriptMessageHandlerForName: &*name,
                            contentWorld: &*self.world
                        ];
                    }
                    if self.console_delegate.is_some()
                        && let Some(c_name) = ns_string(CONSOLE_MESSAGE_HANDLER)
                    {
                        let page_world: *mut AnyObject =
                            msg_send![class!(WKContentWorld), pageWorld];
                        if !page_world.is_null() {
                            let _: () = msg_send![
                                content,
                                removeScriptMessageHandlerForName: &*c_name,
                                contentWorld: page_world
                            ];
                        }
                    }
                }
                if let Some(empty) = ns_string("") {
                    let _: *mut AnyObject =
                        msg_send![&*self.web_view, loadHTMLString: &*empty, baseURL: nil];
                }
                if responds(&self.web_view, sel!(_close)) {
                    let _: () = msg_send![&*self.web_view, _close];
                }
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

    use super::{PageEvent, PageOptions, PageState};

    pub fn clear_worktree_data_store(
        _: uuid::Uuid,
        _: bool,
        on_done: impl FnOnce(Result<(), String>) + 'static,
    ) {
        on_done(Ok(()));
    }

    pub(super) struct Page;

    pub fn note_agent_input() {}

    /// There are no requests where there are no pages.
    pub struct Request;

    impl Page {
        pub fn new(
            _: Rc<Cell<u64>>,
            _: Rc<RefCell<Option<String>>>,
            _: Rc<RefCell<Option<String>>>,
            _: PageOptions,
            _: &mut Window,
            _: &mut App,
        ) -> Option<(
            Self,
            UnboundedReceiver<PageEvent>,
            Option<futures::channel::mpsc::Receiver<String>>,
        )> {
            None
        }
        pub fn clear_own_data_store(&self, on_done: impl FnOnce(Result<(), String>) + 'static) {
            on_done(Ok(()));
        }
        pub fn reattach(&mut self, _: &mut Window, _: &mut App) -> bool {
            false
        }
        pub fn load_request(&self, _: &Request) {}
        pub fn element(&self) -> AnyElement {
            gpui_kit::div().into_any_element()
        }
        pub fn set_pane_kind(&self, _: tempest_core::browser::PaneKind) {}
        pub fn revoke_and_stop_now(&self, _: bool) -> bool {
            true
        }
        pub fn set_loopback_rule_list(
            &self,
            _: Option<&[tempest_core::browser::policy::AllowedLoopbackEndpoint]>,
            _: &std::collections::BTreeSet<String>,
        ) {
        }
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
        pub fn call_async_js(
            &self,
            _: &str,
            _: &str,
            _: bool,
            done: impl FnOnce(Result<String, String>) + 'static,
        ) {
            done(Err("Browser view is unavailable on this platform.".into()));
        }
        pub fn is_parked(&self) -> bool {
            false
        }
        pub fn is_home_window_on_screen(&self) -> bool {
            true
        }
        pub fn is_home_drawn(&self) -> bool {
            true
        }
        pub fn park(&self) -> bool {
            false
        }
        pub fn keep_from_keyboard(&self, _: bool) {}
        pub fn click_at(&self, _: f64, _: f64) -> bool {
            false
        }
        pub fn return_home(&self) {}
        pub fn snapshot_tiff(
            &self,
            _: Option<tempest_core::browser::pick::Rect>,
            _: Option<f64>,
            done: impl FnOnce(Result<Vec<u8>, String>) + 'static,
        ) {
            done(Err("Browser view is unavailable on this platform.".into()));
        }
        pub fn create_pdf_tiff(
            &self,
            _: Option<tempest_core::browser::pick::Rect>,
            done: impl FnOnce(Result<Vec<u8>, String>) + 'static,
        ) {
            done(Err("Browser view is unavailable on this platform.".into()));
        }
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
