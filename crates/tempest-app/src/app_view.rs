//! The main window: a sidebar of repositories and worktrees beside the
//! selected worktree's panes.
//!
//! This view owns the UI's copy of the repository and worktree lists, the
//! pane tree of every worktree opened so far, and every terminal. The
//! [`WorktreeManager`] is only touched from background tasks. Terminals
//! live in a map for as long as their tab exists, so switching tabs or
//! worktrees never restarts one; a terminal that is not rendered costs
//! parsing only.

mod agents;
mod browser;
mod chrome;
mod core_install;
mod cutover;
mod dialogs;
pub(crate) mod diff_comments;
pub(crate) use dialogs::about_key_bindings;
mod fan_out;
mod files;
mod find;
mod history;
mod hosts;
#[cfg(test)]
mod language_tests;
mod layout;
mod phone;
mod pr;
mod pr_watch;
mod run;
mod scheduled_work;
mod session_manager;
mod settings;
mod status;
#[cfg(test)]
pub(crate) mod test_support;
mod updates;
mod vcs;
mod worktree_manager;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempest_core::agents::{AgentCommand, terminal_context_env};
use tempest_core::attention::Attention;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputEvent;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, Context, CursorStyle, Entity, FocusHandle, IntoElement, KeyDownEvent, MouseButton,
    MouseMoveEvent, PathPromptOptions, Pixels, Render, SharedString, Task, Window, anchored,
    canvas, deferred, div, point, prelude::*, px, relative,
};
use parking_lot::Mutex;
use tempest_core::commands::{CHORD_TIMEOUT_MS, KeyOutcome, KeybindingOverrides, Keymap};
use tempest_core::config::{AppConfig, PathResolver, Paths, SessionsOnQuit, write_atomic};
use tempest_core::pane::{EditorType, Pane, PaneNode, PaneTab, default_worktree_tab};
use tempest_core::scrollback_store::{ScrollbackRecord, ScrollbackStore};
use tempest_core::session_state::SessionStateStore;
use tempest_core::types::PaneTabKind;
use tempest_core::worktree::{SidebarInfo, SourceRepo, Worktree, WorktreeManager};
use tempest_hc::{HcNotice, HcTerminal};
use tempest_term::hosted::{self, OpenSpec, PreLaunchLock, SessionHost};
use tempest_term::osc::ProgressState;
use tempest_term::{SpawnOptions, TermSize, Terminal};

use crate::editor_view::{EditorView, EditorViewEvent, FormatSettings};
use crate::lsp::{LspContext, LspNotice};
use crate::palette::{Palette, PaletteAction};
use crate::terminal_view::{TerminalView, TerminalViewEvent};
use crate::theme;

const SIDEBAR_REFRESH: Duration = Duration::from_secs(15);
const SAVE_DELAY: Duration = Duration::from_millis(500);
const SCROLLBACK_SAVE_INTERVAL: Duration = Duration::from_secs(30);
/// How many lines of each terminal are kept for the next launch.
const SCROLLBACK_LINES: usize = 200;

/// Commands that act on what Code Review covers, and so put it away first.
const COVERED_COMMANDS: &[&str] = &[
    "vcs-view",
    "vcs.add-comment",
    "vcs.comments-tray",
    "vcs.send-comments",
    "vcs.stage-hunk",
    "vcs.unstage-hunk",
    "vcs.discard-hunk",
    "vcs.stage-lines",
    "vcs.unstage-lines",
    "vcs.discard-lines",
    "vcs.next-hunk",
    "vcs.prev-hunk",
    "worktree-manager",
    "fan-out.compare",
    "session-manager",
    "scheduled-work",
    "help.keymap",
    "history",
    "new-browser",
    "open-repo-in-browser",
    "view-pr-in-browser",
    "session-panel.toggle",
    "run-script",
    "run-pane.toggle",
    "new-claude",
    "new-pi",
    "new-codex",
    "new-antigravity",
    "new-shell",
    "split-pane",
    "focus-next",
    "focus-prev",
    "focus-left",
    "focus-right",
    "toggle-maximize",
    "reset-ratios",
    "toggle-sidebar",
    "open-plan",
    "open-user-claude-settings",
    "open-workspace-claude-settings",
];

/// Commands this build can run. The registry lists every command so that
/// keybindings stay stable; the rest arrive with their features.
pub(crate) const AVAILABLE_COMMANDS: &[&str] = &[
    "palette.toggle",
    "help.keymap",
    "history",
    "pr-dashboard",
    "new-browser",
    "open-repo-in-browser",
    "session-panel.toggle",
    "view-pr-in-browser",
    "pr.create",
    "pr.link",
    "pr.review",
    "palette.files",
    "run-script",
    "palette.recent-files",
    "open-settings",
    "run-pane.toggle",
    "find-in-files",
    "vcs-view",
    "vcs.refresh",
    "vcs.add-comment",
    "vcs.comments-tray",
    "vcs.send-comments",
    "vcs.stage-hunk",
    "vcs.unstage-hunk",
    "vcs.discard-hunk",
    "vcs.stage-lines",
    "vcs.unstage-lines",
    "vcs.discard-lines",
    "vcs.next-hunk",
    "vcs.prev-hunk",
    "worktree-manager",
    "fan-out.start",
    "fan-out.compare",
    "session-manager",
    "scheduled-work",
    "open-with-neovim",
    "open-with-monaco",
    "attention.next",
    "notifications.toggle-silence",
    "new-claude",
    "new-pi",
    "new-codex",
    "new-antigravity",
    "new-shell",
    "close-tab",
    "split-pane",
    "focus-next",
    "focus-prev",
    "focus-left",
    "focus-right",
    "toggle-maximize",
    "reset-ratios",
    "editor.find-references",
    "editor.rename",
    "editor.go-to-symbol",
    "editor.signature-help",
    "editor.format-document",
    "editor.format-selection",
    "sidebar.workspaces",
    "sidebar.attention",
    "sidebar.files",
    "toggle-sidebar",
    "add-repo",
    "clone-repo",
    "add-host",
    "install-herdr-core",
    "check-for-updates",
    "about",
    "dashboard-view",
    "terminal-view",
    "open-plan",
    "open-user-claude-settings",
    "open-workspace-claude-settings",
];

fn is_available(command_id: &str) -> bool {
    AVAILABLE_COMMANDS.contains(&command_id)
}

/// The normalized chord for a key press, in the registry's spelling.
fn chord_from_event(event: &KeyDownEvent) -> Option<String> {
    let keystroke = &event.keystroke;
    let modifiers = keystroke.modifiers;
    // Bindings name the unshifted key, whatever the platform reports.
    let key = match keystroke.key.as_str() {
        "+" => "=",
        "_" => "-",
        "{" => "[",
        "}" => "]",
        "|" => "\\",
        ":" => ";",
        "\"" => "'",
        "<" => ",",
        ">" => ".",
        "?" => "/",
        "~" => "`",
        other => other,
    };
    tempest_core::keystroke::chord(
        &key.to_lowercase(),
        modifiers.platform,
        modifiers.control,
        modifiers.alt,
        modifiers.shift,
    )
}

/// One terminal's contents waiting to be written out.
struct PendingScrollback {
    id: String,
    /// The live terminal, if its tab has been shown.
    terminal: Option<Terminal>,
    /// What the tab was restored with, kept until it is shown.
    restored: Option<String>,
    cwd: Option<String>,
}

/// A divider being dragged.
struct DividerDrag {
    split_id: String,
    index: usize,
    last_x: Pixels,
}

/// What the background load hands back.
struct Loaded {
    manager: WorktreeManager,
    session: SessionStateStore,
    scrollback_store: ScrollbackStore,
    /// Saved terminal contents by the terminal id they were saved under.
    scrollback: HashMap<String, ScrollbackRecord>,
    host: Option<SessionHost>,
    /// `Some` when the initial `host.hosted()` listing succeeded, `None` when
    /// there is no host or that listing failed (so startup banner
    /// reconciliation waits for `watch_session_host`'s snapshot).
    running: Option<BTreeMap<String, HcTerminal>>,
    layout: layout::Layout,
    host_folders: tempest_core::hosts::HostFolders,
    issue_links: BTreeMap<String, tempest_core::issue::LinkedIssue>,
    diff_comments: tempest_core::diff_comments::DiffCommentStore,
    diff_comments_warning: Option<String>,
    review_sessions: tempest_core::pr::review_sessions::ReviewSessions,
    /// Sessions an earlier Tempest's daemon still keeps.
    previous: Vec<tempest_core::previous_sessions::PreviousDaemon>,
    /// herdr-core is not on this machine.
    core_missing: bool,
    /// Recorded multi-agent fan-out runs.
    fan_out_runs: Vec<tempest_core::fan_out::FanOutRun>,
}

/// On first run of a development build, start from a copy of the installed
/// Tempest's settings and repository list, never touching the originals.
fn seed_from_installed_tempest(paths: &Paths) {
    if tempest_core::config::is_release() {
        // The installed Tempest is this one: its files are used where
        // they are, and kept as they were found the first time.
        if let Err(error) = tempest_core::previous_sessions::keep_copies(paths) {
            eprintln!("tempest: could not keep copies of the earlier settings: {error}");
        }
        return;
    }
    if paths.root().exists() || std::env::var_os(tempest_core::config::CONFIG_DIR_ENV).is_some() {
        return;
    }
    let installed = tempest_core::config::home_dir().join(".config/tempest");
    if std::fs::create_dir_all(paths.root()).is_err() {
        return;
    }
    for file in ["config.json", "repos.json", "repo-settings.json"] {
        let _ = std::fs::copy(installed.join(file), paths.root().join(file));
    }
}

fn load(paths: Paths, live: bool) -> Loaded {
    if live {
        seed_from_installed_tempest(&paths);
    }
    let mut session = SessionStateStore::new(&paths);
    session.load();
    let load_paths = paths.clone();
    let manager =
        WorktreeManager::load(paths, PathResolver::default(), &|id| session.is_repo_collapsed(id));
    // Saved contents for every terminal a saved tab refers to; files for
    // terminals no tab refers to any more are removed.
    let scrollback_store = ScrollbackStore::new(&Paths::new(session_root(&session)));
    let ids = session.terminal_ids();
    let scrollback = scrollback_store.read_many(ids.iter().map(String::as_str));
    scrollback_store.gc(&ids.into_iter().collect());

    let host = if live { connect_session_host() } else { None };
    // Not there at all, as against there and not starting.
    let core_missing =
        live && host.is_none() && PathResolver::default().resolve("hc", None).is_err();
    // What is still running from last time, by the terminal id its tab uses.
    // Keep `None` on error so startup knows the listing was not authoritative.
    let running = host.as_ref().and_then(|host| host.hosted().ok());
    // Programs that ended and whose tabs are gone leave nothing worth keeping.
    if let Some(host) = &host {
        let referenced = session.terminal_ids();
        let _ = host.purge_finished(&|id| referenced.contains(id));
    }
    let layout = layout::Layout::load(&load_paths);
    let host_folders = tempest_core::hosts::HostFolders::load(&load_paths);
    let fan_out_runs = tempest_core::fan_out::FanOutStore::load(&load_paths).runs;
    let issue_links = tempest_core::issue::IssueLinkStore::load(&load_paths).all().clone();
    let (diff_comments, diff_comments_warning) =
        tempest_core::diff_comments::DiffCommentStore::load_checked(
            tempest_core::diff_comments::DiffCommentStore::file(&load_paths),
        );
    let review_sessions = tempest_core::pr::review_sessions::ReviewSessions::load(
        &tempest_core::pr::review_sessions::ReviewSessions::file(&load_paths),
    );
    let previous = if live {
        tempest_core::previous_sessions::find(&load_paths, std::time::Duration::from_secs(2))
    } else {
        Vec::new()
    };
    Loaded {
        manager,
        session,
        scrollback_store,
        scrollback,
        host,
        running,
        layout,
        host_folders,
        issue_links,
        diff_comments,
        diff_comments_warning,
        review_sessions,
        previous,
        core_missing,
        fan_out_runs,
    }
}

/// Connect to herdr-core, which hosts terminals so they outlive the app.
/// `None` (terminals then live in this process and end with it) when `hc`
/// is not installed, cannot be reached, or `TEMPEST_NO_DAEMON=1`.
fn connect_session_host() -> Option<SessionHost> {
    if std::env::var("TEMPEST_NO_DAEMON").is_ok_and(|value| value == "1") {
        return None;
    }
    let hc = PathResolver::default().resolve("hc", None).ok()?;
    let session = tempest_hc::session_name();
    match SessionHost::connect(&session, &hc) {
        Ok(host) => Some(host),
        Err(error) => {
            eprintln!("[tempest] {error}; terminals will not outlive the app");
            None
        }
    }
}

/// The data directory a session store lives in.
fn session_root(session: &SessionStateStore) -> PathBuf {
    session.file().parent().map(PathBuf::from).unwrap_or_default()
}

/// Whether an unclaimed running terminal genuinely belongs to `worktree_path`:
/// its `worktree` label matches, remote terminals are bound to the exact SSH
/// machine named in their core address, and local terminals never match host
/// paths (nor remote terminals local paths).
fn running_matches_worktree(terminal: &HcTerminal, worktree_path: &str) -> bool {
    if !SessionHost::valid_remote_ownership(terminal) {
        return false;
    }
    let remote = hosted::is_remote(&terminal.address);
    let expect_machine = tempest_core::hosts::parse_host_path(worktree_path).map(|(m, _)| m);
    if remote {
        if terminal.address.split('/').next() != expect_machine {
            return false;
        }
    } else if expect_machine.is_some() {
        return false;
    }
    terminal.labels.get(hosted::LABEL_WORKTREE).map(String::as_str) == Some(worktree_path)
}

pub struct AppView {
    focus: FocusHandle,
    manager: Option<Arc<Mutex<WorktreeManager>>>,
    /// The Worktree or Session Manager, shown in place of the worktree's
    /// panes while open.
    managing: Option<worktree_manager::Managing>,
    /// Compare Agent Runs overlay view, shown in place of the worktree's panes while open.
    fan_out_view: Option<Entity<crate::fan_out_view::FanOutView>>,
    /// Recorded multi-agent fan-out runs, newest first.
    fan_out_runs: Vec<tempest_core::fan_out::FanOutRun>,
    /// Monotonic counter incremented on every Keep start, run switch, or Compare
    /// close so stale queued Keep completions never fire across run switches.
    keep_generation: u64,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) keep_post_lock_busy_probe:
        Option<std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    /// Scheduled Work, shown in place of the worktree's panes while open.
    scheduled_work: Option<Entity<crate::scheduled_work_view::ScheduledWorkView>>,
    session: Option<SessionStateStore>,
    scrollback_store: Option<ScrollbackStore>,
    /// Contents saved by the last run, waiting for their tabs to be opened.
    saved_scrollback: HashMap<String, ScrollbackRecord>,
    /// herdr-core, when terminals are hosted there.
    host: Option<SessionHost>,
    /// Terminals found running at launch that no tab has claimed yet.
    running: BTreeMap<String, HcTerminal>,
    /// Every `(worktree_path, terminal_id)` a tab in an opened worktree refers
    /// to, so closing one tab ends only the matching terminal on that worktree
    /// and machine even if a remote host reuses a local terminal id.
    tab_terminals: HashSet<(String, String)>,
    sessions_on_quit: SessionsOnQuit,
    /// The connection to herdr-core dropped and is being re-established.
    reconnecting: bool,
    /// What the core says about each of Tempest's terminals, by terminal id.
    hosted: HashMap<String, agents::Hosted>,
    /// How browser picks reach agents, when not through herdr-core (a
    /// test's stand-in).
    pick_post: Option<Arc<dyn browser::AgentPost>>,
    /// How downloaded files are opened or revealed (a test's stand-in).
    download_opener: Option<Arc<dyn browser::DownloadOpener>>,
    /// The core's address for each, to match its events to them.
    hosted_addresses: HashMap<String, String>,
    config: AppConfig,
    paths: Paths,
    /// The helper agents report through, if it was built beside the app.
    hook_binary: Option<PathBuf>,
    /// Why a tab could not start, by tab id.
    tab_errors: HashMap<String, String>,
    /// Decides what to announce about the agents.
    attention: Attention,
    /// True once `hosted` reflects an authoritative listing (or there is no
    /// session host), so startup banner reconciliation will not treat a failed
    /// initial listing as proof that every terminal died.
    hosted_snapshot_ready: bool,
    /// Startup banners waiting for an authoritative hosted snapshot before
    /// reconciliation can run.
    pending_delivered_reconcile: Option<Vec<tempest_core::attention::DeliveredBanner>>,
    #[cfg(test)]
    performed_effects: Vec<tempest_core::attention::Effect>,
    /// When the attention system is next due a wake-up, if one is set.
    attention_tick_at: Option<u64>,
    /// What the attention system was last told is on screen.
    seen_visibility: Option<(bool, Vec<String>)>,
    /// The zero of the attention system's clock.
    started: Instant,
    /// Terminals whose command is being worked out in the background, scoped
    /// to `(worktree_path, terminal_id)`.
    launching: HashSet<(String, String)>,
    /// Commands worked out and not yet started, scoped to
    /// `(worktree_path, terminal_id)` with the exact agent `kind` so a host
    /// command can never be consumed by a local tab (or different agent kind)
    /// sharing the same terminal id.
    prepared: HashMap<(String, String), (String, AgentCommand)>,
    repos: Vec<SourceRepo>,
    worktrees: HashMap<String, Vec<Worktree>>,
    sidebar_info: HashMap<String, SidebarInfo>,
    /// The last `tempest.titled` seen on each terminal: a new one means an
    /// agent has given a worktree a title, to be read now.
    titles_read: HashMap<String, String>,
    selected: Option<String>,
    /// Pane trees by worktree path, built when a worktree is first opened.
    trees: HashMap<String, PaneNode>,
    /// The pane with keyboard focus, by worktree path.
    focused_panes: HashMap<String, String>,
    /// Terminals by `(worktree_path, terminal_id)`.
    terminals: HashMap<(String, String), Entity<TerminalView>>,
    /// A session write is already on its way.
    save_scheduled: bool,
    /// How many snapshots of the session state have been taken to write,
    /// and the number of the latest one on disk.
    session_snapshot: u64,
    session_written: Arc<parking_lot::Mutex<u64>>,
    /// The snapshot whose write has been begun and not yet seen to finish.
    session_unwritten: Option<(u64, PathBuf, Arc<Vec<u8>>)>,
    keybinding_overrides: Option<KeybindingOverrides>,
    keymap: Keymap,
    /// Bumped on every chord start, so a stale timeout does nothing.
    chord_generation: u64,
    palette: Option<Palette>,
    sidebar_visible: bool,
    /// The pane shown alone, by worktree path.
    maximized_panes: HashMap<String, String>,
    divider_drag: Option<DividerDrag>,
    dialog: Option<dialogs::DialogState>,
    about: Option<dialogs::AboutModal>,
    context_menu: Option<dialogs::ContextMenu>,
    /// The menu shown by right-clicking a repository, and where.
    repo_menu: Option<(gpui_kit::Point<Pixels>, SourceRepo)>,
    /// A message to show until dismissed, such as a failed prepare script.
    notice: Option<String>,
    /// Terminals closed since scrollback was last saved; their files go next time.
    closed_terminals: Vec<String>,
    /// Progress reported by terminals (OSC 9;4), by terminal id.
    progress: HashMap<String, (ProgressState, u8)>,
    /// Move keyboard focus to the current tab on the next render.
    refocus: bool,
    /// The language servers, once the settings are loaded.
    lsp: Option<tempest_lsp::registry::Registry>,
    /// Each server's state as last reported, by server id.
    lsp_states: BTreeMap<String, tempest_lsp::registry::ServerState>,
    /// Each running server's resident memory as last sampled and as shown
    /// ("—" when its process had gone), by server id.
    lsp_memory: HashMap<String, String>,
    /// The loop that samples it; replacing it ends the one before.
    lsp_memory_sampler: Option<Task<()>>,
    /// The built-in editors of open editor tabs, by tab id.
    editors: HashMap<String, Entity<EditorView>>,
    /// Saved cursor, selection and scroll state per file path, kept in `layout.json`.
    editor_view_states: BTreeMap<String, layout::EditorViewState>,
    /// Most-recently-used order for `editor_view_states` (oldest first), used for eviction.
    editor_view_order: Vec<String>,
    /// Each worktree's files as last listed, for "Go to File".
    file_lists: HashMap<String, Arc<Vec<String>>>,
    /// A quit is being confirmed, so a second request changes nothing.
    quitting: bool,
    /// The editors, terminals and file managers found on this machine.
    installed_apps: Vec<&'static tempest_core::open_in::App>,
    /// Find in Files, when it is open.
    find: Option<find::FindPanel>,
    /// The worktrees showing their VCS view in place of their panes.
    vcs_mode: HashSet<String>,
    git_views: HashMap<String, Entity<crate::vcs_view::GitView>>,
    jj_views: HashMap<String, Entity<crate::jj_view::JjView>>,
    /// Every agent's past sessions, for AI Context and the history viewer.
    history: crate::ai_context_view::History,
    /// Shared session-insights transcript cache, used by the Session panel and
    /// editor tabs showing a session's change markers.
    insights_service: Arc<parking_lot::Mutex<tempest_history::insights::service::Service>>,
    /// Pages agents asked to have shown, waiting for the next paint: the
    /// worktree, the terminal that asked, and the address.
    pages_to_show: Vec<(String, String, String)>,
    /// Serialized per-terminal state for fetching remote `tempest.show` pages.
    remote_show: HashMap<String, agents::RemoteShowState>,
    /// Per-host launch generation bumped whenever Keychain forwarding consent,
    /// helper installation, or host membership/target changes so stale prepared
    /// commands (and any secrets they captured) are discarded before dispatch.
    host_launch_epoch: HashMap<String, u64>,
    /// Shared atomic mirror of `host_launch_epoch` passed to `OpenSpec::launch_guard`
    /// so revoking Keychain consent or changing SSH target after `host.open()`
    /// still aborts the background `hc.run()` before credentials are dispatched.
    host_launch_epoch_atoms: HashMap<String, Arc<std::sync::atomic::AtomicU64>>,
    /// Per-host helper probe generation bumped ONLY on helper install/update,
    /// SSH target change, or host removal (never on Keychain consent toggles)
    /// so in-flight helper probes are not abandoned when unrelated host settings
    /// change.
    host_probe_gen: HashMap<String, u64>,
    /// Hosts whose reconnect was observed without a `Window` (e.g. via
    /// `refresh_machines`) and still owe failed remote editors a retry on the
    /// next window-backed render pass.
    pending_editor_retries: HashSet<String>,
    /// `(machine, epoch)` recorded for each host entry in `self.prepared`,
    /// keyed by `(worktree_path, terminal_id)`.
    prepared_epochs: HashMap<(String, String), (String, u64)>,
    /// Host `(worktree_path, terminal_id)` entries confirmed still alive on
    /// their host and ready to reattach without re-preparing a new launch command.
    host_reattach_ready: HashSet<(String, String)>,
    /// Browser tabs' pages, by tab id.
    browsers: HashMap<String, Entity<crate::browser_view::BrowserView>>,
    /// The session's browser downloads, shared by every browser tab.
    browser_downloads: Entity<tempest_core::browser::DownloadHistory>,
    /// Narrow local-only `browser.sock` server (`PLAN.md` Phase 4 exception), active when `live`.
    browser_server: Option<crate::browser_server::BrowserServer>,
    /// In-memory per-terminal capability tokens (`TEMPEST_BROWSER_TOKEN`) minted
    /// when `AppView` launches local terminals/agents. Never written to disk.
    browser_tokens: HashMap<String, browser::BrowserTokenGrant>,
    /// Immutable worktree pin per live local terminal ID. Populated once at launch
    /// or initial adoption so subsequent mutable `herdr-core` `WORKTREE` label
    /// changes can NEVER redirect a terminal's browser authority to another worktree.
    trusted_terminal_worktrees: HashMap<String, String>,
    /// Optional explicit external CLI capability token (`TEMPEST_BROWSER_CLI_TOKEN`)
    /// for controlled non-terminal CLI automation / smoke runs.
    browser_cli_token: Option<String>,
    /// Cached canonicalized local worktree paths so `browser.sock` matching never
    /// performs blocking `std::fs::canonicalize` on the GUI thread.
    worktree_canon_cache: HashMap<String, PathBuf>,
    /// Chat History views, by tab id, so split panes keep their own layout state.
    history_views: HashMap<String, Entity<crate::history_view::HistoryView>>,
    /// The Code Review view, made the first time it is shown.
    code_review: Option<Entity<crate::code_review_view::CodeReviewView>>,
    /// Whether Code Review covers the window: everything right of the
    /// activity bar, sidebar, toolbar, Session panel and Run pane included.
    code_review_open: bool,
    /// Whether Code Review was showing at the last paint.
    code_review_shown: bool,
    /// The Session panel, once it has been shown, and whether it is showing.
    session_panel: Option<Entity<crate::session_panel::SessionPanel>>,
    session_panel_visible: bool,
    /// Each worktree's Run pane, once it has been used.
    run_panes: HashMap<String, run::RunPane>,
    /// Bumped whenever a worktree's Run pane is forgotten so in-flight
    /// `start_script` continuations cannot recreate it after archive/removal.
    run_generations: HashMap<String, u64>,
    run_counter: u64,
    cancelled_runs: HashSet<String>,
    /// Test-only: when set, non-live local PTYs run the unchanged production
    /// `/bin/zsh -l`/`-lic` command with `ZDOTDIR` pointed at this scratch dir.
    #[cfg(test)]
    pub(super) test_zdotdir: Option<PathBuf>,
    /// The scripts each worktree offers, for the toolbar's menu, and the
    /// worktrees being searched for theirs.
    scripts: HashMap<String, Arc<Vec<crate::palette::ScriptChoice>>>,
    scripts_loading: HashSet<String>,
    /// Where the pointer was when the Run pane's top edge was last moved.
    run_pane_drag: Option<Pixels>,
    /// How wide the sidebar and the session panel are, and the edge of
    /// one of them being dragged with where the pointer last was.
    sidebar_width: f32,
    session_panel_width: f32,
    edge_drag: Option<(Edge, Pixels)>,
    /// The layout as last committed to disk.
    saved_layout: layout::Layout,
    layout_save_scheduled: bool,
    /// Monotonic counter and commit tracker so an older in-flight debounced
    /// layout write can never overwrite a newer write (such as on quit).
    layout_snapshot: u64,
    layout_written: Arc<parking_lot::Mutex<u64>>,
    layout_unwritten: Option<(u64, layout::Layout, Arc<Vec<u8>>)>,
    /// What agents about to be started are to be told first, scoped to `(worktree_path, terminal_id)`.
    first_prompts: HashMap<(String, String), String>,
    /// Per-tab launch overrides (prompt, model, effort) for fan-out tabs started locally.
    launch_overrides: HashMap<(String, String), fan_out::AgentLaunchOverride>,
    /// Each repository's settings, as last read or saved.
    repo_settings: HashMap<String, tempest_core::config::RepoSettings>,
    /// Linked issue per worktree path (`issue-links.json`), kept fresh off the
    /// main thread alongside worktree refreshes.
    issue_links: BTreeMap<String, tempest_core::issue::LinkedIssue>,
    /// The settings are being written; and they changed again meanwhile.
    saving_config: bool,
    config_changed_while_saving: bool,
    /// How wide the Git view's and the jj view's lists were last dragged.
    git_list_width: Option<f32>,
    jj_list_width: Option<f32>,
    ai_panel_ratio: Option<f32>,
    /// The other machines herdr-core has, and whether it has a line to each.
    machines: Vec<tempest_hc::Machine>,
    /// Status of `tempest` and `tempest-hook` helper binaries on each SSH host.
    host_helpers: HashMap<String, hosts::HostHelperUiState>,
    /// What Settings → Phone last saw of the phone daemon.
    phone: phone::Phone,
    /// The offer to install herdr-core was turned down.
    core_install_declined: bool,
    /// Where the updater stands: what it found, downloaded or will install.
    updates: updates::Updates,
    /// The folders on those machines that are worktrees here.
    host_folders: tempest_core::hosts::HostFolders,
    /// The directories that were open in each worktree's file tree when
    /// the layout was last read.
    remembered_directories: BTreeMap<String, Vec<String>>,
    /// The file tree's place for the keys, and the entry they are on (a
    /// full path).
    tree_focus: FocusHandle,
    tree_cursor: Option<String>,
    /// Ignored files are shown in the tree like any other, not dimmed.
    show_ignored: bool,
    /// The repositories whose hidden worktrees are being shown.
    hidden_shown: std::collections::HashSet<String>,
    /// Pull requests being checked out: repository and number.
    checking_out: std::collections::HashSet<(String, u64)>,
    /// The settings are showing.
    settings_open: bool,
    /// Which page and search query Settings shows.
    settings_state: Option<Entity<gpui_kit::component::setting::SettingsState>>,
    /// Background performance diagnostics log (`perf/backend.jsonl`).
    perf_trace: tempest_core::perf_trace::PerfTrace,
    /// Main-thread stall monitor task, kept alive while `perf_trace` is enabled.
    perf_monitor: Option<Task<()>>,
    /// Where a new environment variable for an agent is typed.
    env_inputs: Option<settings::EnvInputs>,
    /// Where each agent's extra arguments are typed.
    argument_inputs: Option<settings::ArgumentInputs>,
    /// How many times a variable has been added, and the latest of those
    /// for each name.
    env_asked: u64,
    env_latest: HashMap<String, u64>,
    /// Per-instance Keychain service override (tests only; `None` reads
    /// [`tempest_core::secrets::env_var_service`]).
    #[cfg(test)]
    keychain_service: Option<String>,
    /// The command whose shortcut the next key press sets.
    recording_key: Option<&'static str>,
    /// Whether this is the app proper rather than one under test.
    live: bool,
    /// How much of each subscription is used, once asked; and the
    /// service that asks, made on first use off the main thread.
    subscriptions: Option<tempest_core::subscription::Response>,
    subscription_service: Arc<Mutex<Option<tempest_core::subscription::Service>>>,
    /// Today's token usage, once it is known.
    usage: Option<tempest_core::usage::UsageResponse>,
    /// The agent tab the panel was last about, by worktree.
    session_panel_tabs: HashMap<String, String>,
    /// Local diff review comments (`diff-comments.json`), keyed by worktree.
    diff_comments: tempest_core::diff_comments::DiffCommentStore,
    diff_comments_loaded: bool,
    diff_comments_dirty: bool,
    diff_comments_writing: bool,
    diff_comments_snapshot: u64,
    diff_comments_written: Arc<parking_lot::Mutex<u64>>,
    diff_comments_unwritten: Option<(u64, Arc<tempest_core::diff_comments::DiffCommentStore>)>,
    diff_comments_sending: HashSet<String>,
    /// Comment IDs currently in flight per worktree; edits/deletes are blocked
    /// until delivery succeeds or fails.
    diff_comments_in_flight: HashMap<String, HashSet<String>>,
    /// The agent sessions Code Review started, by pull request
    /// (`review-sessions.json`).
    review_sessions: tempest_core::pr::review_sessions::ReviewSessions,
    review_sessions_loaded: bool,
    review_sessions_dirty: bool,
    review_sessions_saves: u64,
    review_sessions_written: Arc<parking_lot::Mutex<u64>>,
    /// Review sessions a question is on its way to, by terminal id: herdr-core
    /// holds it while the user has something typed in the agent's prompt.
    review_asks_waiting: HashSet<String>,
    /// Comment batches waiting for a newly launched agent tab to start.
    pending_launch_comments: HashMap<String, diff_comments::PendingLaunchComments>,
    /// What GitHub last said about each worktree's pull request, and when it was asked.
    pr_details: HashMap<String, (Instant, Option<tempest_core::pr::detail::PrDetail>)>,
    /// What each pull request is watched for (`pr-watch.json`).
    pr_watch: tempest_core::pr::watch::WatchStore,
    /// What is under way for watched pull requests.
    pr_work: pr_watch::PrWork,
    /// What GitHub last said about each pull request, by address, and when it was asked.
    pr_statuses: HashMap<String, (Instant, Option<tempest_core::pr::review::Detail>)>,
    /// The pull requests the Session panel lists for each worktree.
    panel_prs: HashMap<String, Vec<String>>,
    /// The GitHub account `gh` is signed in as, once known.
    pr_viewer: Option<String>,
    /// A pull request Code Review is to show the changes of when it next comes up.
    pending_review: Option<(String, String, u64)>,
    /// What the sidebar shows.
    sidebar_mode: SidebarMode,
    /// The file tree of each worktree it has been shown for.
    file_trees: HashMap<String, files::FileTree>,
    /// The menu open on a file or folder, if any.
    file_menu: Option<files::FileMenu>,
    /// A terminal whose tab was asked to come forward, on the next render.
    focus_request: Option<String>,
    /// Width of each split as last painted, to turn drag distances into ratios.
    split_widths: Rc<RefCell<HashMap<String, Pixels>>>,
    _tasks: Vec<Task<()>>,
}

/// Build a `PreLaunchLock` for `SessionHost::open` that takes the shared
/// per-worktree launch lock (`try_acquire_worktree_launch_lock`) before
/// `client.run` creates a local terminal and holds it through registration.
pub(crate) fn local_worktree_launch_lock(paths: Paths, worktree_path: String) -> PreLaunchLock {
    PreLaunchLock(Arc::new(move || {
        let guard = tempest_core::fan_out::try_acquire_worktree_launch_lock(&paths, &worktree_path)
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    "Cannot start terminal: this worktree is currently being deleted.".to_owned()
                } else {
                    format!("Could not verify archive lock for worktree: {err}")
                }
            })?;
        Ok(Box::new(guard) as Box<dyn std::any::Any + Send>)
    }))
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_paths(Paths::from_env(), true, window, cx)
    }

    /// The app on a given data directory. When not `live` it keeps to
    /// itself, for tests: no session daemon, no copy of an installed
    /// Tempest's settings, no usage lookups and no first-run dialog.
    pub(crate) fn with_paths(
        paths: Paths,
        live: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        // Coming to the front, or leaving it, changes what the user has seen.
        cx.observe_window_activation(window, |_, _, cx| cx.notify()).detach();
        // Closing the window quits, as in tempest2, and the same way as
        // Cmd+Q: asking first when that would stop something busy, and
        // saving the layout and terminals. Left to close by itself the
        // window would take the app's only view with it and leave the
        // process running with nothing to show, which opening Tempest
        // again only brings to the front. The window stays until the
        // quit goes through, so a cancelled one has it still open.
        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if this.update(cx, |this, cx| this.request_quit(window, cx)).is_err() {
                cx.quit();
                return true;
            }
            false
        });
        let load_paths = paths.clone();
        let history = crate::ai_context_view::open_history(&paths);
        let home = tempest_core::config::home_dir();
        let insights_service =
            Arc::new(parking_lot::Mutex::new(tempest_history::insights::service::Service::new(
                home.join(".claude"),
                home.join(".codex"),
                home.join(".gemini/antigravity-cli/brain"),
            )));

        let load_task = cx.spawn_in(window, async move |this, cx| {
            let loaded =
                cx.background_executor().spawn(async move { load(load_paths, live) }).await;
            let _ = this.update_in(cx, |this, window, cx| this.finish_loading(loaded, window, cx));
        });

        let diff_comments_path = tempest_core::diff_comments::DiffCommentStore::file(&paths);
        let perf_log_file = paths.perf_log_file();
        let mut extra_tasks = vec![load_task];
        if live {
            let socket_path = paths.browser_socket();
            let server_task = cx.spawn_in(window, async move |this, cx| {
                let started = cx
                    .background_executor()
                    .spawn(async move { crate::browser_server::BrowserServer::start(socket_path) })
                    .await;
                let (server, mut rx) = match started {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("tempest: browser.sock unavailable: {err}");
                        return;
                    }
                };
                if this
                    .update(cx, |app, _| {
                        app.browser_server = Some(server);
                    })
                    .is_err()
                {
                    return;
                }
                use futures::StreamExt as _;
                while let Some(rpc) = rx.next().await {
                    if this
                        .update_in(cx, |app, window, cx| {
                            app.handle_browser_rpc(rpc, window, cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            extra_tasks.push(server_task);
        }
        let browser_cli_token = std::env::var("TEMPEST_BROWSER_CLI_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Self {
            focus,
            manager: None,
            managing: None,
            fan_out_view: None,
            fan_out_runs: Vec::new(),
            keep_generation: 0,
            #[cfg(test)]
            keep_post_lock_busy_probe: None,
            scheduled_work: None,
            session: None,
            scrollback_store: None,
            saved_scrollback: HashMap::new(),
            host: None,
            running: BTreeMap::new(),
            tab_terminals: HashSet::new(),
            sessions_on_quit: SessionsOnQuit::Keep,
            reconnecting: false,
            hosted: HashMap::new(),
            pick_post: None,
            download_opener: None,
            hosted_addresses: HashMap::new(),
            config: AppConfig::default(),
            paths,
            hook_binary: std::env::current_exe()
                .ok()
                .and_then(|exe| Some(exe.parent()?.join("tempest-hook")))
                .filter(|hook| hook.is_file()),
            tab_errors: HashMap::new(),
            attention: Attention::new(),
            hosted_snapshot_ready: false,
            pending_delivered_reconcile: None,
            #[cfg(test)]
            performed_effects: Vec::new(),
            attention_tick_at: None,
            seen_visibility: None,
            started: Instant::now(),
            launching: HashSet::new(),
            prepared: HashMap::new(),
            repos: Vec::new(),
            worktrees: HashMap::new(),
            sidebar_info: HashMap::new(),
            titles_read: HashMap::new(),
            selected: None,
            trees: HashMap::new(),
            focused_panes: HashMap::new(),
            terminals: HashMap::new(),
            save_scheduled: false,
            session_snapshot: 0,
            session_written: Default::default(),
            session_unwritten: None,
            keybinding_overrides: None,
            keymap: Keymap::new(None),
            chord_generation: 0,
            palette: None,
            sidebar_visible: true,
            maximized_panes: HashMap::new(),
            divider_drag: None,
            dialog: None,
            about: None,
            context_menu: None,
            repo_menu: None,
            notice: None,
            closed_terminals: Vec::new(),
            progress: HashMap::new(),
            refocus: false,
            lsp: None,
            lsp_states: BTreeMap::new(),
            lsp_memory: HashMap::new(),
            lsp_memory_sampler: None,
            editors: HashMap::new(),
            editor_view_states: BTreeMap::new(),
            editor_view_order: Vec::new(),
            file_lists: HashMap::new(),
            quitting: false,
            installed_apps: Vec::new(),
            find: None,
            vcs_mode: HashSet::new(),
            git_views: HashMap::new(),
            jj_views: HashMap::new(),
            history,
            insights_service,
            pages_to_show: Vec::new(),
            remote_show: HashMap::new(),
            host_launch_epoch: HashMap::new(),
            host_launch_epoch_atoms: HashMap::new(),
            host_probe_gen: HashMap::new(),
            pending_editor_retries: HashSet::new(),
            prepared_epochs: HashMap::new(),
            host_reattach_ready: HashSet::new(),
            browsers: HashMap::new(),
            browser_downloads: cx.new(|_| tempest_core::browser::DownloadHistory::default()),
            browser_server: None,
            browser_tokens: HashMap::new(),
            trusted_terminal_worktrees: HashMap::new(),
            browser_cli_token,
            worktree_canon_cache: HashMap::new(),
            history_views: HashMap::new(),
            code_review: None,
            code_review_open: false,
            code_review_shown: false,
            session_panel: None,
            session_panel_visible: false,
            run_panes: HashMap::new(),
            run_generations: HashMap::new(),
            run_counter: 0,
            cancelled_runs: HashSet::new(),
            #[cfg(test)]
            test_zdotdir: None,
            scripts: HashMap::new(),
            scripts_loading: HashSet::new(),
            run_pane_drag: None,
            sidebar_width: 260.,
            session_panel_width: crate::session_panel::WIDTH,
            edge_drag: None,
            saved_layout: layout::Layout::default(),
            layout_save_scheduled: false,
            layout_snapshot: 0,
            layout_written: Arc::new(parking_lot::Mutex::new(0)),
            layout_unwritten: None,
            repo_settings: HashMap::new(),
            issue_links: BTreeMap::new(),
            saving_config: false,
            config_changed_while_saving: false,
            git_list_width: None,
            jj_list_width: None,
            ai_panel_ratio: None,
            machines: Vec::new(),
            host_helpers: HashMap::new(),
            phone: Default::default(),
            core_install_declined: false,
            updates: updates::Updates::default(),
            host_folders: Default::default(),
            remembered_directories: BTreeMap::new(),
            tree_focus: cx.focus_handle(),
            tree_cursor: None,
            show_ignored: false,
            checking_out: Default::default(),
            hidden_shown: Default::default(),
            settings_open: false,
            settings_state: None,
            perf_trace: tempest_core::perf_trace::PerfTrace::new(perf_log_file),
            perf_monitor: None,
            env_inputs: None,
            argument_inputs: None,
            env_asked: 0,
            env_latest: HashMap::new(),
            #[cfg(test)]
            keychain_service: None,
            recording_key: None,
            live,
            subscriptions: None,
            subscription_service: Arc::default(),
            usage: None,
            first_prompts: HashMap::new(),
            launch_overrides: HashMap::new(),
            session_panel_tabs: HashMap::new(),
            diff_comments: tempest_core::diff_comments::DiffCommentStore::empty(diff_comments_path),
            diff_comments_loaded: false,
            diff_comments_dirty: false,
            diff_comments_writing: false,
            diff_comments_snapshot: 0,
            diff_comments_written: Arc::new(parking_lot::Mutex::new(0)),
            diff_comments_unwritten: None,
            diff_comments_sending: HashSet::new(),
            diff_comments_in_flight: HashMap::new(),
            pending_launch_comments: HashMap::new(),
            review_sessions: Default::default(),
            review_sessions_loaded: false,
            review_sessions_dirty: false,
            review_sessions_saves: 0,
            review_sessions_written: Arc::new(parking_lot::Mutex::new(0)),
            review_asks_waiting: HashSet::new(),
            pr_details: HashMap::new(),
            pr_watch: Default::default(),
            pr_work: Default::default(),
            pr_statuses: HashMap::new(),
            panel_prs: HashMap::new(),
            pr_viewer: None,
            pending_review: None,
            sidebar_mode: SidebarMode::Worktrees,
            file_trees: HashMap::new(),
            file_menu: None,
            focus_request: None,
            split_widths: Rc::default(),
            _tasks: extra_tasks,
        }
    }

    fn finish_loading(&mut self, loaded: Loaded, window: &mut Window, cx: &mut Context<Self>) {
        let Loaded {
            manager,
            session,
            scrollback_store,
            scrollback,
            host,
            running,
            layout,
            host_folders,
            issue_links,
            diff_comments,
            diff_comments_warning,
            review_sessions,
            previous,
            core_missing,
            fan_out_runs,
        } = loaded;
        self.review_sessions.merge_from_disk(review_sessions);
        self.review_sessions_loaded = true;
        if std::mem::take(&mut self.review_sessions_dirty) {
            self.save_review_sessions(cx);
        }
        self.host_folders = host_folders;
        self.fan_out_runs = fan_out_runs;
        self.issue_links = issue_links;
        self.diff_comments.merge_from_disk(diff_comments);
        self.diff_comments_loaded = true;
        if let Some(warning) = diff_comments_warning {
            self.notice = Some(warning);
        }
        if std::mem::take(&mut self.diff_comments_dirty) {
            self.save_diff_comments(cx);
        }
        for worktree in
            self.git_views.keys().chain(self.jj_views.keys()).cloned().collect::<Vec<_>>()
        {
            self.sync_vcs_comments(&worktree, cx);
        }
        self.apply_layout(layout);
        // Seed trusted terminal->worktree bindings strictly from Tempest's own
        // persisted `session-state.json` pane trees BEFORE adopting any herdr-core
        // snapshot so mutable herdr-core labels can never establish trust.
        self.seed_trusted_terminal_worktrees_from_session(&session);
        self.host = host;
        // Known before anything is drawn, so a tab whose terminal is still
        // running attaches to it rather than preparing to start it. When the
        // initial listing failed, keep `hosted_snapshot_ready = false` until
        // `watch_session_host` delivers a real snapshot.
        match (&self.host, running) {
            (None, _) => {
                self.hosted_snapshot_ready = true;
                self.running = BTreeMap::new();
            }
            (Some(_), Some(mut running)) => {
                // Reject any remote terminal whose `worktree` label does not
                // belong to the SSH machine named in its core address before
                // adopting strays or populating `hosted`.
                running.retain(|_, terminal| SessionHost::valid_remote_ownership(terminal));
                self.hosted_snapshot_ready = true;
                self.apply_hosted_snapshot(running.values().cloned().collect(), cx);
                self.running = running;
            }
            (Some(_), None) => {
                self.hosted_snapshot_ready = false;
                self.running = BTreeMap::new();
            }
        }
        self.sessions_on_quit = manager.config().sessions_on_quit.unwrap_or(SessionsOnQuit::Keep);
        self.config = manager.config().clone();
        self.sync_perf_trace(cx);
        // The settings as loaded have the last word on the theme: on a
        // first run they were not there to be read at startup.
        let light = self.config.theme == Some(tempest_core::config::Theme::Light);
        if light != theme::is_light() {
            theme::set_light(light, cx);
        }
        self.start_lsp(cx);
        self.refresh_worktree_canon_cache(cx);
        if self.live {
            self.watch_usage(cx);
            self.watch_subscriptions(cx);
            self.offer_onboarding(window, cx);
            self.watch_machines(window, cx);
            self.watch_for_updates(cx);
            self.watch_phone(cx);
            // Said where it is seen, not only in a log: without it a quit
            // ends what the user may expect to find running.
            let wanted = !std::env::var("TEMPEST_NO_DAEMON").is_ok_and(|value| value == "1");
            if wanted && self.host.is_none() {
                if core_missing {
                    self.offer_core_install(window, cx);
                } else {
                    self.notice = Some(
                        "herdr-core (hc) is installed but did not start. Terminals and agents will end when Tempest quits, and SSH hosts are not available."
                            .to_owned(),
                    );
                }
            }
        }
        // Which apps a worktree can be opened in; looked up once, off this thread.
        cx.spawn(async move |this, cx| {
            let apps = cx
                .background_executor()
                .spawn(async { tempest_core::open_in::installed(&PathResolver::default()) })
                .await;
            let _ = this.update(cx, |this, _| this.installed_apps = apps);
        })
        .detach();
        self.scrollback_store = Some(scrollback_store);
        self.saved_scrollback = scrollback;
        self.keybinding_overrides = manager.config().keybindings.clone();
        self.keymap = Keymap::new(self.keybinding_overrides.as_ref());
        self.repos = manager.repos();
        // A copy for this thread: the manager can be busy for a long time
        // (a prepare script), and nothing here may wait for it.
        self.repo_settings = self
            .repos
            .iter()
            .map(|repo| (repo.path.clone(), manager.repo_settings(&repo.path)))
            .collect();
        for repo in &self.repos {
            self.worktrees.insert(repo.id.clone(), manager.worktrees(&repo.id));
        }
        let known: Vec<String> = manager
            .all_worktrees()
            .into_iter()
            .map(|ws| ws.path)
            .chain(self.host_worktree_paths())
            .collect();
        let remembered = session
            .state()
            .and_then(|state| state.selected_worktree_path.clone())
            .filter(|path| known.contains(path));
        self.session = Some(session);
        let manager = Arc::new(Mutex::new(manager));
        self.manager = Some(manager.clone());

        let first = remembered.or_else(|| known.first().cloned());
        if previous.is_empty() {
            if let Some(path) = first {
                self.select_worktree(&path, window, cx);
            }
        } else {
            // Opening a worktree restores its tabs, and a restored agent
            // tab resumes its conversation: not while the earlier
            // Tempest's daemon may still be running that same one.
            self.offer_to_stop_previous_sessions(previous, first, window, cx);
        }

        if self.live {
            // Reconcile any banners macOS Notification Center kept from before
            // a restart: withdraw dead or already-seen ones, and adopt the
            // rest so viewing their tab withdraws them later. Always run even
            // when empty so `Attention` drops its pre-reconcile tracking.
            cx.spawn(async move |this, cx| {
                let delivered = crate::native::delivered_notifications().await;
                let _ = this.update(cx, |this, cx| {
                    this.reconcile_delivered_notifications(delivered, cx);
                });
            })
            .detach();
        }

        // Keep the sidebar's branch names and diff counts fresh, and notice
        // worktrees added or removed outside Tempest.
        let perf_trace = self.perf_trace.clone();
        let refresh_paths = self.paths.clone();
        let refresh = cx.spawn(async move |this, cx| {
            loop {
                let manager = manager.clone();
                let trace = perf_trace.clone();
                let paths = refresh_paths.clone();
                let (changes, infos, issue_links) = cx
                    .background_executor()
                    .spawn(async move {
                        trace.measure_sync("sidebar.refresh", None, || {
                            let (changes, targets) = {
                                let mut manager = manager.lock();
                                (manager.check_for_worktree_changes(), manager.sidebar_targets())
                            };
                            let infos: Vec<(String, SidebarInfo)> = targets
                                .into_iter()
                                .filter_map(|target| {
                                    Some((target.worktree_path.clone(), target.info()?))
                                })
                                .collect();
                            let issue_links =
                                tempest_core::issue::IssueLinkStore::load(&paths).all().clone();
                            (changes, infos, issue_links)
                        })
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if !changes.is_empty() || this.fan_out_view.is_some() {
                        this.reload_fan_out_runs(cx);
                    }
                    this.apply_worktree_changes(changes, cx);
                    this.sidebar_info.extend(infos);
                    if this.issue_links != issue_links {
                        this.issue_links = issue_links;
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(SIDEBAR_REFRESH).await;
            }
        });
        self._tasks.push(refresh);

        let autosave = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SCROLLBACK_SAVE_INTERVAL).await;
                if this.update(cx, |this, cx| this.save_scrollback(cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(autosave);
        self.watch_session_host(cx);
        self.start_pr_watch(window, cx);

        // On quit, write the layout and every terminal's contents before exiting.
        cx.on_app_quit(|this, cx| {
            // Language servers are children of this process; do not leave them.
            let lsp = this.lsp.clone();
            let session = this.session.as_mut().and_then(SessionStateStore::take_pending_write);
            // Or, with nothing new, the snapshot whose write was begun and
            // has not been seen to finish: quitting may cut that write off.
            let session = match session {
                Some((file, bytes)) => Some(this.session_write(file, bytes).1),
                None => this.session_unwritten.clone().map(|(number, file, bytes)| {
                    Self::numbered_write(number, this.session_written.clone(), file, bytes)
                }),
            };
            let scrollback = this.scrollback_job(cx);
            let layout_save = this.layout_for_quit(cx);
            let comments_save = this.diff_comments_for_quit();
            // With "keep", hosted terminals simply run on in herdr-core.
            let stop = (this.sessions_on_quit == SessionsOnQuit::Stop).then(|| this.host.clone());
            // An update agreed to is put in place once this process has
            // ended, by a script that waits for it.
            let swap = this.update_swap_on_quit();
            cx.background_executor().spawn(async move {
                if let Some(swap) = swap {
                    let log = tempest_core::update::swap_log();
                    let started = log
                        .parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| tempest_core::update::spawn_swap(&swap, &log));
                    if let Err(error) = started {
                        eprintln!("could not start the update: {error}");
                    }
                }
                // Quitting is given a fraction of a second, which is not
                // enough for a server to say goodbye in: they are ended,
                // at once and whatever else is slow.
                let servers = lsp.map(|_| std::thread::spawn(tempest_lsp::server::kill_all));
                if let Some(write) = session {
                    let _ = write();
                }
                if let Some(write) = layout_save {
                    let _ = write();
                }
                if let Some(write) = comments_save {
                    let _ = write();
                }
                if let Some(job) = scrollback {
                    job();
                }
                if let Some(host) = stop.flatten() {
                    let _ = host.close_all();
                }
                if let Some(servers) = servers {
                    let _ = servers.join();
                }
            })
        })
        .detach();

        // Development aid: type into the focused terminal a moment after
        // startup. `\n` in TEMPEST_DEBUG_TYPE presses return.
        if let Ok(text) = std::env::var("TEMPEST_DEBUG_TYPE") {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(1500)).await;
                let _ = this.update(cx, |this, cx| {
                    let selected = this.selected.clone();
                    let terminal = selected
                        .zip(
                            this.current_pane()
                                .and_then(|pane| pane.selected_tab())
                                .and_then(|tab| tab.terminal_id.clone()),
                        )
                        .and_then(|key| this.terminals.get(&key))
                        .map(|view| view.read(cx).terminal().clone());
                    if let Some(terminal) = terminal {
                        terminal.write(text.replace("\\n", "\r").as_bytes());
                    }
                });
            })
            .detach();
        }

        // Development aid: run commands at startup, e.g.
        // TEMPEST_RUN_COMMANDS=split-pane,palette.toggle, to script a
        // state for screenshots and smoke tests.
        if let Ok(commands) = std::env::var("TEMPEST_RUN_COMMANDS") {
            for command_id in commands.split(',').filter(|id| !id.is_empty()) {
                match command_id {
                    "debug.open-pr" => self.open_or_update_pr(true, window, cx),
                    // What the switch in Settings → Phone does.
                    "debug.phone-on" => self.set_phone_on(true, cx),
                    "debug.phone-off" => self.set_phone_on(false, cx),
                    "debug.new-worktree" | "debug.new-workspace" => {
                        if let Some(repo_id) = self.repos.first().map(|repo| repo.id.clone()) {
                            self.open_new_worktree(&repo_id, window, cx);
                        }
                    }
                    _ => self.run_command(command_id, window, cx),
                }
            }
        }
        // Search the worktree: TEMPEST_FIND=query
        if let Ok(query) = std::env::var("TEMPEST_FIND") {
            self.find_for_testing(&query, window, cx);
        }
        // Open an address in a browser tab: TEMPEST_OPEN_URL=https://example.com
        if let Ok(url) = std::env::var("TEMPEST_OPEN_URL") {
            self.open_in_browser_tab(&url, window, cx);
        }
        // TEMPEST_BROWSER_SCRIPT=script runs it in every browser page that
        // is open, once the pages have had time to load: a smoke run's
        // way to follow a link.
        if let Ok(script) = std::env::var("TEMPEST_BROWSER_SCRIPT") {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let _ = this.update(cx, |this, cx| {
                    for view in this.browsers.values() {
                        view.read(cx).run_script_for_testing(&script);
                    }
                });
            })
            .detach();
        }
        // TEMPEST_BROWSER_KEYS="cmd-= cmd-f" gives the page of the browser
        // tab in front the keyboard and presses those keys, as GPUI would
        // dispatch them: a smoke run's way to see the pane's own keys work
        // while the page has the keyboard.
        if let Ok(keys) = std::env::var("TEMPEST_BROWSER_KEYS") {
            // Keys are parsed from text that lasts; this is said once.
            let keys: &'static str = keys.leak();
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let browser = this.update(cx, |this, _| {
                    let tab = this.current_pane()?.selected_tab()?;
                    this.browsers.get(&tab.id).cloned()
                });
                let Ok(Some(browser)) = browser else {
                    return;
                };
                let _ = cx.update(|window, cx| {
                    browser.update(cx, |browser, cx| browser.focus(window, cx));
                });
                for key in keys.split_whitespace() {
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    let Ok(keystroke) = gpui_kit::Keystroke::parse(key) else {
                        continue;
                    };
                    let _ = cx.update(|window, cx| window.dispatch_keystroke(keystroke, cx));
                }
            })
            .detach();
        }
        // TEMPEST_TERMINAL_FIND=text searches the terminal in front, once
        // it has had time to print something.
        if let Ok(text) = std::env::var("TEMPEST_TERMINAL_FIND") {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let _ = this.update_in(cx, |this, window, cx| {
                    let view = this.selected.clone().and_then(|path| {
                        let tab = this.current_pane()?.selected_tab()?.clone();
                        this.terminal_for(&tab, &path, cx)
                    });
                    if let Some(view) = view {
                        view.update(cx, |view, cx| view.find(&text, window, cx));
                    }
                });
            })
            .detach();
        }
        // And open a file in the editor: TEMPEST_OPEN_FILE=/path/to/file[:line]
        if let Ok(target) = std::env::var("TEMPEST_OPEN_FILE") {
            let (path, line) = match target.rsplit_once(':') {
                Some((path, line)) if line.parse::<u32>().is_ok() => (path, line.parse().ok()),
                _ => (target.as_str(), None),
            };
            // The built-in editor, whatever the settings: this hook is mostly
            // for testing it. TEMPEST_OPEN_WITH=default follows the settings,
            // and =neovim uses the terminal editor.
            let editor = match std::env::var("TEMPEST_OPEN_WITH").as_deref() {
                Ok("default") => None,
                Ok("neovim") => Some(EditorType::Neovim),
                _ => Some(EditorType::BuiltIn),
            };
            self.open_file(path, line, editor, window, cx);
        }
        cx.notify();
    }

    // --- Session persistence ---

    /// Write the session soon. Changes within the delay share one write.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        if self.save_scheduled {
            return;
        }
        self.save_scheduled = true;
        // Detached: the task clears the flag itself, and must not be
        // cancelled by anything it does to this view.
        // One writer: the flag stays up until a write has finished, so a
        // slow write can never land on top of a later one.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SAVE_DELAY).await;
                let pending = this
                    .update(cx, |this, _| {
                        let pending =
                            this.session.as_mut().and_then(SessionStateStore::take_pending_write);
                        if pending.is_none() {
                            this.save_scheduled = false;
                        }
                        pending.map(|(file, bytes)| this.session_write(file, bytes))
                    })
                    .ok()
                    .flatten();
                let Some((number, write)) = pending else {
                    return;
                };
                let written = cx.background_executor().spawn(async move { write() }).await;
                if written.is_ok() {
                    // Seen to finish: quitting need not write it again.
                    let _ = this.update(cx, |this, _| {
                        if this.session_unwritten.as_ref().is_some_and(|(n, _, _)| *n == number) {
                            this.session_unwritten = None;
                        }
                    });
                }
                if written.is_err() {
                    // Left for the next change, or for quitting, to write.
                    let _ = this.update(cx, |this, _| {
                        this.save_scheduled = false;
                        if let Some(session) = &mut this.session {
                            session.mark_dirty();
                        }
                    });
                    return;
                }
            }
        })
        .detach();
    }

    /// The writing of one snapshot of the session state, to be done off
    /// the main thread, with the snapshot's number. Snapshots are numbered
    /// as they are taken, and an older one never lands on a newer:
    /// quitting writes on its own, while a save from a moment before may
    /// still be on its way.
    fn session_write(&mut self, file: PathBuf, bytes: Vec<u8>) -> (u64, SessionWrite) {
        self.session_snapshot += 1;
        let (number, bytes) = (self.session_snapshot, Arc::new(bytes));
        self.session_unwritten = Some((number, file.clone(), bytes.clone()));
        (number, Self::numbered_write(number, self.session_written.clone(), file, bytes))
    }

    fn numbered_write(
        number: u64,
        written: Arc<parking_lot::Mutex<u64>>,
        file: PathBuf,
        bytes: Arc<Vec<u8>>,
    ) -> SessionWrite {
        Box::new(move || {
            let mut written = written.lock();
            if *written > number {
                return Ok(());
            }
            write_atomic(&file, &bytes)?;
            *written = number;
            Ok(())
        })
    }

    fn save_tree(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        if let (Some(session), Some(tree)) = (&mut self.session, self.trees.get(worktree_path)) {
            session.save_pane_state(worktree_path, tree.to_state());
        }
        self.schedule_save(cx);
    }

    // --- Worktrees and panes ---

    /// Build a worktree's pane tree if it has not been loaded yet.
    ///
    /// A saved layout is restored as before (with any still-running terminals
    /// adopted alongside it). A worktree with no saved layout takes its tabs
    /// from any terminals already running in it (such as an agent started by
    /// `create_worktree`), falling back to the configured default tab only
    /// when nothing is running there yet.
    pub(super) fn ensure_worktree_tree(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.trees.contains_key(path) {
            return;
        }
        let saved = self.session.as_ref().and_then(|session| session.pane_state(path));
        let tree = match saved {
            Some(state) => {
                // Hand each tab what its terminal showed last time. The
                // tab gets a new terminal id, so the old file is moved on.
                let mut state = state.clone();
                let mut consumed = Vec::new();
                let on_host = tempest_core::hosts::is_host_path(path);
                state.for_each_tab_mut(&mut |tab| {
                    let Some(old_id) = &tab.terminal_id else {
                        return;
                    };
                    // On a host, a terminal that is not listed may only
                    // be out of reach. The tab keeps its id and looks
                    // again once the host answers; with a new id it
                    // would start a second copy beside the first.
                    if on_host {
                        if self
                            .running
                            .get(old_id)
                            .is_some_and(|t| running_matches_worktree(t, path))
                        {
                            self.running.remove(old_id);
                        }
                        tab.live = Some(true);
                        return;
                    }
                    // Still running in herdr-core: the tab keeps its
                    // terminal and attaches to the same process (only if the
                    // running record actually belongs to this local worktree).
                    if self.running.get(old_id).is_some_and(|t| running_matches_worktree(t, path)) {
                        self.running.remove(old_id);
                        tab.live = Some(true);
                        return;
                    }
                    if let Some(record) = self.saved_scrollback.remove(old_id) {
                        tab.scrollback_content = Some(record.scrollback);
                        tab.shell_cwd = tab.shell_cwd.take().or(record.cwd);
                        consumed.push(old_id.clone());
                    }
                });
                let tree = without_code_review_tabs(PaneNode::from_state(&state));
                self.discard_scrollback(consumed, cx);
                self.adopt_running_terminals(tree, path)
            }
            None => self
                .tree_from_running_terminals(path)
                .unwrap_or_else(|| new_worktree_tree(self.config.default_pane_kind)),
        };
        self.trees.insert(path.to_owned(), tree);
        self.drop_closed_terminals(cx);
        self.save_tree(path, cx);
        self.save_scrollback(cx);
    }

    /// Pick up worktrees created outside this window (for example by the
    /// `tempest` CLI or MCP `create_worktree`) without waiting for the
    /// periodic sidebar refresh.
    pub(super) fn refresh_worktrees(&mut self, cx: &mut Context<Self>) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let (changes, issue_links) = cx
                .background_executor()
                .spawn(async move {
                    let changes = manager.lock().check_for_worktree_changes();
                    let links = tempest_core::issue::IssueLinkStore::load(&paths).all().clone();
                    (changes, links)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut changed = !changes.is_empty();
                for (repo_id, worktrees) in changes {
                    this.worktrees.insert(repo_id, worktrees);
                }
                this.reload_fan_out_runs(cx);
                if this.issue_links != issue_links {
                    this.issue_links = issue_links;
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn select_worktree(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        // Going to a worktree is going to see it, not an overlay view.
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.file_menu = None;
        self.ensure_worktree_tree(path, cx);
        self.selected = Some(path.to_owned());
        if let Some(session) = &mut self.session {
            session.set_selected_worktree_path(path);
        }
        self.schedule_save(cx);
        self.save_layout(cx);
        // The file tree follows the worktree. Find in Files is still local-only.
        if tempest_core::hosts::is_host_path(path) {
            self.find = None;
        }
        if self.sidebar_mode == SidebarMode::Files {
            self.show_files(cx);
        }
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    fn current_tree(&self) -> Option<(&str, &PaneNode)> {
        let path = self.selected.as_deref()?;
        Some((path, self.trees.get(path)?))
    }

    /// The focused pane of the selected worktree, or its first pane.
    fn current_pane(&self) -> Option<&Pane> {
        let (path, tree) = self.current_tree()?;
        self.focused_panes
            .get(path)
            .and_then(|id| tree.find_pane(id))
            .or_else(|| tree.all_panes().into_iter().next())
    }

    /// Replace the selected worktree's tree and persist it.
    fn set_tree(&mut self, tree: PaneNode, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        self.trees.insert(path.clone(), tree);
        self.drop_closed_terminals(cx);
        self.save_tree(&path, cx);
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    /// Let go of terminals whose tabs are gone, which ends their processes.
    fn drop_closed_terminals(&mut self, cx: &mut Context<Self>) {
        let open: HashSet<(String, String)> = self
            .trees
            .iter()
            .flat_map(|(worktree, tree)| {
                tree.all_panes().into_iter().flat_map(move |pane| {
                    pane.tabs
                        .iter()
                        .filter_map(move |tab| Some((worktree.clone(), tab.terminal_id.clone()?)))
                })
            })
            .collect();
        let closed_entries: Vec<(String, String)> =
            self.tab_terminals.iter().filter(|key| !open.contains(*key)).cloned().collect();
        self.terminals.retain(|key, _| open.contains(key));
        self.tab_terminals = open;
        if closed_entries.is_empty() {
            return;
        }
        for entry @ (worktree, id) in &closed_entries {
            self.first_prompts.remove(entry);
            if self.pending_launch_comments.get(id).is_some_and(|p| p.worktree == *worktree) {
                self.fail_pending_launch_comments(
                    id,
                    "Agent tab was closed before starting.".to_owned(),
                    cx,
                );
            }
        }
        // Only forget attention / scrollback for terminal ids that no remaining
        // tab on any other worktree still holds.
        let still_open_ids: HashSet<&str> =
            self.tab_terminals.iter().map(|(_, id)| id.as_str()).collect();
        let closed_unique_ids: Vec<String> = closed_entries
            .iter()
            .map(|(_, id)| id)
            .filter(|id| !still_open_ids.contains(id.as_str()))
            .cloned()
            .collect();
        if !closed_unique_ids.is_empty() {
            for id in &closed_unique_ids {
                self.revoke_terminal_browser_grant(id);
            }
            self.forget_terminals(&closed_unique_ids, cx);
        }
        // A hosted terminal outlives its view, so closing its tab has to
        // end it explicitly. Off this thread: it is a round trip to the core.
        if let Some(host) = self.host.clone() {
            let targets: Vec<(String, Option<String>, String)> = closed_entries
                .into_iter()
                .map(|(worktree, id)| {
                    let machine =
                        tempest_core::hosts::parse_host_path(&worktree).map(|(m, _)| m.to_owned());
                    (id, machine, worktree)
                })
                .collect();
            std::thread::spawn(move || {
                for (id, machine, worktree) in targets {
                    let _ = host.close_on(&id, machine.as_deref(), Some(&worktree));
                }
            });
        }
        self.closed_terminals.extend(closed_unique_ids);
    }

    /// Remove and return every unclaimed running terminal belonging to
    /// `worktree_path`, oldest first.
    fn take_running_for(&mut self, worktree_path: &str) -> Vec<(String, HcTerminal)> {
        let mut ids: Vec<(u64, String)> = self
            .running
            .iter()
            .filter(|(_, terminal)| running_matches_worktree(terminal, worktree_path))
            .map(|(id, terminal)| (terminal.created_ms, id.clone()))
            .collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|(_, id)| self.running.remove(&id).map(|terminal| (id, terminal)))
            .collect()
    }

    /// A worktree with no saved layout takes its tabs from any terminals
    /// already running in it instead of opening a default tab alongside them.
    fn tree_from_running_terminals(&mut self, worktree_path: &str) -> Option<PaneNode> {
        let strays = self.take_running_for(worktree_path);
        if strays.is_empty() {
            return None;
        }
        let mut selected = None;
        let mut tabs = Vec::with_capacity(strays.len());
        for (id, terminal) in strays {
            let wants_focus =
                terminal.labels.get(tempest_hc::labels::FOCUS).is_some_and(|focus| focus == "1");
            let tab = agents::tab_for_stray(&id, &terminal);
            if wants_focus || selected.is_none() {
                selected = Some(tab.id.clone());
            }
            tabs.push(tab);
        }
        let mut pane = Pane::new(None);
        pane.tabs = tabs;
        pane.selected_tab_id = selected;
        Some(PaneNode::Leaf(pane))
    }

    /// Give a tab to any terminal still running for this worktree that no
    /// saved tab refers to, so nothing runs out of sight.
    fn adopt_running_terminals(&mut self, tree: PaneNode, worktree_path: &str) -> PaneNode {
        let strays = self.take_running_for(worktree_path);
        let Some(pane_id) = tree.all_panes().first().map(|pane| pane.id.clone()) else {
            return tree;
        };
        strays.into_iter().fold(tree, |tree, (id, terminal)| {
            let wants_focus =
                terminal.labels.get(tempest_hc::labels::FOCUS).is_some_and(|focus| focus == "1");
            let tab = agents::tab_for_stray(&id, &terminal);
            tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                if wants_focus || pane.selected_tab_id.is_none() {
                    pane.selected_tab_id = Some(tab.id.clone());
                }
                pane.tabs.push(tab.clone());
                pane
            })
        })
    }

    /// Follow herdr-core's events. For now this is only how the app learns
    /// that the connection dropped; agent status arrives the same way.
    fn watch_session_host(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let (notices, mut heard) = futures::channel::mpsc::unbounded();
        cx.spawn(async move |this, cx| {
            let subscribed = cx
                .background_executor()
                .spawn({
                    let host = host.clone();
                    async move {
                        host.subscribe(move |notice| drop(notices.unbounded_send(notice))).ok()
                    }
                })
                .await;
            let Some(snapshot) = subscribed else {
                let _ = this.update(cx, |this, cx| this.session_host_lost(cx));
                return;
            };
            let _ = this.update(cx, |this, cx| this.apply_hosted_snapshot(snapshot, cx));
            use futures::StreamExt;
            while let Some(notice) = heard.next().await {
                match notice {
                    HcNotice::Event(event) => {
                        if this.update(cx, |this, cx| this.apply_hosted_event(event, cx)).is_err() {
                            return;
                        }
                    }
                    HcNotice::Resync if !host.is_connected() => {
                        let _ = this.update(cx, |this, cx| this.session_host_lost(cx));
                        return;
                    }
                    // Events were missed: ask for everything again.
                    HcNotice::Resync => {
                        let host = host.clone();
                        let listed =
                            cx.background_executor().spawn(async move { host.hosted().ok() }).await;
                        if let Some(listed) = listed {
                            let terminals = listed.into_values().collect();
                            let _ = this
                                .update(cx, |this, cx| this.apply_hosted_snapshot(terminals, cx));
                        }
                    }
                }
            }
        })
        .detach();
    }

    /// herdr-core went away (stopped, restarted or crashed). The programs
    /// may well still be running under its holder. Keep trying to get back
    /// to them; views are rebuilt, and so reattached, once connected.
    fn session_host_lost(&mut self, cx: &mut Context<Self>) {
        if self.reconnecting {
            return;
        }
        self.reconnecting = true;
        self.terminals.clear();
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let host = cx.background_executor().spawn(async { connect_session_host() }).await;
                let Some(host) = host else {
                    if this.update(cx, |_, _| ()).is_err() {
                        return;
                    }
                    continue;
                };
                let _ = this.update(cx, |this, cx| {
                    let client = host.client().clone();
                    this.host = Some(host);
                    this.reconnecting = false;
                    this.refocus = true;
                    // Rebind open remote editors and Git views to the new client
                    // while preserving unsaved text.
                    for editor in this.editors.values() {
                        editor.read(cx).rebind_host(client.clone());
                    }
                    let git_views: Vec<_> = this.git_views.values().cloned().collect();
                    for view in git_views {
                        view.update(cx, |view, cx| view.rebind_host(client.clone(), cx));
                    }
                    if let Some(root) = this.selected.clone()
                        && tempest_core::hosts::is_host_path(&root)
                        && this.file_trees.contains_key(&root)
                    {
                        this.refresh_host_tree(&root, cx);
                    }
                    this.watch_session_host(cx);
                    cx.notify();
                });
                return;
            }
        })
        .detach();
    }

    /// Apply refreshed worktree lists and forget Run panes belonging to
    /// worktrees that disappeared outside Tempest.
    pub(super) fn apply_worktree_changes(
        &mut self,
        changes: Vec<(String, Vec<Worktree>)>,
        cx: &mut Context<Self>,
    ) {
        if changes.is_empty() {
            return;
        }
        for (repo_id, worktrees) in changes {
            self.worktrees.insert(repo_id, worktrees);
        }
        let known: HashSet<String> =
            self.worktrees.values().flatten().map(|worktree| worktree.path.clone()).collect();
        let gone: Vec<String> =
            self.run_panes.keys().filter(|path| !known.contains(*path)).cloned().collect();
        for path in gone {
            self.forget_run_pane(&path, cx);
        }
    }

    /// Whether a full-window modal (Settings, a dialog, or About) currently
    /// covers the workspace panes and Run pane.
    pub(super) fn has_blocking_overlay(&self) -> bool {
        self.settings_open || self.dialog.is_some() || self.about.is_some()
    }

    /// Hosted terminals that are not on screen need no emulator here: the
    /// core keeps their screens and repaints on attach. Let their views go,
    /// and tell the attention system which terminals are on screen.
    fn release_hidden_terminals(&mut self, window_active: bool, cx: &mut Context<Self>) {
        let (selected_path, visible_ids): (Option<String>, HashSet<String>) = match self
            .current_tree()
        {
            // Code Review, Worktree Manager, Compare Agent Runs and Scheduled
            // Work cover every pane, the Git view the worktree's.
            _ if self.code_review_open
                || self.managing.is_some()
                || self.fan_out_view.is_some()
                || self.scheduled_work.is_some() =>
            {
                (None, HashSet::new())
            }
            Some((path, _)) if self.vcs_mode.contains(path) => (None, HashSet::new()),
            Some((path, tree)) => {
                let maximized = self.maximized_panes.get(path).and_then(|id| tree.find_pane(id));
                let panes = maximized.map(|pane| vec![pane]).unwrap_or_else(|| tree.all_panes());
                let ids = panes
                    .into_iter()
                    .filter_map(|pane| pane.selected_tab()?.terminal_id.clone())
                    .collect();
                (Some(path.to_owned()), ids)
            }
            None => (None, HashSet::new()),
        };
        let mut visible: Vec<String> = visible_ids.iter().cloned().collect();
        if let Some(run_terminal) = self.visible_run_terminal() {
            visible.push(run_terminal.to_owned());
        }
        if self.host.is_some() {
            self.terminals.retain(|(worktree, id), _| {
                selected_path.as_deref() == Some(worktree.as_str()) && visible_ids.contains(id)
            });
            if window_active {
                self.mark_seen(&visible);
            }
        }
        visible.sort();
        visible.dedup();
        self.attention_visibility(window_active, &visible, cx);
    }

    // --- Scrollback persistence ---

    /// Delete saved contents that are no longer needed.
    fn discard_scrollback(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        let Some(store) = self.scrollback_store.clone().filter(|_| !ids.is_empty()) else {
            return;
        };
        cx.background_executor()
            .spawn(async move {
                for id in ids {
                    store.delete(&id);
                }
            })
            .detach();
    }

    /// What to write for every open terminal, gathered without doing any I/O.
    fn scrollback_job(&mut self, cx: &mut Context<Self>) -> Option<impl FnOnce() + Send + use<>> {
        if self.host.is_some() {
            // The core keeps every terminal's screen and history itself.
            self.closed_terminals.clear();
            return None;
        }
        let store = self.scrollback_store.clone()?;
        let closed = std::mem::take(&mut self.closed_terminals);
        // A tab not yet shown has no terminal; keep what it was restored with.
        let mut pending: Vec<PendingScrollback> = Vec::new();
        for (worktree, tree) in &self.trees {
            for tab in tree.all_panes().into_iter().flat_map(|pane| pane.tabs.iter()) {
                let Some(id) = &tab.terminal_id else {
                    continue;
                };
                let terminal = self
                    .terminals
                    .get(&(worktree.clone(), id.clone()))
                    .map(|view| view.read(cx).terminal().clone());
                pending.push(PendingScrollback {
                    id: id.clone(),
                    terminal,
                    restored: tab.scrollback_content.clone(),
                    cwd: tab.shell_cwd.clone(),
                });
            }
        }
        Some(move || {
            for id in closed {
                store.delete(&id);
            }
            for PendingScrollback { id, terminal, restored, cwd } in pending {
                let scrollback = match terminal {
                    Some(terminal) => terminal.serialize(SCROLLBACK_LINES),
                    None => restored.unwrap_or_default(),
                };
                if !scrollback.is_empty() {
                    let _ = store.write(&id, &ScrollbackRecord { scrollback, cwd });
                }
            }
        })
    }

    /// Save every terminal's recent output in the background.
    fn save_scrollback(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.scrollback_job(cx) {
            cx.background_executor().spawn(async move { job() }).detach();
        }
    }

    fn terminal_for(
        &mut self,
        tab: &PaneTab,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        if self.reconnecting {
            return None;
        }
        let id = tab.terminal_id.clone()?;
        let key = (worktree_path.to_owned(), id.clone());
        if let Some(view) = self.terminals.get(&key) {
            return Some(view.clone());
        }
        if tempest_core::hosts::is_host_path(worktree_path) {
            return self.host_terminal_for(tab, &id, worktree_path, cx);
        }
        let (mut launch, kind) = self.launch_for_tab(tab, &id, worktree_path, cx)?;
        let worktree =
            self.worktrees.values().flatten().find(|worktree| worktree.path == worktree_path);
        let repo = worktree
            .and_then(|worktree| self.repos.iter().find(|repo| repo.path == worktree.repo_path));
        launch.env.extend(terminal_context_env(
            &id,
            worktree_path,
            worktree.map(|worktree| (worktree.id.as_str(), worktree.name.as_str())),
            repo.map(|repo| repo.id.as_str()),
            kind,
        ));
        // Mint a worktree-scoped capability token, pin `trusted_terminal_worktrees`,
        // and persist positive `gui_launched_terminal` provenance ONLY when Tempest GUI
        // is launching a brand-new terminal process. Attaching a view to an already-running,
        // adopted, or legacy `herdr-core` terminal never upgrades it into trusted authority.
        let attaching_existing = self.hosted.contains_key(&id) || tab.reattach;
        if !attaching_existing {
            let browser_token = self.mint_browser_token(
                worktree_path.to_owned(),
                id.clone(),
                kind,
                tab.label.clone(),
            );
            launch.env.insert("TEMPEST_BROWSER_TOKEN".to_owned(), browser_token);
            self.mark_tab_gui_launched(worktree_path, &id, cx);
        }
        // So the `tempest` command line inside finds the same data.
        launch.env.insert(
            "TEMPEST_CONFIG_DIR".to_owned(),
            self.paths.root().to_string_lossy().into_owned(),
        );
        // And the same terminals.
        launch.env.insert("TEMPEST_HC_SESSION".to_owned(), tempest_hc::session_name());
        // And any scratch Keychain service override, so nested `tempest` CLI
        // calls never fall back to the live Keychain service.
        if let Some(service) = tempest_core::secrets::keychain_service_override() {
            launch.env.insert(tempest_core::secrets::KEYCHAIN_SERVICE_ENV.to_owned(), service);
        }
        let cwd = tab.shell_cwd.clone().unwrap_or_else(|| worktree_path.to_owned());
        let size = TermSize::new(120, 40);
        let (terminal, events) = match &self.host {
            Some(host) => {
                let labels = agents::launch_labels(tab, kind, &launch);
                let spec = OpenSpec {
                    terminal_id: id.clone(),
                    command: launch.command,
                    cwd: Some(cwd),
                    env: BTreeMap::from([
                        ("TERM".to_owned(), "xterm-256color".to_owned()),
                        ("COLORTERM".to_owned(), "truecolor".to_owned()),
                        // As tempest2 names itself to programs, and with our version.
                        ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
                        ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
                    ])
                    .into_iter()
                    .chain(launch.env)
                    .collect(),
                    worktree: worktree_path.to_owned(),
                    kind: kind.to_owned(),
                    labels,
                    machine: None,
                    // What the tab showed before, when its program is not
                    // found running: after a restart of the machine, or
                    // the first launch after an earlier Tempest.
                    restored: tab.scrollback_content.clone(),
                    attach_only: false,
                    expected_machine_target: None,
                    launch_guard: None,
                    pre_launch_lock: Some(local_worktree_launch_lock(
                        self.paths.clone(),
                        worktree_path.to_owned(),
                    )),
                };
                host.open(spec, size)
            }
            None => {
                #[cfg(test)]
                let command = if self.live || self.test_zdotdir.is_some() {
                    launch.command
                } else {
                    test_shell_command(launch.command)
                };
                #[cfg(not(test))]
                let command = launch.command;
                #[cfg(test)]
                if let Some(zdotdir) = &self.test_zdotdir {
                    launch.env.insert("ZDOTDIR".to_owned(), zdotdir.to_string_lossy().into_owned());
                }
                let options = SpawnOptions {
                    command,
                    env: launch.env.into_iter().collect(),
                    cwd: Some(PathBuf::from(cwd)),
                    restored_scrollback: tab.scrollback_content.clone(),
                    ..Default::default()
                };
                // Opening the PTY and starting the program wait on the
                // system: the terminal is shown at once and starts off this
                // thread. One whose view is gone by then starts nothing.
                let (terminal, events, pending) = Terminal::spawn_deferred(options, size);
                cx.background_executor().spawn(async move { pending.start() }).detach();
                (terminal, events)
            }
        };
        let view = cx.new(|cx| TerminalView::new(terminal, events, cx));
        let event_worktree = worktree_path.to_owned();
        let terminal_id = id.clone();
        cx.subscribe(&view, move |this, _, event: &TerminalViewEvent, cx| {
            this.on_terminal_event(&event_worktree, &terminal_id, event, cx)
        })
        .detach();
        self.terminals.insert((worktree_path.to_owned(), id), view.clone());
        Some(view)
    }

    /// Where a terminal's tab is: worktree path, pane id, tab id.
    fn locate_terminal(&self, terminal_id: &str) -> Option<(String, String, String)> {
        self.trees.iter().find_map(|(path, tree)| {
            tree.all_panes().into_iter().find_map(|pane| {
                let tab =
                    pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                Some((path.clone(), pane.id.clone(), tab.id.clone()))
            })
        })
    }

    /// Where a terminal's tab is within a specific worktree: pane id, tab id.
    fn locate_terminal_in(
        &self,
        worktree_path: &str,
        terminal_id: &str,
    ) -> Option<(String, String)> {
        let tree = self.trees.get(worktree_path)?;
        tree.all_panes().into_iter().find_map(|pane| {
            let tab =
                pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
            Some((pane.id.clone(), tab.id.clone()))
        })
    }

    pub(super) fn on_terminal_event(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        event: &TerminalViewEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalViewEvent::Started => {
                self.on_launch_terminal_started(worktree_path, terminal_id, cx);
            }
            TerminalViewEvent::SpawnFailed(message) => {
                if self
                    .pending_launch_comments
                    .get(terminal_id)
                    .is_some_and(|p| p.worktree == worktree_path)
                {
                    self.fail_pending_launch_comments(terminal_id, message.clone(), cx);
                }
            }
            TerminalViewEvent::Exited(code) => {
                if self
                    .pending_launch_comments
                    .get(terminal_id)
                    .is_some_and(|p| p.worktree == worktree_path)
                {
                    self.on_launch_terminal_exited(terminal_id, *code, cx);
                }
            }
            TerminalViewEvent::CloseRequested => {
                let Some((pane_id, tab_id)) = self.locate_terminal_in(worktree_path, terminal_id)
                else {
                    return;
                };
                if let Some(tree) = self.trees.get(worktree_path) {
                    let tree = tree_without_tab(tree, &pane_id, &tab_id);
                    self.trees.insert(worktree_path.to_owned(), tree);
                    self.progress.remove(terminal_id);
                    self.drop_closed_terminals(cx);
                    self.save_tree(worktree_path, cx);
                    // Focus moves on the next render, which has the window.
                    self.refocus = true;
                    cx.notify();
                }
            }
            TerminalViewEvent::Cwd(cwd) => {
                let Some((pane_id, tab_id)) = self.locate_terminal_in(worktree_path, terminal_id)
                else {
                    return;
                };
                if let Some(tree) = self.trees.get(worktree_path) {
                    let tree = tree.updating_pane(&pane_id, &|pane| {
                        let mut pane = pane.clone();
                        if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                            tab.shell_cwd = Some(cwd.clone());
                        }
                        pane
                    });
                    self.trees.insert(worktree_path.to_owned(), tree);
                    self.save_tree(worktree_path, cx);
                }
            }
            TerminalViewEvent::Progress { state, value } => {
                if *state == ProgressState::None {
                    self.progress.remove(terminal_id);
                } else {
                    self.progress.insert(terminal_id.to_owned(), (*state, *value));
                }
                cx.notify();
            }
            TerminalViewEvent::Notification { title, body } => {
                self.terminal_notification(terminal_id, title, body.as_deref(), cx);
            }
            TerminalViewEvent::PromptAnswered => {
                self.prompt_answered(terminal_id, cx);
            }
            TerminalViewEvent::OpenUrl { url, in_pane: false } => cx.open_url(url),
            TerminalViewEvent::OpenUrl { url, in_pane: true } => {
                // Beside the terminal, as a page an agent shows is.
                if self.locate_terminal_in(worktree_path, terminal_id).is_some() {
                    self.pages_to_show.push((
                        worktree_path.to_owned(),
                        terminal_id.to_owned(),
                        url.clone(),
                    ));
                    cx.notify();
                }
            }
        }
    }

    fn focus_current_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Nor behind Code Review or Scheduled Work, which have inputs of their own.
        if self.palette.is_some() || self.code_review_open || self.scheduled_work.is_some() {
            return;
        }
        // Nothing behind a manager or Compare Agent Runs may take the keys.
        if self.managing.is_some() || self.fan_out_view.is_some() {
            self.focus.focus(window, cx);
            return;
        }
        let editor = self
            .current_pane()
            .and_then(|pane| pane.selected_tab())
            .and_then(|tab| self.editors.get(&tab.id))
            .cloned();
        if let Some(editor) = editor {
            editor.update(cx, |editor, cx| editor.focus(window, cx));
            return;
        }
        // A browser's page, or its address field while it has no page.
        let browser = self
            .current_pane()
            .and_then(|pane| pane.selected_tab())
            .and_then(|tab| self.browsers.get(&tab.id))
            .cloned();
        if let Some(browser) = browser {
            browser.update(cx, |browser, cx| browser.focus(window, cx));
            return;
        }
        let target = self.selected.clone().and_then(|path| {
            let tab = self.current_pane()?.selected_tab()?.clone();
            self.terminal_for(&tab, &path, cx)
        });
        match target {
            Some(view) => view.read(cx).focus_handle().focus(window, cx),
            None => self.focus.focus(window, cx),
        }
    }

    fn select_tab(
        &mut self,
        pane_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A tab is selected to be seen, not left behind an overlay.
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        let path = path.to_owned();
        let tab_id = tab_id.to_owned();
        let tree = tree.updating_pane(pane_id, &|pane| Pane {
            selected_tab_id: Some(tab_id.clone()),
            ..pane.clone()
        });
        self.focused_panes.insert(path, pane_id.to_owned());
        self.save_layout(cx);
        self.set_tree(tree, window, cx);
    }

    fn add_tab(
        &mut self,
        pane_id: &str,
        tab: PaneTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        let path = path.to_owned();
        let tree = tree.updating_pane(pane_id, &|pane| {
            let mut pane = pane.clone();
            pane.selected_tab_id = Some(tab.id.clone());
            pane.tabs.push(tab.clone());
            pane
        });
        self.focused_panes.insert(path, pane_id.to_owned());
        self.save_layout(cx);
        self.set_tree(tree, window, cx);
    }

    fn close_tab(
        &mut self,
        pane_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, tree)) = self.current_tree() else {
            return;
        };
        if tree.find_pane(pane_id).is_none() {
            return;
        }
        // Unsaved changes are not thrown away without asking.
        if let Some(editor) = self.editors.get(tab_id).filter(|editor| editor.read(cx).is_dirty()) {
            let editor = editor.clone();
            let name = editor.read(cx).file_name();
            let answer = window.prompt(
                gpui_kit::PromptLevel::Warning,
                &format!("Save changes to {name}?"),
                Some("Your changes will be lost if you do not save them."),
                &["Save", "Don't Save", "Cancel"],
                cx,
            );
            let (pane_id, tab_id) = (pane_id.to_owned(), tab_id.to_owned());
            cx.spawn_in(window, async move |this, cx| {
                let close = match answer.await {
                    Ok(0) => {
                        match editor.update_in(cx, |editor, window, cx| editor.save(window, cx)) {
                            Ok(saving) => saving.await,
                            Err(_) => false,
                        }
                    }
                    Ok(1) => true,
                    _ => false,
                };
                if close {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.close_tab_now(&pane_id, &tab_id, window, cx)
                    });
                }
            })
            .detach();
            return;
        }
        self.close_tab_now(pane_id, tab_id, window, cx);
    }

    fn close_tab_now(
        &mut self,
        pane_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, tree)) = self.current_tree() else {
            return;
        };
        let tree = tree_without_tab(tree, pane_id, tab_id);
        self.set_tree(tree, window, cx);
    }

    // --- Keys and commands ---

    /// Every key press passes through here before anything inside the
    /// window sees it, so Tempest's shortcuts win over a focused terminal.
    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(about) = &self.about {
            // About sits above every other overlay and keeps keyboard focus inside itself.
            if event.keystroke.key == "tab"
                && !event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
            {
                if !about.focus.contains_focused(window, cx) {
                    about.close_focus.focus(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                return;
            }
            match event.keystroke.key.as_str() {
                "escape" => self.close_about(window, cx),
                "enter" | "space" => {
                    if about.url_focus.is_focused(window) {
                        cx.open_url(dialogs::ABOUT_URL);
                    } else {
                        self.close_about(window, cx);
                    }
                }
                _ => {}
            }
            cx.stop_propagation();
            return;
        }
        if self.dialog.is_some() {
            // A dialog sits above settings and takes the keyboard; only its own keys do anything.
            if self.dialog_key(event, window, cx) {
                cx.stop_propagation();
            }
            return;
        }
        if self.settings_open {
            // A shortcut being recorded takes the next key press whole.
            if let Some(command) = self.recording_key {
                if event.keystroke.key == "escape" {
                    self.recording_key = None;
                    cx.notify();
                } else if let Some(chord) = chord_from_event(event) {
                    self.recording_key = None;
                    self.set_keybinding(command, Some(Some(chord)), cx);
                }
                cx.stop_propagation();
                return;
            }
            // The settings take the keyboard; Escape puts them away.
            if event.keystroke.key == "escape" {
                self.settings_open = false;
                cx.notify();
                cx.stop_propagation();
            }
            return;
        }
        if self.palette.is_some() && self.palette_key(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        if self.find.is_some() && self.find_key(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key == "escape"
            && !event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.shift
            && let Some(view) = self.fan_out_view.clone()
        {
            let closed_diff = view.update(cx, |view, cx| view.close_shared_diff(cx));
            if !closed_diff {
                self.close_fan_out_view(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        let Some(chord) = chord_from_event(event) else {
            return;
        };
        let in_editor = self.active_editor(window, cx).is_some();
        match self.keymap.press_in(&chord, in_editor) {
            KeyOutcome::Unbound => {}
            KeyOutcome::Aborted => cx.stop_propagation(),
            KeyOutcome::Pending => {
                cx.stop_propagation();
                self.chord_generation += 1;
                let generation = self.chord_generation;
                cx.spawn(async move |this, cx| {
                    let timeout = Duration::from_millis(CHORD_TIMEOUT_MS);
                    cx.background_executor().timer(timeout).await;
                    let _ = this.update(cx, |this, _| {
                        if this.chord_generation == generation {
                            this.keymap.clear_pending();
                        }
                    });
                })
                .detach();
            }
            KeyOutcome::Run(command_id) => {
                cx.stop_propagation();
                self.run_command(command_id, window, cx);
            }
        }
    }

    /// The built-in editor whose document text currently holds keyboard focus,
    /// if no modal or overlay is covering the worktree's panes.
    fn active_editor(&self, window: &Window, cx: &gpui_kit::App) -> Option<Entity<EditorView>> {
        if self.about.is_some()
            || self.dialog.is_some()
            || self.settings_open
            || self.palette.is_some()
            || self.find.is_some()
            || self.code_review_open
            || self.managing.is_some()
            || self.fan_out_view.is_some()
            || self.scheduled_work.is_some()
        {
            return None;
        }
        if self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) {
            return None;
        }
        let pane_editor = self
            .current_pane()
            .and_then(|pane| pane.selected_tab())
            .and_then(|tab| self.editors.get(&tab.id).cloned());
        if let Some(editor) =
            pane_editor.filter(|editor| editor.read(cx).is_text_focused(window, cx))
        {
            return Some(editor);
        }
        self.editors.values().find(|editor| editor.read(cx).is_text_focused(window, cx)).cloned()
    }

    /// The editor an editor command should act on: the focused one, or else
    /// the current pane's active editor tab (for palette / menu invocations),
    /// unless a modal or overlay is open.
    fn target_editor(&self, window: &Window, cx: &gpui_kit::App) -> Option<Entity<EditorView>> {
        if self.about.is_some()
            || self.dialog.is_some()
            || self.settings_open
            || self.palette.is_some()
            || self.find.is_some()
            || self.code_review_open
            || self.managing.is_some()
            || self.fan_out_view.is_some()
            || self.scheduled_work.is_some()
        {
            return None;
        }
        if let Some(editor) = self.active_editor(window, cx) {
            return Some(editor);
        }
        if self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) {
            return None;
        }
        self.current_pane()
            .and_then(|pane| pane.selected_tab())
            .and_then(|tab| self.editors.get(&tab.id).cloned())
    }

    pub(crate) fn run_command(
        &mut self,
        command_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refused_on_host(command_id, cx) {
            return;
        }
        // What a command shows in the worktree's place, its sidebar or Run
        // pane would be hidden behind Code Review. ⌘5 with no worktree
        // shows nothing.
        let was_reviewing = self.code_review_open
            && (command_id == "close-tab"
                || (COVERED_COMMANDS.contains(&command_id)
                    && !(command_id == "vcs-view" && self.selected.is_none())));
        if was_reviewing {
            self.set_code_review_open(false, window, cx);
            // ⌘W puts Code Review away; it must not close a tab hidden
            // behind it.
            if command_id == "close-tab" {
                return;
            }
        }
        if self.managing.is_some() {
            match command_id {
                // ⌘W closes what is in front: a manager, not a tab behind it.
                "close-tab" => return self.close_managing(window, cx),
                // ⌘R measures again.
                "vcs.refresh" => {
                    self.refresh_managing(cx);
                    return;
                }
                _ => {}
            }
        }
        if self.fan_out_view.is_some() {
            match command_id {
                "close-tab" => return self.close_fan_out_view(window, cx),
                "vcs.refresh" => {
                    if let Some(view) = self.fan_out_view.clone() {
                        view.update(cx, |view, cx| view.refresh(cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        if self.scheduled_work.is_some() {
            match command_id {
                "close-tab" => return self.close_scheduled_work(window, cx),
                "vcs.refresh" => {
                    if let Some(view) = self.scheduled_work.clone() {
                        view.update(cx, |view, cx| view.refresh(cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        // What a command shows in the worktree's place would be hidden
        // behind the Worktree or Session Manager, Compare Agent Runs, or Scheduled Work.
        let was_managing = (!worktree_manager::keeps_worktree_manager(command_id)
            && self.managing.take().is_some())
            || (!fan_out::keeps_fan_out_view(command_id) && self.fan_out_view.take().is_some())
            || (!scheduled_work::keeps_scheduled_work(command_id)
                && self.scheduled_work.take().is_some());
        if was_managing {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
        match command_id {
            "palette.toggle" => self.toggle_palette(window, cx),
            "help.keymap" => self.show_single_tab(PaneTabKind::KeymapHelp, window, cx),
            "history" => self.show_single_tab(PaneTabKind::HistoryViewer, window, cx),
            "new-browser" => self.open_in_browser_tab("", window, cx),
            "open-repo-in-browser" => self.open_repo_in_browser(window, cx),
            // Kept for tempest2's id (and smoke runs): it shows Code
            // Review rather than toggling it.
            "pr-dashboard" => self.set_code_review_open(true, window, cx),
            "view-pr-in-browser" => self.view_pr_in_browser(window, cx),
            "pr.create" => self.open_pr_dialog(false, window, cx),
            "pr.link" => self.open_link_pr(window, cx),
            "pr.review" => self.open_review_pr(window, cx),
            // Out of Code Review or the Worktree Manager into a panel it was
            // hiding: that is the panel asked for, so it stays.
            "session-panel.toggle"
                if (was_managing || was_reviewing) && self.session_panel_visible =>
            {
                cx.notify()
            }
            "session-panel.toggle" => {
                self.session_panel_visible = !self.session_panel_visible;
                self.save_layout(cx);
                cx.notify();
            }
            "palette.files" => self.open_file_palette(None, window, cx),
            "run-script" => self.open_script_palette(window, cx),
            // For smoke runs: the settings of the first repository.
            "debug.repo-settings" => {
                if let Some(repo) = self.repos.first().cloned() {
                    self.open_repo_settings(repo, window, cx);
                }
            }
            "palette.recent-files" => self.open_recent_palette(window, cx),
            "open-settings" => {
                self.settings_open = !self.settings_open;
                if self.settings_open && self.env_inputs.is_none() {
                    let page_ix = std::env::var("TEMPEST_SETTINGS_PAGE")
                        .ok()
                        .and_then(|wanted| settings::page_index_for(&wanted))
                        .unwrap_or(0);
                    self.settings_state = Some(cx.new(|cx| {
                        let mut state =
                            gpui_kit::component::setting::SettingsState::new(window, cx);
                        if page_ix > 0 {
                            state.set_selected_index(
                                gpui_kit::component::setting::SelectIndex {
                                    page_ix,
                                    group_ix: None,
                                },
                                cx,
                            );
                        }
                        state
                    }));
                    self.argument_inputs =
                        Some(settings::ArgumentInputs::new(&self.config.clone(), window, cx));
                    self.env_inputs = Some(settings::EnvInputs::new(window, cx));
                }
                cx.notify();
            }
            "run-pane.toggle"
                if (was_managing || was_reviewing)
                    && self.selected.as_ref().is_some_and(|path| self.run_pane_visible(path)) =>
            {
                cx.notify()
            }
            "run-pane.toggle" => self.toggle_run_pane(cx),
            "find-in-files" => self.toggle_find(window, cx),
            "vcs-view" if self.selected.is_none() => {}
            // Out of Code Review or the Worktree Manager into a VCS view
            // it was hiding: that is the view asked for, so it stays.
            "vcs-view"
                if (was_managing || was_reviewing)
                    && self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) =>
            {
                cx.notify()
            }
            "vcs-view" => self.toggle_vcs_view(window, cx),
            "vcs.refresh" => self.refresh_vcs_view(cx),
            "vcs.add-comment" => self.command_add_diff_comment(window, cx),
            "vcs.comments-tray" => self.command_toggle_comments_tray(window, cx),
            "vcs.send-comments" => self.command_send_diff_comments(window, cx),
            "vcs.stage-hunk" | "vcs.unstage-hunk" | "vcs.discard-hunk" | "vcs.stage-lines"
            | "vcs.unstage-lines" | "vcs.discard-lines" | "vcs.next-hunk" | "vcs.prev-hunk" => {
                self.command_vcs_hunk(command_id, window, cx)
            }
            "worktree-manager" => self.toggle_worktree_manager(window, cx),
            "fan-out.start" => self.open_fan_out_dialog(None, window, cx),
            "fan-out.compare" => self.toggle_fan_out_view(window, cx),
            "session-manager" => self.toggle_session_manager(window, cx),
            "scheduled-work" => self.toggle_scheduled_work(window, cx),
            "open-with-neovim" => self.open_file_palette(Some(EditorType::Neovim), window, cx),
            "open-with-monaco" => self.open_file_palette(Some(EditorType::BuiltIn), window, cx),
            "attention.next" => self.go_to_next_waiting(window, cx),
            "notifications.toggle-silence" => self.toggle_silence(cx),
            "new-shell" => {
                if let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) {
                    let tab = default_worktree_tab(Some(PaneTabKind::Shell));
                    self.add_tab(&pane_id, tab, window, cx);
                }
            }
            "new-claude" | "new-pi" | "new-codex" | "new-antigravity" => {
                let kind = match command_id {
                    "new-pi" => PaneTabKind::Pi,
                    "new-codex" => PaneTabKind::Codex,
                    "new-antigravity" => PaneTabKind::Antigravity,
                    _ => PaneTabKind::Claude,
                };
                if let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) {
                    let tab = default_worktree_tab(Some(kind));
                    self.add_tab(&pane_id, tab, window, cx);
                }
            }
            "close-tab" => self.close_current_tab(window, cx),
            "split-pane" => self.split_pane(window, cx),
            "focus-next" | "focus-right" => self.focus_adjacent_pane(1, window, cx),
            "focus-prev" | "focus-left" => self.focus_adjacent_pane(-1, window, cx),
            "toggle-maximize" => self.toggle_maximize(window, cx),
            "reset-ratios" => {
                if let Some((_, tree)) = self.current_tree() {
                    let tree = tree.resetting_ratios();
                    self.set_tree(tree, window, cx);
                }
            }
            "editor.find-references"
            | "editor.rename"
            | "editor.go-to-symbol"
            | "editor.signature-help"
            | "editor.format-document"
            | "editor.format-selection" => {
                if let Some(editor) = self.target_editor(window, cx) {
                    editor.update(cx, |editor, cx| {
                        editor.run_command(command_id, window, cx);
                    });
                }
            }
            "sidebar.workspaces" => {
                self.set_code_review_open(false, window, cx);
                self.sidebar_visible = true;
                self.sidebar_mode = SidebarMode::Worktrees;
                cx.notify();
            }
            "sidebar.attention" => {
                // The same command again goes back to the worktrees.
                let showing = self.sidebar_visible
                    && self.sidebar_mode == SidebarMode::Attention
                    && !self.code_review_open
                    && !was_managing;
                self.set_code_review_open(false, window, cx);
                self.sidebar_mode =
                    if showing { SidebarMode::Worktrees } else { SidebarMode::Attention };
                self.sidebar_visible = true;
                cx.notify();
            }
            "sidebar.files" => {
                self.set_code_review_open(false, window, cx);
                self.sidebar_mode = SidebarMode::Files;
                self.sidebar_visible = true;
                self.show_files(cx);
            }
            "toggle-sidebar" if was_managing && self.sidebar_visible => cx.notify(),
            "toggle-sidebar" => {
                self.sidebar_visible = !self.sidebar_visible;
                cx.notify();
            }
            "add-repo" => self.add_repo(cx),
            "clone-repo" => self.open_clone_repo(window, cx),
            "add-host" => self.open_add_host(window, cx),
            "install-herdr-core" => self.ask_core_install(window, cx),
            "check-for-updates" => self.check_for_updates_now(window, cx),
            "about" => self.open_about(window, cx),
            "dashboard-view" => {
                let open = !self.code_review_open;
                self.set_code_review_open(open, window, cx)
            }
            // Back from Code Review or the Git or jj view to the worktree's tabs.
            "terminal-view" => {
                self.set_code_review_open(false, window, cx);
                if self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) {
                    self.toggle_vcs_view(window, cx);
                }
            }
            "open-plan" => self.open_current_plan(window, cx),
            "open-user-claude-settings" => {
                let file = tempest_core::config::home_dir().join(".claude/settings.json");
                self.open_claude_settings(file, None, window, cx);
            }
            "open-workspace-claude-settings" => {
                if let Some(worktree) = self.selected.clone() {
                    let file = PathBuf::from(&worktree).join(".claude/settings.json");
                    self.open_claude_settings(file, Some(PathBuf::from(worktree)), window, cx);
                }
            }
            // Commands whose features are not ported yet.
            _ => {}
        }
    }

    // --- Palette ---

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.open_palette(None, window, cx);
    }

    fn open_palette(
        &mut self,
        files: Option<crate::palette::FileList>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let palette = Palette::new(files, window, cx);
        cx.subscribe_in(&palette.input, window, |this, _, event: &InputEvent, window, cx| {
            match event {
                InputEvent::Change => {
                    if let Some(palette) = &mut this.palette {
                        palette.selected = 0;
                    }
                    this.refresh_file_matches(window, cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.run_palette_selection(window, cx),
                _ => {}
            }
        })
        .detach();
        palette.input.update(cx, |input, cx| input.focus(window, cx));
        self.palette = Some(palette);
        self.refresh_file_matches(window, cx);
        cx.notify();
    }

    /// Look again for the files matching the palette's query, if what was
    /// found is not of the query and list it has now. With no query that
    /// is the first few, at once; otherwise it is looked for off the main
    /// thread, and a newer query stops the looking for an older one. Once
    /// what was found is of the query, what was asked for meanwhile (Enter,
    /// or a pane to the side) is done.
    pub(crate) fn refresh_file_matches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(palette) = &mut self.palette else {
            return;
        };
        let Some((query, files, recent)) = palette.file_matches_wanted(cx) else {
            palette.matching = None;
            // Not if the query or the worktree changed since it was asked.
            let query = palette.query(cx);
            let pending = palette
                .pending
                .take()
                .filter(|pending| pending.query == query && pending.worktree == self.selected);
            match pending.map(|pending| pending.action) {
                Some(PaletteAction::Choose) => self.run_palette_selection_as_shown(window, cx),
                Some(PaletteAction::Beside { left }) => {
                    self.open_chosen_file_beside(left, window, cx)
                }
                None => {}
            }
            return;
        };
        if query.is_empty() {
            let found = crate::palette::match_files(&query, &files, recent);
            palette.found_files(query, files, found, cx);
            return self.refresh_file_matches(window, cx);
        }
        // Already being looked for.
        if palette
            .matching
            .as_ref()
            .is_some_and(|(asked, list, _)| *asked == query && Arc::ptr_eq(list, &files))
        {
            return;
        }
        let (asked, list) = (query.clone(), files.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let (query, files) = (asked.clone(), list.clone());
            let found = cx
                .background_executor()
                .spawn(async move { crate::palette::match_files(&query, &files, recent) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(palette) = &mut this.palette else {
                    return;
                };
                palette.found_files(asked, list, found, cx);
                cx.notify();
                this.refresh_file_matches(window, cx);
            });
        });
        palette.matching = Some((query, files, task));
    }

    /// Do `action` once the palette's file matches are of its query as it
    /// is now: at once if they are.
    fn when_files_matched(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(palette) = &mut self.palette {
            let query = palette.query(cx);
            palette.pending =
                Some(crate::palette::Pending { action, query, worktree: self.selected.clone() });
        }
        self.refresh_file_matches(window, cx);
    }

    /// "Open Recent File": the worktree's files opened lately, newest
    /// first, without those still open in a tab.
    fn open_recent_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        let open: HashSet<&str> = self
            .current_tree()
            .into_iter()
            .flat_map(|(_, tree)| tree.all_panes())
            .flat_map(|pane| &pane.tabs)
            .flat_map(|tab| [tab.editor_file_path.as_deref(), tab.markdown_file_path.as_deref()])
            .flatten()
            .collect();
        let files: Vec<String> = self
            .session
            .as_ref()
            .map(|session| session.recent_files(&root))
            .unwrap_or_default()
            .iter()
            .filter(|file| !open.contains(file.as_str()))
            .cloned()
            .collect();
        let list = crate::palette::FileList {
            root,
            editor: None,
            loading: false,
            files: Arc::new(files),
            scripts: None,
            recent: true,
        };
        self.palette = None;
        self.open_palette(Some(list), window, cx);
    }

    /// "Go to File": the palette, choosing among the worktree's files.
    fn open_file_palette(
        &mut self,
        editor: Option<EditorType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.selected.clone() else {
            return;
        };
        // Show what was found last time at once, and look again.
        let known = self.file_lists.get(&root).cloned();
        let list = crate::palette::FileList {
            root: root.clone(),
            editor,
            loading: known.is_none(),
            files: known.unwrap_or_default(),
            scripts: None,
            recent: false,
        };
        let host_target = tempest_core::hosts::parse_host_path(&root)
            .map(|(machine, there)| (machine.to_owned(), there.to_owned()));
        let host = self.host.clone();
        self.palette = None;
        self.open_palette(Some(list), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let dir = PathBuf::from(&root);
            let files = cx
                .background_executor()
                .spawn(async move {
                    if let Some((machine, remote_root)) = host_target {
                        let Some(host) = host else {
                            return Arc::new(Vec::new());
                        };
                        return Arc::new(
                            crate::host_fs::HostFs::new(host.client().clone(), machine)
                                .list_files(&remote_root),
                        );
                    }
                    Arc::new(tempest_core::files::list_files(&dir))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.file_lists.insert(root.clone(), files.clone());
                if let Some(list) = this.palette.as_mut().and_then(|palette| palette.files.as_mut())
                    && list.root == root
                    && list.scripts.is_none()
                    && !list.recent
                {
                    list.files = files;
                    list.loading = false;
                    this.refresh_file_matches(window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Keys the palette handles itself. Returns whether the key was taken.
    fn palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(palette) = &mut self.palette else {
            return false;
        };
        let count = if palette.files.is_some() {
            palette.file_matches().len()
        } else {
            palette.matches(&is_available, cx).len()
        };
        match event.keystroke.key.as_str() {
            "escape" => self.toggle_palette(window, cx),
            "down" => palette.move_selection(1, count),
            "up" => palette.move_selection(-1, count),
            "enter" => self.run_palette_selection(window, cx),
            // A file can be opened in a pane of its own, to the left or
            // the right, as in tempest2.
            side @ ("left" | "right")
                if palette.files.as_ref().is_some_and(|list| list.scripts.is_none()) =>
            {
                let left = side == "left";
                self.when_files_matched(PaletteAction::Beside { left }, window, cx);
            }
            // And a command that opens a tab can open it in a pane of
            // its own, to that side.
            side @ ("left" | "right") if palette.files.is_none() => {
                let chosen = palette.matches(&is_available, cx).get(palette.selected).copied();
                if !chosen.is_some_and(|command| command.can_open_as_pane) {
                    return false;
                }
                self.open_pane_beside(side == "left", window, cx);
                self.run_palette_selection(window, cx);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    /// Open the file chosen in the palette in a pane of its own, to the
    /// left or the right, as in tempest2.
    fn open_chosen_file_beside(&mut self, left: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(palette) = &self.palette else {
            return;
        };
        let count = palette.file_matches().len();
        if count == 0 {
            return;
        }
        // A file already in a tab is gone to, where it is: a pane
        // made for it would be left empty.
        let chosen = palette.file_matches().get(palette.selected).map(|found| found.file.clone());
        let root = palette.files.as_ref().map(|list| (list.root.clone(), list.recent));
        let already_open = chosen.zip(root).is_some_and(|(file, (root, recent))| {
            let path = if recent {
                file
            } else if tempest_core::hosts::is_host_path(&root) {
                tempest_core::hosts::join_host_path(&root, &file)
            } else {
                format!("{}/{file}", root.trim_end_matches('/'))
            };
            self.current_tree().is_some_and(|(_, tree)| {
                tree.all_panes().iter().flat_map(|pane| pane.tabs.iter()).any(|tab| {
                    [&tab.editor_file_path, &tab.markdown_file_path, &tab.image_file_path]
                        .into_iter()
                        .flatten()
                        .any(|open| *open == path)
                })
            })
        });
        if !already_open {
            self.open_pane_beside(left, window, cx);
        }
        self.run_palette_selection(window, cx);
        cx.notify();
    }

    fn run_palette_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A file is chosen from what matches the query as it is now, which
        // may still be being looked for.
        if self.palette.as_ref().is_some_and(|palette| palette.file_matches_wanted(cx).is_some()) {
            return self.when_files_matched(PaletteAction::Choose, window, cx);
        }
        self.run_palette_selection_as_shown(window, cx);
    }

    /// Run or open what is selected in the palette's list as it is shown.
    fn run_palette_selection_as_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(palette) = self.palette.take() else {
            return;
        };
        if let Some(list) = &palette.files {
            let chosen =
                palette.file_matches().get(palette.selected).map(|found| found.file.clone());
            if let Some(scripts) = &list.scripts {
                let script = chosen
                    .and_then(|shown| list.files.iter().position(|file| *file == shown))
                    .and_then(|index| scripts.get(index).cloned());
                self.focus_current_tab(window, cx);
                if let Some(script) = script {
                    self.run_script(list.root.clone(), script, window, cx);
                }
                cx.notify();
                return;
            }
            match chosen {
                Some(file) => {
                    let path = if list.recent {
                        file
                    } else if tempest_core::hosts::is_host_path(&list.root) {
                        tempest_core::hosts::join_host_path(&list.root, &file)
                    } else {
                        format!("{}/{file}", list.root.trim_end_matches('/'))
                    };
                    self.open_file(&path, None, list.editor, window, cx);
                }
                None => self.focus_current_tab(window, cx),
            }
            cx.notify();
            return;
        }
        let chosen =
            palette.matches(&is_available, cx).get(palette.selected).map(|command| command.id);
        self.focus_current_tab(window, cx);
        if let Some(command_id) = chosen {
            self.run_command(command_id, window, cx);
        }
        cx.notify();
    }

    // --- Editor tabs ---

    /// Open a worktree's directory in another app.
    pub(crate) fn open_worktree_in(
        &mut self,
        app_id: &str,
        worktree_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tempest_core::open_in::{Open, open_command};
        match open_command(app_id, worktree_path) {
            Some(Open::Spawn(command)) => {
                std::thread::spawn(move || {
                    if let Some((program, arguments)) = command.split_first() {
                        let _ = std::process::Command::new(program)
                            .args(arguments)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                });
            }
            // A terminal program gets a tab in that worktree, opened on its directory.
            Some(Open::InTerminal(_)) => {
                self.select_worktree(worktree_path, window, cx);
                self.open_file(worktree_path, None, Some(EditorType::Neovim), window, cx);
            }
            None => {}
        }
        cx.notify();
    }

    /// Whether files open in the built-in editor when nothing says
    /// otherwise. As in tempest2: only if the `editor` setting is "monaco";
    /// the default is the terminal editor, `nvim`.
    fn builtin_editor_is_default(&self) -> bool {
        self.config.editor.as_deref() == Some("monaco")
    }

    /// Whether a tab shows its file in the built-in editor rather than in
    /// a terminal editor such as Neovim.
    fn is_builtin_editor(&self, tab: &PaneTab) -> bool {
        tab.kind == PaneTabKind::Editor
            && match tab.editor_type {
                Some(kind) => kind == EditorType::BuiltIn,
                None => self.builtin_editor_is_default(),
            }
    }

    /// Show a file: its tab if it has one in this worktree, else a new
    /// tab in the current pane. `editor` chooses between the built-in
    /// editor and the terminal one; `None` follows the settings.
    pub(crate) fn open_file(
        &mut self,
        path: &str,
        line: Option<u32>,
        editor: Option<EditorType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A file is opened to be seen.
        self.set_code_review_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        // Remembered for "Open Recent File".
        if let (Some(worktree), Some(session)) = (self.selected.clone(), &mut self.session) {
            session.record_recent_file(&worktree, path);
            self.schedule_save(cx);
        }
        let on_host = tempest_core::hosts::is_host_path(path);
        // Markdown and images open in their viewers on local worktrees, unless
        // an editor or a line was asked for. On a host, open in the editor.
        if !on_host
            && editor.is_none()
            && line.is_none()
            && (tempest_core::files::is_markdown_file(path)
                || tempest_core::files::is_image_file(path))
        {
            return self.open_in_viewer(path, window, cx);
        }
        let configured_editor = self.config.editor.as_deref().unwrap_or("nvim");
        let builtin = match editor {
            Some(kind) => kind == EditorType::BuiltIn,
            None => {
                self.builtin_editor_is_default()
                    || (on_host && matches!(configured_editor, "code" | "zed"))
            }
        };
        let Some((_, tree)) = self.current_tree() else {
            return;
        };
        let existing = tree.all_panes().into_iter().find_map(|pane| {
            let tab = pane.tabs.iter().find(|tab| {
                tab.kind == PaneTabKind::Editor
                    && self.is_builtin_editor(tab) == builtin
                    && tab.editor_file_path.as_deref() == Some(path)
            })?;
            Some((pane.id.clone(), tab.id.clone()))
        });
        if let Some((pane_id, tab_id)) = existing {
            self.select_tab(&pane_id, &tab_id, window, cx);
            // Already open: its editor goes to the line asked for.
            if let (Some(line), Some(editor)) = (line, self.editors.get(&tab_id)) {
                editor.update(cx, |editor, cx| editor.go_to_line(line, window, cx));
            }
            return;
        }
        let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) else {
            return;
        };
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        let mut tab = PaneTab::new(PaneTabKind::Editor, name);
        tab.editor_file_path = Some(path.to_owned());
        tab.editor_line_number = line;
        if builtin {
            tab.editor_type = Some(EditorType::BuiltIn);
        } else {
            // A terminal editor runs in a terminal of its own.
            tab.editor_type = Some(EditorType::Neovim);
            tab.terminal_id = Some(uuid::Uuid::new_v4().to_string());
        }
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Open a file a coding-agent session changed, always in the built-in editor
    /// with that session's baseline marked. Reuses an editor tab already showing
    /// this file's session changes (matching tempest2's `openChangedFile`).
    pub(crate) fn open_changed_file(
        &mut self,
        path: &str,
        request: tempest_history::insights::service::Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tempest_core::pane::SessionChangesRef;
        use tempest_history::insights::service::AgentKind;

        let Some(agent_kind) = request.agent_kind else {
            return self.open_file(path, None, Some(EditorType::BuiltIn), window, cx);
        };
        let tab_kind = match agent_kind {
            AgentKind::Claude => PaneTabKind::Claude,
            AgentKind::Codex => PaneTabKind::Codex,
            AgentKind::Pi => PaneTabKind::Pi,
            AgentKind::Antigravity => PaneTabKind::Antigravity,
        };
        let session_changes = SessionChangesRef {
            agent_kind: tab_kind,
            session_id: request.session_id.clone(),
            worktree_path: request.workspace_path.clone(),
        };

        self.set_code_review_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        if let (Some(worktree), Some(session)) = (self.selected.clone(), &mut self.session) {
            session.record_recent_file(&worktree, path);
            self.schedule_save(cx);
        }
        let Some((worktree_path, tree)) = self.current_tree() else {
            return;
        };
        let worktree_path = worktree_path.to_owned();
        // Reuse an existing built-in editor tab for this file (preferring one
        // already marking session changes) so we never have two independent
        // editors/save-locks/LSP writers for the same path.
        let existing = tree
            .all_panes()
            .into_iter()
            .find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| {
                    tab.kind == PaneTabKind::Editor
                        && self.is_builtin_editor(tab)
                        && tab.editor_file_path.as_deref() == Some(path)
                        && tab.session_changes.is_some()
                })?;
                Some((pane.id.clone(), tab.id.clone()))
            })
            .or_else(|| {
                tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane.tabs.iter().find(|tab| {
                        tab.kind == PaneTabKind::Editor
                            && self.is_builtin_editor(tab)
                            && tab.editor_file_path.as_deref() == Some(path)
                    })?;
                    Some((pane.id.clone(), tab.id.clone()))
                })
            });
        if let Some((pane_id, tab_id)) = existing {
            if let Some(tree) = self.trees.get(&worktree_path).cloned() {
                let updated_ref = session_changes.clone();
                let target_tab_id = tab_id.clone();
                let next = tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    if let Some(tab) = pane.tabs.iter_mut().find(|t| t.id == target_tab_id) {
                        tab.session_changes = Some(updated_ref.clone());
                    }
                    pane
                });
                self.trees.insert(worktree_path, next);
            }
            self.select_tab(&pane_id, &tab_id, window, cx);
            if let Some(editor) = self.editors.get(&tab_id).cloned() {
                let baseline = crate::editor_view::SessionBaselineContext {
                    request,
                    history: self.history.clone(),
                    service: self.insights_service.clone(),
                };
                editor.update(cx, |editor, cx| editor.set_session_baseline(baseline, cx));
            }
            return;
        }
        let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) else {
            return;
        };
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        let mut tab = PaneTab::new(PaneTabKind::Editor, name);
        tab.editor_file_path = Some(path.to_owned());
        tab.editor_type = Some(EditorType::BuiltIn);
        tab.session_changes = Some(session_changes);
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// The keymap reference: every command and the keys that run it, with
    /// the user's own bindings applied.
    fn render_keymap_help(&self) -> AnyElement {
        use tempest_core::commands::{COMMANDS, CommandCategory, effective_keystroke_for};
        use tempest_core::keystroke::format_keystroke;
        let mut page = div()
            .id("keymap-help")
            .size_full()
            .overflow_y_scroll()
            .px_8()
            .py_6()
            .flex()
            .flex_col()
            .gap_5()
            .child(div().text_size(px(18.)).child("Keyboard Shortcuts"));
        for category in CommandCategory::ALL {
            let commands: Vec<_> =
                COMMANDS.iter().filter(|command| command.category == category).collect();
            if commands.is_empty() {
                continue;
            }
            let mut section = div().flex().flex_col().max_w(px(560.)).child(
                div()
                    .pb_1()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(category.title().to_uppercase()),
            );
            for command in commands {
                let keys = effective_keystroke_for(command.id, self.keybinding_overrides.as_ref())
                    .map(format_keystroke);
                // What this build cannot do yet is listed, dimmed.
                let available = is_available(command.id);
                section = section.child(
                    div()
                        .py_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(theme::surface0())
                        .text_size(px(13.))
                        .text_color(if available { theme::text() } else { theme::overlay() })
                        .child(command.label)
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(if keys.is_some() {
                                    theme::subtext()
                                } else {
                                    theme::overlay()
                                })
                                .child(keys.unwrap_or_else(|| "—".to_owned())),
                        ),
                );
            }
            page = page.child(section);
        }
        page.into_any_element()
    }

    /// How an editor in the current worktree reaches language servers:
    /// nothing if they are switched off, globally or for the repository.
    fn lsp_context(&self) -> Option<LspContext> {
        let worktree_path = self.selected.clone()?;
        if self.config.lsp_disabled == Some(true) {
            return None;
        }
        let worktree =
            self.worktrees.values().flatten().find(|worktree| worktree.path == worktree_path)?;
        let disabled = self
            .repo_settings
            .get(&worktree.repo_path)
            .is_some_and(|settings| settings.disable_lsp == Some(true));
        if disabled {
            return None;
        }
        Some(LspContext { registry: self.lsp.clone()?, workspace_path: worktree_path })
    }

    /// The strip under an editor that says what its language server is
    /// doing, with the means to restart or stop it. Nothing when the
    /// file's language has no server or none has been asked for.
    fn render_lsp_status(
        &self,
        tab: &PaneTab,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use tempest_lsp::server::Status;
        let path = tab.editor_file_path.as_deref()?;
        let recipe =
            tempest_lsp::recipes::recipe_for_language(tempest_core::files::infer_language(path))?;
        let id = format!("{worktree_path}::{}", recipe.name);
        let state = self.lsp_states.get(&id)?;
        let memory = self.lsp_memory.get(&id).cloned();
        let (word, color) = match state.status {
            Status::Installing => ("installing…", theme::blue()),
            Status::Starting => ("starting…", theme::blue()),
            Status::Ready => ("ready", theme::green()),
            Status::Indexing => ("indexing…", theme::blue()),
            Status::Error => ("failed", theme::red()),
            Status::Stopped => ("stopped", theme::overlay()),
        };
        let link = |element_id: &'static str, label: &'static str| {
            div()
                .id(element_id)
                .cursor_pointer()
                .text_color(theme::subtext())
                .hover(|style| style.text_color(theme::text()))
                .child(label)
        };
        let (restart_id, stop_id) = (id.clone(), id);
        Some(
            div()
                .flex_none()
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .bg(theme::crust())
                .child(div().size(px(6.)).flex_none().rounded_full().bg(color))
                .child(format!("{} {word}", state.server_name))
                .children(memory.map(|shown| {
                    div()
                        .id(SharedString::from(format!("lsp-memory-{}", tab.id)))
                        .font_family("Menlo")
                        .child(shown)
                        .tooltip(|window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new("Resident memory")
                                .build(window, cx)
                        })
                }))
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_color(theme::red())
                        .children(state.last_error.clone()),
                )
                .child(link("lsp-restart", "Restart").on_click(cx.listener(
                    move |this, _, _, _| {
                        if let Some(lsp) = this.lsp.clone() {
                            let id = restart_id.clone();
                            std::thread::spawn(move || lsp.restart(&id));
                        }
                    },
                )))
                .child(link("lsp-stop", "Stop").on_click(cx.listener(move |this, _, _, _| {
                    if let Some(lsp) = this.lsp.clone() {
                        let id = stop_id.clone();
                        std::thread::spawn(move || lsp.stop(&id));
                    }
                })))
                .into_any_element(),
        )
    }

    /// The formatting settings for files of the current worktree.
    fn format_settings(&self) -> Option<FormatSettings> {
        let worktree_path = self.selected.clone()?;
        let repo =
            self.worktrees.values().flatten().find(|worktree| worktree.path == worktree_path).map(
                |worktree| self.repo_settings.get(&worktree.repo_path).cloned().unwrap_or_default(),
            );
        Some(FormatSettings { config: self.config.clone(), repo, worktree_path })
    }

    /// Start the language server registry and follow what it reports.
    fn start_lsp(&mut self, cx: &mut Context<Self>) {
        let (notices, mut heard) = futures::channel::mpsc::unbounded();
        let search_path = PathResolver::default().search_path().to_owned();
        let installer = tempest_lsp::install::Installer::new(
            self.paths.root().join("lsp"),
            search_path.clone(),
        );
        self.lsp = Some(tempest_lsp::registry::Registry::new(
            tempest_lsp::recipes::RECIPES,
            installer,
            search_path,
            Box::new(crate::lsp::Notices(notices)),
        ));
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(notice) = heard.next().await {
                let alive = this.update(cx, |this, cx| match notice {
                    LspNotice::State(state) => {
                        use tempest_lsp::server::Status;
                        if !matches!(state.status, Status::Ready | Status::Indexing) {
                            this.lsp_memory.remove(&state.id);
                        }
                        if state.status == Status::Stopped {
                            this.lsp_states.remove(&state.id);
                        } else {
                            this.lsp_states.insert(state.id.clone(), state);
                        }
                        cx.notify();
                    }
                    LspNotice::Diagnostics { server_id, uri, version, diagnostics } => {
                        let matching: Vec<_> = this
                            .editors
                            .values()
                            .filter(|editor| {
                                let view = editor.read(cx);
                                view.uri() == Some(uri.as_str())
                                    && view.server_id() == Some(server_id.as_str())
                            })
                            .cloned()
                            .collect();
                        for editor in matching {
                            editor.update(cx, |editor, cx| {
                                editor.set_diagnostics(version, &diagnostics, cx)
                            });
                        }
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
        self.sample_lsp_memory(cx);
    }

    /// Every couple of seconds, ask `ps` how much memory each running
    /// server of the worktree in front holds (off this thread), and redraw
    /// only when a figure as shown has changed. Those are the servers the
    /// editor's strip and the status bar's card can show; with none,
    /// nothing is run.
    fn sample_lsp_memory(&mut self, cx: &mut Context<Self>) {
        let (Some(registry), perf_trace) = (self.lsp.clone(), self.perf_trace.clone()) else {
            return;
        };
        self.lsp_memory_sampler = Some(cx.spawn(async move |this, cx| {
            use tempest_lsp::{memory, server::Status};
            let up = |status: Status| matches!(status, Status::Ready | Status::Indexing);
            loop {
                cx.background_executor().timer(memory::SAMPLE_INTERVAL).await;
                // The servers that are up in the worktree in front.
                let Ok(wanted) = this.update(cx, |this, _| {
                    let worktree = this.selected.clone();
                    this.lsp_states
                        .values()
                        .filter(|state| Some(&state.workspace_path) == worktree.as_ref())
                        .filter(|state| up(state.status))
                        .map(|state| state.id.clone())
                        .collect::<std::collections::HashSet<_>>()
                }) else {
                    return;
                };
                let sampled: HashMap<String, String> = if wanted.is_empty() {
                    HashMap::new()
                } else {
                    let (registry, perf_trace) = (registry.clone(), perf_trace.clone());
                    cx.background_executor()
                        .spawn(async move {
                            perf_trace.measure_sync("lsp.memorySample", None, || {
                                let live: Vec<_> = registry
                                    .live_pids()
                                    .into_iter()
                                    .filter(|(id, _)| wanted.contains(id))
                                    .collect();
                                memory::sample_pids(&live)
                                    .into_iter()
                                    .map(|sample| {
                                        (sample.server_id, memory::format_rss(sample.rss_bytes))
                                    })
                                    .collect()
                            })
                        })
                        .await
                };
                let alive = this.update(cx, |this, cx| {
                    // A server restarted while `ps` ran is not shown the
                    // old process's figure.
                    let mut sampled = sampled;
                    sampled.retain(|id, _| this.lsp_states.get(id).is_some_and(|s| up(s.status)));
                    if sampled != this.lsp_memory {
                        this.lsp_memory = sampled;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    /// Make sure every editor tab on screen has its editor, and let go of
    /// those whose tabs have closed.
    fn sync_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open: HashSet<String> = self
            .trees
            .values()
            .flat_map(PaneNode::all_panes)
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| self.is_builtin_editor(tab))
            .map(|tab| tab.id.clone())
            .collect();
        let closing: Vec<String> =
            self.editors.keys().filter(|tab_id| !open.contains(*tab_id)).cloned().collect();
        if !closing.is_empty() {
            for tab_id in &closing {
                self.record_editor_tab_view_state(tab_id, cx);
            }
            self.editors.retain(|tab_id, _| open.contains(tab_id));
            // Any remaining active editor on the same path keeps precedence.
            self.save_layout(cx);
        }
        let visible: Vec<PaneTab> = match self.current_tree() {
            Some((_, tree)) => tree
                .all_panes()
                .into_iter()
                .filter_map(|pane| pane.selected_tab())
                .filter(|tab| self.is_builtin_editor(tab) && !self.editors.contains_key(&tab.id))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        for tab in visible {
            let Some(path) = tab.editor_file_path.clone() else {
                continue;
            };
            let saved_view_state = self.editor_view_states.get(&path).cloned();
            let (line, view_state) = if tab.restored_from_session {
                // Restored tabs prefer their persisted view state, falling back
                // to `editor_line_number` (e.g. from tempest2) when none is saved.
                match saved_view_state {
                    Some(saved) => (None, Some(saved)),
                    None => (tab.editor_line_number, None),
                }
            } else if tab.editor_line_number.is_some_and(|l| l > 0) {
                (tab.editor_line_number, None)
            } else {
                (None, saved_view_state)
            };
            let format = self.format_settings();
            let editor = if let Some((machine, remote_path)) =
                tempest_core::hosts::parse_host_path(&path)
            {
                let (machine, remote_path) = (machine.to_owned(), remote_path.to_owned());
                match self.host.clone() {
                    Some(host) => {
                        let host_fs = crate::host_fs::HostFs::new(host.client().clone(), machine);
                        cx.new(|cx| {
                            EditorView::new_remote(
                                path.clone(),
                                host_fs,
                                remote_path,
                                line,
                                view_state,
                                format,
                                window,
                                cx,
                            )
                        })
                    }
                    None => cx.new(|cx| {
                        EditorView::failed(
                            PathBuf::from(&path),
                            "A file on another machine needs herdr-core (hc), which is not running here."
                                .to_owned(),
                            cx,
                        )
                    }),
                }
            } else {
                let lsp = self.lsp_context();
                let session_baseline = tab.session_changes.as_ref().and_then(|sc| {
                    use tempest_history::insights::service::{AgentKind, Request};
                    let agent_kind = match sc.agent_kind {
                        PaneTabKind::Claude => AgentKind::Claude,
                        PaneTabKind::Codex => AgentKind::Codex,
                        PaneTabKind::Pi => AgentKind::Pi,
                        PaneTabKind::Antigravity => AgentKind::Antigravity,
                        _ => return None,
                    };
                    Some(crate::editor_view::SessionBaselineContext {
                        request: Request {
                            workspace_path: sc.worktree_path.clone(),
                            agent_kind: Some(agent_kind),
                            session_id: sc.session_id.clone(),
                        },
                        history: self.history.clone(),
                        service: self.insights_service.clone(),
                    })
                });
                cx.new(|cx| {
                    EditorView::open(
                        PathBuf::from(path),
                        line,
                        view_state,
                        lsp,
                        format,
                        session_baseline,
                        window,
                        cx,
                    )
                })
            };
            let tab_id = tab.id.clone();
            cx.subscribe_in(
                &editor,
                window,
                move |this, _, event: &EditorViewEvent, window, cx| {
                    match event {
                        // The tab's label shows whether there are unsaved changes.
                        EditorViewEvent::DirtyChanged => cx.notify(),
                        EditorViewEvent::Saved => {
                            if let Some(root) = this.selected.clone()
                                && tempest_core::hosts::is_host_path(&root)
                            {
                                this.read_file_badges(&root, cx);
                            }
                        }
                        EditorViewEvent::ViewStateChanged => {
                            this.record_editor_tab_view_state(&tab_id, cx);
                            this.schedule_layout_write(cx);
                        }
                        EditorViewEvent::OpenFile { path, line } => {
                            // Guard against delayed async import/LSP results arriving
                            // after the user switched tabs or worktrees.
                            let still_visible = this.current_tree().is_some_and(|(_, tree)| {
                                tree.all_panes()
                                    .into_iter()
                                    .any(|pane| pane.selected_tab().is_some_and(|t| t.id == tab_id))
                            });
                            if still_visible {
                                this.open_file(
                                    &path.clone(),
                                    *line,
                                    Some(EditorType::BuiltIn),
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                },
            )
            .detach();
            self.editors.insert(tab.id, editor);
            self.refocus = true;
        }
    }

    // --- Pane commands ---

    fn close_current_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.current_pane() else {
            return;
        };
        if let Some(tab_id) = pane.selected_tab_id.clone() {
            let pane_id = pane.id.clone();
            self.close_tab(&pane_id, &tab_id, window, cx);
        }
    }

    /// Move a dragged tab to a pane: before one of its tabs, or to its end.
    fn move_tab(
        &mut self,
        dragged: &DraggedTab,
        to_pane: &str,
        before_tab: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if before_tab == Some(dragged.tab_id.as_str()) {
            return;
        }
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        let Some(target) = tree.find_pane(to_pane) else {
            return;
        };
        // The place is counted among the tabs that will be there once the
        // dragged one has been taken out.
        let at = before_tab.and_then(|before| {
            target
                .tabs
                .iter()
                .filter(|tab| tab.id != dragged.tab_id)
                .position(|tab| tab.id == before)
        });
        let path = path.to_owned();
        let tree = tree.moving_tab(&dragged.tab_id, &dragged.pane_id, to_pane, at);
        self.focused_panes.insert(path.clone(), to_pane.to_owned());
        self.maximized_panes.remove(&path);
        self.set_tree(tree, window, cx);
    }

    fn split_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.split_pane_with(default_worktree_tab(Some(PaneTabKind::Shell)), window, cx);
    }

    /// A new pane beside the one in front, holding a tab.
    fn split_pane_with(&mut self, tab: PaneTab, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        let Some(anchor) = self.current_pane().map(|pane| pane.id.clone()) else {
            return;
        };
        let path = path.to_owned();
        let new_pane = Pane::new(Some(tab));
        let tree = tree.adding_pane(&new_pane, &anchor);
        self.focused_panes.insert(path.clone(), new_pane.id.clone());
        self.maximized_panes.remove(&path);
        self.set_tree(tree, window, cx);
    }

    /// Make an empty pane beside the one in front and go to it, for what
    /// is opened next.
    fn open_pane_beside(&mut self, before: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        let Some(anchor) = self.current_pane().map(|pane| pane.id.clone()) else {
            return;
        };
        let path = path.to_owned();
        let new_pane = Pane::new(None);
        let tree = if before {
            tree.adding_pane_before(&new_pane, &anchor)
        } else {
            tree.adding_pane(&new_pane, &anchor)
        };
        self.focused_panes.insert(path.clone(), new_pane.id.clone());
        self.maximized_panes.remove(&path);
        self.set_tree(tree, window, cx);
    }

    fn focus_adjacent_pane(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        // With one pane maximized there is nowhere to go.
        if self.maximized_panes.contains_key(path) {
            return;
        }
        let panes = tree.all_panes();
        let current = self.current_pane().map(|pane| pane.id.as_str());
        let index = panes.iter().position(|pane| Some(pane.id.as_str()) == current).unwrap_or(0);
        let next =
            panes[(index as isize + step).rem_euclid(panes.len() as isize) as usize].id.clone();
        let path = path.to_owned();
        self.focused_panes.insert(path, next);
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    fn toggle_maximize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if self.maximized_panes.remove(&path).is_none()
            && let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone())
        {
            self.maximized_panes.insert(path, pane_id);
        }
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    /// Show the plan the Claude session in front is working to, if it has
    /// written one. The transcript is read off the main thread.
    fn open_current_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(worktree), Some(tab)) =
            (self.selected.clone(), self.current_pane().and_then(|pane| pane.selected_tab()))
        else {
            return;
        };
        if tempest_core::hosts::is_host_path(&worktree) {
            return;
        }
        let (PaneTabKind::Claude, Some(session)) = (tab.kind, tab.session_id.clone()) else {
            self.notice = Some("Open Current Plan is for a Claude tab with a session.".to_owned());
            return cx.notify();
        };
        cx.spawn_in(window, async move |this, cx| {
            let plan = cx
                .background_executor()
                .spawn(async move { tempest_core::agents::claude_plan_path(&session, &worktree) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match plan {
                Some(plan) => this.open_in_viewer(&plan.to_string_lossy(), window, cx),
                None => {
                    this.notice = Some("This session has not written a plan.".to_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Open one of Claude's settings files in the editor. One that is not
    /// there yet is made, empty, once the user has agreed.
    /// `within` is the directory a new file must really be in: a
    /// worktree's `.claude` may be a link to somewhere else, and nothing
    /// is made there.
    fn open_claude_settings(
        &mut self,
        file: PathBuf,
        within: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = file.to_string_lossy().into_owned();
        cx.spawn_in(window, async move |this, cx| {
            let looked = file.clone();
            let exists = cx.background_executor().spawn(async move { looked.is_file() }).await;
            if !exists {
                let answer = cx.update(|window, cx| {
                    window.prompt(
                        gpui_kit::PromptLevel::Info,
                        "Create the settings file?",
                        Some(&format!("{path} does not exist yet.")),
                        &["Create", "Cancel"],
                        cx,
                    )
                });
                let Ok(answer) = answer else {
                    return;
                };
                if answer.await != Ok(0) {
                    return;
                }
                let made = cx
                    .background_executor()
                    .spawn(async move {
                        if let Some(folder) = file.parent() {
                            std::fs::create_dir_all(folder)?;
                            let inside = match &within {
                                None => true,
                                Some(within) => matches!(
                                    (folder.canonicalize(), within.canonicalize()),
                                    (Ok(folder), Ok(within)) if folder.starts_with(&within)
                                ),
                            };
                            if !inside {
                                return Err(std::io::Error::other(
                                    "its folder is a link to somewhere outside the worktree",
                                ));
                            }
                        }
                        // Not over a file made in the meantime.
                        match std::fs::OpenOptions::new().write(true).create_new(true).open(&file) {
                            Ok(mut made) => std::io::Write::write_all(&mut made, b"{}\n"),
                            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                                Ok(())
                            }
                            Err(error) => Err(error),
                        }
                    })
                    .await;
                if let Err(error) = made {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some(format!("Could not create {path}: {error}"));
                        cx.notify();
                    });
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.open_file(&path, None, None, window, cx);
            });
        })
        .detach();
    }

    fn add_repo(&mut self, cx: &mut Context<Self>) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add Repository".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let added = cx
                .background_executor()
                .spawn(async move {
                    let mut manager = manager.lock();
                    let repo = manager.add_repo(&path.to_string_lossy())?;
                    let worktrees = manager.worktrees(&repo.id);
                    Ok::<_, tempest_core::vcs::VcsError>((repo, worktrees))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A folder that is not a repository is ignored, as in tempest2.
                if let Ok((repo, worktrees)) = added {
                    if !this.repos.iter().any(|existing| existing.id == repo.id) {
                        this.repos.push(repo.clone());
                    }
                    this.worktrees.insert(repo.id, worktrees);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // --- Dividers ---

    fn drag_divider(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.drag_run_pane(event, cx) || self.drag_edge(event, cx) {
            return;
        }
        let Some(drag) = &mut self.divider_drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_divider_drag(cx);
            return;
        }
        let width = self.split_widths.borrow().get(&drag.split_id).copied().unwrap_or(px(0.));
        if width <= px(0.) {
            return;
        }
        let delta = f32::from(event.position.x - drag.last_x) / f32::from(width);
        drag.last_x = event.position.x;
        let (split_id, index) = (drag.split_id.clone(), drag.index);
        if let Some(path) = self.selected.clone()
            && let Some(tree) = self.trees.get(&path)
        {
            let tree = tree.dragging_divider(&split_id, index, delta as f64);
            self.trees.insert(path, tree);
            cx.notify();
        }
    }

    fn end_divider_drag(&mut self, cx: &mut Context<Self>) {
        if self.run_pane_drag.take().is_some() | self.edge_drag.take().is_some() {
            self.save_layout(cx);
        }
        if self.divider_drag.take().is_some()
            && let Some(path) = self.selected.clone()
        {
            self.save_tree(&path, cx);
        }
    }

    fn toggle_repo(&mut self, repo_id: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.repos.iter_mut().find(|repo| repo.id == repo_id) else {
            return;
        };
        repo.is_expanded = !repo.is_expanded;
        if let Some(session) = &mut self.session {
            session.set_repo_collapsed(repo_id, !repo.is_expanded);
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Follow the pointer while the edge of the sidebar or of the session
    /// panel is being dragged. Returns whether one is.
    fn drag_edge(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) -> bool {
        let Some((edge, last)) = self.edge_drag else {
            return false;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.edge_drag = None;
            return false;
        }
        let moved = f32::from(event.position.x - last);
        match edge {
            Edge::Sidebar => self.sidebar_width = (self.sidebar_width + moved).clamp(180., 520.),
            // The panel is on the right: dragging left makes it wider.
            Edge::SessionPanel => {
                self.session_panel_width = (self.session_panel_width - moved).clamp(220., 640.)
            }
        }
        self.edge_drag = Some((edge, event.position.x));
        cx.notify();
        true
    }

    /// The edge of a side panel, to drag.
    fn render_edge(&self, edge: Edge, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(match edge {
                Edge::Sidebar => "sidebar-edge",
                Edge::SessionPanel => "session-panel-edge",
            })
            .w(px(4.))
            .h_full()
            .flex_none()
            // Over the panel's own border, so it takes no room of its own.
            .mx(px(-2.))
            .cursor(CursorStyle::ResizeLeftRight)
            .hover(|style| style.bg(theme::blue().opacity(0.5)))
            .when(self.edge_drag.is_some_and(|(dragged, _)| dragged == edge), |handle| {
                handle.bg(theme::blue().opacity(0.5))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.edge_drag = Some((edge, event.position.x));
                    cx.stop_propagation();
                }),
            )
    }

    // --- Rendering ---

    /// The sidebar: one of its three lists, and under the worktrees the
    /// way to add a repository.
    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w(px(self.sidebar_width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(theme::crust())
            .child(div().flex_1().min_h_0().child(self.render_sidebar_content(cx)))
            .when(self.sidebar_mode == SidebarMode::Worktrees, |sidebar| {
                sidebar.child(self.render_sidebar_foot(cx))
            })
            .into_any_element()
    }

    fn render_sidebar_content(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.sidebar_mode {
            SidebarMode::Attention => return self.render_attention_list(cx).into_any_element(),
            SidebarMode::Files => return self.render_file_tree(cx),
            SidebarMode::Worktrees => {}
        }
        let mut list = div()
            .id("sidebar-list")
            .flex_1()
            .overflow_y_scroll()
            .px_2()
            .py_2()
            .flex()
            .flex_col()
            .gap_0p5();
        if self.manager.is_none() {
            list = list.child(div().p_2().text_color(theme::overlay()).child("Loading…"));
        } else if self.repos.is_empty() {
            list =
                list.child(div().p_2().text_color(theme::overlay()).child("No repositories yet."));
        }
        for (index, repo) in self.repos.iter().enumerate() {
            let repo_id = repo.id.clone();
            let worktrees = self.worktrees.get(&repo.id).map(Vec::as_slice).unwrap_or_default();
            let group = SharedString::from(format!("repo-row-{}", repo.id));
            // A repository heads its worktrees: smaller, heavier, quieter.
            list = list.child(
                div()
                    .id(SharedString::from(format!("repo-{}", repo.id)))
                    .group(group.clone())
                    .h(px(28.))
                    .when(index > 0, |row| row.mt_2())
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(theme::subtext())
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_repo(&repo_id, cx)))
                    .on_mouse_down(MouseButton::Right, {
                        let repo = repo.clone();
                        cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            this.context_menu = None;
                            this.repo_menu = Some((event.position, repo.clone()));
                            cx.notify();
                        })
                    })
                    .child(
                        Icon::new(if repo.is_expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .with_size(px(12.))
                        .text_color(theme::overlay()),
                    )
                    .child(Icon::new(IconName::FolderGit2).with_size(px(14.)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(repo.name.to_uppercase()),
                    )
                    // Folded, it says how many worktrees it holds.
                    .when(!repo.is_expanded && !worktrees.is_empty(), |row| {
                        row.child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme::overlay())
                                .child(worktrees.len().to_string()),
                        )
                    })
                    .child({
                        let repo_id = repo.id.clone();
                        div()
                            .id(SharedString::from(format!("new-worktree-{}", repo.id)))
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .text_color(theme::overlay())
                            // Out of the way until the pointer is on the row.
                            .invisible()
                            .group_hover(group, |style| style.visible())
                            .hover(|style| style.bg(theme::surface1()).text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_new_worktree(&repo_id, window, cx);
                            }))
                            .child(Icon::new(IconName::Plus).with_size(px(12.)))
                    }),
            );
            if !repo.is_expanded {
                continue;
            }
            // Those put out of the way are under a line of their own,
            // which opens to show them.
            let (hidden, shown): (Vec<&Worktree>, Vec<&Worktree>) =
                worktrees.iter().partition(|worktree| self.is_worktree_hidden(&worktree.path));
            for worktree in shown {
                list = list.child(self.render_worktree_row(worktree, cx));
            }
            if hidden.is_empty() {
                continue;
            }
            let open = self.hidden_shown.contains(&repo.id);
            let repo_id = repo.id.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("hidden-{}", repo.id)))
                    .h(px(22.))
                    .pl(px(26.))
                    .pr_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.hidden_shown.remove(&repo_id) {
                            this.hidden_shown.insert(repo_id.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .with_size(px(11.)),
                    )
                    .child(format!("Hidden  {}", hidden.len())),
            );
            if open {
                for worktree in hidden {
                    list = list
                        .child(div().opacity(0.6).child(self.render_worktree_row(worktree, cx)));
                }
            }
        }

        let list = list.children(self.render_hosts(cx));
        div().size_full().flex().flex_col().child(list).into_any_element()
    }

    /// Whether a worktree has been put out of the way in the sidebar.
    pub(crate) fn is_worktree_hidden(&self, worktree_path: &str) -> bool {
        self.session
            .as_ref()
            .and_then(|session| session.state())
            .and_then(|state| state.hidden_worktree_paths.as_ref())
            .is_some_and(|hidden| hidden.iter().any(|path| path == worktree_path))
    }

    /// Put a worktree out of the way in the sidebar, or bring it back.
    /// It goes on as before: only where it is listed changes.
    pub(crate) fn set_worktree_hidden(
        &mut self,
        worktree_path: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = &mut self.session {
            session.set_worktree_hidden(worktree_path, hidden);
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// A worktree under its repository: a dot for how its agents are
    /// doing, its title (or failing one its name) and what has changed, and
    /// under them its branch.
    fn render_worktree_row(&self, worktree: &Worktree, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected.as_deref() == Some(worktree.path.as_str());
        let info = self.sidebar_info.get(&worktree.path);
        let path = worktree.path.clone();
        let activity = self.worktree_activity(&worktree.path);
        // The dot sits under the repository's icon, so names line up.
        let dot =
            div().w(px(14.)).h(px(18.)).flex_none().flex().items_center().justify_center().child(
                match activity
                    .filter(|activity| *activity != tempest_core::attention::Activity::Idle)
                {
                    Some(activity) => {
                        div().size(px(7.)).rounded_full().bg(agents::activity_color(activity))
                    }
                    None => {
                        div().size(px(7.)).rounded_full().border_1().border_color(theme::surface1())
                    }
                },
            );
        let stats = info.and_then(|info| info.diff_stats).filter(|stats| stats.files_changed > 0);
        // Under a title, a worktree with no branch to show still says which
        // one it is, by its folder.
        let branch = info
            .and_then(|info| info.bookmark_name.clone())
            .map(|branch| (IconName::GitBranch, branch))
            .or_else(|| {
                worktree.title.is_some().then(|| (IconName::Folder, worktree.name.clone()))
            });
        let linked_issue = self.issue_links.get(&worktree.path).cloned();

        div()
            .id(SharedString::from(format!("worktree-{}", worktree.id)))
            .debug_selector({
                let id = worktree.id.clone();
                move || format!("worktree-{id}")
            })
            .relative()
            // Past the repository's chevron.
            .pl(px(26.))
            .pr_2()
            .py_1()
            .flex()
            .items_start()
            .gap_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| {
                row.bg(theme::surface0()).child(
                    div()
                        .absolute()
                        .left_0()
                        .top_1()
                        .bottom_1()
                        .w(px(2.))
                        .rounded_r_sm()
                        .bg(theme::blue()),
                )
            })
            .hover(|style| style.bg(theme::surface0()))
            .on_click(
                cx.listener(move |this, _, window, cx| this.select_worktree(&path, window, cx)),
            )
            .on_mouse_down(MouseButton::Right, {
                let worktree = worktree.clone();
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.repo_menu = None;
                    this.context_menu = Some(dialogs::ContextMenu {
                        position: event.position,
                        worktree: worktree.clone(),
                    });
                    cx.notify();
                })
            })
            .child(dot)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(18.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(13.))
                            .text_color(if selected { theme::text() } else { theme::subtext1() })
                            .child(div().flex_1().truncate().child(worktree.label().to_owned()))
                            .children(stats.map(|stats| {
                                // In a box of their own, apart from the name.
                                div()
                                    .flex_none()
                                    .flex()
                                    .gap_1()
                                    .px_1p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme::surface1())
                                    .text_size(px(10.))
                                    .child(
                                        div()
                                            .text_color(theme::green())
                                            .child(format!("+{}", stats.additions)),
                                    )
                                    .child(
                                        div()
                                            .text_color(theme::red())
                                            .child(format!("−{}", stats.deletions)),
                                    )
                            })),
                    )
                    .when(branch.is_some() || linked_issue.is_some(), |col| {
                        let worktree_id = worktree.id.clone();
                        col.child(
                            div()
                                .h(px(16.))
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .children(branch.map(|(icon, branch)| {
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(Icon::new(icon).with_size(px(10.)))
                                        .child(div().truncate().child(branch))
                                }))
                                .children(linked_issue.map(|issue| {
                                    div()
                                        .debug_selector(move || {
                                            format!("worktree-issue-{worktree_id}")
                                        })
                                        .flex_none()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(theme::surface0())
                                        .text_size(px(10.))
                                        .text_color(theme::blue())
                                        .child(format!("#{}", issue.number))
                                })),
                        )
                    })
                    .children(self.render_sidebar_run_badge(&worktree.path, cx)),
            )
    }

    fn render_node(
        &mut self,
        node: &PaneNode,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            PaneNode::Leaf(pane) => self.render_pane(pane, worktree_path, cx).into_any_element(),
            PaneNode::Split { id, children, ratios } => {
                let widths = self.split_widths.clone();
                let split_id = id.clone();
                // Remember how wide this split is, for divider drags.
                let measure = canvas(
                    move |bounds, _, _| {
                        widths.borrow_mut().insert(split_id, bounds.size.width);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full();
                let mut row = div().relative().size_full().flex().child(measure);
                for (index, child) in children.iter().enumerate() {
                    let ratio = ratios.get(index).copied().unwrap_or(1. / children.len() as f64);
                    if index > 0 {
                        let split_id = id.clone();
                        row = row.child(
                            div()
                                .id(SharedString::from(format!("divider-{id}-{index}")))
                                .h_full()
                                .w(px(5.))
                                .flex_none()
                                .cursor(CursorStyle::ResizeLeftRight)
                                .bg(theme::crust())
                                .hover(|style| style.bg(theme::surface1()))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(
                                        move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                                            this.divider_drag = Some(DividerDrag {
                                                split_id: split_id.clone(),
                                                index: index - 1,
                                                last_x: event.position.x,
                                            });
                                            cx.stop_propagation();
                                        },
                                    ),
                                ),
                        );
                    }
                    row = row.child(
                        div()
                            .h_full()
                            .flex_basis(relative(ratio as f32))
                            .flex_grow(1.)
                            .flex_shrink(1.)
                            .min_w(px(60.))
                            .overflow_hidden()
                            .child(self.render_node(child, worktree_path, cx)),
                    );
                }
                row.into_any_element()
            }
        }
    }

    fn render_pane(
        &mut self,
        pane: &Pane,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bar_pane = pane.id.clone();
        let mut tab_bar = div()
            .id(SharedString::from(format!("tab-bar-{}", pane.id)))
            .h(px(28.))
            .flex_none()
            .flex()
            .items_center()
            .bg(theme::base())
            .border_b_1()
            .border_color(theme::surface0())
            // A tab dropped on the bar itself goes to the end.
            .drag_over::<DraggedTab>(|style, _, _, _| style.bg(theme::surface0()))
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                this.move_tab(dragged, &bar_pane, None, window, cx);
            }));
        for tab in &pane.tabs {
            let selected = Some(&tab.id) == pane.selected_tab_id.as_ref();
            let tab_background = theme::pane_background(tab.needs_terminal());
            // In the light theme a terminal's tab is still dark when in front.
            let on_dark = selected && theme::is_light() && tab.needs_terminal();
            let (pane_id, tab_id) = (pane.id.clone(), tab.id.clone());
            let (close_pane_id, close_tab_id) = (pane.id.clone(), tab.id.clone());
            tab_bar = tab_bar.child(
                div()
                    .id(SharedString::from(format!("tab-{}", tab.id)))
                    .debug_selector({
                        let id = tab.id.clone();
                        move || format!("tab-{id}")
                    })
                    .group("tab")
                    .h_full()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .relative()
                    .border_r_1()
                    .border_color(theme::surface0())
                    .text_color(match (selected, on_dark) {
                        (true, true) => theme::on_terminal(false),
                        (true, false) => theme::text(),
                        (false, _) => theme::overlay(),
                    })
                    .when(selected, |tab| {
                        // The tab in front is lit along its top edge, and is
                        // of a piece with what is under it.
                        tab.bg(tab_background).child(
                            div().absolute().top_0().left_0().right_0().h(px(2.)).bg(theme::blue()),
                        )
                    })
                    .hover(|style| style.text_color(theme::text()))
                    .child(Icon::new(chrome::tab_icon(tab.kind)).with_size(px(13.)).text_color(
                        match (selected, on_dark) {
                            (true, true) => theme::on_terminal(true),
                            (true, false) => theme::subtext(),
                            (false, _) => theme::overlay(),
                        },
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_tab(&pane_id, &tab_id, window, cx)
                    }))
                    // The middle button closes a tab, as in a browser.
                    .on_mouse_down(MouseButton::Middle, {
                        let (pane_id, tab_id) = (pane.id.clone(), tab.id.clone());
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab(&pane_id, &tab_id, window, cx)
                        })
                    })
                    // Tabs are dragged to reorder them, or to another pane.
                    .on_drag(
                        DraggedTab {
                            pane_id: pane.id.clone(),
                            tab_id: tab.id.clone(),
                            label: tab.label.clone(),
                        },
                        |dragged, _, _, cx| {
                            let label = dragged.label.clone();
                            cx.new(|_| crate::terminal_view::DraggedFileLabel(label))
                        },
                    )
                    .drag_over::<DraggedTab>(|style, _, _, _| {
                        style.border_l_2().border_color(theme::blue())
                    })
                    .on_drop(cx.listener({
                        let (to_pane, before) = (pane.id.clone(), tab.id.clone());
                        move |this, dragged: &DraggedTab, window, cx| {
                            cx.stop_propagation();
                            this.move_tab(dragged, &to_pane, Some(&before), window, cx);
                        }
                    }))
                    .children(self.tab_activity(tab).map(|activity| {
                        div()
                            .size(px(6.))
                            .flex_none()
                            .rounded_full()
                            .bg(agents::activity_color(activity))
                    }))
                    .children(
                        self.editors
                            .get(&tab.id)
                            .filter(|editor| editor.read(cx).is_dirty())
                            .map(|_| div().text_color(theme::subtext()).child("●")),
                    )
                    .child(tab.label.clone())
                    // What the file has gained and lost since the last commit.
                    .children(
                        self.editors
                            .get(&tab.id)
                            .map(|editor| editor.read(cx).change_summary())
                            .filter(|summary| *summary != (0, 0))
                            .map(|(added, removed)| {
                                div()
                                    .flex()
                                    .gap_1()
                                    .text_size(px(10.))
                                    .child(
                                        div().text_color(theme::green()).child(format!("+{added}")),
                                    )
                                    .child(
                                        div().text_color(theme::red()).child(format!("−{removed}")),
                                    )
                            }),
                    )
                    .children(tab.terminal_id.as_ref().and_then(|id| self.progress.get(id)).map(
                        |(state, value)| {
                            let (text, color) = match state {
                                ProgressState::Error => (format!("{value}%"), theme::red()),
                                ProgressState::Pause => (format!("{value}%"), theme::overlay()),
                                ProgressState::Indeterminate => ("…".to_owned(), theme::blue()),
                                _ => (format!("{value}%"), theme::blue()),
                            };
                            div().text_size(px(10.)).text_color(color).child(text)
                        },
                    ))
                    .children(self.browsers.get(&tab.id).and_then(|view| {
                        let view = view.read(cx);
                        match view.control_state() {
                            tempest_core::browser::control::ControlState::AgentDriving(_) => Some(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(theme::mauve().opacity(0.22))
                                    .text_size(px(10.))
                                    .text_color(theme::mauve())
                                    .child("Agent"),
                            ),
                            tempest_core::browser::control::ControlState::UserDriving {
                                pending_handoff: true,
                                ..
                            } => Some(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(theme::yellow().opacity(0.22))
                                    .text_size(px(10.))
                                    .text_color(theme::yellow())
                                    .child("Needs you"),
                            ),
                            tempest_core::browser::control::ControlState::UserDriving {
                                pending_handoff: false,
                                ..
                            } => Some(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(theme::surface1())
                                    .text_size(px(10.))
                                    .text_color(theme::subtext())
                                    .child("You"),
                            ),
                            _ => None,
                        }
                    }))
                    .child(
                        div()
                            .id(SharedString::from(format!("close-{}", tab.id)))
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .text_color(theme::overlay())
                            .hover(|style| style.bg(theme::surface1()).text_color(theme::text()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab(&close_pane_id, &close_tab_id, window, cx)
                            }))
                            .child(Icon::new(IconName::X).with_size(px(11.))),
                    ),
            );
        }
        tab_bar = tab_bar.child(self.render_new_tab_button(&pane.id, cx));

        let content: AnyElement = match pane.selected_tab() {
            Some(tab) if self.is_builtin_editor(tab) => match self.editors.get(&tab.id) {
                Some(editor) => div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().flex_1().overflow_hidden().child(editor.clone()))
                    .children(self.render_lsp_status(tab, worktree_path, cx))
                    .into_any_element(),
                None => div().into_any_element(),
            },
            Some(tab) if tab.kind == PaneTabKind::KeymapHelp => self.render_keymap_help(),
            Some(tab)
                if matches!(
                    tab.kind,
                    PaneTabKind::Browser | PaneTabKind::MarkdownViewer | PaneTabKind::ImageViewer
                ) =>
            {
                match self.browsers.get(&tab.id) {
                    Some(view) => view.clone().into_any_element(),
                    None => div().into_any_element(),
                }
            }
            Some(tab) if tab.kind == PaneTabKind::HistoryViewer => {
                match self.history_views.get(&tab.id) {
                    Some(view) => view.clone().into_any_element(),
                    None => div().into_any_element(),
                }
            }
            Some(tab) => match self.terminal_for(tab, worktree_path, cx) {
                Some(terminal) => terminal.into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(theme::overlay())
                    .child(if self.reconnecting {
                        "Reconnecting to herdr-core…".to_owned()
                    } else {
                        let launching = tab.terminal_id.as_ref().is_some_and(|id| {
                            self.launching.contains(&(worktree_path.to_owned(), id.clone()))
                        });
                        match self.tab_errors.get(&tab.id) {
                            Some(error) => error.clone(),
                            None if launching => format!("Starting {}…", tab.label),
                            None => {
                                format!("{} tabs are not available in this build yet.", tab.label)
                            }
                        }
                    })
                    .into_any_element(),
            },
            None => div().into_any_element(),
        };

        let shows_terminal = pane.selected_tab().is_none_or(PaneTab::needs_terminal);
        // Active background `AgentDriving` tabs stay painted behind GPUI's
        // content in their pane for a short idle window so screenshots of
        // unselected tabs remain live without stealing focus (`docs/phase0-spikes.md`).
        let selected_id = pane.selected_tab().map(|t| t.id.as_str());
        let hidden_live_browsers: Vec<Entity<crate::browser_view::BrowserView>> = pane
            .tabs
            .iter()
            .filter(|tab| tab.kind == PaneTabKind::Browser && Some(tab.id.as_str()) != selected_id)
            .filter_map(|tab| self.browsers.get(&tab.id))
            .filter(|view| view.read(cx).should_paint_behind())
            .cloned()
            .collect();
        let pane_bg = theme::pane_background(shows_terminal);
        let mut area = div().flex_1().overflow_hidden().relative();
        if hidden_live_browsers.is_empty() {
            area = area.pl_2().pt_1().child(content);
        } else {
            area = area
                .children(
                    hidden_live_browsers
                        .into_iter()
                        .map(|view| div().absolute().inset_0().child(view)),
                )
                .child(
                    div().absolute().inset_0().occlude().bg(pane_bg).pl_2().pt_1().child(content),
                );
        }
        div().size_full().flex().flex_col().bg(pane_bg).child(tab_bar).child(
            area
                // A tab dropped on a side of the pane makes a pane of
                // its own there. The zones are only there during a
                // drag: GPUI counts any hitbox over a native view as
                // covering it, so at other times they would keep
                // clicks from a browser page's left and right quarters.
                .when(cx.has_active_drag(), |area| {
                    area.child(self.split_drop_zone(&pane.id, true, cx))
                        .child(self.split_drop_zone(&pane.id, false, cx))
                }),
        )
    }

    /// The window right of the activity bar when neither Code Review nor
    /// the Worktree Manager is covering it: the sidebar, the worktree's
    /// panes (or its Git view) with its toolbar and Run pane, and the
    /// Session panel.
    fn render_worktree_body(
        &mut self,
        body: gpui_kit::Div,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let current = self.current_tree().map(|(path, tree)| (path.to_owned(), tree.clone()));
        let vcs = self.selected.clone().filter(|path| self.vcs_mode.contains(path));
        let main: AnyElement = match current {
            Some(_) if vcs.is_some() => self.render_vcs_view(&vcs.unwrap_or_default()),
            Some((path, tree)) => {
                let maximized =
                    self.maximized_panes.get(&path).and_then(|id| tree.find_pane(id)).cloned();
                match maximized {
                    Some(pane) => self.render_pane(&pane, &path, cx).into_any_element(),
                    None => self.render_node(&tree, &path, cx),
                }
            }
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme::overlay())
                .child(if self.manager.is_some() { "Select a worktree" } else { "" })
                .into_any_element(),
        };

        let run_pane = self.selected.clone().and_then(|path| self.render_run_pane(&path, cx));
        body.when(self.sidebar_visible, |body| {
            body.child(self.render_sidebar(cx)).child(self.render_edge(Edge::Sidebar, cx))
        })
        .child(
            div()
                .flex_1()
                .h_full()
                .overflow_hidden()
                .flex()
                .flex_col()
                .children(self.render_worktree_toolbar(cx).or_else(|| self.render_host_toolbar(cx)))
                .children(self.render_host_helpers_banner(cx))
                .child(div().flex_1().min_h_0().w_full().overflow_hidden().child(main))
                .children(run_pane),
        )
        .children(
            self.session_panel
                .clone()
                .filter(|_| self.session_panel_visible && self.selected_host().is_none())
                .map(|panel| {
                    div()
                        .debug_selector(|| "session-panel".to_owned())
                        .h_full()
                        .flex_none()
                        .flex()
                        .child(self.render_edge(Edge::SessionPanel, cx))
                        .child(div().w(px(self.session_panel_width)).h_full().child(panel))
                }),
        )
    }

    /// A quarter of a pane, at its left or right, that takes a dragged tab
    /// and puts it in a new pane on that side. It shows only while a tab
    /// is over it.
    fn split_drop_zone(
        &self,
        pane_id: &str,
        before: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let target = pane_id.to_owned();
        div()
            .debug_selector(move || {
                format!("split-drop-zone-{}", if before { "left" } else { "right" })
            })
            .absolute()
            .top_0()
            .bottom_0()
            .w(gpui_kit::relative(0.25))
            .map(|zone| if before { zone.left_0() } else { zone.right_0() })
            .drag_over::<DraggedTab>(|style, _, _, _| style.bg(theme::blue().opacity(0.18)))
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                this.split_with_tab(dragged, &target, before, window, cx);
            }))
    }

    /// Put a dragged tab in a new pane beside another.
    fn split_with_tab(
        &mut self,
        dragged: &DraggedTab,
        beside: &str,
        before: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((path, tree)) = self.current_tree() else {
            return;
        };
        // A pane's only tab is already a pane of its own beside nothing.
        let alone = tree.find_pane(&dragged.pane_id).is_none_or(|pane| pane.tabs.len() <= 1);
        if tree.find_pane(beside).is_none() || (alone && dragged.pane_id == beside) {
            return;
        }
        let path = path.to_owned();
        let new_pane = Pane::new(None);
        let tree = if before {
            tree.adding_pane_before(&new_pane, beside)
        } else {
            tree.adding_pane(&new_pane, beside)
        };
        let tree = tree.moving_tab(&dragged.tab_id, &dragged.pane_id, &new_pane.id, None);
        self.focused_panes.insert(path.clone(), new_pane.id.clone());
        self.maximized_panes.remove(&path);
        self.set_tree(tree, window, cx);
    }
}

/// The writing of a snapshot of the session state.
type SessionWrite = Box<dyn FnOnce() -> std::io::Result<()> + Send>;

/// A tab being dragged to another place.
#[derive(Clone)]
struct DraggedTab {
    pane_id: String,
    tab_id: String,
    label: String,
}

/// An edge that can be dragged to resize what it bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Sidebar,
    SessionPanel,
}

/// What the sidebar is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarMode {
    Worktrees,
    /// The agents doing or wanting something.
    Attention,
    /// The current worktree's files.
    Files,
}

/// A tree with one tab closed. The last tab takes its pane with it, and the
/// last pane is replaced by a fresh one.
fn tree_without_tab(tree: &PaneNode, pane_id: &str, tab_id: &str) -> PaneNode {
    let Some(pane) = tree.find_pane(pane_id) else {
        return tree.clone();
    };
    if pane.tabs.len() <= 1 {
        return tree.removing_pane(pane_id).unwrap_or_else(|| new_worktree_tree(None));
    }
    tree.updating_pane(pane_id, &|pane| {
        let index = pane.tabs.iter().position(|tab| tab.id == tab_id).unwrap_or(0);
        let mut pane = pane.clone();
        pane.tabs.retain(|tab| tab.id != tab_id);
        if pane.selected_tab_id.as_deref() == Some(tab_id) {
            let neighbour = index.min(pane.tabs.len() - 1);
            pane.selected_tab_id = Some(pane.tabs[neighbour].id.clone());
        }
        pane
    })
}

/// A tree without the Code Review tabs an earlier build kept: Code Review
/// covers the window now, and is not a tab.
fn without_code_review_tabs(mut tree: PaneNode) -> PaneNode {
    loop {
        let found = tree.all_panes().into_iter().find_map(|pane| {
            let tab = pane.tabs.iter().find(|tab| tab.kind == PaneTabKind::PrDashboard)?;
            Some((pane.id.clone(), tab.id.clone()))
        });
        let Some((pane_id, tab_id)) = found else {
            return tree;
        };
        tree = tree_without_tab(&tree, &pane_id, &tab_id);
    }
}

/// The layout of a worktree opened for the first time: the configured
/// default pane if it is an agent, and a shell otherwise, until the other
/// kinds of pane are ported.
fn new_worktree_tree(default: Option<PaneTabKind>) -> PaneNode {
    use PaneTabKind::{Antigravity, Claude, Codex, Pi, Shell};
    let kind = default.filter(|kind| matches!(kind, Claude | Pi | Codex | Antigravity));
    PaneNode::Leaf(Pane::new(Some(default_worktree_tab(Some(kind.unwrap_or(Shell))))))
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.answer_focus_request(window, cx);
        self.sync_editors(window, cx);
        self.drain_pending_editor_retries(window, cx);
        self.sync_browsers(window, cx);
        self.sync_history(window, cx);
        self.sync_session_panel(window, cx);
        self.ensure_scripts(cx);
        self.sync_code_review(window, cx);
        self.sync_worktree_manager(cx);
        self.sync_fan_out_view(cx);
        self.sync_scheduled_work(cx);
        if std::mem::take(&mut self.refocus) {
            self.focus_current_tab(window, cx);
        }
        self.release_hidden_terminals(window.is_window_active(), cx);
        let find = self.render_find(window, cx);
        let palette = self.palette.as_ref().map(|palette| {
            let left = (window.viewport_size().width - px(560.)) / 2.;
            // A click on a row chooses it, as Enter does the selected one.
            // A file row stands for the file drawn in it, in this palette:
            // the list may have been replaced before the click comes.
            let shown: Vec<String> =
                palette.file_matches().iter().map(|found| found.file.clone()).collect();
            let files = palette.files.is_some();
            let drawn_in = palette.input.entity_id();
            let mut pick = |index: usize| -> crate::palette::OnClick {
                let file = shown.get(index).cloned();
                Box::new(cx.listener(move |this, _, window, cx| {
                    let Some(palette) = &mut this.palette else {
                        return;
                    };
                    if files {
                        let now = palette
                            .file_matches()
                            .iter()
                            .position(|found| Some(&found.file) == file.as_ref());
                        match now {
                            Some(at) if palette.input.entity_id() == drawn_in => {
                                palette.selected = at
                            }
                            _ => return,
                        }
                    } else {
                        palette.selected = index;
                    }
                    // The row clicked is the one shown, whatever is
                    // being looked for meanwhile.
                    this.run_palette_selection_as_shown(window, cx);
                }))
            };
            let list = if palette.files.is_some() {
                palette.render_files(&mut pick).into_any_element()
            } else {
                let matches = palette.matches(&is_available, cx);
                let query = palette.input.read(cx).value().to_string();
                palette
                    .render(&matches, &query, self.keybinding_overrides.as_ref(), &mut pick)
                    .into_any_element()
            };
            deferred(anchored().position(point(left, px(90.))).child(list)).with_priority(1)
        });

        let review = self.code_review.clone().filter(|_| self.code_review_open);
        let covering = review
            .map(IntoElement::into_any_element)
            .or_else(|| self.managing.as_ref().map(worktree_manager::Managing::element))
            .or_else(|| self.fan_out_view.clone().map(IntoElement::into_any_element))
            .or_else(|| self.scheduled_work.clone().map(IntoElement::into_any_element));
        let body = div().flex_1().min_h_0().w_full().flex().child(self.render_activity_bar(cx));
        let body = match covering {
            // Code Review and the Worktree Manager cover all but the
            // activity bar, which still leads back out of them.
            Some(cover) => body
                .child(div().flex_1().min_w_0().min_h_0().h_full().overflow_hidden().child(cover)),
            None => self.render_worktree_body(body, cx),
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .text_color(theme::text())
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key))
            .on_mouse_move(cx.listener(Self::drag_divider))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_divider_drag(cx)))
            .child(self.render_title_bar(cx))
            .child(body)
            .child(self.render_status_bar(cx))
            .children(self.render_debug_card(cx))
            .children(self.render_settings(cx))
            .children(palette)
            .children(find)
            .children(self.render_context_menu(cx))
            .children(self.render_repo_menu(cx))
            .children(self.render_file_menu(cx))
            .children(self.notice.clone().map(|notice| {
                div()
                    .id("notice")
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .max_w(px(480.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme::red())
                    .bg(theme::surface0())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    }))
                    .child(notice)
            }))
            .children(self.render_dialog(cx))
            .children(self.render_about(window, cx))
    }
}

#[cfg(test)]
impl AppView {
    pub(crate) fn is_about_open(&self) -> bool {
        self.about.is_some()
    }
}

/// Avoid sourcing the user's login/interactive startup files (`~/.zprofile`,
/// `~/.zshrc`, etc.) when non-live harness tests spawn local shells, scripts,
/// or stand-in agent binaries. Production runs (and `tempest-core` command
/// builder tests) still use the real `-l` / `-lic` login shells.
#[cfg(test)]
pub(super) fn test_shell_command(mut command: Vec<String>) -> Vec<String> {
    if command.first().map(String::as_str) == Some("/bin/zsh") {
        match command.get(1).map(String::as_str) {
            Some("-lic") => command[1] = "-fc".to_owned(),
            Some("-l") => command[1] = "-f".to_owned(),
            _ => {}
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::test_support::app_on_repo;
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn the_plus_of_a_pane_opens_what_is_chosen_in_that_pane(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let first = view.read_with(cx, |app, _| app.current_pane().unwrap().id.clone());
        // A second pane, which is then the one in front.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, true, window, cx)
        });
        view.read_with(cx, |app, _| assert_ne!(app.current_pane().unwrap().id, first));
        // Chosen from the first pane's plus, it opens there, in front.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_in_pane(&first, PaneTabKind::HistoryViewer, false, window, cx)
        });
        view.read_with(cx, |app, _| {
            let (_, tree) = app.current_tree().unwrap();
            let pane = tree.find_pane(&first).unwrap();
            assert_eq!(pane.tabs.len(), 2);
            assert_eq!(pane.selected_tab().unwrap().kind, PaneTabKind::HistoryViewer);
            assert_eq!(app.current_pane().unwrap().id, first);
        });
    }

    #[test]
    fn code_review_tabs_of_an_earlier_build_are_not_restored() {
        let review = || default_worktree_tab(Some(PaneTabKind::PrDashboard));
        let shell = default_worktree_tab(Some(PaneTabKind::Shell));
        let mut pane = Pane::new(Some(review()));
        pane.tabs.push(shell.clone());
        pane.selected_tab_id = Some(pane.tabs[0].id.clone());
        let alone = Pane::new(Some(review()));
        let tree = PaneNode::Leaf(pane.clone()).adding_pane(&alone, &pane.id);
        let tree = without_code_review_tabs(tree);
        let panes = tree.all_panes();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].tabs.len(), 1);
        assert_eq!(panes[0].selected_tab().unwrap().id, shell.id);
    }

    #[gpui_kit::test]
    fn closing_the_window_quits_instead(cx: &mut TestAppContext) {
        // Left to close, the window would leave the app running with
        // nothing on screen and nothing to bring it back.
        let (_scratch, view, cx) = app_on_repo(cx);
        view.read_with(cx, |app, _| assert!(!app.quitting));
        assert!(!cx.simulate_close(), "the window closes only with the app");
        view.read_with(cx, |app, _| assert!(app.quitting, "closing the window asks to quit"));
    }

    #[gpui_kit::test]
    fn a_worktree_is_put_out_of_the_way_and_brought_back(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.worktree.clone();
        view.read_with(cx, |app, _| assert!(!app.is_worktree_hidden(&path)));
        view.update(cx, |app, cx| app.set_worktree_hidden(&path, true, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.is_worktree_hidden(&path));
            // Hidden is only where it is listed: it is still the one in front.
            assert_eq!(app.selected.as_deref(), Some(path.as_str()));
        });
        view.update(cx, |app, cx| app.set_worktree_hidden(&path, false, cx));
        view.read_with(cx, |app, _| assert!(!app.is_worktree_hidden(&path)));
    }

    #[gpui_kit::test]
    fn the_sides_of_a_pane_still_belong_to_what_it_shows(cx: &mut TestAppContext) {
        // The places a dragged tab can be dropped lie over the pane's
        // left and right quarters; a click there must still reach the
        // terminal underneath.
        let (_scratch, view, cx) = app_on_repo(cx);
        cx.run_until_parked();
        let terminal = view.read_with(cx, |app, _| app.terminals.values().next().cloned());
        let Some(terminal) = terminal else {
            panic!("the shell tab has no terminal");
        };
        let size = cx.update(|window, _| window.viewport_size());
        // Well inside the pane's left quarter, below the tab bar.
        let place = gpui_kit::point(size.width * 0.3, size.height * 0.5);
        cx.simulate_mouse_down(place, MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(place, MouseButton::Right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| assert!(terminal.menu_is_open()));
    }

    #[gpui_kit::test]
    fn a_pane_has_no_drop_zones_until_a_tab_is_dragged(cx: &mut TestAppContext) {
        // Any hitbox over a browser page keeps clicks from it, so the
        // zones a dragged tab is dropped on are not drawn at other times.
        let (_scratch, view, cx) = app_on_repo(cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("split-drop-zone-left").is_none());
        assert!(cx.debug_bounds("split-drop-zone-right").is_none());

        // They come with a drag of a tab, and go when it is let go.
        let tab_id = view
            .read_with(cx, |app, _| app.current_pane().unwrap().selected_tab().unwrap().id.clone());
        let selector: &'static str = format!("tab-{tab_id}").leak();
        let tab = cx.debug_bounds(selector).expect("the tab is drawn").center();
        let size = cx.update(|window, _| window.viewport_size());
        let middle = gpui_kit::point(size.width * 0.5, size.height * 0.5);
        cx.simulate_mouse_down(tab, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(middle, Some(MouseButton::Left), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("split-drop-zone-left").is_some());
        assert!(cx.debug_bounds("split-drop-zone-right").is_some());
        cx.simulate_mouse_up(middle, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("split-drop-zone-left").is_none());
    }

    #[gpui_kit::test]
    fn a_tab_is_moved_within_its_pane_and_to_another(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        // Shell and History in one pane; Shortcuts in another.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::HistoryViewer, false, false, window, cx);
        });
        let first = view.read_with(cx, |app, _| app.current_pane().unwrap().id.clone());
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, true, window, cx)
        });
        let second = view.read_with(cx, |app, _| app.current_pane().unwrap().id.clone());
        let layout = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                let (_, tree) = app.current_tree().unwrap();
                tree.all_panes()
                    .iter()
                    .map(|pane| pane.tabs.iter().map(|tab| tab.kind).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
        };
        let tab = |kind: PaneTabKind, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, _| {
                let (_, tree) = app.current_tree().unwrap();
                let pane = tree
                    .all_panes()
                    .into_iter()
                    .find(|pane| pane.tabs.iter().any(|tab| tab.kind == kind))
                    .unwrap();
                let tab = pane.tabs.iter().find(|tab| tab.kind == kind).unwrap();
                DraggedTab {
                    pane_id: pane.id.clone(),
                    tab_id: tab.id.clone(),
                    label: tab.label.clone(),
                }
            })
        };
        use PaneTabKind::{HistoryViewer, KeymapHelp, Shell};

        // History before Shell, in the same pane.
        let (dragged, before) = (tab(HistoryViewer, cx), tab(Shell, cx).tab_id);
        view.update_in(cx, |app, window, cx| {
            app.move_tab(&dragged, &first, Some(&before), window, cx)
        });
        assert_eq!(layout(cx), [vec![HistoryViewer, Shell], vec![KeymapHelp]]);
        // To the end again: dropped on the bar.
        let dragged = tab(HistoryViewer, cx);
        view.update_in(cx, |app, window, cx| app.move_tab(&dragged, &first, None, window, cx));
        assert_eq!(layout(cx), [vec![Shell, HistoryViewer], vec![KeymapHelp]]);
        // Dropped on itself, nothing moves.
        let dragged = tab(HistoryViewer, cx);
        let itself = dragged.tab_id.clone();
        view.update_in(cx, |app, window, cx| {
            app.move_tab(&dragged, &first, Some(&itself), window, cx)
        });
        assert_eq!(layout(cx), [vec![Shell, HistoryViewer], vec![KeymapHelp]]);

        // History to the other pane, before Shortcuts; it comes to the front there.
        let (dragged, before) = (tab(HistoryViewer, cx), tab(KeymapHelp, cx).tab_id);
        view.update_in(cx, |app, window, cx| {
            app.move_tab(&dragged, &second, Some(&before), window, cx)
        });
        assert_eq!(layout(cx), [vec![Shell], vec![HistoryViewer, KeymapHelp]]);
        view.read_with(cx, |app, _| {
            let pane = app.current_pane().unwrap();
            assert_eq!(pane.id, second);
            assert_eq!(pane.selected_tab().unwrap().kind, HistoryViewer);
        });
        // The last tab out of a pane takes the pane with it.
        for kind in [HistoryViewer, KeymapHelp] {
            let dragged = tab(kind, cx);
            view.update_in(cx, |app, window, cx| app.move_tab(&dragged, &first, None, window, cx));
        }
        assert_eq!(layout(cx), [vec![Shell, HistoryViewer, KeymapHelp]]);

        // Dropped on the left of the pane, a tab becomes a pane there;
        // a pane's only tab stays where it is.
        let dragged = tab(HistoryViewer, cx);
        view.update_in(cx, |app, window, cx| {
            app.split_with_tab(&dragged, &first, true, window, cx)
        });
        assert_eq!(layout(cx), [vec![HistoryViewer], vec![Shell, KeymapHelp]]);
        let dragged = tab(HistoryViewer, cx);
        let own = dragged.pane_id.clone();
        view.update_in(cx, |app, window, cx| app.split_with_tab(&dragged, &own, false, window, cx));
        assert_eq!(layout(cx), [vec![HistoryViewer], vec![Shell, KeymapHelp]]);
        // On the right of the other pane, and its own pane is gone.
        let dragged = tab(HistoryViewer, cx);
        view.update_in(cx, |app, window, cx| {
            app.split_with_tab(&dragged, &first, false, window, cx)
        });
        assert_eq!(layout(cx), [vec![Shell, KeymapHelp], vec![HistoryViewer]]);
    }
}
