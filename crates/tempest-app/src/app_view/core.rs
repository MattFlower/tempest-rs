//! Process-wide shared state (`AppCore`) and multi-window coordination.
//!
//! One `Entity<AppCore>` exists per Tempest process (or per test fixture).
//! Every `AppView` window holds a handle to the same `AppCore` and observes it
//! so changes to repositories, worktrees, configuration, agent status, LSP,
//! pull requests, or tab ownership repaint every open window without ever
//! duplicating background timers, watchers, sockets, or file writers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedSender;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Context, Entity, Task, WeakEntity, WindowBounds,
    WindowOptions, point, px, size,
};
use parking_lot::Mutex;
use tempest_core::agents::AgentCommand;
use tempest_core::archive_request::ArchiveReport;
use tempest_core::attention::Attention;
use tempest_core::commands::KeybindingOverrides;
use tempest_core::config::{
    AppConfig, AutomaticHosts, PathResolver, Paths, SessionsOnQuit, WorktreeOrder, write_atomic,
};
use tempest_core::pane::{EditorType, Pane, PaneNode, PaneTab};
use tempest_core::pr::review::PushTarget;
use tempest_core::scrollback_store::{ScrollbackRecord, ScrollbackStore};
use tempest_core::session_state::{SessionStateStore, WindowFrameState, WindowSessionState};
use tempest_core::types::{AgentKind, PaneTabKind};
use tempest_core::worktree::{SidebarInfo, SourceRepo, Worktree, WorktreeManager};
use tempest_hc::{HcNotice, HcTerminal};
use tempest_term::hosted::SessionHost;
use tempest_term::osc::ProgressState;

#[cfg(test)]
use super::load;
use super::ticket_hosts::{
    AdoptedClone, KeptOnHost, MadeClone, TicketHosts, TicketHostsParts, forget_links, runs_here,
};
use super::worktree_links::{IssueLinksOnDisk, PrCheckoutsOnDisk};
use super::{
    AppView, Loaded, PendingScrollback, SAVE_DELAY, SCROLLBACK_LINES, SCROLLBACK_SAVE_INTERVAL,
    SIDEBAR_REFRESH, SessionWrite, agents, browser, connect_session_host, diff_comments, files,
    hosts, is_run_terminal, layout, new_worktree_tree, pr_watch, run, running_matches_worktree,
    tree_without_tab, updates, without_pr_review_tabs,
};
use crate::editor_view::EditorView;
use crate::lsp::LspNotice;
use crate::terminal_view::{TerminalView, TerminalViewEvent};
use crate::theme;

/// Background sidebar refresh result for a single worktree.
/// What the sidebar's Gardening group says about a repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GardeningInfo {
    /// Gardener branches checked out, hidden worktrees included: what the
    /// Gardener counts against the cap.
    pub(super) open: usize,
    /// The configured cap, read from the repository's policy.
    pub(super) max_open: usize,
    /// Directory names (`arch-<run id>`) of the worktrees that survived.
    pub(super) survivors: HashSet<String>,
}

impl GardeningInfo {
    fn read(repo: &str) -> Self {
        use tempest_core::arch::config::{ArchitectureConfig, GardenerConfig};
        let root = std::path::Path::new(repo);
        let max_open = ArchitectureConfig::load(root)
            .map(|c| c.gardener.max_open_worktrees)
            .unwrap_or_else(|_| GardenerConfig::default().max_open_worktrees);
        let gardening = tempest_core::arch::gardener::gardening(root).unwrap_or_default();
        let survivors = gardening
            .survivors
            .iter()
            .filter_map(|s| s.worktree.file_name()?.to_str().map(str::to_owned))
            .collect();
        Self { open: gardening.open, max_open, survivors }
    }

    /// Whether the Gardener worktree at `path` survived review.
    pub(super) fn survived(&self, path: &str) -> bool {
        std::path::Path::new(path.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| self.survivors.contains(n))
    }
}

pub(super) enum SidebarInfoUpdate {
    Full(SidebarInfo),
    TimestampsOnly {
        created_at_ms: Option<i64>,
        last_modified_at_ms: Option<i64>,
    },
    /// The worktree's branch and where it is pushed to.
    PushedBranch(PushedBranch),
}

/// The branch a worktree's work is on, and where it is pushed to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PushedBranch {
    /// In Jujutsu the bookmark of the change before when the current one is empty
    /// and has none, as after `jj new`: a pull request is opened from that one.
    pub(super) name: Option<String>,
    pub(super) to: PushTarget,
}

impl PushedBranch {
    const UNREAD: Self = Self { name: None, to: PushTarget::Unread };

    pub(super) fn read(
        tools: &tempest_core::pr::Tools,
        folder: &Path,
        shown: Option<&str>,
    ) -> Self {
        let name = shown.map(str::to_owned).or_else(|| {
            let is_jj = folder.join(".jj").is_dir();
            is_jj
                .then(|| {
                    tempest_core::pr::current_head(tools, folder, tempest_core::types::VcsType::Jj)
                })
                .flatten()
        });
        let to = name.as_deref().map_or(PushTarget::Unread, |branch| {
            tempest_core::pr::review::push_target(tools, folder, branch)
        });
        Self { name, to }
    }
}

/// What `targets` have to say of each worktree, and of the repositories its
/// branch is pushed to: of none when that cannot be told, as what was read before
/// may no longer be so.
fn read_sidebar_targets(
    tools: &tempest_core::pr::Tools,
    targets: Vec<tempest_core::worktree::SidebarTarget>,
) -> Vec<(String, SidebarInfoUpdate)> {
    let mut infos = Vec::new();
    for target in targets {
        let path = target.worktree_path.clone();
        let Some(info) = target.info() else {
            let (created_at_ms, last_modified_at_ms) = target.timestamps();
            let entry = SidebarInfoUpdate::TimestampsOnly { created_at_ms, last_modified_at_ms };
            infos.push((path.clone(), entry));
            infos.push((path, SidebarInfoUpdate::PushedBranch(PushedBranch::UNREAD)));
            continue;
        };
        let branch = PushedBranch::read(tools, Path::new(&path), info.bookmark_name.as_deref());
        infos.push((path.clone(), SidebarInfoUpdate::Full(info)));
        infos.push((path, SidebarInfoUpdate::PushedBranch(branch)));
    }
    infos
}

/// A `HostRunner` that refuses every command when a machine cannot be bound
/// (e.g. its name now belongs to another machine).
struct RefusedHostRunner(String);

impl tempest_core::host_worktrees::HostRunner for RefusedHostRunner {
    fn run(
        &self,
        _argv: &[&str],
        _cwd: Option<&str>,
        _within: Duration,
    ) -> Result<tempest_core::host_worktrees::RunOutput, String> {
        Err(self.0.clone())
    }
}

/// Fetch creation and last-modified timestamps for worktrees on one connected
/// SSH host in a single batched invocation.
fn collect_host_machine_timestamps(
    runner: &super::host_repos::BoundHcRunner,
    dirs: &[String],
) -> Vec<(String, SidebarInfoUpdate)> {
    if dirs.is_empty() {
        return Vec::new();
    }
    let machine = runner.runner.machine.clone();
    let dir_refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let mut updates = Vec::new();
    for (dir, created_at_ms, last_modified_at_ms) in
        tempest_core::host_worktrees::worktree_timestamps(runner, &dir_refs)
    {
        if let Some(wt_path) = tempest_core::hosts::host_path(&machine, &dir) {
            updates.push((
                wt_path,
                SidebarInfoUpdate::TimestampsOnly { created_at_ms, last_modified_at_ms },
            ));
        }
    }
    updates
}

/// Read the checked-out branch and push target for each folder on one connected
/// SSH host so pull-request branch matching includes host worktrees.
fn collect_host_machine_pushed_branches(
    runner: &super::host_repos::BoundHcRunner,
    dirs: &[String],
) -> Vec<(String, SidebarInfoUpdate)> {
    let machine = runner.runner.machine.clone();
    let mut updates = Vec::new();
    for dir in dirs {
        if runner.is_lost() {
            break;
        }
        let Some(wt_path) = tempest_core::hosts::host_path(&machine, dir) else {
            continue;
        };
        let branch = match tempest_core::pr::read_host_branch_and_push_target(runner, dir) {
            tempest_core::pr::HostBranchState::OnBranch { name, to } => {
                PushedBranch { name: Some(name), to }
            }
            tempest_core::pr::HostBranchState::Unread => PushedBranch::UNREAD,
            tempest_core::pr::HostBranchState::Unreachable => break,
        };
        updates.push((wt_path, SidebarInfoUpdate::PushedBranch(branch)));
    }
    updates
}

/// One additional window queued for restoration on startup: carries its
/// original persisted `WindowSessionState` so detached trees and scrollback
/// are only hydrated/consumed once `open_window` succeeds.
pub(super) type RestoredWindowSpec = (WindowInit, WindowSessionState);
/// Initial window spec plus any additional restored windows.
pub(super) type PlannedWindowRestore = (Option<WindowInit>, Vec<RestoredWindowSpec>);

/// What an [`AppView`] window starts with when opened.
#[derive(Clone, Debug)]
pub(crate) struct WindowInit {
    pub(crate) id: String,
    pub(crate) worktree: Option<String>,
    pub(crate) detached: bool,
    pub(crate) detached_tree: Option<PaneNode>,
    pub(crate) sidebar_visible: Option<bool>,
    pub(crate) sidebar_width: Option<f32>,
    pub(crate) session_panel_visible: Option<bool>,
    pub(crate) session_panel_width: Option<f32>,
    pub(crate) extra: BTreeMap<String, serde_json::Value>,
    /// Optional `(pane_id, tab_id, line)` to focus and jump to once opened
    /// (e.g. when reopening a parked primary tree for an already-open file).
    pub(crate) pending_tab_focus: Option<(String, String, Option<u32>)>,
}

impl WindowInit {
    pub(crate) fn initial() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            worktree: None,
            detached: false,
            detached_tree: None,
            sidebar_visible: None,
            sidebar_width: None,
            session_panel_visible: None,
            session_panel_width: None,
            extra: BTreeMap::new(),
            pending_tab_focus: None,
        }
    }

    pub(crate) fn blank(worktree: Option<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            worktree,
            detached: false,
            detached_tree: None,
            sidebar_visible: None,
            sidebar_width: None,
            session_panel_visible: None,
            session_panel_width: None,
            extra: BTreeMap::new(),
            pending_tab_focus: None,
        }
    }

    pub(crate) fn detached_with(worktree: String, tree: PaneNode) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            worktree: Some(worktree),
            detached: true,
            detached_tree: Some(tree),
            sidebar_visible: Some(false),
            sidebar_width: None,
            session_panel_visible: Some(false),
            session_panel_width: None,
            extra: BTreeMap::new(),
            pending_tab_focus: None,
        }
    }
}

/// In-flight detached tab move waiting for its new window to register.
pub(super) struct PendingDetachedMove {
    pub(super) source_window_id: String,
    pub(super) source_pane_id: String,
    pub(super) worktree: String,
    pub(super) tree: PaneNode,
}

/// Live metadata for one open Tempest window, tracked by [`AppCore`].
pub(super) struct WindowRecord {
    pub(super) id: String,
    pub(super) handle: AnyWindowHandle,
    pub(super) view: WeakEntity<AppView>,
    pub(super) worktree: Option<String>,
    /// True when this window holds tabs popped out from `worktree` into its own
    /// `detached_tree` rather than owning `core.trees[worktree]`.
    pub(super) detached: bool,
    pub(super) detached_tree: Option<PaneNode>,
    pub(super) frame: Option<WindowFrameState>,
    pub(super) display_uuid: Option<String>,
    pub(super) sidebar_visible: bool,
    pub(super) sidebar_width: f32,
    pub(super) session_panel_visible: bool,
    pub(super) session_panel_width: f32,
    pub(super) extra: BTreeMap<String, serde_json::Value>,
    pub(super) is_active: bool,
    pub(super) visible_terminals: Vec<String>,
    pub(super) focused_pane: Option<String>,
    pub(super) fan_out_view_open: bool,
    pub(super) last_active_seq: u64,
}

impl WindowRecord {
    pub(super) fn to_session_state(&self) -> WindowSessionState {
        WindowSessionState {
            id: self.id.clone(),
            worktree_path: self.worktree.clone(),
            detached: self.detached,
            pane_tree: self.detached_tree.as_ref().map(PaneNode::to_state),
            frame: self.frame.clone(),
            display_uuid: self.display_uuid.clone(),
            sidebar_visible: Some(self.sidebar_visible),
            sidebar_width: Some(self.sidebar_width),
            session_panel_visible: Some(self.session_panel_visible),
            session_panel_width: Some(self.session_panel_width),
            extra: self.extra.clone(),
        }
    }
}

/// Convert GPUI's [`WindowBounds`] into a persisted [`WindowFrameState`].
pub(crate) fn frame_from_window_bounds(wb: WindowBounds) -> WindowFrameState {
    let (bounds, maximized, fullscreen) = match wb {
        WindowBounds::Windowed(b) => (b, false, false),
        WindowBounds::Maximized(b) => (b, true, false),
        WindowBounds::Fullscreen(b) => (b, false, true),
    };
    WindowFrameState {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
        maximized,
        fullscreen,
    }
}

/// Build [`WindowOptions`] from a persisted frame & display UUID, falling back
/// to a centered default window if the frame is invalid or its display is gone.
pub(crate) fn window_options_for_saved(
    frame: Option<&WindowFrameState>,
    display_uuid: Option<&str>,
    cx: &App,
) -> WindowOptions {
    let displays = cx.displays();
    let matched_display = display_uuid.and_then(|wanted| {
        displays.iter().find(|d| d.uuid().ok().is_some_and(|u| u.to_string() == wanted))
    });
    let display_id = matched_display.map(|d| d.id());

    let window_bounds = match frame.filter(|f| f.is_valid()) {
        Some(f) => {
            // If the saved display is no longer connected, clamp the origin
            // into the primary display so the window never opens off-screen.
            let primary = cx.primary_display();
            let target_display = matched_display.or(primary.as_ref());
            let (x, y, w, h) = if let Some(disp) = target_display {
                let db = disp.bounds();
                let dw = f32::from(db.size.width).max(640.0);
                let dh = f32::from(db.size.height).max(480.0);
                let w = f.width.clamp(480.0, dw);
                let h = f.height.clamp(320.0, dh);
                let x = if matched_display.is_some() {
                    f.x.clamp(-w + 80.0, dw - 80.0)
                } else {
                    f.x.clamp(0.0, (dw - w).max(0.0))
                };
                let y = if matched_display.is_some() {
                    f.y.clamp(0.0, (dh - 60.0).max(0.0))
                } else {
                    f.y.clamp(0.0, (dh - h).max(0.0))
                };
                (x, y, w, h)
            } else {
                (f.x, f.y, f.width, f.height)
            };
            let rect = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
            if f.fullscreen {
                WindowBounds::Fullscreen(rect)
            } else if f.maximized {
                WindowBounds::Maximized(rect)
            } else {
                WindowBounds::Windowed(rect)
            }
        }
        None => {
            let bounds = Bounds::centered(display_id, size(px(1400.), px(900.)), cx);
            WindowBounds::Windowed(bounds)
        }
    };

    WindowOptions {
        window_bounds: Some(window_bounds),
        display_id,
        app_id: Some(tempest_core::config::app_id().to_owned()),
        ..gpui_kit::component::TitleBar::window_options()
    }
}

/// Monotonic identifier for a single rendered notice instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NoticeId(u64);

/// Single notice banner slot that stamps every assignment with a monotonic
/// [`NoticeId`] so a stale click on an earlier banner can never dismiss a newly
/// issued notice, even when both carry identical text, and drops any attached
/// action whenever the notice is replaced or cleared.
#[derive(Default, Clone, Debug)]
pub(super) struct NoticeSlot {
    text: Option<String>,
    id: u64,
    action: Option<NoticeActionKind>,
}

impl NoticeSlot {
    /// Set a plain notice, advancing the slot's id and clearing any prior action.
    pub(super) fn set(&mut self, message: String) {
        self.id = self.id.wrapping_add(1);
        self.text = Some(message);
        self.action = None;
    }

    /// Set a notice paired with an interactive action, advancing the slot's id.
    pub(super) fn set_with_action(&mut self, message: String, action: NoticeActionKind) {
        self.id = self.id.wrapping_add(1);
        self.text = Some(message);
        self.action = Some(action);
    }

    /// Replace the slot with `Some(message)` or clear it when `None`.
    pub(super) fn set_opt(&mut self, message: Option<String>) {
        match message {
            Some(msg) => self.set(msg),
            None => self.clear(),
        }
    }

    /// Clear any active notice and action, advancing the slot's id.
    pub(super) fn clear(&mut self) {
        self.id = self.id.wrapping_add(1);
        self.text = None;
        self.action = None;
    }

    /// Clear the active notice only if its id still matches `expected`.
    pub(super) fn clear_id(&mut self, expected: NoticeId) -> bool {
        if self.text.is_some() && self.id == expected.0 {
            self.clear();
            true
        } else {
            false
        }
    }

    /// Current notice text and id, when set.
    pub(super) fn current(&self) -> Option<(&str, NoticeId)> {
        self.text.as_deref().map(|text| (text, NoticeId(self.id)))
    }

    /// Active action attached to the current notice, if any.
    pub(super) fn action(&self) -> Option<&NoticeActionKind> {
        self.text.as_ref()?;
        self.action.as_ref()
    }

    /// Mutably borrow the active action attached to the current notice, if any.
    pub(super) fn action_mut(&mut self) -> Option<&mut NoticeActionKind> {
        self.text.as_ref()?;
        self.action.as_mut()
    }

    pub(super) fn as_deref(&self) -> Option<&str> {
        self.text.as_deref()
    }

    #[cfg(test)]
    pub(super) fn clone_text(&self) -> Option<String> {
        self.text.clone()
    }

    #[cfg(test)]
    pub(super) fn is_some(&self) -> bool {
        self.text.is_some()
    }

    #[cfg(test)]
    pub(super) fn is_none(&self) -> bool {
        self.text.is_none()
    }
}

/// Process-wide state shared by every Tempest window.
/// Optional interactive action attached to [`AppCore::notice`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NoticeActionKind {
    /// PR Auto-fix could not reach an agent for `url`.
    PrAutoFix { url: String, worktree_path: Option<String>, agent_id: Option<String> },
}

/// What a worktree gets back when it is kept although archiving it had begun.
#[derive(Default)]
pub(super) struct SetAside {
    pub(super) pr_monitor: Option<super::pr_monitor::PausedMonitor>,
    /// The tabs of its detached windows, by window. The others are in the
    /// saved session.
    pub(super) detached: Vec<(String, tempest_core::pane::PaneNodeState)>,
    /// The window whose dialog asks whether to remove it after all.
    pub(super) asked_in: Option<String>,
}

pub(crate) struct AppCore {
    pub(super) manager: Option<Arc<Mutex<WorktreeManager>>>,
    pub(super) session: Option<SessionStateStore>,
    pub(super) scrollback_store: Option<ScrollbackStore>,
    pub(super) saved_scrollback: HashMap<String, ScrollbackRecord>,
    pub(super) host: Option<SessionHost>,
    pub(super) running: BTreeMap<String, HcTerminal>,
    pub(super) tab_terminals: HashSet<(String, String)>,
    pub(super) sessions_on_quit: SessionsOnQuit,
    pub(super) reconnecting: bool,
    /// Counts the connections to herdr-core that took the place of a lost one,
    /// to tell an answer over the one before (`take_machines_answer`).
    pub(super) host_generation: u64,
    pub(super) hosted: HashMap<String, agents::Hosted>,
    pub(super) pick_post: Option<Arc<dyn browser::AgentPost>>,
    pub(super) download_opener: Option<Arc<dyn browser::DownloadOpener>>,
    pub(super) hosted_addresses: HashMap<String, String>,
    pub(super) config: AppConfig,
    pub(super) paths: Paths,
    pub(super) hook_binary: Option<PathBuf>,
    pub(super) tab_errors: HashMap<String, String>,
    pub(super) attention: Attention,
    pub(super) hosted_snapshot_ready: bool,
    pub(super) pending_delivered_reconcile: Option<Vec<tempest_core::attention::DeliveredBanner>>,
    #[cfg(test)]
    pub(super) performed_effects: Vec<tempest_core::attention::Effect>,
    pub(super) attention_tick_at: Option<u64>,
    pub(super) seen_visibility: Option<(bool, Vec<String>)>,
    pub(super) started: Instant,
    pub(super) launching: HashSet<(String, String)>,
    pub(super) prepared: HashMap<(String, String), (String, AgentCommand)>,
    pub(super) repos: Vec<SourceRepo>,
    pub(super) worktrees: HashMap<String, Vec<Worktree>>,
    pub(super) sidebar_info: HashMap<String, SidebarInfo>,
    /// Each worktree's branch and where it is pushed to, by the worktree's path:
    /// read with `sidebar_info`.
    pub(super) pushed_branches: HashMap<String, PushedBranch>,
    /// Per repository path with Gardener worktrees: how many may be open, and
    /// the directory names of those that survived review.
    pub(super) gardening: HashMap<String, GardeningInfo>,
    /// Monotonic generation bumped whenever a sidebar info scan starts.
    pub(super) sidebar_info_gen: u64,
    /// Generation of the newest sidebar info scan applied so far; older scans are dropped.
    pub(super) sidebar_info_applied_gen: u64,
    /// Monotonic generation per SSH host for independent host sidebar probes.
    pub(super) host_sidebar_gen: HashMap<String, u64>,
    /// Generation of the newest host sidebar probe applied per SSH host.
    pub(super) host_sidebar_applied_gen: HashMap<String, u64>,
    /// SSH hosts currently running a sidebar probe.
    host_sidebar_scanning: HashSet<String>,
    /// SSH hosts queued for one follow-up sidebar probe when their in-flight probe ends.
    host_sidebar_pending: HashSet<String>,
    pub(super) titles_read: HashMap<String, String>,
    /// The last request to archive its worktree seen from each terminal.
    pub(super) archives_asked: HashMap<String, u64>,
    /// By terminal, held while an answer is written there: whether a newer request is
    /// there is asked first, and its answer is not to come in between.
    pub(super) archive_answering: HashMap<String, Arc<Mutex<()>>>,
    /// What each of those terminals has been told is in the way of that, as of
    /// its last answer, with its address: another with its ID was told nothing.
    /// If the answer was read, its next request can confirm this.
    pub(super) archives_told: HashMap<String, (String, ArchiveReport)>,
    /// Worktrees being archived, and what each gets back if it is kept.
    pub(super) set_aside: HashMap<String, SetAside>,
    /// The worktrees whose agent browser has lost its sign-ins for good.
    #[cfg(test)]
    pub(super) logins_deleted: Vec<String>,
    /// Primary pane tree per worktree path.
    pub(super) trees: HashMap<String, PaneNode>,
    /// Terminals by `(worktree_path, terminal_id)`.
    pub(super) terminals: HashMap<(String, String), Entity<TerminalView>>,
    pub(super) save_scheduled: bool,
    pub(super) session_snapshot: u64,
    pub(super) session_written: Arc<parking_lot::Mutex<u64>>,
    pub(super) session_unwritten: Option<(u64, PathBuf, Arc<Vec<u8>>)>,
    pub(super) keybinding_overrides: Option<KeybindingOverrides>,
    pub(super) keymap: tempest_core::commands::Keymap,
    pub(super) env_asked: u64,
    pub(super) env_latest: HashMap<String, u64>,
    pub(super) closed_terminals: Vec<String>,
    pub(super) progress: HashMap<String, (ProgressState, u8)>,
    pub(super) lsp: Option<tempest_lsp::registry::Registry>,
    pub(super) lsp_remote_host: Option<Arc<tempest_lsp::remote::HcRemoteHost>>,
    pub(super) lsp_states: BTreeMap<String, tempest_lsp::registry::ServerState>,
    pub(super) lsp_memory: HashMap<String, String>,
    pub(super) lsp_memory_sampler: Option<Task<()>>,
    pub(super) editors: HashMap<String, Entity<EditorView>>,
    pub(super) editor_view_states: BTreeMap<String, layout::EditorViewState>,
    pub(super) editor_view_order: Vec<String>,
    pub(super) file_lists: HashMap<String, Arc<Vec<String>>>,
    pub(super) quitting: bool,
    pub(super) installed_apps: Vec<&'static tempest_core::open_in::App>,
    /// True when `omlx-cli` (or `omlx`) is found via `config.omlx_path`, `PATH`,
    /// or the standard macOS app bundle locations.
    pub(super) omlx_available: bool,
    /// Generation counter for background oMLX availability probes so an older
    /// probe cannot overwrite a newer `omlx_path` check.
    pub(super) omlx_probe_gen: u64,
    pub(super) history: crate::ai_context_view::History,
    /// What was read of the sessions on SSH hosts.
    pub(super) remote_insights: Arc<tempest_history::RemoteService>,
    pub(super) insights_service:
        Arc<parking_lot::Mutex<tempest_history::insights::service::Service>>,
    pub(super) pages_to_show: Vec<(String, String, String)>,
    pub(super) remote_show: HashMap<String, agents::RemoteShowState>,
    pub(super) host_launch_epoch: HashMap<String, u64>,
    pub(super) host_launch_epoch_atoms: HashMap<String, Arc<std::sync::atomic::AtomicU64>>,
    pub(super) host_probe_gen: HashMap<String, u64>,
    pub(super) pending_editor_retries: HashSet<String>,
    /// Hosts whose repositories a window is to ask for their worktrees;
    /// `true` to ask their plain folders whether they are repositories too.
    pub(super) pending_host_syncs: HashMap<String, bool>,
    /// Worktrees on hosts that an answer from git lacked, while git is being
    /// asked about them again.
    pub(super) host_worktrees_in_doubt: HashSet<String>,
    pub(super) prepared_epochs: HashMap<(String, String), (String, u64)>,
    pub(super) host_reattach_ready: HashSet<(String, String)>,
    pub(super) shell_probe_retried: HashSet<(String, String)>,
    pub(super) browsers: HashMap<String, Entity<crate::browser_view::BrowserView>>,
    pub(super) browser_downloads: Entity<tempest_core::browser::DownloadHistory>,
    pub(super) browser_server: Option<crate::browser_server::BrowserServer>,
    pub(super) computer: super::computer::Computer,
    pub(super) browser_tokens: HashMap<String, browser::BrowserTokenGrant>,
    pub(super) trusted_terminal_worktrees: HashMap<String, String>,
    pub(super) browser_cli_token: Option<String>,
    pub(super) worktree_canon_cache: HashMap<String, PathBuf>,
    pub(super) history_views: HashMap<String, Entity<crate::history_view::HistoryView>>,
    pub(super) run_panes: HashMap<String, run::RunPane>,
    pub(super) run_generations: HashMap<String, u64>,
    pub(super) run_counter: u64,
    pub(super) cancelled_runs: HashSet<String>,
    #[cfg(test)]
    pub(super) test_zdotdir: Option<PathBuf>,
    pub(super) scripts: HashMap<String, Arc<Vec<crate::palette::ScriptChoice>>>,
    pub(super) scripts_loading: HashSet<String>,
    pub(super) default_sidebar_width: f32,
    pub(super) default_session_panel_width: f32,
    pub(super) default_session_panel_visible: bool,
    pub(super) saved_layout: layout::Layout,
    pub(super) layout_save_scheduled: bool,
    pub(super) layout_snapshot: u64,
    pub(super) layout_written: Arc<parking_lot::Mutex<u64>>,
    pub(super) layout_unwritten: Option<(u64, layout::Layout, Arc<Vec<u8>>)>,
    pub(super) first_prompts: HashMap<(String, String), String>,
    pub(super) launch_overrides: HashMap<(String, String), super::fan_out::AgentLaunchOverride>,
    pub(super) fan_out_runs: Vec<tempest_core::fan_out::FanOutRun>,
    /// Process-wide per-run monotonic generation bumped on every Keep start so
    /// a new Keep designation in another window invalidates stale Keep dialogs
    /// and in-flight teardowns for that run.
    pub(super) keep_run_generations: HashMap<String, Arc<std::sync::atomic::AtomicU64>>,
    /// Worktree paths currently in Phase 2 Keep deletion; prevents another
    /// window from designating them as a winner or opening new editors in them.
    pub(super) keep_deleting_worktrees: HashSet<String>,
    /// Shared registry mapping local worktrees to monotonic edit/save counters
    /// and off-thread-cached canonical roots (never performs filesystem I/O on
    /// the main UI thread).
    pub(super) worktree_guard_registry:
        Arc<std::sync::Mutex<crate::editor_view::WorktreeGuardRegistry>>,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) keep_post_lock_busy_probe: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) keep_phase2_gate:
        Option<(futures::channel::oneshot::Sender<()>, futures::channel::oneshot::Receiver<()>)>,
    pub(super) repo_settings: HashMap<String, tempest_core::config::RepoSettings>,
    pub(super) issue_links: super::worktree_links::IssueLinks,
    pub(super) pr_checkouts: super::worktree_links::PrCheckouts,
    /// Ask Linear and ptrack about issues for New Worktree's From Linear and
    /// From ptrack; tests give stand-ins.
    pub(super) trackers: tempest_linear::Providers,
    /// What Settings → Linear shows.
    pub(super) linear_settings: super::linear::LinearSettings,
    /// What Settings → ptrack shows.
    pub(super) ptrack_settings: super::ptrack::PtrackSettings,
    /// Client for Claude Code Cloud & Anthropic Managed Agents sessions.
    pub(super) cloud_client: tempest_claude_cloud::CloudClient,
    /// What Settings → Claude Cloud shows.
    pub(super) claude_cloud_settings: super::claude_cloud::ClaudeCloudSettings,
    /// Automatic ticket pickup loop state and cached teams/workflow states.
    pub(super) linear_auto: super::linear_auto::LinearAutoState,
    /// Where Linear sends the browser back to; tests use 0 (any free port).
    pub(super) linear_redirect_port: u16,
    /// Stands in for the browser in tests: given Linear's approval page.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(super) linear_browser: Option<Arc<dyn Fn(String) + Send + Sync>>,
    pub(super) saving_config: bool,
    pub(super) config_changed_while_saving: bool,
    /// Last-synced Change Review backend values on the UI thread, passed as the
    /// merge baseline on saves so background Settings refreshes never race with
    /// unrelated saves (F3).
    pub(super) synced_change_review_backend: tempest_core::config::ChangeReviewBackendBaseline,
    pub(super) git_list_width: Option<f32>,
    pub(super) jj_list_width: Option<f32>,
    pub(super) ai_panel_ratio: Option<f32>,
    pub(super) machines: Vec<tempest_hc::Machine>,
    pub(super) host_helpers: HashMap<String, hosts::HostHelperUiState>,
    pub(super) port_forwards: tempest_core::port_forward::PortForwardTable,
    #[allow(clippy::type_complexity)]
    pub(super) port_forward_handles:
        Arc<Mutex<HashMap<String, (u64, Box<dyn super::port_forwards::PortForwardHandle>)>>>,
    pub(super) port_forward_backend: Arc<dyn super::port_forwards::PortForwardBackend>,
    pub(super) port_forward_tracker: Arc<tempest_core::port_forward::ssh::TunnelProcessTracker>,
    /// This Mac's ssh-agent forwarded to hosts (`agent_forwards.rs`); the
    /// `ssh` processes are in `port_forward_tracker` too, so quitting ends them.
    pub(super) agent_forwards: HashMap<String, super::agent_forwards::AgentForwardEntry>,
    pub(super) agent_tunnels: super::agent_forwards::AgentTunnels,
    pub(super) agent_forward_generation: u64,
    pub(super) agent_forward_ssh: std::path::PathBuf,
    /// This Mac's agent socket, in place of `SSH_AUTH_SOCK` (tests).
    pub(super) agent_forward_local: Option<String>,
    /// Whether the last regular look at herdr-core's machines answered, and
    /// its connection is not known to have ended since: agent forwards run
    /// only on what it has just said is connected.
    pub(super) machines_verified: bool,
    /// There while what herdr-core last said of its machines is recent enough
    /// for Automatic to choose a host by. Takes itself away when it is not.
    pub(super) machines_recent: Option<Task<()>>,
    pub(super) port_forward_start_cancels:
        HashMap<String, (u64, Arc<std::sync::atomic::AtomicBool>)>,
    pub(super) port_forward_stopping: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    #[allow(clippy::type_complexity)]
    pub(super) port_forward_waiters: HashMap<
        String,
        Vec<(
            u64,
            futures::channel::oneshot::Sender<
                Result<
                    (tempest_core::port_forward::PortForward, bool),
                    tempest_core::port_forward::ForwardError,
                >,
            >,
            bool,
        )>,
    >,
    pub(super) port_forward_reconnect_attempts: HashMap<String, u32>,
    pub(super) port_forward_grace: Duration,
    /// Mac-minted per-terminal capabilities for remote SSH host browser RPCs,
    /// keyed by public `grant_id`.
    pub(super) remote_browser_grants: HashMap<String, super::port_forwards::RemoteBrowserGrant>,
    pub(super) remote_browser_rpc_cancel:
        HashMap<String, HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// Pending remote response/chunk doc cleanup records, retained across
    /// transient disconnects until deleted from the exact original machine
    /// registration (or dropped when that registration is removed/rebound).
    pub(super) remote_browser_rpc_responses: Vec<super::port_forwards::PendingRemoteRpcCleanup>,
    pub(super) phone: super::phone::Phone,
    pub(super) core_install_declined: bool,
    pub(super) core_install: super::core_install::CoreInstallState,
    pub(super) updates: updates::Updates,
    pub(super) host_folders: tempest_core::hosts::HostFolders,
    /// The Claude Code Cloud sessions listed as worktrees, and how each was
    /// doing when last asked, by worktree path.
    pub(super) cloud_worktrees: tempest_core::cloud_worktrees::CloudWorktrees,
    pub(super) cloud_states: HashMap<String, super::cloud_worktrees::CloudState>,
    pub(super) cloud_saves: super::cloud_worktrees::CloudSaves,
    pub(super) moved_worktrees: tempest_core::move_to_host::MovedWorktreesStore,
    pub(super) moved_worktrees_latest: Arc<Mutex<tempest_core::move_to_host::MovedWorktreesStore>>,
    pub(super) moved_worktrees_save_lock: Arc<std::sync::Mutex<()>>,
    /// Active moves keyed by local worktree path -> unique move reservation ID.
    pub(super) moves_in_flight: HashMap<String, String>,
    /// Recovery state for incomplete/failed moves, keyed by
    /// `(local_worktree, machine, machine_id, target, host_repo)` so recovery authority is
    /// strictly isolated per host registration and target and never transfers across rebinds.
    pub(super) move_recovery:
        HashMap<super::move_to_host::MoveRecoveryKey, super::move_to_host::MoveRecoveryState>,
    pub(super) pending_move_handovers: HashMap<String, super::move_to_host::PendingMoveHandover>,
    /// Latest completed move's `(move_id, launched_host_term_id)` per local worktree path,
    /// binding the toolbar "Stop Local Agent" action to that exact handover so a superseded
    /// earlier confirmation can never surface under a newer moved badge.
    pub(super) latest_move_handover: HashMap<String, (String, Option<String>)>,
    /// Explicit opt-in hand-off fallback offered after an exact-resume pre-launch probe or
    /// launch failure (keyed by local worktree path; never auto-triggered).
    pub(super) failed_exact_resume_fallbacks:
        HashMap<String, super::move_to_host::FailedExactResumeFallback>,
    pub(super) remembered_directories: BTreeMap<String, Vec<String>>,
    pub(super) checking_out: HashSet<(String, u64)>,
    pub(super) perf_trace: tempest_core::perf_trace::PerfTrace,
    pub(super) perf_monitor: Option<Task<()>>,
    #[cfg(test)]
    pub(super) keychain_service: Option<String>,
    #[cfg(test)]
    pub(super) home_override: Option<PathBuf>,
    pub(super) live: bool,
    pub(super) subscriptions: Option<tempest_core::subscription::Response>,
    pub(super) subscription_service: Arc<Mutex<Option<tempest_core::subscription::Service>>>,
    pub(super) usage: Option<tempest_core::usage::UsageResponse>,
    pub(super) diff_comments: tempest_core::diff_comments::DiffCommentStore,
    pub(super) diff_comments_loaded: bool,
    pub(super) diff_comments_dirty: bool,
    pub(super) diff_comments_writing: bool,
    pub(super) diff_comments_snapshot: u64,
    pub(super) diff_comments_written: Arc<parking_lot::Mutex<u64>>,
    pub(super) diff_comments_unwritten:
        Option<(u64, Arc<tempest_core::diff_comments::DiffCommentStore>)>,
    pub(super) diff_comments_sending: HashSet<String>,
    pub(super) diff_comments_in_flight: HashMap<String, HashSet<String>>,
    pub(super) review_sessions: tempest_core::pr::review_sessions::ReviewSessions,
    pub(super) review_sessions_loaded: bool,
    pub(super) review_sessions_dirty: bool,
    pub(super) review_sessions_saves: u64,
    pub(super) review_sessions_written: Arc<parking_lot::Mutex<u64>>,
    pub(super) omlx_sessions: tempest_core::agents::OmlxSessionStore,
    pub(super) omlx_sessions_loaded: bool,
    pub(super) omlx_sessions_dirty: bool,
    pub(super) omlx_sessions_saves: u64,
    pub(super) omlx_sessions_written: Arc<parking_lot::Mutex<u64>>,
    /// Terminal ids currently hosted in `herdr-core` with `tempest.omlx=1`.
    pub(super) hosted_omlx: HashSet<String>,
    pub(super) review_asks_waiting: HashSet<String>,
    pub(super) pending_launch_comments: HashMap<String, diff_comments::PendingLaunchComments>,
    pub(super) pr_details: HashMap<String, (Instant, Option<tempest_core::pr::detail::PrDetail>)>,
    pub(super) pr_watch: tempest_core::pr::watch::WatchStore,
    pub(super) pr_work: pr_watch::PrWork,
    pub(super) pr_auto_review: super::pr_auto_review::PrAutoReviewState,
    pub(super) pr_monitor: super::pr_monitor::PrMonitorWork,
    /// In-flight check-fix sends (shared by BOTH manual sends and PR Auto-fix)
    /// keyed by `"{pr_key}\0{run_key}"` so neither two windows nor Auto-fix
    /// can double-send the same check run.
    pub(super) pr_checks_sending: HashSet<String>,
    /// Newly launched agent tabs for manual check-fix sends awaiting launch
    /// confirmation before recording receipts in `pr-watch.json`.
    pub(super) pending_check_fix_launches: HashMap<String, super::pr::PendingCheckFixLaunch>,
    /// Workflow run IDs currently being re-run across any window.
    pub(super) pr_checks_rerunning: HashSet<u64>,
    pub(super) pr_statuses: HashMap<String, (Instant, Option<tempest_core::pr::review::Detail>)>,
    pub(super) panel_prs: HashMap<String, Vec<String>>,
    /// In-memory PR states remembered for worktrees that do not yet have a
    /// saved pane layout in `session-state.json` (flushed into `session` as
    /// soon as `save_tree` persists that worktree's layout).
    pub(super) discovered_pr_states: HashMap<String, tempest_core::session_state::OpenPrState>,
    /// Same-repository open (including draft) pull requests discovered for
    /// each worktree's current branch by `discover_branch_prs`, newest first.
    pub(super) discovered_branch_prs: HashMap<String, pr_watch::DiscoveredBranchPrs>,
    /// Last confirmed head branch (`Some(branch)`) or detached/bookmarkless
    /// state (`None`) observed for each worktree by `discover_branch_prs`.
    pub(super) discovered_branch_heads: HashMap<String, Option<String>>,
    pub(super) pr_viewer: Option<String>,
    pub(super) file_trees: HashMap<String, files::FileTree>,
    /// Active Find & Replace (or Undo) operations across all windows so two
    /// windows can never run overlapping replaces on the same worktree or files.
    pub(super) active_replaces: HashMap<u64, super::find::ActiveReplaceLock>,
    pub(super) next_replace_lock_id: u64,
    /// Latest undoable replace batch per worktree (combining on-disk backup id
    /// with any in-memory dirty-buffer edits applied in the same batch).
    pub(super) replace_undos: HashMap<String, Arc<super::find::ReplaceUndoRecord>>,
    #[cfg(test)]
    pub(super) replace_test_gate: Option<super::find::ReplaceTestGate>,
    /// Transient process-wide notice banner (shown in open windows until dismissed).
    pub(super) notice: NoticeSlot,
    /// Open Tempest windows, in creation order.
    pub(super) windows: Vec<WindowRecord>,
    /// Detached trees for windows that have been requested via `open_new_window`
    /// but have not finished registering yet, so `drop_closed_terminals` never
    /// tears down an in-flight tab and failed window creation can roll back.
    pub(super) pending_detached_trees: HashMap<String, PendingDetachedMove>,
    /// Restored windows whose `open_window` failed on startup, preserved in
    /// `session-state.json` so a failed restore does not erase saved layouts.
    pub(super) unopened_restored_windows: Vec<WindowSessionState>,
    /// Terminal IDs reserved by deferred detached windows during startup restore
    /// so primary-window stray adoption never steals them before they open.
    pub(super) pending_restore_terminal_ids: HashSet<String>,
    /// System notification click received before Window 1 finished opening.
    pub(super) pending_notification_terminal: Option<Option<String>>,
    pub(super) active_seq: u64,
    /// Singleton Settings overlay owner window.
    pub(super) settings_window: Option<AnyWindowHandle>,
    /// Shared process console log buffer shown in the Console Log pop-out window.
    pub(super) console_log: tempest_core::console_log::ConsoleLog,
    /// Singleton Console Log pop-out window handle (not registered in `windows`).
    pub(super) console_log_window: Option<AnyWindowHandle>,
    /// True while a deferred `open_window` for Console Log is in flight.
    pub(super) console_log_opening: bool,
    /// Target window currently highlighted during a cross-window tab drag.
    pub(super) cross_window_drag_target: Option<AnyWindowHandle>,
    pub(super) loaded: bool,
    /// Saved additional windows waiting until previous-session cutover finishes.
    pub(super) pending_windows_restore: Option<Vec<WindowSessionState>>,
    #[cfg(test)]
    pub(super) background_loops_started: u32,
    /// Takes the clones pickup makes on hosts ([`Self::keep_made_clone`]).
    pub(super) made_clones: UnboundedSender<MadeClone>,
    pub(super) _tasks: Vec<Task<()>>,
}

/// Tickets worked on on hosts ([`super::ticket_hosts`]).
impl AppCore {
    /// Build an `HcClient` and host runner factory when herdr-core is running,
    /// keeping `host_repos::HcRunner` behind `core.rs`.
    pub(super) fn host_runner_pair(
        &self,
    ) -> Option<(tempest_hc::HcClient, super::ticket_hosts::RunnerOn)> {
        self.host.clone().map(|host| {
            let client = host.client().clone();
            let folders = self.host_folders.clone();
            let runner_on =
                move |machine: &str| -> Box<dyn tempest_core::host_worktrees::HostRunner> {
                    let runner = super::host_repos::HcRunner {
                        host: host.clone(),
                        machine: machine.to_owned(),
                    };
                    match host.client().machines() {
                        Ok(machines) => match super::host_repos::BoundHcRunner::for_host(
                            runner, &machines, &folders,
                        ) {
                            Ok(bound) => Box::new(bound),
                            Err(error) => Box::new(RefusedHostRunner(error)),
                        },
                        Err(error) => {
                            Box::new(RefusedHostRunner(crate::host_fs::hc_error(machine, error)))
                        }
                    }
                };
            (client, Box::new(runner_on) as _)
        })
    }

    /// The hosts as a poll of `repo` is to see them.
    pub(super) fn ticket_hosts(
        &self,
        repo: &SourceRepo,
        manager: Arc<Mutex<WorktreeManager>>,
        agent: AgentKind,
    ) -> TicketHosts {
        let systems = self.machines.iter().filter_map(|machine| {
            let os = self.host_helpers.get(&machine.name)?.os()?;
            Some((machine.name.clone(), ((machine.target.clone(), machine.id.clone()), os)))
        });
        TicketHosts::new(TicketHostsParts {
            core: self.host_runner_pair(),
            manager,
            paths: self.paths.clone(),
            config: self.config.placement.clone().unwrap_or_default(),
            folders: self.host_folders.clone(),
            allowed: self.automatic_hosts(&repo.path),
            repo: repo.clone(),
            agent,
            systems: systems.collect(),
            own: self.worktrees_on_hosts(&repo.path),
            made_clones: self.made_clones.clone(),
        })
    }

    /// The SSH hosts Tempest may choose by itself for the repository at
    /// `repo_path`.
    pub(super) fn automatic_hosts(&self, repo_path: &str) -> AutomaticHosts {
        let settings = self.repo_settings.get(repo_path);
        settings.and_then(|settings| settings.automatic_hosts.clone()).unwrap_or_default()
    }

    /// The worktrees on hosts of the repository at `repo_path` here.
    pub(super) fn worktrees_on_hosts(&self, repo_path: &str) -> Vec<String> {
        self.host_folders
            .repos_linked_to(repo_path)
            .flat_map(|repo| self.host_folders.worktrees_of(repo))
            .map(|folder| folder.worktree_path())
            .collect()
    }

    /// The label that sends tickets to `machine` even while this Mac is free,
    /// once it is known what it runs; none when that is what this Mac runs,
    /// which only sends tickets there when busy.
    pub(super) fn ticket_label_of(&self, machine: &str) -> Option<&'static str> {
        let os = self.host_helpers.get(machine).and_then(hosts::HostHelperUiState::os)?;
        (!runs_here(&[os])).then(|| os.label())
    }

    /// Save a clone pickup just made on a host as Tempest's own, whatever
    /// becomes of the worktree it was made for.
    fn keep_made_clone(&mut self, made: MadeClone, cx: &mut Context<Self>) {
        let MadeClone { repo: mut clone, on: (target, id) } = made;
        // The host or the repository can have been removed here while git was
        // cloning, or the host's name given to another machine.
        let is_same = |machine: &tempest_hc::Machine| {
            machine.name == clone.machine && machine.target == target && machine.id == id
        };
        if !self.machines.iter().any(is_same) {
            return;
        }
        clone.local_repo.take_if(|local| !self.repos.iter().any(|repo| repo.path == *local));
        let (machine, path) = (clone.machine.clone(), clone.path.clone());
        if self.host_folders.is_another_machine(&machine, &target, &id) {
            return;
        }
        self.host_folders.bind_machine(&machine, &target, &id);
        self.host_folders.add_repo(clone);
        self.host_folders.prefer_repo(&machine, &path);
        self.save_host_folders(cx);
        cx.notify();
    }

    /// Save a clone finished on a host before an earlier Tempest run quit,
    /// listing its worktrees when available, and drop it from the pending
    /// claim record only once `hosts.json` is saved.
    pub(super) fn keep_adopted_clone(&mut self, adopted: AdoptedClone, cx: &mut Context<Self>) {
        let AdoptedClone {
            made: MadeClone { repo: mut clone, on: (target, id) },
            listed,
            claim_id,
            clone_path,
        } = adopted;
        let replaced = self.machines.iter().any(|machine| {
            machine.name == clone.machine && (machine.target != target || machine.id != id)
        });
        if replaced {
            let paths = self.paths.clone();
            let machine = clone.machine.clone();
            cx.background_executor()
                .spawn(async move {
                    super::linear_auto::forget_pending_claim_clone(
                        &paths,
                        &claim_id,
                        &machine,
                        &clone_path,
                    );
                })
                .detach();
            return;
        }
        clone.local_repo.take_if(|local| !self.repos.iter().any(|repo| repo.path == *local));
        let (machine, path) = (clone.machine.clone(), clone.path.clone());
        self.host_folders.add_repo(clone);
        self.host_folders.prefer_repo(&machine, &path);
        if let Some(listed) = &listed {
            self.settle_linked_worktrees(&machine, &path, listed, None);
            self.host_folders.add_listed(&machine, &path, listed);
        }
        let paths = self.paths.clone();
        self.save_host_folders_then(
            move || {
                super::linear_auto::forget_pending_claim_clone(
                    &paths,
                    &claim_id,
                    &machine,
                    &clone_path,
                );
            },
            cx,
        );
        cx.notify();
    }

    /// Choose the path that each worktree in a host's listing is kept by, when a
    /// folder in the sidebar leads to it through a link: git's when anything goes
    /// by that already, or it is that of `made`, which an agent is started in.
    /// Before the listing is used. Returns whether anything changed.
    pub(super) fn settle_linked_worktrees(
        &mut self,
        machine: &str,
        repo: &str,
        listed: &tempest_core::hosts::HostListing,
        made: Option<&str>,
    ) -> bool {
        let Self {
            host_folders, trees, hosted, issue_links, windows, fan_out_runs, session, ..
        } = self;
        host_folders.settle_linked(machine, repo, listed, |path| {
            made == Some(path)
                || trees.contains_key(path)
                || issue_links.contains_key(path)
                || hosted.values().any(|hosted| hosted.worktree == path)
                || windows.iter().any(|window| window.worktree.as_deref() == Some(path))
                || session.as_ref().is_some_and(|session| session.pane_state(path).is_some())
                || fan_out_runs
                    .iter()
                    .any(|run| run.contestants.iter().any(|one| one.worktree_path == path))
        })
    }

    /// Hand over a single worktree at `kept_path` (listed by git as
    /// `listed_path`) from whatever other repository kept it to `repo`, if
    /// `listed` is newer than what was known of it. Uses the branch from
    /// `listed` when present (on Git without `-z`, a newline in the path can
    /// keep the listing from matching). Returns its `ssh://` path when it
    /// changed hands.
    pub(super) fn hand_over_made_worktree(
        &mut self,
        machine: &str,
        repo: &str,
        kept_path: &str,
        listed_path: &str,
        listed: &tempest_core::hosts::HostListing,
    ) -> Option<String> {
        let path = tempest_core::hosts::host_path(machine, kept_path)?;
        let owner = self
            .host_folders
            .find(&path)
            .and_then(|folder| folder.repo.clone())
            .filter(|owner| owner != repo)?;
        let made = listed.worktrees.iter().find(|worktree| worktree.path == listed_path);
        let to = (repo, made.and_then(|made| made.branch.as_deref()));
        self.host_folders
            .hand_over(machine, &owner, kept_path, Some(to), listed.asked)
            .then_some(path)
    }

    /// List the worktree at `path`, made on a host, in the sidebar. The record
    /// of its launch goes once that is saved, so that quitting before then
    /// does not lose it, and stays if it is not among those listed. Working copies the host no longer has are left to
    /// `sync_host_repos`, which also closes what is open in them.
    ///
    /// Returns whether `path` replaced a worktree that another repository kept
    /// there. When it did, the old repository's pull request state and watches
    /// are forgotten, while `issue_links` is left alone so pickup's own ticket
    /// is never removed from memory or `issue-links.json`.
    pub(super) fn keep_on_host(
        &mut self,
        path: &str,
        kept: &KeptOnHost,
        cx: &mut Context<Self>,
    ) -> bool {
        let KeptOnHost { repo, on: (target, id), clone_remote, listed, .. } = kept;
        if target.trim().is_empty()
            || id.is_empty()
            || self.host_folders.is_another_machine(&repo.machine, target, id)
        {
            return false;
        }
        self.host_folders.bind_machine(&repo.machine, target, id);
        self.host_folders.saw_remote(&repo.machine, &repo.path, clone_remote.as_ref());
        self.host_folders.add_repo(repo.clone());
        self.settle_linked_worktrees(&repo.machine, &repo.path, listed, Some(path));
        let replaced = tempest_core::hosts::parse_host_path(path)
            .filter(|(machine, _)| *machine == repo.machine)
            .and_then(|(machine, folder)| {
                self.hand_over_made_worktree(machine, &repo.path, folder, folder, listed)
            });
        let was_replaced = replaced.is_some();
        if let Some(replaced) = replaced {
            self.forget_replaced_worktree_prs(&[replaced], cx);
        }
        self.host_folders.add_listed_uncontested(&repo.machine, &repo.path, listed);
        // The same path can still be listed as another repository's.
        let found = self.host_folders.find(path);
        let listed = found.is_some_and(|folder| folder.repo.as_deref() == Some(&repo.path));
        let (paths, path) = (self.paths.clone(), path.to_owned());
        self.save_host_folders_then(
            move || {
                if listed {
                    super::linear_auto::forget_started_launch(&paths, &path);
                }
            },
            cx,
        );
        was_replaced
    }

    /// Forget the issues of worktrees that are gone from their hosts, so
    /// that others made at the same paths do not take them on.
    pub(super) fn forget_host_issues(&mut self, gone: &[String], cx: &mut Context<Self>) {
        let linked: Vec<_> = gone
            .iter()
            .filter_map(|path| Some((path.clone(), self.issue_links.remove(path)?)))
            .collect();
        if linked.is_empty() {
            return;
        }
        let paths = self.paths.clone();
        let forgotten = cx
            .background_executor()
            .spawn(async move { (forget_links(&paths, &linked), Instant::now()) });
        cx.spawn(async move |this, cx| {
            let (forgotten, at) = forgotten.await;
            let _ = this.update(cx, |this, cx| {
                for path in &forgotten {
                    if this.issue_links.remove_as_of(path, at) {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Forget what was known of worktrees' pull requests where another
    /// repository has one at the same path now, which stays open.
    pub(super) fn forget_replaced_worktree_prs(
        &mut self,
        replaced: &[String],
        cx: &mut Context<Self>,
    ) {
        for path in replaced {
            self.forget_pr_worktree_state(path);
            self.unbind_pr_watches_for_worktree(path, cx);
            // Kept with its tabs, which stay.
            if let Some(session) = &mut self.session {
                session.save_pr_state(path, None);
            }
        }
        if !replaced.is_empty() {
            self.schedule_save(cx);
        }
    }

    /// Forget what was known of worktrees that are gone from their hosts, where
    /// another repository has one at the same path now, which stays open: their
    /// issues and pull requests are not the new one's.
    pub(super) fn forget_replaced_worktrees(
        &mut self,
        replaced: &[String],
        cx: &mut Context<Self>,
    ) {
        self.forget_host_issues(replaced, cx);
        self.forget_replaced_worktree_prs(replaced, cx);
    }
}

impl AppCore {
    /// Create a process-wide [`AppCore`] without spawning its own background
    /// `load()` task (the caller runs `load()` once on the background executor
    /// and passes the result to [`Self::finish_loading`]). Performs zero disk I/O
    /// on the main thread.
    pub(crate) fn new_unloaded(paths: Paths, live: bool, cx: &mut Context<Self>) -> Self {
        let (history, insights_service) = if live {
            let home = tempest_core::config::home_dir();
            (
                crate::ai_context_view::open_history(&paths),
                Arc::new(parking_lot::Mutex::new(
                    tempest_history::insights::service::Service::new(
                        home.join(".claude"),
                        home.join(".codex"),
                        home.join(".gemini/antigravity-cli/brain"),
                    ),
                )),
            )
        } else {
            let scratch_home = paths.root();
            (
                crate::ai_context_view::History::default(),
                Arc::new(parking_lot::Mutex::new(
                    tempest_history::insights::service::Service::new(
                        scratch_home.join(".claude"),
                        scratch_home.join(".codex"),
                        scratch_home.join(".gemini/antigravity-cli/brain"),
                    ),
                )),
            )
        };

        let diff_comments_path = tempest_core::diff_comments::DiffCommentStore::file(&paths);
        let perf_log_file = paths.perf_log_file();
        let (made_clones, mut clones) = futures::channel::mpsc::unbounded();
        let mut extra_tasks = vec![cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some(clone) = clones.next().await {
                if this.update(cx, |core: &mut Self, cx| core.keep_made_clone(clone, cx)).is_err() {
                    return;
                }
            }
        })];
        if live {
            let socket_path = paths.browser_socket();
            let server_task = cx.spawn(async move |this, cx| {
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
                    .update(cx, |core, _| {
                        core.browser_server = Some(server);
                    })
                    .is_err()
                {
                    return;
                }
                use futures::StreamExt as _;
                while let Some(rpc) = rx.next().await {
                    let target = this
                        .read_with(cx, |core, _| {
                            core.window_for_browser_rpc(&rpc)
                                .or_else(|| core.active_or_first_window())
                                .map(|w| (w.handle, w.view.clone()))
                        })
                        .ok()
                        .flatten();
                    if let Some((handle, view)) = target {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = view.update(cx, |app, cx| {
                                app.handle_browser_rpc(rpc, window, cx);
                            });
                        });
                    } else {
                        let _ = rpc.reply.send(Err(
                            tempest_core::browser::protocol::BrowserError::new(
                                500,
                                "internal_error",
                                "No open Tempest window",
                            ),
                        ));
                    }
                }
            });
            extra_tasks.push(server_task);
        }
        let browser_cli_token = std::env::var("TEMPEST_BROWSER_CLI_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let worktree_guard_registry = Arc::new(std::sync::Mutex::new(
            crate::editor_view::WorktreeGuardRegistry::new(paths.clone()),
        ));

        // Tests never read the real Keychain, reach a tracker, or run Claude.
        #[cfg(not(test))]
        let trackers = tempest_linear::providers_from_paths(&paths);
        #[cfg(test)]
        let trackers = {
            let unconnected = |auth| {
                tempest_linear::LinearIssueProvider::new(
                    tempest_linear::LinearClient::with_claude_runner(
                        auth,
                        Arc::new(tempest_linear::claude::DisabledClaudeRunner),
                    ),
                )
            };
            let store = || Arc::new(tempest_linear::credentials::MemoryStore::default());
            tempest_linear::Providers {
                linear: unconnected(tempest_linear::Auth::new(
                    store(),
                    tempest_linear::Endpoints::at("http://127.0.0.1:9"),
                )),
                ptrack: unconnected(tempest_linear::Auth::ptrack(store())),
            }
        };

        Self {
            manager: None,
            session: None,
            scrollback_store: None,
            saved_scrollback: HashMap::new(),
            host: None,
            running: BTreeMap::new(),
            tab_terminals: HashSet::new(),
            sessions_on_quit: SessionsOnQuit::Keep,
            reconnecting: false,
            host_generation: 0,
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
            pushed_branches: HashMap::new(),
            gardening: HashMap::new(),
            sidebar_info_gen: 0,
            sidebar_info_applied_gen: 0,
            host_sidebar_gen: HashMap::new(),
            host_sidebar_applied_gen: HashMap::new(),
            host_sidebar_scanning: HashSet::new(),
            host_sidebar_pending: HashSet::new(),
            titles_read: HashMap::new(),
            archives_asked: HashMap::new(),
            archive_answering: HashMap::new(),
            archives_told: HashMap::new(),
            set_aside: HashMap::new(),
            #[cfg(test)]
            logins_deleted: Vec::new(),
            trees: HashMap::new(),
            terminals: HashMap::new(),
            save_scheduled: false,
            session_snapshot: 0,
            session_written: Default::default(),
            session_unwritten: None,
            keybinding_overrides: None,
            keymap: tempest_core::commands::Keymap::new(None),
            env_asked: 0,
            env_latest: HashMap::new(),
            closed_terminals: Vec::new(),
            progress: HashMap::new(),
            lsp: None,
            lsp_remote_host: None,
            lsp_states: BTreeMap::new(),
            lsp_memory: HashMap::new(),
            lsp_memory_sampler: None,
            editors: HashMap::new(),
            editor_view_states: BTreeMap::new(),
            editor_view_order: Vec::new(),
            file_lists: HashMap::new(),
            quitting: false,
            installed_apps: Vec::new(),
            omlx_available: false,
            omlx_probe_gen: 0,
            history,
            insights_service,
            remote_insights: Arc::default(),
            pages_to_show: Vec::new(),
            remote_show: HashMap::new(),
            host_launch_epoch: HashMap::new(),
            host_launch_epoch_atoms: HashMap::new(),
            host_probe_gen: HashMap::new(),
            pending_editor_retries: HashSet::new(),
            pending_host_syncs: HashMap::new(),
            host_worktrees_in_doubt: HashSet::new(),
            prepared_epochs: HashMap::new(),
            host_reattach_ready: HashSet::new(),
            shell_probe_retried: HashSet::new(),
            browsers: HashMap::new(),
            browser_downloads: cx.new(|_| tempest_core::browser::DownloadHistory::default()),
            browser_server: None,
            computer: Default::default(),
            browser_tokens: HashMap::new(),
            trusted_terminal_worktrees: HashMap::new(),
            browser_cli_token,
            worktree_canon_cache: HashMap::new(),
            history_views: HashMap::new(),
            run_panes: HashMap::new(),
            run_generations: HashMap::new(),
            run_counter: 0,
            cancelled_runs: HashSet::new(),
            #[cfg(test)]
            test_zdotdir: None,
            scripts: HashMap::new(),
            scripts_loading: HashSet::new(),
            default_sidebar_width: 260.,
            default_session_panel_width: crate::session_panel::WIDTH,
            default_session_panel_visible: false,
            saved_layout: layout::Layout::default(),
            layout_save_scheduled: false,
            layout_snapshot: 0,
            layout_written: Arc::new(parking_lot::Mutex::new(0)),
            layout_unwritten: None,
            first_prompts: HashMap::new(),
            launch_overrides: HashMap::new(),
            fan_out_runs: Vec::new(),
            keep_run_generations: HashMap::new(),
            keep_deleting_worktrees: HashSet::new(),
            worktree_guard_registry,
            #[cfg(test)]
            keep_post_lock_busy_probe: None,
            #[cfg(test)]
            keep_phase2_gate: None,
            repo_settings: HashMap::new(),
            issue_links: Default::default(),
            pr_checkouts: Default::default(),
            trackers,
            linear_settings: Default::default(),
            ptrack_settings: Default::default(),
            cloud_client: tempest_claude_cloud::CloudClient::system(),
            claude_cloud_settings: Default::default(),
            linear_auto: Default::default(),
            linear_redirect_port: tempest_linear::oauth::REDIRECT_PORT,
            #[cfg(test)]
            linear_browser: None,
            saving_config: false,
            config_changed_while_saving: false,
            synced_change_review_backend:
                tempest_core::config::ChangeReviewBackendBaseline::default(),
            git_list_width: None,
            jj_list_width: None,
            ai_panel_ratio: None,
            machines: Vec::new(),
            host_helpers: HashMap::new(),
            port_forwards: tempest_core::port_forward::PortForwardTable::new(),
            port_forward_handles: Arc::new(Mutex::new(HashMap::new())),
            port_forward_backend: Arc::new(super::port_forwards::SshPortForwardBackend),
            port_forward_tracker: Arc::new(
                tempest_core::port_forward::ssh::TunnelProcessTracker::new(),
            ),
            agent_forwards: HashMap::new(),
            agent_tunnels: Default::default(),
            agent_forward_generation: 0,
            agent_forward_ssh: super::agent_forwards::default_ssh(),
            agent_forward_local: None,
            machines_verified: false,
            machines_recent: None,
            port_forward_start_cancels: HashMap::new(),
            port_forward_stopping: Arc::new(Mutex::new(Vec::new())),
            port_forward_waiters: HashMap::new(),
            port_forward_reconnect_attempts: HashMap::new(),
            port_forward_grace: tempest_core::port_forward::DEFAULT_GRACE_PERIOD,
            remote_browser_grants: HashMap::new(),
            remote_browser_rpc_cancel: HashMap::new(),
            remote_browser_rpc_responses: Vec::new(),
            phone: Default::default(),
            core_install_declined: false,
            core_install: super::core_install::CoreInstallState::Idle,
            updates: updates::Updates::default(),
            host_folders: Default::default(),
            cloud_worktrees: Default::default(),
            cloud_states: HashMap::new(),
            cloud_saves: Default::default(),
            moved_worktrees: Default::default(),
            moved_worktrees_latest: Arc::new(Mutex::new(Default::default())),
            moved_worktrees_save_lock: Arc::new(std::sync::Mutex::new(())),
            moves_in_flight: HashMap::new(),
            move_recovery: HashMap::new(),
            pending_move_handovers: HashMap::new(),
            latest_move_handover: HashMap::new(),
            failed_exact_resume_fallbacks: HashMap::new(),
            remembered_directories: BTreeMap::new(),
            checking_out: Default::default(),
            perf_trace: tempest_core::perf_trace::PerfTrace::new(perf_log_file),
            perf_monitor: None,
            #[cfg(test)]
            keychain_service: None,
            #[cfg(test)]
            home_override: None,
            live,
            subscriptions: None,
            subscription_service: Arc::default(),
            usage: None,
            diff_comments: tempest_core::diff_comments::DiffCommentStore::empty(diff_comments_path),
            diff_comments_loaded: false,
            diff_comments_dirty: false,
            diff_comments_writing: false,
            diff_comments_snapshot: 0,
            diff_comments_written: Arc::new(parking_lot::Mutex::new(0)),
            diff_comments_unwritten: None,
            diff_comments_sending: HashSet::new(),
            diff_comments_in_flight: HashMap::new(),
            review_sessions: Default::default(),
            review_sessions_loaded: false,
            review_sessions_dirty: false,
            review_sessions_saves: 0,
            review_sessions_written: Arc::new(parking_lot::Mutex::new(0)),
            omlx_sessions: Default::default(),
            omlx_sessions_loaded: false,
            omlx_sessions_dirty: false,
            omlx_sessions_saves: 0,
            omlx_sessions_written: Arc::new(parking_lot::Mutex::new(0)),
            hosted_omlx: HashSet::new(),
            review_asks_waiting: HashSet::new(),
            pending_launch_comments: HashMap::new(),
            pr_details: HashMap::new(),
            pr_watch: Default::default(),
            pr_work: Default::default(),
            pr_auto_review: Default::default(),
            pr_monitor: Default::default(),
            pr_checks_sending: HashSet::new(),
            pending_check_fix_launches: HashMap::new(),
            pr_checks_rerunning: HashSet::new(),
            pr_statuses: HashMap::new(),
            panel_prs: HashMap::new(),
            discovered_pr_states: HashMap::new(),
            discovered_branch_prs: HashMap::new(),
            discovered_branch_heads: HashMap::new(),
            pr_viewer: None,
            file_trees: HashMap::new(),
            active_replaces: HashMap::new(),
            next_replace_lock_id: 0,
            replace_undos: HashMap::new(),
            #[cfg(test)]
            replace_test_gate: None,
            notice: NoticeSlot::default(),
            windows: Vec::new(),
            pending_detached_trees: HashMap::new(),
            unopened_restored_windows: Vec::new(),
            pending_restore_terminal_ids: HashSet::new(),
            pending_notification_terminal: None,
            active_seq: 0,
            settings_window: None,
            console_log: if live {
                tempest_core::console_log::ConsoleLog::global().clone()
            } else {
                tempest_core::console_log::ConsoleLog::new()
            },
            console_log_window: None,
            console_log_opening: false,
            cross_window_drag_target: None,
            loaded: false,
            pending_windows_restore: None,
            #[cfg(test)]
            background_loops_started: 0,
            made_clones,
            _tasks: extra_tasks,
        }
    }

    /// Create a process-wide [`AppCore`] and immediately start background loading
    /// (used by tests and standalone fixtures).
    #[cfg(test)]
    pub(crate) fn new(paths: Paths, live: bool, cx: &mut Context<Self>) -> Self {
        let load_paths = paths.clone();
        let mut core = Self::new_unloaded(paths, live, cx);
        let load_task = cx.spawn(async move |this, cx| {
            let loaded =
                cx.background_executor().spawn(async move { load(load_paths, live) }).await;
            let _ = this.update(cx, |this, cx| this.finish_loading(loaded, cx));
        });
        core._tasks.push(load_task);
        core
    }

    // --- Window registry & routing ---

    pub(super) fn register_window(&mut self, mut record: WindowRecord, cx: &mut Context<Self>) {
        self.pending_detached_trees.remove(&record.id);
        // Track any restored detached terminals in `tab_terminals` immediately so
        // closing the detached window before any tree mutation still closes them in hc.
        if let (Some(wt), Some(tree)) = (record.worktree.as_ref(), record.detached_tree.as_ref()) {
            for term_id in tree
                .all_panes()
                .into_iter()
                .flat_map(|pane| pane.tabs.iter().filter_map(|t| t.terminal_id.as_ref()))
            {
                self.tab_terminals.insert((wt.clone(), term_id.clone()));
            }
        }
        if record.is_active {
            self.active_seq += 1;
            record.last_active_seq = self.active_seq;
        }
        self.windows.push(record);
        if self.loaded {
            self.sync_session_windows(cx);
        }
        cx.notify();
    }

    pub(super) fn unregister_window(&mut self, window_id: &str, cx: &mut Context<Self>) {
        let Some(pos) = self.windows.iter().position(|w| w.id == window_id) else {
            return;
        };
        let removed = self.windows.remove(pos);
        if self.settings_window == Some(removed.handle) {
            self.settings_window = None;
        }
        if self.cross_window_drag_target == Some(removed.handle) {
            self.cross_window_drag_target = None;
        }
        if matches!(
            &self.core_install,
            super::core_install::CoreInstallState::Prompting { window_id: id, .. } if id == window_id
        ) {
            self.core_install = super::core_install::CoreInstallState::Idle;
        }
        // If a detached window closed, drop any view entities owned exclusively
        // by its tabs (editors, live WKWebViews, viewers) so nothing leaks.
        if let Some(tree) = removed.detached_tree {
            let tab_ids: Vec<String> = tree
                .all_panes()
                .into_iter()
                .flat_map(|pane| pane.tabs.iter().map(|tab| tab.id.clone()))
                .collect();
            for tab_id in tab_ids {
                self.editors.remove(&tab_id);
                if let Some(browser) = self.browsers.remove(&tab_id) {
                    browser.update(cx, |b, cx| b.on_tab_closed(cx));
                }
                self.history_views.remove(&tab_id);
            }
        }
        // If a primary window closed while a detached window on the same worktree
        // remains, leave the detached window as-is (its tabs stay intact and the
        // primary tree remains parked in `self.trees`).
        self.drop_closed_terminals(cx);
        self.recompute_visibility(cx);
        if !self.quitting {
            self.sync_session_windows(cx);
            // Its dialog went unanswered, so the worktree it asked about stays.
            let unanswered: Vec<_> = self
                .set_aside
                .iter()
                .filter(|(_, aside)| aside.asked_in.as_deref() == Some(window_id))
                .map(|(path, _)| path.clone())
                .collect();
            for path in unanswered {
                self.put_worktree_back(&path, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn window_count(&self) -> usize {
        self.windows.len()
    }

    pub(super) fn window_by_id(&self, id: &str) -> Option<&WindowRecord> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub(super) fn window_by_id_mut(&mut self, id: &str) -> Option<&mut WindowRecord> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    pub(super) fn primary_window_for(&self, worktree: &str) -> Option<&WindowRecord> {
        self.windows.iter().find(|w| !w.detached && w.worktree.as_deref() == Some(worktree))
    }

    pub(super) fn primary_window_for_worktree(&self, worktree: &str) -> Option<&WindowRecord> {
        self.primary_window_for(worktree)
    }

    pub(super) fn window_owning_terminal(&self, terminal_id: &str) -> Option<&WindowRecord> {
        self.window_for_terminal(terminal_id)
    }

    pub(super) fn window_owning_tab(&self, tab_id: &str) -> Option<&WindowRecord> {
        self.window_for_tab(tab_id)
    }

    pub(super) fn locate_terminal_anywhere(
        &self,
        terminal_id: &str,
    ) -> Option<(String, String, String)> {
        self.locate_terminal(terminal_id)
    }

    pub(super) fn save_windows_state(&mut self, cx: &mut Context<Self>) {
        self.sync_session_windows(cx);
    }

    /// The window that owns `worktree`: its primary window if open, else any
    /// detached window on `worktree`.
    pub(super) fn window_for_worktree(&self, worktree: &str) -> Option<&WindowRecord> {
        self.primary_window_for(worktree).or_else(|| {
            self.windows.iter().filter(|w| w.worktree.as_deref() == Some(worktree)).max_by(
                |a, b| a.last_active_seq.cmp(&b.last_active_seq).then_with(|| a.id.cmp(&b.id)),
            )
        })
    }

    /// Snapshot `(entity_id, file_name, revision)` for every built-in editor
    /// currently holding unsaved changes across open windows and parked trees.
    pub(super) fn dirty_editor_snapshots(
        &self,
        cx: &App,
    ) -> Vec<(gpui_kit::EntityId, String, u64)> {
        let mut items: Vec<_> = self
            .editors
            .values()
            .filter_map(|ed| {
                let view = ed.read(cx);
                Some((ed.entity_id(), view.file_name(), view.dirty_revision()?))
            })
            .collect();
        items.sort_by(|a, b| a.1.cmp(&b.1));
        items
    }

    /// Snapshot dirty editors belonging to `worktree_path` (primary tree and all
    /// detached windows on `worktree_path`).
    pub(super) fn dirty_editors_for_worktree(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> Vec<(gpui_kit::EntityId, String, u64)> {
        let mut tab_ids = HashSet::new();
        if let Some(tree) = self.trees.get(worktree_path) {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    tab_ids.insert(tab.id.as_str());
                }
            }
        }
        for w in &self.windows {
            if w.detached
                && w.worktree.as_deref() == Some(worktree_path)
                && let Some(tree) = &w.detached_tree
            {
                for pane in tree.all_panes() {
                    for tab in &pane.tabs {
                        tab_ids.insert(tab.id.as_str());
                    }
                }
            }
        }
        let mut items: Vec<_> = tab_ids
            .into_iter()
            .filter_map(|tab_id| {
                let ed = self.editors.get(tab_id)?;
                let view = ed.read(cx);
                Some((ed.entity_id(), view.file_name(), view.dirty_revision()?))
            })
            .collect();
        items.sort_by(|a, b| a.1.cmp(&b.1));
        items
    }

    /// Focus an existing tab in `worktree_path`'s primary tree — activating the
    /// primary window if one is open, or opening a primary window on the parked
    /// tree if none is open yet (preserving one-owner without duplicating tabs).
    pub(super) fn focus_or_open_primary_for_tab(
        &mut self,
        worktree_path: &str,
        pane_id: String,
        tab_id: String,
        line: Option<u32>,
        baseline: Option<crate::editor_view::SessionBaselineContext>,
        cx: &mut Context<Self>,
    ) {
        if let Some(win) = self.primary_window_for(worktree_path) {
            let handle = win.handle;
            let view = win.view.clone();
            let editor = self.editors.get(&tab_id).cloned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_win, cx| {
                    other_win.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.reveal_tab(&pane_id, &tab_id, other_win, cx);
                    });
                    if let Some(editor) = editor {
                        if let Some(line) = line {
                            editor.update(cx, |ed, cx| ed.go_to_line(line, other_win, cx));
                        }
                        if let Some(baseline) = baseline {
                            editor.update(cx, |ed, cx| ed.set_session_baseline(baseline, cx));
                        }
                    }
                });
            });
            return;
        }
        // Primary tree is parked in `self.trees` with no primary window open.
        // Select the tab in the parked tree, apply any baseline, and open a
        // primary window carrying `(pane_id, tab_id, line)` so it focuses the
        // exact pane/tab and jumps to `line` even on an already-live editor.
        if let Some(tree) = self.trees.get(worktree_path).cloned() {
            let updated = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                pane.selected_tab_id = Some(tab_id.clone());
                if let Some(line) = line
                    && let Some(tab) = pane.tabs.iter_mut().find(|t| t.id == tab_id)
                {
                    tab.editor_line_number = Some(line);
                    // Override restored cursor state so an unmaterialized tab honors the explicit jump.
                    tab.restored_from_session = false;
                }
                pane
            });
            self.trees.insert(worktree_path.to_owned(), updated);
            self.save_tree(worktree_path, cx);
        }
        if let Some(editor) = self.editors.get(&tab_id).cloned()
            && let Some(baseline) = baseline
        {
            editor.update(cx, |ed, cx| ed.set_session_baseline(baseline, cx));
        }
        let mut init = WindowInit::blank(Some(worktree_path.to_owned()));
        init.pending_tab_focus = Some((pane_id, tab_id, line));
        self.open_new_window(init, None, cx);
    }

    /// The window currently displaying `terminal_id`, checking detached windows
    /// first, then primary windows, then Run panes.
    pub(super) fn window_for_terminal(&self, terminal_id: &str) -> Option<&WindowRecord> {
        if let Some(win) = self.windows.iter().find(|w| {
            w.detached_tree.as_ref().is_some_and(|tree| {
                tree.all_panes()
                    .into_iter()
                    .any(|p| p.tabs.iter().any(|t| t.terminal_id.as_deref() == Some(terminal_id)))
            })
        }) {
            return Some(win);
        }
        if let Some((path, _, _)) = self.locate_primary_terminal(terminal_id)
            && let Some(win) = self.primary_window_for(&path)
        {
            return Some(win);
        }
        if let Some((path, _)) = self.locate_run_terminal(terminal_id)
            && let Some(win) = self.window_for_worktree(&path)
        {
            return Some(win);
        }
        None
    }

    /// The window currently holding tab `tab_id`.
    pub(super) fn window_for_tab(&self, tab_id: &str) -> Option<&WindowRecord> {
        if let Some(win) = self.windows.iter().find(|w| {
            w.detached_tree.as_ref().is_some_and(|tree| tree.find_pane_by_tab_id(tab_id).is_some())
        }) {
            return Some(win);
        }
        for (path, tree) in &self.trees {
            if tree.find_pane_by_tab_id(tab_id).is_some() {
                return self.primary_window_for(path);
            }
        }
        None
    }

    /// The active (key) window, falling back to the most recently active window,
    /// then the first open window.
    pub(super) fn active_or_first_window(&self) -> Option<&WindowRecord> {
        self.windows
            .iter()
            .find(|w| w.is_active)
            .or_else(|| self.windows.iter().max_by_key(|w| w.last_active_seq))
            .or_else(|| self.windows.first())
    }

    /// Pick which window should handle an incoming browser RPC: the
    /// window showing the caller's worktree if open, else the key window.
    pub(super) fn window_for_browser_rpc(
        &self,
        rpc: &crate::browser_server::IncomingBrowserRpc,
    ) -> Option<&WindowRecord> {
        let candidate = rpc
            .remote_identity
            .as_ref()
            .map(|r| r.worktree.as_str())
            .or_else(|| {
                rpc.caller
                    .terminal_id
                    .as_deref()
                    .and_then(|id| self.trusted_terminal_worktrees.get(id).map(String::as_str))
            })
            .or(rpc.caller.worktree_path.as_deref());
        candidate.and_then(|wt| self.window_for_worktree(wt))
    }

    /// Choose a worktree for a brand-new window: the first known worktree not
    /// currently open in any primary window (or `None` if all are already open).
    pub(super) fn next_free_worktree(&self) -> Option<String> {
        let claimed: HashSet<&str> = self
            .windows
            .iter()
            .filter(|w| !w.detached)
            .filter_map(|w| w.worktree.as_deref())
            .collect();
        self.repos
            .iter()
            .flat_map(|repo| self.worktrees.get(&repo.id).into_iter().flatten())
            .map(|wt| wt.path.clone())
            .chain(self.host_worktree_paths())
            .chain(self.cloud_worktree_paths())
            .find(|path| !claimed.contains(path.as_str()))
    }

    pub(super) fn set_window_focused_pane(&mut self, window_id: &str, pane_id: Option<String>) {
        if let Some(w) = self.window_by_id_mut(window_id) {
            w.focused_pane = pane_id;
        }
    }

    pub(super) fn set_window_fan_out_open(&mut self, window_id: &str, open: bool) {
        if let Some(w) = self.window_by_id_mut(window_id) {
            w.fan_out_view_open = open;
        }
    }

    pub(super) fn bump_keep_run_generation(
        &mut self,
        run_id: &str,
    ) -> (u64, Arc<std::sync::atomic::AtomicU64>) {
        let atom = self
            .keep_run_generations
            .entry(run_id.to_owned())
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .clone();
        let next = atom.fetch_add(1, std::sync::atomic::Ordering::AcqRel).wrapping_add(1);
        (next, atom)
    }

    pub(super) fn keep_run_generation(&self, run_id: &str) -> u64 {
        self.keep_run_generations
            .get(run_id)
            .map(|a| a.load(std::sync::atomic::Ordering::Acquire))
            .unwrap_or(0)
    }

    /// Pure in-memory check against actively deleting worktrees and their
    /// off-thread-cached canonical roots (never performs filesystem I/O).
    pub(super) fn is_path_in_deleting_worktree(&self, path: &str) -> bool {
        if self.keep_deleting_worktrees.is_empty() {
            return false;
        }
        let p = std::path::Path::new(path);
        self.keep_deleting_worktrees.iter().any(|wt| {
            wt == path
                || p.starts_with(wt)
                || self.worktree_canon_cache.get(wt).is_some_and(|cw| p.starts_with(cw))
        })
    }

    pub(super) fn worktree_editor_epoch(
        &mut self,
        worktree_path: &str,
    ) -> Arc<std::sync::atomic::AtomicU64> {
        self.worktree_guard_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ensure_epoch(worktree_path)
    }

    pub(super) fn mark_keep_deleting(&mut self, worktree_path: String) {
        self.keep_deleting_worktrees.insert(worktree_path.clone());
        self.worktree_guard_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mark_deleting(worktree_path);
    }

    pub(super) fn unmark_keep_deleting(&mut self, worktree_path: &str) {
        self.keep_deleting_worktrees.remove(worktree_path);
        self.worktree_guard_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unmark_deleting(worktree_path);
    }

    /// Pure in-memory sync of all known local worktrees into the shared
    /// `WorktreeGuardRegistry` (zero filesystem I/O).
    pub(super) fn sync_known_worktree_guards(&self) {
        let mut reg = self.worktree_guard_registry.lock().unwrap_or_else(|e| e.into_inner());
        for wt in self.worktrees.values().flatten() {
            reg.register_local_worktree(&wt.path);
        }
        for run in &self.fan_out_runs {
            for c in &run.contestants {
                reg.register_local_worktree(&c.worktree_path);
            }
        }
        for wt in self.trees.keys() {
            reg.register_local_worktree(wt);
        }
        for wt in &self.keep_deleting_worktrees {
            reg.register_local_worktree(wt);
        }
    }

    /// Pure in-memory worktree guard lookup for `file_path` (zero filesystem
    /// I/O). Returns the shared registry handle, local owning worktree (if
    /// any), and initial in-memory guards for `EditorView::set_worktree_guard_context`.
    pub(super) fn worktree_guard_context_for_local_file(
        &self,
        owner_worktree: Option<&str>,
        file_path: &str,
    ) -> (
        Arc<std::sync::Mutex<crate::editor_view::WorktreeGuardRegistry>>,
        Option<String>,
        Vec<crate::editor_view::WorktreeGuard>,
    ) {
        self.sync_known_worktree_guards();
        let owner = owner_worktree
            .filter(|wt| tempest_core::cloud_worktrees::is_local_path(wt))
            .map(str::to_owned);
        let initial_guards = self
            .worktree_guard_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .guards_in_memory(owner.as_deref(), std::path::Path::new(file_path), None);
        (self.worktree_guard_registry.clone(), owner, initial_guards)
    }

    /// Snapshot cross-thread dirty + change-epoch watches (plus per-tab baseline
    /// epochs for teardown recovery, and any local editors whose canonical path
    /// or worktree canonical root must be checked off-thread) with ZERO
    /// filesystem I/O on the main UI thread.
    #[allow(clippy::type_complexity)]
    pub(super) fn editor_change_watches_in_worktree(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> (
        Vec<(Arc<std::sync::atomic::AtomicBool>, Arc<std::sync::atomic::AtomicU64>, u64)>,
        HashMap<String, u64>,
        Vec<(
            Option<PathBuf>,
            PathBuf,
            Arc<std::sync::atomic::AtomicBool>,
            Arc<std::sync::atomic::AtomicU64>,
            u64,
        )>,
    ) {
        let mut seen = HashSet::new();
        let mut watches = Vec::new();
        let mut baseline_epochs = HashMap::new();
        let mut deferred_editors = Vec::new();
        for (_, tree) in self.all_trees().into_iter().filter(|(wt, _)| *wt == worktree_path) {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if seen.insert(tab.id.clone())
                        && let Some(ed) = self.editors.get(&tab.id)
                    {
                        let (dirty, epoch_atom, epoch) = ed.read(cx).change_watch();
                        baseline_epochs.insert(tab.id.clone(), epoch);
                        watches.push((dirty, epoch_atom, epoch));
                    }
                }
            }
        }
        let wt_root = std::path::Path::new(worktree_path);
        let canon_wt = self.worktree_canon_cache.get(worktree_path);
        for (tab_id, ed) in &self.editors {
            if !seen.contains(tab_id) {
                let editor = ed.read(cx);
                if editor.is_remote() {
                    continue;
                }
                let raw_match = editor.path().starts_with(wt_root);
                let canon_match = canon_wt.is_some_and(|cw| {
                    editor.path().starts_with(cw)
                        || editor.canonical_path().is_some_and(|cf| cf.starts_with(cw))
                });
                if raw_match || canon_match {
                    let (dirty, epoch_atom, epoch) = editor.change_watch();
                    baseline_epochs.insert(tab_id.clone(), epoch);
                    watches.push((dirty, epoch_atom, epoch));
                } else if canon_wt.is_none() || editor.canonical_path().is_none() {
                    // Either the worktree's canonical root or this editor's
                    // canonical path isn't cached yet: let the Phase-2
                    // background worker check canonical containment off-thread.
                    let (dirty, epoch_atom, epoch) = editor.change_watch();
                    deferred_editors.push((
                        editor.canonical_path().map(std::path::Path::to_path_buf),
                        editor.path().to_path_buf(),
                        dirty,
                        epoch_atom,
                        epoch,
                    ));
                }
            }
        }
        (watches, baseline_epochs, deferred_editors)
    }

    pub(super) fn update_window_frame(
        &mut self,
        window_id: &str,
        frame: WindowFrameState,
        display_uuid: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(w) = self.window_by_id_mut(window_id) else {
            return;
        };
        if w.frame.as_ref() == Some(&frame) && w.display_uuid == display_uuid {
            return;
        }
        w.frame = Some(frame);
        w.display_uuid = display_uuid;
        if self.loaded {
            self.sync_session_windows(cx);
        }
    }

    pub(super) fn update_window_ui_state(
        &mut self,
        window_id: &str,
        sidebar_visible: bool,
        sidebar_width: f32,
        session_panel_visible: bool,
        session_panel_width: f32,
        cx: &mut Context<Self>,
    ) {
        self.default_sidebar_width = sidebar_width;
        self.default_session_panel_width = session_panel_width;
        self.default_session_panel_visible = session_panel_visible;
        if let Some(w) = self.window_by_id_mut(window_id) {
            w.sidebar_visible = sidebar_visible;
            w.sidebar_width = sidebar_width;
            w.session_panel_visible = session_panel_visible;
            w.session_panel_width = session_panel_width;
        }
        if self.loaded {
            self.sync_session_windows(cx);
        }
    }

    /// Record which terminals `window_id` is currently painting, then release
    /// hosted views hidden in EVERY window and update Attention with the active
    /// window's visible terminals.
    pub(super) fn update_window_visibility(
        &mut self,
        window_id: &str,
        is_active: bool,
        visible_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if is_active {
            self.active_seq += 1;
            let seq = self.active_seq;
            for w in &mut self.windows {
                if w.id == window_id {
                    w.is_active = true;
                    w.last_active_seq = seq;
                    w.visible_terminals = visible_ids.clone();
                } else {
                    w.is_active = false;
                }
            }
        } else if let Some(w) = self.window_by_id_mut(window_id) {
            w.is_active = false;
            w.visible_terminals = visible_ids;
        }
        self.recompute_visibility(cx);
    }

    pub(super) fn recompute_visibility(&mut self, cx: &mut Context<Self>) {
        // Keep a hosted terminal's emulator alive as long as ANY open window is
        // painting it; drop it once hidden in every window.
        let mut all_visible: HashSet<(String, String)> = HashSet::new();
        let mut active_visible: Vec<String> = Vec::new();
        let mut any_active = false;
        for w in &self.windows {
            if let Some(wt) = &w.worktree {
                for id in &w.visible_terminals {
                    all_visible.insert((wt.clone(), id.clone()));
                }
            }
            if w.is_active {
                any_active = true;
                active_visible.extend(w.visible_terminals.iter().cloned());
            }
        }
        active_visible.sort();
        active_visible.dedup();
        if any_active {
            self.mark_cloud_seen(&active_visible, cx);
        }
        if self.host.is_some() {
            self.terminals.retain(|key, _| all_visible.contains(key));
            if any_active {
                self.mark_seen(&active_visible);
            }
        }
        self.attention_visibility(any_active, &active_visible, cx);
    }

    /// Every `(worktree_path, &PaneNode)` across all primary trees and open
    /// detached windows.
    pub(super) fn all_trees(&self) -> Vec<(&str, &PaneNode)> {
        let mut result: Vec<(&str, &PaneNode)> =
            self.trees.iter().map(|(path, tree)| (path.as_str(), tree)).collect();
        for w in &self.windows {
            if let (Some(wt), Some(tree)) = (w.worktree.as_deref(), w.detached_tree.as_ref()) {
                result.push((wt, tree));
            }
        }
        for pending in self.pending_detached_trees.values() {
            result.push((pending.worktree.as_str(), &pending.tree));
        }
        result
    }

    /// Every `(worktree_path, terminal_id)` currently held by any open tab in
    /// any primary tree or detached window.
    pub(super) fn open_terminal_keys(&self) -> HashSet<(String, String)> {
        self.all_trees()
            .into_iter()
            .flat_map(|(worktree, tree)| {
                let wt = worktree.to_owned();
                tree.all_panes().into_iter().flat_map(move |pane| {
                    let wt = wt.clone();
                    pane.tabs
                        .iter()
                        .filter_map(move |tab| Some((wt.clone(), tab.terminal_id.clone()?)))
                })
            })
            .collect()
    }

    /// Find an already-open file tab across the worktree's primary tree and all
    /// detached windows on that worktree. Returns `(detached_window_id, pane_id, tab_id)`
    /// where `None` means it lives in `self.trees[worktree]`.
    pub(super) fn find_open_file_tab(
        &self,
        worktree: &str,
        path: &str,
        builtin: bool,
    ) -> Option<(Option<String>, String, String)> {
        let matches = |tab: &PaneTab| {
            tab.kind == PaneTabKind::Editor
                && self.is_builtin_editor(tab) == builtin
                && tab.editor_file_path.as_deref() == Some(path)
        };
        if let Some(tree) = self.trees.get(worktree)
            && let Some(found) = tree.all_panes().into_iter().find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| matches(tab))?;
                Some((None, pane.id.clone(), tab.id.clone()))
            })
        {
            return Some(found);
        }
        for w in &self.windows {
            if w.detached
                && w.worktree.as_deref() == Some(worktree)
                && let Some(tree) = &w.detached_tree
                && let Some(found) = tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane.tabs.iter().find(|tab| matches(tab))?;
                    Some((Some(w.id.clone()), pane.id.clone(), tab.id.clone()))
                })
            {
                return Some(found);
            }
        }
        None
    }

    pub(super) fn builtin_editor_is_default(&self) -> bool {
        self.config.editor.as_deref() == Some("monaco")
    }

    /// Find any live open window (other than `exclude_window_id`) that already
    /// holds an open `Editor` tab for `path` (matching `builtin`), across all
    /// worktrees and detached windows, so clicking an absolute file link never
    /// opens a second editor buffer for a file already open in another window.
    pub(super) fn find_other_window_with_open_file(
        &self,
        exclude_window_id: &str,
        path: &str,
        builtin: bool,
    ) -> Option<(gpui_kit::AnyWindowHandle, gpui_kit::WeakEntity<AppView>, String, String)> {
        let matches = |tab: &PaneTab| {
            tab.kind == PaneTabKind::Editor
                && self.is_builtin_editor(tab) == builtin
                && tab.editor_file_path.as_deref() == Some(path)
        };
        for w in &self.windows {
            if w.id == exclude_window_id {
                continue;
            }
            let tree = if w.detached {
                w.detached_tree.as_ref()
            } else {
                w.worktree.as_deref().and_then(|wt| self.trees.get(wt))
            };
            let Some(tree) = tree else {
                continue;
            };
            if let Some((pane_id, tab_id)) = tree.all_panes().into_iter().find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| matches(tab))?;
                Some((pane.id.clone(), tab.id.clone()))
            }) {
                return Some((w.handle, w.view.clone(), pane_id, tab_id));
            }
        }
        None
    }

    /// Find the most specific registered local worktree whose directory
    /// contains `local_path` (or fallback to the first local worktree).
    pub(super) fn local_worktree_for_path(&self, local_path: &str) -> Option<String> {
        let target = std::path::Path::new(local_path);
        self.worktrees
            .values()
            .flatten()
            .filter(|w| !tempest_core::hosts::is_host_path(&w.path))
            .filter(|w| target.starts_with(&w.path))
            .max_by_key(|w| w.path.len())
            .map(|w| w.path.clone())
            .or_else(|| {
                self.worktrees
                    .values()
                    .flatten()
                    .find(|w| !tempest_core::hosts::is_host_path(&w.path))
                    .map(|w| w.path.clone())
            })
    }

    /// Find the most specific registered SSH host worktree on the same machine
    /// as `host_file_path` (`ssh://<machine>/...`), preferring one containing
    /// `host_file_path`, then `preferred_wt` if on that machine, then the first
    /// registered folder on that machine.
    pub(super) fn host_worktree_for_path(
        &self,
        host_file_path: &str,
        preferred_wt: Option<&str>,
    ) -> Option<String> {
        let (machine, _) = tempest_core::hosts::parse_host_path(host_file_path)?;
        let on_same_machine =
            |wt: &str| tempest_core::hosts::parse_host_path(wt).is_some_and(|(m, _)| m == machine);
        self.worktrees
            .values()
            .flatten()
            .filter(|w| on_same_machine(&w.path))
            .filter(|w| tempest_core::hosts::host_relative_path(&w.path, host_file_path).is_some())
            .max_by_key(|w| w.path.len())
            .map(|w| w.path.clone())
            .or_else(|| preferred_wt.filter(|wt| on_same_machine(wt)).map(str::to_owned))
            .or_else(|| {
                self.worktrees
                    .values()
                    .flatten()
                    .find(|w| on_same_machine(&w.path))
                    .map(|w| w.path.clone())
            })
    }

    /// Match a non-local `file://<uri_host>/...` authority to a known Tempest
    /// SSH machine name (checking `hint_machine` first, then `Machine::name`,
    /// `Machine::host`, the hostname in `Machine::target`, and registered host
    /// worktrees).
    pub(super) fn resolve_uri_host_machine(
        &self,
        uri_host: &str,
        hint_machine: Option<&str>,
    ) -> Option<String> {
        fn clean(s: &str) -> &str {
            let t = s.trim().trim_end_matches('.');
            if t.len() > 6 && t[t.len() - 6..].eq_ignore_ascii_case(".local") {
                &t[..t.len() - 6]
            } else {
                t
            }
        }
        let wanted = clean(uri_host);
        if wanted.is_empty() {
            return None;
        }
        fn target_host(target: &str) -> Option<&str> {
            let t = target.trim();
            if t.is_empty() || t.contains(char::is_whitespace) {
                return None;
            }
            let after_at = t.rsplit_once('@').map_or(t, |(_, h)| h);
            let before_port = after_at.split_once(':').map_or(after_at, |(h, _)| h);
            (!before_port.is_empty()).then_some(before_port)
        }
        let machine_matches = |m: &tempest_hc::Machine| {
            clean(&m.name).eq_ignore_ascii_case(wanted)
                || (!m.host.is_empty() && clean(&m.host).eq_ignore_ascii_case(wanted))
                || target_host(&m.target).is_some_and(|th| clean(th).eq_ignore_ascii_case(wanted))
        };

        if let Some(hint) = hint_machine {
            if clean(hint).eq_ignore_ascii_case(wanted) {
                return Some(hint.to_owned());
            }
            if let Some(m) = self.machines.iter().find(|m| m.name == hint)
                && machine_matches(m)
            {
                return Some(m.name.clone());
            }
        }
        if let Some(m) = self.machines.iter().find(|m| machine_matches(m)) {
            return Some(m.name.clone());
        }
        self.worktrees
            .values()
            .flatten()
            .filter_map(|w| tempest_core::hosts::parse_host_path(&w.path).map(|(m, _)| m))
            .find(|m| clean(m).eq_ignore_ascii_case(wanted))
            .map(str::to_owned)
    }

    pub(super) fn is_builtin_editor(&self, tab: &PaneTab) -> bool {
        tab.kind == PaneTabKind::Editor
            && match tab.editor_type {
                Some(kind) => kind == EditorType::BuiltIn,
                None => self.builtin_editor_is_default(),
            }
    }

    /// If `worktree` is not hydrated in `self.trees` yet, check whether its
    /// persisted primary tree in `SessionStateStore` contains an open editor
    /// for `path` (matching `builtin`) and hydrate it so one-owner lookup finds it.
    pub(super) fn hydrate_primary_if_persisted_file(
        &mut self,
        worktree: &str,
        path: &str,
        builtin: bool,
        cx: &mut Context<Self>,
    ) {
        if self.trees.contains_key(worktree) {
            return;
        }
        let default_builtin = self.builtin_editor_is_default();
        let persisted_has_file =
            self.session.as_ref().and_then(|s| s.pane_state(worktree)).is_some_and(|state| {
                state.tabs().iter().any(|tab| {
                    let is_builtin = match tab.editor_type {
                        Some(kind) => kind == EditorType::BuiltIn,
                        None => default_builtin,
                    };
                    tab.kind == "editor"
                        && is_builtin == builtin
                        && tab.editor_file_path.as_deref() == Some(path)
                })
            });
        if persisted_has_file {
            self.ensure_worktree_tree(worktree, cx);
        }
    }

    /// Build the window snapshot to persist into `SessionStateStore`, returning
    /// `None` while `pending_windows_restore` is waiting on previous-daemon
    /// cutover so the placeholder Window 1 never overwrites saved layouts.
    pub(super) fn snapshot_windows_for_persistence(&self) -> Option<Vec<WindowSessionState>> {
        if self.pending_windows_restore.is_some() {
            return None;
        }
        let mut states: Vec<WindowSessionState> =
            self.windows.iter().map(WindowRecord::to_session_state).collect();
        // A worktree being archived may yet be kept, or the app quit before that
        // is decided: its windows are saved with the tabs they would get back.
        for state in states.iter_mut().filter(|state| state.detached && state.pane_tree.is_none()) {
            let aside = state.worktree_path.as_ref().and_then(|path| self.set_aside.get(path));
            let tabs = aside.and_then(|it| it.detached.iter().find(|(id, _)| *id == state.id));
            state.pane_tree = tabs.map(|(_, tabs)| tabs.clone());
        }
        states.extend(self.unopened_restored_windows.iter().cloned());
        Some(states)
    }

    /// Snapshot all open windows into `SessionStateStore` and schedule a save.
    pub(super) fn sync_session_windows(&mut self, cx: &mut Context<Self>) {
        let Some(states) = self.snapshot_windows_for_persistence() else {
            return;
        };
        let selected = self
            .active_or_first_window()
            .and_then(|w| w.worktree.clone())
            .or_else(|| self.windows.iter().find_map(|w| w.worktree.clone()));
        if let Some(session) = &mut self.session {
            if let Some(path) = selected {
                session.set_selected_worktree_path(&path);
            }
            session.save_windows(states);
        }
        self.schedule_save(cx);
    }

    /// Show a transient notice banner across open windows until dismissed.
    pub(super) fn show_notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice.set(message);
        cx.notify();
    }

    /// Show a transient notice banner with interactive controls until dismissed.
    pub(super) fn set_notice_with_action(
        &mut self,
        message: String,
        kind: NoticeActionKind,
        cx: &mut Context<Self>,
    ) {
        self.notice.set_with_action(message, kind);
        cx.notify();
    }

    /// Dismiss any active process-wide notice and its action.
    pub(super) fn clear_notice(&mut self) {
        self.notice.clear();
    }

    /// Dismiss the current process-wide notice if its id still matches `expected`.
    pub(super) fn clear_notice_id(&mut self, expected: NoticeId) -> bool {
        self.notice.clear_id(expected)
    }

    /// Dismiss the current process-wide notice if it is an Auto-fix trouble
    /// notice for `url`.
    pub(super) fn clear_pr_auto_fix_notice(&mut self, url: &str) {
        let key = tempest_core::pr::watch::WatchStore::store_key(url);
        let matches = matches!(
            self.notice.action(),
            Some(NoticeActionKind::PrAutoFix { url: target, .. })
                if tempest_core::pr::watch::WatchStore::store_key(target) == key
        );
        if matches {
            self.clear_notice();
        }
    }

    /// Active action for the current [`Self::notice`], if any.
    pub(super) fn active_notice_action(&self) -> Option<&NoticeActionKind> {
        self.notice.action()
    }

    /// Whether `path` currently belongs to a selectable worktree in the sidebar.
    pub(super) fn is_listed_worktree(&self, path: &str) -> bool {
        self.worktrees.values().flatten().any(|wt| wt.path == path)
            || self.host_folders.find(path).is_some()
            || self.cloud_worktrees.find(path).is_some()
    }

    /// Human-readable display name for a listed worktree path, if known.
    pub(super) fn worktree_display_name(&self, path: &str) -> Option<String> {
        if let Some(wt) = self.worktrees.values().flatten().find(|wt| wt.path == path) {
            return Some(
                wt.title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| wt.name.clone()),
            );
        }
        if let Some(folder) = self.host_folders.find(path) {
            return Some(folder.label().to_owned());
        }
        if let Some(cloud) = self.cloud_worktrees.find(path) {
            return Some(cloud.label().to_owned());
        }
        None
    }

    /// Open a new Tempest window sharing this [`AppCore`]. Deferred so callers
    /// inside an `AppView` or `AppCore` update never re-entrantly borrow `App`.
    pub(crate) fn open_new_window(
        &mut self,
        init: WindowInit,
        options: Option<WindowOptions>,
        cx: &mut Context<Self>,
    ) {
        let core = cx.entity().clone();
        let pending_id = init.id.clone();
        cx.defer(move |cx| {
            let opts = options.unwrap_or_else(|| {
                let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    app_id: Some(tempest_core::config::app_id().to_owned()),
                    ..gpui_kit::component::TitleBar::window_options()
                }
            });
            let opened = gpui_kit::open_window(opts, cx, |window, cx| {
                window.set_window_title("Tempest");
                cx.new(|cx| AppView::with_core(core.clone(), init, window, cx))
            });
            if let Err(error) = opened {
                eprintln!("tempest: could not open window: {error}");
                core.update(cx, |core, cx| {
                    if let Some(pending) = core.pending_detached_trees.remove(&pending_id) {
                        core.rollback_pending_detached_move(pending, cx);
                    }
                    core.show_notice(format!("Could not open window: {error}"), cx);
                });
            }
        });
    }

    /// Open the singleton Console Log pop-out window, or bring it to the front
    /// if it is already open. Deferred so callers inside an `AppView` or
    /// `AppCore` update never re-entrantly borrow `App`.
    pub(crate) fn open_console_log_window(&mut self, cx: &mut Context<Self>) {
        let core = cx.entity().clone();
        if let Some(existing) = self.console_log_window {
            cx.defer(move |cx| {
                let activated = existing.update(cx, |_, window, _| window.activate_window());
                if activated.is_err() {
                    core.update(cx, |core, cx| {
                        if core.console_log_window == Some(existing) {
                            core.console_log_window = None;
                        }
                        core.open_console_log_window(cx);
                    });
                }
            });
            return;
        }
        if self.console_log_opening {
            return;
        }
        self.console_log_opening = true;
        let log = self.console_log.clone();
        cx.defer(move |cx| {
            let bounds = Bounds::centered(None, size(px(860.), px(540.)), cx);
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(520.), px(280.))),
                app_id: Some(tempest_core::config::app_id().to_owned()),
                ..gpui_kit::component::TitleBar::window_options()
            };
            let core_for_open = core.clone();
            let opened = gpui_kit::open_window(opts, cx, |window, cx| {
                window.set_window_title("Console Log");
                let handle = window.window_handle();
                let core_close = core_for_open.clone();
                window.on_window_should_close(cx, move |_, cx| {
                    core_close.update(cx, |core, _| {
                        if core.console_log_window == Some(handle) {
                            core.console_log_window = None;
                        }
                    });
                    true
                });
                cx.new(|cx| {
                    let core_release = core_for_open.clone();
                    cx.on_release(move |_, cx| {
                        core_release.update(cx, |core, _| {
                            if core.console_log_window == Some(handle) {
                                core.console_log_window = None;
                            }
                        });
                    })
                    .detach();
                    crate::console_log_view::ConsoleLogView::new(log.clone(), window, cx)
                })
            });
            match opened {
                Ok((window_handle, _view)) => {
                    core.update(cx, |core, _| {
                        core.console_log_opening = false;
                        core.console_log_window = Some(window_handle);
                    });
                }
                Err(error) => {
                    eprintln!("tempest: could not open Console Log window: {error}");
                    core.update(cx, |core, cx| {
                        core.console_log_opening = false;
                        core.show_notice(format!("Could not open Console Log: {error}"), cx);
                    });
                }
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn console_log(&self) -> tempest_core::console_log::ConsoleLog {
        self.console_log.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_gh_path_for_test(&mut self, path: &str) {
        self.config.gh_path = Some(path.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn console_log_window_handle(&self) -> Option<AnyWindowHandle> {
        self.console_log_window
    }

    /// Run a menu-bar command in the active (key) window, or the first window.
    pub(crate) fn run_command_in_active_window(
        &mut self,
        command_id: &'static str,
        cx: &mut Context<Self>,
    ) {
        if command_id == "window.new" {
            let next = self.next_free_worktree();
            self.open_new_window(WindowInit::blank(next), None, cx);
            return;
        }
        if command_id == "console-log" {
            self.open_console_log_window(cx);
            return;
        }
        // When Console Log is the active window, File → Close Window closes it
        // rather than a workspace window behind it. Every other menu command
        // continues to dispatch to the most recently active workspace window so
        // commands can be run while inspecting the Console Log.
        if command_id == "window.close"
            && let Some(console_handle) = self.console_log_window
        {
            let fallback = self.active_or_first_window().map(|w| (w.handle, w.view.clone()));
            cx.defer(move |cx| {
                let closed_console = console_handle
                    .update(cx, |_, window, _| {
                        if window.is_window_active() {
                            window.remove_window();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !closed_console && let Some((handle, view)) = fallback {
                    let ran = handle.update(cx, |_, window, cx| {
                        let _ =
                            view.update(cx, |view, cx| view.run_command(command_id, window, cx));
                    });
                    if let Err(error) = ran {
                        eprintln!("could not run {command_id} from the menu: {error}");
                    }
                }
            });
            return;
        }
        let Some((handle, view)) =
            self.active_or_first_window().map(|w| (w.handle, w.view.clone()))
        else {
            return;
        };
        cx.defer(move |cx| {
            let ran = handle.update(cx, |_, window, cx| {
                let _ = view.update(cx, |view, cx| view.run_command(command_id, window, cx));
            });
            if let Err(error) = ran {
                eprintln!("could not run {command_id} from the menu: {error}");
            }
        });
    }

    /// Quit requested from `Cmd+Q` or the application menu.
    pub(crate) fn request_quit_from_menu(&mut self, cx: &mut Context<Self>) {
        let Some((handle, view)) =
            self.active_or_first_window().map(|w| (w.handle, w.view.clone()))
        else {
            cx.quit();
            return;
        };
        cx.defer(move |cx| {
            let asked = handle.update(cx, |_, window, cx| {
                let _ = view.update(cx, |view, cx| view.request_quit(window, cx));
            });
            if asked.is_err() {
                cx.quit();
            }
        });
    }

    /// Focus a terminal tab in response to clicking a system notification banner.
    pub(crate) fn focus_terminal_from_notification(
        &mut self,
        terminal_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target = terminal_id
            .as_deref()
            .and_then(|id| {
                self.window_for_terminal(id).or_else(|| {
                    self.hosted.get(id).and_then(|h| self.window_for_worktree(&h.worktree))
                })
            })
            .or_else(|| self.active_or_first_window())
            .map(|w| (w.handle, w.view.clone()));
        let Some((handle, view)) = target else {
            // Arrived before Window 1 opened (e.g. notification launched Tempest);
            // queue and replay once startup loading registers restored windows.
            self.pending_notification_terminal = Some(terminal_id);
            return;
        };
        cx.defer(move |cx| {
            cx.activate(true);
            let _ = handle.update(cx, |_, window, cx| {
                window.activate_window();
                if let Some(terminal_id) = terminal_id {
                    let _ = view.update(cx, |view, cx| view.focus_terminal(terminal_id, cx));
                }
            });
        });
    }

    /// Move `tab_id` from `source_window_id` into a brand-new detached window,
    /// preserving hosted terminals (detached in old window, attached in new
    /// without restarting), local PTYs, editors with unsaved changes, and live
    /// browser tabs (`WKWebView`).
    pub(super) fn move_tab_to_new_window(
        &mut self,
        source_window_id: &str,
        pane_id: &str,
        tab_id: &str,
        options: Option<WindowOptions>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((worktree, detached, source_tree)) = self.window_tree_cloned(source_window_id)
        else {
            return false;
        };
        let total_tabs: usize = source_tree.all_panes().iter().map(|p| p.tabs.len()).sum();
        if total_tabs <= 1 {
            return false;
        }
        let Some(tab) = source_tree
            .find_pane(pane_id)
            .and_then(|pane| pane.tabs.iter().find(|t| t.id == tab_id))
            .cloned()
        else {
            return false;
        };
        let remaining = tree_without_tab(&source_tree, pane_id, tab_id);
        let new_tree = PaneNode::Leaf(Pane::new(Some(tab.clone())));
        // Atomically detach the old hosted view (without killing the terminal in
        // herdr-core!) so the new window attaches fresh at its own size.
        if self.host.is_some()
            && let Some(term_id) = &tab.terminal_id
        {
            self.terminals.remove(&(worktree.clone(), term_id.clone()));
        }
        if detached {
            if let Some(w) = self.window_by_id_mut(source_window_id) {
                w.detached_tree = Some(remaining);
            }
        } else {
            self.trees.insert(worktree.clone(), remaining);
            self.save_tree(&worktree, cx);
        }
        // Keep the moved tab owned in `pending_detached_trees` until the new window
        // finishes registering so `drop_closed_terminals` never kills it in transit
        // and a failed open rolls it cleanly back to its source window/pane.
        if let Some(term_id) = &tab.terminal_id {
            self.tab_terminals.insert((worktree.clone(), term_id.clone()));
        }
        let init = WindowInit::detached_with(worktree.clone(), new_tree.clone());
        self.pending_detached_trees.insert(
            init.id.clone(),
            PendingDetachedMove {
                source_window_id: source_window_id.to_owned(),
                source_pane_id: pane_id.to_owned(),
                worktree,
                tree: new_tree,
            },
        );
        self.open_new_window(init, options, cx);
        cx.notify();
        true
    }

    /// Restore tabs from a failed `move_tab_to_new_window` back into the source
    /// window/pane (detached or primary), falling back to hydrating the primary
    /// tree so a dirty tab is never discarded.
    pub(super) fn rollback_pending_detached_move(
        &mut self,
        pending: PendingDetachedMove,
        cx: &mut Context<Self>,
    ) {
        let tabs: Vec<PaneTab> =
            pending.tree.all_panes().into_iter().flat_map(|p| p.tabs.iter().cloned()).collect();
        if tabs.is_empty() {
            return;
        }
        if let Some(src_win) = self.window_by_id_mut(&pending.source_window_id)
            && src_win.detached
            && let Some(src_tree) = src_win.detached_tree.clone()
        {
            let target_pane = src_tree
                .find_pane(&pending.source_pane_id)
                .map(|p| p.id.clone())
                .or_else(|| src_tree.all_panes().first().map(|p| p.id.clone()));
            if let Some(target_pane) = target_pane {
                let mut updated = src_tree;
                for tab in tabs {
                    updated = updated.updating_pane(&target_pane, &|p| {
                        let mut p = p.clone();
                        p.selected_tab_id = Some(tab.id.clone());
                        p.tabs.push(tab.clone());
                        p
                    });
                }
                src_win.detached_tree = Some(updated);
                self.sync_session_windows(cx);
                cx.notify();
                return;
            }
        }
        if !self.trees.contains_key(&pending.worktree) {
            self.ensure_worktree_tree(&pending.worktree, cx);
        }
        if let Some(mut existing) = self.trees.get(&pending.worktree).cloned()
            && let Some(target_pane) = existing
                .find_pane(&pending.source_pane_id)
                .map(|p| p.id.clone())
                .or_else(|| existing.all_panes().first().map(|p| p.id.clone()))
        {
            for tab in tabs {
                existing = existing.updating_pane(&target_pane, &|p| {
                    let mut p = p.clone();
                    p.selected_tab_id = Some(tab.id.clone());
                    p.tabs.push(tab.clone());
                    p
                });
            }
            self.trees.insert(pending.worktree.clone(), existing);
            self.save_tree(&pending.worktree, cx);
            cx.notify();
        }
    }

    /// Move `tab_id` from `source_window_id` into `target_window_id` (optionally
    /// into a specific pane/position or split side). Only allowed when the target
    /// window shows the same worktree or has no worktree selected yet.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn move_tab_between_windows(
        &mut self,
        source_window_id: &str,
        from_pane_id: &str,
        tab_id: &str,
        target_window_id: &str,
        to_pane_id: Option<&str>,
        before_tab_id: Option<&str>,
        split_side: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        if source_window_id == target_window_id {
            return false;
        }
        let Some((src_worktree, src_detached, src_tree)) =
            self.window_tree_cloned(source_window_id)
        else {
            return false;
        };
        let (target_empty, target_handle, target_view, target_detached) = {
            let Some(target_win) = self.window_by_id(target_window_id) else {
                return false;
            };
            let target_empty = target_win.worktree.is_none();
            if !target_empty && target_win.worktree.as_deref() != Some(src_worktree.as_str()) {
                return false;
            }
            (target_empty, target_win.handle, target_win.view.clone(), target_win.detached)
        };
        let Some(tab) = src_tree
            .find_pane(from_pane_id)
            .and_then(|p| p.tabs.iter().find(|t| t.id == tab_id))
            .cloned()
        else {
            return false;
        };

        let src_total_tabs: usize = src_tree.all_panes().iter().map(|p| p.tabs.len()).sum();
        let close_source_window = src_detached && src_total_tabs <= 1;

        // Detach hosted terminal view so the target window attaches cleanly.
        if self.host.is_some()
            && let Some(term_id) = &tab.terminal_id
        {
            self.terminals.remove(&(src_worktree.clone(), term_id.clone()));
        }

        // 1. Insert into target window first so the tab is never unowned.

        if target_empty {
            let new_tree = PaneNode::Leaf(Pane::new(Some(tab.clone())));
            if let Some(w) = self.window_by_id_mut(target_window_id) {
                w.worktree = Some(src_worktree.clone());
                w.detached = true;
                w.detached_tree = Some(new_tree);
            }
            let wt = src_worktree.clone();
            cx.defer(move |cx| {
                let _ = target_handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = target_view.update(cx, |app, cx| {
                        app.selected = Some(wt);
                        app.detached = true;
                        app.refocus = true;
                        cx.notify();
                    });
                });
            });
        } else {
            let Some((_, _, tgt_tree)) = self.window_tree_cloned(target_window_id) else {
                return false;
            };
            let anchor_pane = to_pane_id
                .filter(|id| tgt_tree.find_pane(id).is_some())
                .map(str::to_owned)
                .or_else(|| tgt_tree.all_panes().first().map(|p| p.id.clone()));
            let Some(anchor_pane) = anchor_pane else {
                return false;
            };
            let (next_tree, focused_pane) = if let Some(before) = split_side {
                let new_pane = Pane::new(Some(tab.clone()));
                let next = if before {
                    tgt_tree.adding_pane_before(&new_pane, &anchor_pane)
                } else {
                    tgt_tree.adding_pane(&new_pane, &anchor_pane)
                };
                (next, new_pane.id)
            } else {
                let next = tgt_tree.updating_pane(&anchor_pane, &|pane| {
                    let mut pane = pane.clone();
                    let idx = before_tab_id
                        .and_then(|b| pane.tabs.iter().position(|t| t.id == b))
                        .unwrap_or(pane.tabs.len());
                    pane.tabs.insert(idx, tab.clone());
                    pane.selected_tab_id = Some(tab.id.clone());
                    pane
                });
                (next, anchor_pane)
            };
            if target_detached {
                if let Some(w) = self.window_by_id_mut(target_window_id) {
                    w.detached_tree = Some(next_tree);
                }
            } else {
                self.trees.insert(src_worktree.clone(), next_tree);
                self.save_tree(&src_worktree, cx);
            }
            let wt = src_worktree.clone();
            cx.defer(move |cx| {
                let _ = target_handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = target_view.update(cx, |app, cx| {
                        app.focused_panes.insert(wt.clone(), focused_pane);
                        app.maximized_panes.remove(&wt);
                        app.refocus = true;
                        cx.notify();
                    });
                });
            });
        }

        // 2. Remove from source window (or close source window if it was a
        //    detached window whose last tab just moved out).
        if close_source_window {
            let source_handle = self.window_by_id(source_window_id).map(|w| w.handle);
            if let Some(w) = self.window_by_id_mut(source_window_id) {
                w.detached_tree = None;
            }
            self.unregister_window(source_window_id, cx);
            if let Some(handle) = source_handle {
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                });
            }
        } else {
            let remaining = tree_without_tab(&src_tree, from_pane_id, tab_id);
            if src_detached {
                if let Some(w) = self.window_by_id_mut(source_window_id) {
                    w.detached_tree = Some(remaining);
                }
            } else {
                self.trees.insert(src_worktree.clone(), remaining);
                self.save_tree(&src_worktree, cx);
            }
        }

        self.sync_session_windows(cx);
        self.drop_closed_terminals(cx);
        cx.notify();
        true
    }

    pub(super) fn window_tree_cloned(&self, window_id: &str) -> Option<(String, bool, PaneNode)> {
        let w = self.window_by_id(window_id)?;
        let wt = w.worktree.clone()?;
        if w.detached {
            Some((wt, true, w.detached_tree.clone()?))
        } else {
            Some((wt.clone(), false, self.trees.get(&wt)?.clone()))
        }
    }

    /// Locate a terminal across ALL primary trees and detached windows.
    /// Returns `(worktree_path, pane_id, tab_id)`.
    pub(super) fn locate_terminal(&self, terminal_id: &str) -> Option<(String, String, String)> {
        if let Some(found) = self.locate_primary_terminal(terminal_id) {
            return Some(found);
        }
        for w in &self.windows {
            if let (Some(path), Some(tree)) = (w.worktree.as_ref(), w.detached_tree.as_ref())
                && let Some((pane_id, tab_id)) = tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane
                        .tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                    Some((pane.id.clone(), tab.id.clone()))
                })
            {
                return Some((path.clone(), pane_id, tab_id));
            }
        }
        None
    }

    pub(super) fn locate_primary_terminal(
        &self,
        terminal_id: &str,
    ) -> Option<(String, String, String)> {
        self.trees.iter().find_map(|(path, tree)| {
            tree.all_panes().into_iter().find_map(|pane| {
                let tab =
                    pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                Some((path.clone(), pane.id.clone(), tab.id.clone()))
            })
        })
    }

    /// Locate a terminal within `worktree_path` (primary tree or any detached
    /// window on `worktree_path`). Returns `(Option<detached_window_id>, pane_id, tab_id)`.
    pub(super) fn locate_terminal_in_any(
        &self,
        worktree_path: &str,
        terminal_id: &str,
    ) -> Option<(Option<String>, String, String)> {
        if let Some(tree) = self.trees.get(worktree_path)
            && let Some(found) = tree.all_panes().into_iter().find_map(|pane| {
                let tab =
                    pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                Some((None, pane.id.clone(), tab.id.clone()))
            })
        {
            return Some(found);
        }
        for w in &self.windows {
            if w.detached
                && w.worktree.as_deref() == Some(worktree_path)
                && let Some(tree) = &w.detached_tree
                && let Some(found) = tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane
                        .tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                    Some((Some(w.id.clone()), pane.id.clone(), tab.id.clone()))
                })
            {
                return Some(found);
            }
        }
        None
    }

    /// Update the tree holding `(detached_window_id, worktree_path)` in place.
    pub(super) fn update_tree_for(
        &mut self,
        detached_window_id: Option<&str>,
        worktree_path: &str,
        update: impl FnOnce(&PaneNode) -> PaneNode,
        cx: &mut Context<Self>,
    ) {
        if let Some(wid) = detached_window_id {
            if let Some(w) = self.window_by_id_mut(wid)
                && let Some(tree) = w.detached_tree.as_ref()
            {
                w.detached_tree = Some(update(tree));
                self.sync_session_windows(cx);
            }
        } else if let Some(tree) = self.trees.get(worktree_path) {
            let next = update(tree);
            self.trees.insert(worktree_path.to_owned(), next);
            self.save_tree(worktree_path, cx);
        }
    }

    /// Remove a tab from whichever tree (primary or detached) owns `(worktree_path, terminal_id)`.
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
                if self
                    .pending_check_fix_launches
                    .get(terminal_id)
                    .is_some_and(|p| p.worktree == worktree_path)
                {
                    self.fail_pending_check_fix_launch(terminal_id, message.clone(), cx);
                }
                self.fail_pending_move_handover(worktree_path, terminal_id, message.clone(), cx);
            }
            TerminalViewEvent::Exited(code) => {
                if self
                    .pending_launch_comments
                    .get(terminal_id)
                    .is_some_and(|p| p.worktree == worktree_path)
                {
                    self.on_launch_terminal_exited(terminal_id, *code, cx);
                }
                if self
                    .pending_check_fix_launches
                    .get(terminal_id)
                    .is_some_and(|p| p.worktree == worktree_path)
                {
                    self.on_check_fix_terminal_exited(terminal_id, *code, cx);
                }
                self.on_pending_move_handover_exited(worktree_path, terminal_id, *code, cx);
            }
            TerminalViewEvent::CloseRequested => {
                let Some((detached_win, pane_id, tab_id)) =
                    self.locate_terminal_in_any(worktree_path, terminal_id)
                else {
                    return;
                };
                self.update_tree_for(
                    detached_win.as_deref(),
                    worktree_path,
                    |tree| tree_without_tab(tree, &pane_id, &tab_id),
                    cx,
                );
                self.progress.remove(terminal_id);
                self.drop_closed_terminals(cx);
                let owner_view = detached_win
                    .as_deref()
                    .and_then(|wid| self.window_by_id(wid))
                    .or_else(|| self.primary_window_for(worktree_path))
                    .map(|w| w.view.clone());
                if let Some(view) = owner_view {
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |app, cx| {
                            app.refocus = true;
                            cx.notify();
                        });
                    });
                }
                cx.notify();
            }
            TerminalViewEvent::Cwd(cwd) => {
                let Some((detached_win, pane_id, tab_id)) =
                    self.locate_terminal_in_any(worktree_path, terminal_id)
                else {
                    return;
                };
                let cwd = cwd.clone();
                self.update_tree_for(
                    detached_win.as_deref(),
                    worktree_path,
                    |tree| {
                        tree.updating_pane(&pane_id, &|pane| {
                            let mut pane = pane.clone();
                            if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                                tab.shell_cwd = Some(cwd.clone());
                            }
                            pane
                        })
                    },
                    cx,
                );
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
                self.open_terminal_url_in_tab(worktree_path, Some(terminal_id), url, cx);
            }
            TerminalViewEvent::OpenFile { file, builtin_only } => {
                self.open_terminal_file_in_tab(
                    worktree_path,
                    Some(terminal_id),
                    file.clone(),
                    *builtin_only,
                    cx,
                );
            }
        }
    }

    fn terminal_tab_and_cwd(
        &self,
        worktree_path: &str,
        terminal_id: &str,
    ) -> Option<(String, Option<String>)> {
        if let Some(tree) = self.trees.get(worktree_path)
            && let Some(found) = tree.all_panes().into_iter().find_map(|pane| {
                let tab =
                    pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                Some((tab.id.clone(), tab.shell_cwd.clone()))
            })
        {
            return Some(found);
        }
        for w in &self.windows {
            if w.detached
                && w.worktree.as_deref() == Some(worktree_path)
                && let Some(tree) = &w.detached_tree
                && let Some(found) = tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane
                        .tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                    Some((tab.id.clone(), tab.shell_cwd.clone()))
                })
            {
                return Some(found);
            }
        }
        None
    }

    /// Route a file link or file path clicked in a terminal (main pane or Run
    /// pane) to the window that owns it, resolving relative paths against the
    /// terminal's working directory and worktree off the main thread.
    pub(super) fn open_terminal_file_in_tab(
        &self,
        worktree_path: &str,
        terminal_id: Option<&str>,
        file: tempest_core::file_links::FileRef,
        builtin_only: bool,
        cx: &mut Context<Self>,
    ) {
        let (tab_id, shell_cwd) =
            match terminal_id.and_then(|id| self.terminal_tab_and_cwd(worktree_path, id)) {
                Some((id, cwd)) => (Some(id), cwd),
                None => (None, None),
            };
        let target = tab_id
            .as_deref()
            .and_then(|id| self.window_owning_tab(id))
            .or_else(|| self.window_for_worktree(worktree_path))
            .or_else(|| self.active_or_first_window())
            .map(|w| (w.handle, w.view.clone()));
        let Some((handle, owner_view)) = target else {
            return;
        };
        let is_host = tempest_core::hosts::is_host_path(worktree_path);
        let mut roots = Vec::new();
        if !is_host && let Some(cwd) = shell_cwd.as_ref().filter(|c| !c.is_empty()) {
            roots.push(cwd.clone());
        }
        if !worktree_path.is_empty() && !roots.iter().any(|r| r == worktree_path) {
            roots.push(worktree_path.to_owned());
        }
        let remote_cwd = is_host.then_some(shell_cwd).flatten();
        let leave_vcs = tab_id.is_none();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = owner_view.update(cx, |app, cx| {
                    app.open_clicked_file(
                        file,
                        roots,
                        remote_cwd,
                        tab_id,
                        true,
                        leave_vcs,
                        builtin_only,
                        false,
                        window,
                        cx,
                    );
                });
            });
        });
    }

    /// Route a URL clicked in a terminal (main pane or Run pane) to a new
    /// browser tab in the window that owns it, falling back to the system
    /// browser if no window can host a tab.
    pub(super) fn open_terminal_url_in_tab(
        &self,
        worktree_path: &str,
        terminal_id: Option<&str>,
        url: &str,
        cx: &mut Context<Self>,
    ) {
        let tab_id = terminal_id.and_then(|id| {
            self.locate_terminal_in_any(worktree_path, id).map(|(_, _, tab_id)| tab_id)
        });
        let target = tab_id
            .as_deref()
            .and_then(|id| self.window_owning_tab(id))
            .or_else(|| self.window_for_worktree(worktree_path))
            .or_else(|| self.active_or_first_window())
            .map(|w| (w.handle, w.view.clone()));
        let Some((handle, owner_view)) = target else {
            cx.open_url(url);
            return;
        };
        let url = url.to_owned();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = owner_view.update(cx, |app, cx| {
                    app.open_url_from_terminal(tab_id.as_deref(), &url, window, cx);
                });
            });
        });
    }

    // --- Finish loading (runs ONCE per process) ---

    pub(crate) fn finish_loading(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        let Loaded {
            manager,
            session,
            scrollback_store,
            scrollback,
            host,
            running,
            layout,
            host_folders,
            cloud_worktrees,
            moved_worktrees,
            issue_links,
            launches_on_record,
            pr_checkouts,
            diff_comments,
            diff_comments_warning,
            review_sessions,
            omlx_sessions,
            previous,
            core_missing,
            fan_out_runs,
            computer_included,
        } = loaded;
        self.loaded = true;
        #[cfg(test)]
        {
            self.background_loops_started += 1;
        }
        self.review_sessions.merge_from_disk(review_sessions);
        self.review_sessions_loaded = true;
        if std::mem::take(&mut self.review_sessions_dirty) {
            self.save_review_sessions(cx);
        }
        self.omlx_sessions.merge_from_disk(omlx_sessions);
        self.omlx_sessions_loaded = true;
        // Also seed from any restored oMLX tabs already saved in session-state.json.
        if let Some(state) = session.state() {
            let trees = state
                .worktrees
                .values()
                .map(|wt| &wt.pane_tree)
                .chain(session.windows().iter().filter_map(|w| w.pane_tree.as_ref()));
            for node in trees {
                for tab in node.tabs() {
                    if tab.use_omlx == Some(true)
                        && let Some(sid) = tab.session_id.as_deref()
                        && self.omlx_sessions.record(&tab.kind, sid)
                    {
                        self.omlx_sessions_dirty = true;
                    }
                }
            }
        }
        if std::mem::take(&mut self.omlx_sessions_dirty) {
            self.save_omlx_sessions(cx);
        }
        self.host_folders = host_folders;
        self.cloud_worktrees_loaded(cloud_worktrees);
        self.moved_worktrees = moved_worktrees;
        self.fan_out_runs = fan_out_runs;
        self.computer.available = computer_included;
        self.issue_links.show(issue_links);
        self.show_launches_on_record(launches_on_record, cx);
        self.pr_checkouts.show(pr_checkouts);
        self.diff_comments.merge_from_disk(diff_comments);
        self.diff_comments_loaded = true;
        if let Some(warning) = diff_comments_warning {
            self.show_notice(warning, cx);
        }
        if std::mem::take(&mut self.diff_comments_dirty) {
            self.save_diff_comments(cx);
        }
        // Sync diff comments into any already-open VCS views across windows.
        let views_to_sync: Vec<WeakEntity<AppView>> =
            self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views_to_sync {
                let _ = view.update(cx, |app, cx| app.sync_all_vcs_comments(cx));
            }
        });

        self.apply_layout(layout);
        self.seed_trusted_terminal_worktrees_from_session(&session);
        self.host = host;
        match (&self.host, running) {
            (None, _) => {
                self.hosted_snapshot_ready = true;
                self.running = BTreeMap::new();
            }
            (Some(_), Some(mut running)) => {
                running.retain(|_, terminal| SessionHost::valid_remote_ownership(terminal));
                // A script left running on a host by an earlier run of the
                // app (one that could not reach the machine as it quit)
                // belongs to no tab: it is never adopted, and is ended
                // (now, or when its machine connects).
                running.retain(|_, terminal| !is_run_terminal(terminal));
                self.end_left_runs(cx);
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
        self.synced_change_review_backend =
            tempest_core::config::ChangeReviewBackendBaseline::from_config(&self.config);
        self.sync_auto_pickup_pauses(cx);
        self.sync_perf_trace(cx);
        let light = self.config.theme == Some(tempest_core::config::Theme::Light);
        if light != theme::is_light() {
            theme::set_light(light, cx);
        }
        self.start_lsp(cx);
        self.refresh_worktree_canon_cache(cx);
        if self.live {
            self.watch_usage(cx);
            self.watch_subscriptions(cx);
            self.watch_machines(cx);
            self.watch_cloud_worktrees(cx);
            self.watch_port_forwards(cx);
            self.watch_for_updates(cx);
            self.watch_phone(cx);
            self.watch_computer(cx);
            cx.spawn(async move |this, cx| {
                let apps = cx
                    .background_executor()
                    .spawn(async { tempest_core::open_in::installed(&PathResolver::default()) })
                    .await;
                let _ = this.update(cx, |this, _| this.installed_apps = apps);
            })
            .detach();
            self.refresh_omlx_availability(cx);
        }
        self.scrollback_store = Some(scrollback_store);
        self.saved_scrollback = scrollback;
        self.keybinding_overrides = manager.config().keybindings.clone();
        self.repos = manager.repos();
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
            .chain(self.cloud_worktrees.sessions.iter().map(|session| session.worktree_path()))
            .collect();
        let saved_windows: Vec<WindowSessionState> = session.windows().to_vec();
        let remembered = session
            .state()
            .and_then(|state| state.selected_worktree_path.clone())
            .filter(|path| known.contains(path));
        self.session = Some(session);
        let manager = Arc::new(Mutex::new(manager));
        self.manager = Some(manager.clone());

        let first_worktree = remembered.or_else(|| known.first().cloned());

        // Hydrate windows (or defer until previous-daemon cutover finishes).
        let initial_window = self.windows.first().map(|w| (w.handle, w.view.clone()));
        let live = self.live;
        let has_host = self.host.is_some();
        if let Some((handle, view)) = initial_window {
            let core_entity = cx.entity().clone();
            if !previous.is_empty() {
                self.pending_windows_restore = (!saved_windows.is_empty()).then_some(saved_windows);
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = view.update(cx, |app, cx| {
                            if live {
                                app.offer_onboarding(window, cx);
                                let wanted = !std::env::var("TEMPEST_NO_DAEMON")
                                    .is_ok_and(|value| value == "1");
                                if wanted && !has_host {
                                    if core_missing {
                                        app.offer_core_install(window, cx);
                                    } else {
                                        app.notice.set(
                                            "herdr-core (hc) is installed but did not start. Terminals and agents will end when Tempest quits, and SSH hosts are not available."
                                                .to_owned(),
                                        );
                                    }
                                }
                            }
                            app.offer_to_stop_previous_sessions(
                                previous,
                                first_worktree,
                                window,
                                cx,
                            );
                        });
                    });
                });
            } else {
                let extra_windows = self.plan_windows_restore(&saved_windows, &known);
                let first_spec = extra_windows.0;
                let rest_specs = extra_windows.1;
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = view.update(cx, |app, cx| {
                            app.apply_loaded_defaults(cx);
                            if live {
                                app.offer_onboarding(window, cx);
                                let wanted = !std::env::var("TEMPEST_NO_DAEMON")
                                    .is_ok_and(|value| value == "1");
                                if wanted && !has_host {
                                    if core_missing {
                                        app.offer_core_install(window, cx);
                                    } else {
                                        app.notice.set(
                                            "herdr-core (hc) is installed but did not start. Terminals and agents will end when Tempest quits, and SSH hosts are not available."
                                                .to_owned(),
                                        );
                                    }
                                }
                            }
                            if let Some(spec) = first_spec {
                                app.apply_restored_window_spec(spec, window, cx);
                            } else if let Some(path) = first_worktree {
                                app.select_worktree(&path, window, cx);
                            }
                            app.run_startup_smoke_aids(window, cx);
                        });
                    });
                    for (init, saved_state) in rest_specs {
                        let opts = window_options_for_saved(
                            saved_state.frame.as_ref(),
                            saved_state.display_uuid.as_deref(),
                            cx,
                        );
                        let fallback_state = saved_state.clone();
                        let opened = gpui_kit::open_window(opts, cx, |window, cx| {
                            window.set_window_title("Tempest");
                            let mut init = init;
                            if init.detached
                                && init.detached_tree.is_none()
                                && let (Some(wt), Some(pane_state)) =
                                    (init.worktree.as_deref(), saved_state.pane_tree.as_ref())
                            {
                                let tree = core_entity.update(cx, |core, _| {
                                    for id in
                                        pane_state.tabs().iter().filter_map(|t| t.terminal_id.as_ref())
                                    {
                                        core.pending_restore_terminal_ids.remove(id);
                                    }
                                    core.hydrate_saved_tree(pane_state, wt, false)
                                });
                                init.detached_tree = Some(tree);
                            }
                            cx.new(|cx| AppView::with_core(core_entity.clone(), init, window, cx))
                        });
                        if let Err(error) = opened {
                            eprintln!("tempest: could not restore window: {error}");
                            core_entity.update(cx, |core, cx| {
                                core.unopened_restored_windows.push(fallback_state);
                                core.sync_session_windows(cx);
                            });
                        }
                    }
                    core_entity.update(cx, |core, cx| {
                        if let Some(pending) = core.pending_notification_terminal.take() {
                            core.focus_terminal_from_notification(pending, cx);
                        }
                    });
                });
            }
        }

        if self.live {
            cx.spawn(async move |this, cx| {
                let delivered = crate::native::delivered_notifications().await;
                let _ = this.update(cx, |this, cx| {
                    this.reconcile_delivered_notifications(delivered, cx);
                });
            })
            .detach();
        }

        // ONE sidebar refresh loop for the whole process.
        let perf_trace = self.perf_trace.clone();
        let refresh_paths = self.paths.clone();
        let refresh = cx.spawn(async move |this, cx| {
            loop {
                let Ok((scan_gen, tools)) = this.update(cx, |this, cx| {
                    this.refresh_all_host_sidebar_infos(false, cx);
                    (this.next_sidebar_info_gen(), this.pr_tools())
                }) else {
                    break;
                };
                let manager = manager.clone();
                let trace = perf_trace.clone();
                let paths = refresh_paths.clone();
                let (changes, repos, infos, on_record, issue_links, pr_checkouts) = cx
                    .background_executor()
                    .spawn(async move {
                        trace.measure_sync("sidebar.refresh", None, || {
                            let (changes, repos, targets) = {
                                let mut manager = manager.lock();
                                let changes = manager.check_for_worktree_changes();
                                (changes, manager.repos(), manager.sidebar_targets())
                            };
                            let infos = read_sidebar_targets(&tools, targets);
                            // Before the links: a ticket is linked first.
                            let on_record = super::linear_auto::LaunchesOnRecord::read(&paths);
                            let issue_links = IssueLinksOnDisk::read(&paths);
                            let pr_checkouts = PrCheckoutsOnDisk::read(&paths);
                            (changes, repos, infos, on_record, issue_links, pr_checkouts)
                        })
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if !changes.is_empty() || this.windows.iter().any(|w| w.fan_out_view_open) {
                        this.reload_fan_out_runs(cx);
                    }
                    this.apply_colocated(&repos);
                    this.apply_worktree_changes(changes, cx);
                    this.apply_sidebar_infos(scan_gen, infos);
                    this.let_go_of_others_prs(cx);
                    // Runs end and survivors appear without the app's doing.
                    this.refresh_gardening(cx);
                    this.show_launches_on_record(on_record, cx);
                    this.issue_links.show(issue_links);
                    if this.pr_checkouts.show(pr_checkouts) {
                        this.nudge_branch_pr_discovery();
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

        // ONE scrollback autosave loop for the whole process.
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
        self.start_pr_watch(cx);
        self.start_pr_auto_review(cx);
        self.start_linear_auto(cx);

        // ONE app-quit handler for the whole process.
        cx.on_app_quit(|this, cx| {
            let lsp = this.lsp.clone();
            // Ensure the latest window snapshot is captured into SessionStateStore
            // (preserving pending startup restores and any unopened restored windows).
            if let Some(states) = this.snapshot_windows_for_persistence()
                && !states.is_empty()
                && let Some(session) = &mut this.session
            {
                session.save_windows(states);
            }
            let session = this.session.as_mut().and_then(SessionStateStore::take_pending_write);
            let session = match session {
                Some((file, bytes)) => Some(this.session_write(file, bytes).1),
                None => this.session_unwritten.clone().map(|(number, file, bytes)| {
                    Self::numbered_write(number, this.session_written.clone(), file, bytes)
                }),
            };
            let scrollback = this.scrollback_job(cx);
            let layout_save = this.layout_for_quit(cx);
            let comments_save = this.diff_comments_for_quit();
            let stop = (this.sessions_on_quit == SessionsOnQuit::Stop).then(|| this.host.clone());
            let swap = this.update_swap_on_quit();
            let stop_forwards = this.take_port_forwards_for_quit();
            this.shutdown_pr_monitors();
            this.cancel_all_pr_auto_reviews(false, cx);
            let auto_review_save = this.auto_review_records_for_quit();
            // Scripts belong to the app, on a host as here: they end with it.
            let host_runs = this.host.clone().map(|host| (host, this.host_runs(None)));
            cx.background_executor().spawn(async move {
                let forwards_thread = std::thread::spawn(stop_forwards);
                // One whose machine is out of reach is ended when this app
                // next finds it connected.
                if let Some((host, runs)) = host_runs {
                    let _ = run::end_runs(&host, &runs);
                }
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
                auto_review_save();
                if let Some(job) = scrollback {
                    job();
                }
                if let Some(host) = stop.flatten() {
                    let _ = host.close_all();
                }
                if let Some(servers) = servers {
                    let _ = servers.join();
                }
                let _ = forwards_thread.join();
            })
        })
        .detach();

        cx.notify();
    }

    /// Turn persisted `WindowSessionState`s into restoration specs for Window 1
    /// and any additional windows, ensuring no two primary windows claim the
    /// same worktree and hydrating detached trees with live running terminals.
    pub(super) fn plan_windows_restore(
        &mut self,
        saved_windows: &[WindowSessionState],
        known: &[String],
    ) -> PlannedWindowRestore {
        if saved_windows.is_empty() {
            return (None, Vec::new());
        }
        let known_set: HashSet<&str> = known.iter().map(String::as_str).collect();
        let mut claimed_primary: HashSet<String> = HashSet::new();
        let mut hydrated: Vec<RestoredWindowSpec> = Vec::new();
        for saved in saved_windows {
            let wt = saved.worktree_path.clone().filter(|path| known_set.contains(path.as_str()));
            if saved.detached {
                let (Some(path), Some(pane_state)) = (wt, saved.pane_tree.as_ref()) else {
                    continue;
                };
                // Hydrate Window 1 immediately (already open); defer hydration for
                // additional detached windows until `open_window` succeeds so a
                // failed open never consumes scrollback or alters the saved state.
                let tree = if hydrated.is_empty() {
                    Some(self.hydrate_saved_tree(pane_state, &path, false))
                } else {
                    for id in pane_state.tabs().iter().filter_map(|t| t.terminal_id.as_ref()) {
                        self.pending_restore_terminal_ids.insert(id.clone());
                    }
                    None
                };
                let init = WindowInit {
                    id: saved.id.clone(),
                    worktree: Some(path),
                    detached: true,
                    detached_tree: tree,
                    sidebar_visible: saved.sidebar_visible.or(Some(false)),
                    sidebar_width: saved.sidebar_width,
                    session_panel_visible: saved.session_panel_visible.or(Some(false)),
                    session_panel_width: saved.session_panel_width,
                    extra: saved.extra.clone(),
                    pending_tab_focus: None,
                };
                hydrated.push((init, saved.clone()));
            } else {
                let wt = wt.filter(|path| claimed_primary.insert(path.clone()));
                let init = WindowInit {
                    id: saved.id.clone(),
                    worktree: wt,
                    detached: false,
                    detached_tree: None,
                    sidebar_visible: saved.sidebar_visible,
                    sidebar_width: saved.sidebar_width,
                    session_panel_visible: saved.session_panel_visible,
                    session_panel_width: saved.session_panel_width,
                    extra: saved.extra.clone(),
                    pending_tab_focus: None,
                };
                hydrated.push((init, saved.clone()));
            }
        }
        if hydrated.is_empty() {
            return (None, Vec::new());
        }
        let first = hydrated.remove(0).0;
        (Some(first), hydrated)
    }

    /// Bring a persisted [`PaneNodeState`] to life, matching running terminals
    /// and restoring scrollback for dead ones.
    pub(super) fn hydrate_saved_tree(
        &mut self,
        saved: &tempest_core::pane::PaneNodeState,
        path: &str,
        adopt_strays: bool,
    ) -> PaneNode {
        let mut state = saved.clone();
        let mut consumed = Vec::new();
        let on_host = tempest_core::hosts::is_host_path(path);
        state.for_each_tab_mut(&mut |tab| {
            let Some(old_id) = &tab.terminal_id else {
                return;
            };
            if on_host {
                if self.running.get(old_id).is_some_and(|t| running_matches_worktree(t, path)) {
                    self.running.remove(old_id);
                }
                tab.live = Some(true);
                return;
            }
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
        let tree = without_pr_review_tabs(PaneNode::from_state(&state));
        if !consumed.is_empty()
            && let Some(store) = self.scrollback_store.clone()
        {
            std::thread::spawn(move || {
                for id in consumed {
                    store.delete(&id);
                }
            });
        }
        if adopt_strays { self.adopt_running_terminals(tree, path) } else { tree }
    }

    // --- Session persistence ---

    pub(super) fn schedule_save(&mut self, cx: &mut Context<Self>) {
        if self.save_scheduled {
            return;
        }
        self.save_scheduled = true;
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
                    let _ = this.update(cx, |this, _| {
                        if this.session_unwritten.as_ref().is_some_and(|(n, _, _)| *n == number) {
                            this.session_unwritten = None;
                        }
                    });
                }
                if written.is_err() {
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

    pub(super) fn session_write(&mut self, file: PathBuf, bytes: Vec<u8>) -> (u64, SessionWrite) {
        self.session_snapshot += 1;
        let (number, bytes) = (self.session_snapshot, Arc::new(bytes));
        self.session_unwritten = Some((number, file.clone(), bytes.clone()));
        (number, Self::numbered_write(number, self.session_written.clone(), file, bytes))
    }

    pub(super) fn numbered_write(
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

    pub(super) fn save_tree(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        if let (Some(session), Some(tree)) = (&mut self.session, self.trees.get(worktree_path)) {
            session.save_pane_state(worktree_path, tree.to_state());
            if session.pr_state(worktree_path).is_none()
                && let Some(pr) = self.discovered_pr_states.get(worktree_path).cloned()
            {
                session.save_pr_state(worktree_path, Some(pr));
            }
        }
        self.schedule_save(cx);
    }

    pub(super) fn ensure_worktree_tree(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.trees.contains_key(path) {
            return;
        }
        let saved = self.session.as_ref().and_then(|session| session.pane_state(path)).cloned();
        let tree = match saved {
            Some(state) => self.hydrate_saved_tree(&state, path, true),
            None => self.tree_from_running_terminals(path).unwrap_or_else(|| {
                new_worktree_tree(if tempest_core::cloud_worktrees::is_cloud_path(path) {
                    Some(tempest_core::types::PaneTabKind::Claude)
                } else if self.has_unstarted_pending_launch(path) {
                    // A pending automatic pickup launch is still waiting to
                    // start this ticket's agent with its prompt; open a shell
                    // so opening the worktree does not start an unprompted
                    // agent that would be mistaken for the ticket's.
                    None
                } else {
                    self.config.default_pane_kind
                })
            }),
        };
        self.trees.insert(path.to_owned(), tree);
        self.drop_closed_terminals(cx);
        self.save_tree(path, cx);
        self.save_scrollback(cx);
    }

    /// Take over which repositories have a `.git` beside `.jj` now, from the
    /// manager's list. The rest of what is here stays: it can have changed since.
    fn apply_colocated(&mut self, now: &[SourceRepo]) {
        for repo in &mut self.repos {
            if let Some(found) = now.iter().find(|found| found.id == repo.id) {
                repo.is_colocated = found.is_colocated;
            }
        }
    }

    pub(super) fn refresh_worktrees(&mut self, cx: &mut Context<Self>) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let (changes, repos, on_record, issue_links, pr_checkouts) = cx
                .background_executor()
                .spawn(async move {
                    let (changes, repos) = {
                        let mut manager = manager.lock();
                        (manager.check_for_worktree_changes(), manager.repos())
                    };
                    let on_record = super::linear_auto::LaunchesOnRecord::read(&paths);
                    let links = IssueLinksOnDisk::read(&paths);
                    let pr_checkouts = PrCheckoutsOnDisk::read(&paths);
                    (changes, repos, on_record, links, pr_checkouts)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.show_launches_on_record(on_record, cx);
                this.apply_colocated(&repos);
                let mut changed = !changes.is_empty();
                let had_changes = changed;
                let mut added_worktree = false;
                for (repo_id, worktrees) in changes {
                    let prev_paths: HashSet<&str> = this
                        .worktrees
                        .get(&repo_id)
                        .into_iter()
                        .flatten()
                        .map(|wt| wt.path.as_str())
                        .collect();
                    if worktrees.iter().any(|wt| !prev_paths.contains(wt.path.as_str())) {
                        added_worktree = true;
                    }
                    this.worktrees.insert(repo_id, worktrees);
                }
                this.reload_fan_out_runs(cx);
                changed |= this.issue_links.show(issue_links);
                let pr_checkouts_changed = this.pr_checkouts.show(pr_checkouts);
                changed |= pr_checkouts_changed;
                if had_changes {
                    this.refresh_sidebar_info(cx);
                }
                if added_worktree || pr_checkouts_changed {
                    this.nudge_branch_pr_discovery();
                }
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn drop_closed_terminals(&mut self, cx: &mut Context<Self>) {
        let open = self.open_terminal_keys();
        let closed_entries: Vec<(String, String)> =
            self.tab_terminals.iter().filter(|key| !open.contains(*key)).cloned().collect();
        self.terminals.retain(|key, _| open.contains(key));
        self.tab_terminals = open;
        if closed_entries.is_empty() {
            return;
        }
        for entry @ (worktree, id) in &closed_entries {
            self.first_prompts.remove(entry);
            self.launch_overrides.remove(entry);
            if self.pending_launch_comments.get(id).is_some_and(|p| p.worktree == *worktree) {
                self.fail_pending_launch_comments(
                    id,
                    "Agent tab was closed before starting.".to_owned(),
                    cx,
                );
            }
            if self.pending_check_fix_launches.get(id).is_some_and(|p| p.worktree == *worktree) {
                self.fail_pending_check_fix_launch(
                    id,
                    "Agent tab was closed before starting.".to_owned(),
                    cx,
                );
            }
            self.fail_pending_move_handover(
                worktree,
                id,
                "Host agent tab was closed before starting.".to_owned(),
                cx,
            );
        }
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

    fn take_running_for(&mut self, worktree_path: &str) -> Vec<(String, HcTerminal)> {
        let mut ids: Vec<(u64, String)> = self
            .running
            .iter()
            .filter(|(id, terminal)| {
                !self.pending_restore_terminal_ids.contains(id.as_str())
                    && running_matches_worktree(terminal, worktree_path)
            })
            .map(|(id, terminal)| (terminal.created_ms, id.clone()))
            .collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|(_, id)| self.running.remove(&id).map(|terminal| (id, terminal)))
            .collect()
    }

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

    pub(super) fn watch_session_host(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn session_host_lost(&mut self, cx: &mut Context<Self>) {
        if self.reconnecting {
            return;
        }
        self.reconnecting = true;
        self.terminals.clear();
        // Until a herdr-core has said again which hosts are connected, Automatic
        // chooses none and no ssh-agent is forwarded.
        self.forget_machines_answer(cx);
        self.machines_unverified(cx);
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
                    this.host_generation += 1;
                    this.sync_lsp_remote_host();
                    if let Some(lsp) = this.lsp.clone() {
                        std::thread::spawn(move || lsp.restart_errored_remote());
                    }
                    this.reconnecting = false;
                    for editor in this.editors.values() {
                        editor.read(cx).rebind_host(client.clone());
                    }
                    let views: Vec<WeakEntity<AppView>> =
                        this.windows.iter().map(|w| w.view.clone()).collect();
                    let rebind_client = client.clone();
                    cx.defer(move |cx| {
                        for view in views {
                            let _ = view.update(cx, |app, cx| {
                                app.rebind_host_after_reconnect(rebind_client.clone(), cx);
                            });
                        }
                    });
                    for root in this
                        .windows
                        .iter()
                        .filter_map(|w| w.worktree.clone())
                        .collect::<HashSet<_>>()
                    {
                        if tempest_core::hosts::is_host_path(&root)
                            && this.file_trees.contains_key(&root)
                        {
                            this.refresh_host_tree(&root, cx);
                        }
                    }
                    this.watch_session_host(cx);
                    cx.notify();
                });
                return;
            }
        })
        .detach();
    }

    pub(super) fn apply_worktree_changes(
        &mut self,
        changes: Vec<(String, Vec<Worktree>)>,
        cx: &mut Context<Self>,
    ) {
        if changes.is_empty() {
            return;
        }
        let mut added_worktree = false;
        for (repo_id, worktrees) in changes {
            let prev_paths: HashSet<&str> = self
                .worktrees
                .get(&repo_id)
                .into_iter()
                .flatten()
                .map(|wt| wt.path.as_str())
                .collect();
            if worktrees.iter().any(|wt| !prev_paths.contains(wt.path.as_str())) {
                added_worktree = true;
            }
            self.worktrees.insert(repo_id, worktrees);
        }
        if added_worktree {
            self.nudge_branch_pr_discovery();
        }
        let known: HashSet<String> =
            self.worktrees.values().flatten().map(|worktree| worktree.path.clone()).collect();
        // A folder on a host is not among them: it goes with the folder.
        let gone: Vec<String> = self
            .run_panes
            .keys()
            .filter(|path| !tempest_core::hosts::is_host_path(path) && !known.contains(*path))
            .cloned()
            .collect();
        for path in gone {
            self.forget_run_pane(&path, cx);
        }
    }

    pub(super) fn scrollback_job(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<impl FnOnce() + Send + use<>> {
        if self.host.is_some() {
            self.closed_terminals.clear();
            return None;
        }
        let store = self.scrollback_store.clone()?;
        let closed = std::mem::take(&mut self.closed_terminals);
        let mut pending: Vec<PendingScrollback> = Vec::new();
        for (worktree, tree) in self.all_trees() {
            for tab in tree.all_panes().into_iter().flat_map(|pane| pane.tabs.iter()) {
                let Some(id) = &tab.terminal_id else {
                    continue;
                };
                let terminal = self
                    .terminals
                    .get(&(worktree.to_owned(), id.clone()))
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

    pub(super) fn save_scrollback(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.scrollback_job(cx) {
            cx.background_executor().spawn(async move { job() }).detach();
        }
    }

    /// Attach or rebind the `herdr-core` remote host backend on `self.lsp`.
    pub(super) fn sync_lsp_remote_host(&mut self) {
        let Some(host) = &self.host else {
            return;
        };
        let client = host.client().clone();
        if let Some(remote) = &self.lsp_remote_host {
            remote.rebind_client(client);
            if let Some(lsp) = &self.lsp {
                lsp.set_remote_host(Some(remote.clone()));
            }
        } else {
            let remote = Arc::new(tempest_lsp::remote::HcRemoteHost::new(client));
            if let Some(lsp) = &self.lsp {
                lsp.set_remote_host(Some(remote.clone()));
            }
            self.lsp_remote_host = Some(remote);
        }
    }

    pub(super) fn start_lsp(&mut self, cx: &mut Context<Self>) {
        let (notices, mut heard) = futures::channel::mpsc::unbounded();
        let search_path = PathResolver::default().search_path().to_owned();
        let installer = tempest_lsp::install::Installer::new(
            self.paths.root().join("lsp"),
            search_path.clone(),
        );
        let registry = tempest_lsp::registry::Registry::new(
            tempest_lsp::recipes::RECIPES,
            installer,
            search_path,
            Box::new(crate::lsp::Notices(notices)),
        );
        self.lsp = Some(registry);
        self.sync_lsp_remote_host();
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
                    break;
                }
            }
        })
        .detach();
        self.watch_lsp_memory(cx);
    }

    pub(super) fn watch_lsp_memory(&mut self, cx: &mut Context<Self>) {
        let (Some(registry), perf_trace) = (self.lsp.clone(), self.perf_trace.clone()) else {
            return;
        };
        self.lsp_memory_sampler = Some(cx.spawn(async move |this, cx| {
            use tempest_lsp::{memory, server::Status};
            let up = |status: Status| matches!(status, Status::Ready | Status::Indexing);
            loop {
                cx.background_executor().timer(memory::SAMPLE_INTERVAL).await;
                let Ok(wanted) = this.update(cx, |this, _| {
                    let active_worktrees: HashSet<&str> =
                        this.windows.iter().filter_map(|w| w.worktree.as_deref()).collect();
                    this.lsp_states
                        .values()
                        .filter(|state| {
                            active_worktrees.contains(state.workspace_path.as_str())
                                && up(state.status)
                        })
                        .map(|state| state.id.clone())
                        .collect::<HashSet<_>>()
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
                                registry
                                    .sample_memory_matching(&wanted)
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

    pub(super) fn is_worktree_hidden(&self, worktree_path: &str) -> bool {
        self.session
            .as_ref()
            .and_then(|session| session.state())
            .and_then(|state| state.hidden_worktree_paths.as_ref())
            .is_some_and(|hidden| hidden.iter().any(|path| path == worktree_path))
    }

    pub(super) fn set_worktree_hidden(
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

    pub(super) fn next_sidebar_info_gen(&mut self) -> u64 {
        self.sidebar_info_gen += 1;
        self.sidebar_info_gen
    }

    pub(super) fn apply_sidebar_infos(
        &mut self,
        scan_gen: u64,
        infos: Vec<(String, SidebarInfoUpdate)>,
    ) {
        if scan_gen < self.sidebar_info_applied_gen {
            return;
        }
        self.sidebar_info_applied_gen = scan_gen;
        self.apply_sidebar_info_updates(infos);
    }

    fn apply_sidebar_info_updates(&mut self, infos: Vec<(String, SidebarInfoUpdate)>) {
        let max_opt = |a: Option<i64>, b: Option<i64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        for (path, entry) in infos {
            let entry = match entry {
                SidebarInfoUpdate::PushedBranch(branch) => {
                    if let Some(prev) = self.pushed_branches.get(&path) {
                        self.pr_work.note_pushed_branch_change(&path, prev, &branch);
                    }
                    self.pushed_branches.insert(path, branch);
                    continue;
                }
                entry => entry,
            };
            let prev = self.sidebar_info.get(&path);
            let prev_created = prev.and_then(|info| info.created_at_ms);
            let prev_modified = prev.and_then(|info| info.last_modified_at_ms);
            match entry {
                SidebarInfoUpdate::Full(mut info) => {
                    info.created_at_ms = info.created_at_ms.or(prev_created);
                    info.last_modified_at_ms = max_opt(prev_modified, info.last_modified_at_ms);
                    self.sidebar_info.insert(path, info);
                }
                SidebarInfoUpdate::TimestampsOnly { created_at_ms, last_modified_at_ms } => {
                    let info = self.sidebar_info.entry(path).or_default();
                    if info.created_at_ms.is_none() {
                        info.created_at_ms = created_at_ms;
                    }
                    info.last_modified_at_ms =
                        max_opt(info.last_modified_at_ms, last_modified_at_ms);
                }
                SidebarInfoUpdate::PushedBranch(_) => {}
            }
        }
    }

    /// Connected SSH hosts and the worktree directories on each to probe for timestamps.
    #[cfg(test)]
    pub(super) fn host_worktree_timestamp_batches(
        &self,
    ) -> Option<Vec<(super::host_repos::BoundHcRunner, Vec<String>)>> {
        let mut by_machine: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for folder in &self.host_folders.folders {
            if folder.repo.is_none() {
                continue;
            }
            if !self.machines.iter().any(|m| m.name == folder.machine && m.is_connected()) {
                continue;
            }
            by_machine.entry(folder.machine.clone()).or_default().push(folder.path.clone());
        }
        let bound: Vec<(super::host_repos::BoundHcRunner, Vec<String>)> = by_machine
            .into_iter()
            .filter_map(|(machine, dirs)| {
                let runner = self.bound_host_runner(&machine).ok()?;
                Some((runner, dirs))
            })
            .collect();
        if bound.is_empty() {
            return None;
        }
        Some(bound)
    }

    /// Probe timestamps and pushed branches for every connected bound SSH host,
    /// each in its own coalesced background task so slow hosts never delay
    /// local sidebar updates or other hosts. When `queue_if_busy` is false
    /// (periodic ticks), a host with a probe already in flight is skipped rather
    /// than immediately re-probed upon completion.
    pub(super) fn refresh_all_host_sidebar_infos(
        &mut self,
        queue_if_busy: bool,
        cx: &mut Context<Self>,
    ) {
        let mut machines: Vec<String> = self
            .host_folders
            .folders
            .iter()
            .map(|folder| folder.machine.as_str())
            .filter(|machine| self.machines.iter().any(|m| m.name == *machine && m.is_connected()))
            .map(str::to_owned)
            .collect();
        machines.sort_unstable();
        machines.dedup();
        for machine in machines {
            self.refresh_host_sidebar_info_inner(&machine, queue_if_busy, cx);
        }
    }

    /// Probe timestamps and pushed branches for one connected SSH host in a
    /// coalesced background task, queueing one follow-up probe if busy.
    pub(super) fn refresh_host_sidebar_info(&mut self, machine: &str, cx: &mut Context<Self>) {
        self.refresh_host_sidebar_info_inner(machine, true, cx);
    }

    fn refresh_host_sidebar_info_inner(
        &mut self,
        machine: &str,
        queue_if_busy: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.machines.iter().any(|m| m.name == machine && m.is_connected()) {
            return;
        }
        let mut timestamp_dirs: Vec<String> = Vec::new();
        let mut branch_dirs: Vec<String> = Vec::new();
        for folder in self.host_folders.of(machine) {
            if folder.repo.is_some() {
                timestamp_dirs.push(folder.path.clone());
            }
            branch_dirs.push(folder.path.clone());
        }
        if branch_dirs.is_empty() {
            return;
        }
        let Ok(runner) = self.bound_host_runner(machine) else {
            return;
        };
        if self.host_sidebar_scanning.contains(machine) {
            if queue_if_busy {
                self.host_sidebar_pending.insert(machine.to_owned());
            }
            return;
        }
        self.host_sidebar_scanning.insert(machine.to_owned());
        let scan_gen = {
            let entry = self.host_sidebar_gen.entry(machine.to_owned()).or_insert(0);
            *entry += 1;
            *entry
        };
        let machine_owned = machine.to_owned();
        cx.spawn(async move |this, cx| {
            let infos = cx
                .background_executor()
                .spawn(async move {
                    let mut infos = collect_host_machine_timestamps(&runner, &timestamp_dirs);
                    infos.extend(collect_host_machine_pushed_branches(&runner, &branch_dirs));
                    infos
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.host_sidebar_scanning.remove(&machine_owned);
                let applied =
                    this.host_sidebar_applied_gen.get(&machine_owned).copied().unwrap_or(0);
                if scan_gen >= applied {
                    this.host_sidebar_applied_gen.insert(machine_owned.clone(), scan_gen);
                    this.apply_sidebar_info_updates(infos);
                    this.let_go_of_others_prs(cx);
                    cx.notify();
                }
                if this.host_sidebar_pending.remove(&machine_owned) {
                    this.refresh_host_sidebar_info_inner(&machine_owned, false, cx);
                }
            });
        })
        .detach();
    }

    /// Re-read branch, diff and timestamp info for every worktree off the main thread.
    /// Read the Gardener's cap and survivors for repositories that have
    /// Gardener worktrees, off the main thread.
    pub(super) fn refresh_gardening(&mut self, cx: &mut Context<Self>) {
        let repos: Vec<String> = self
            .repos
            .iter()
            .filter(|repo| {
                self.worktrees.get(&repo.id).is_some_and(|list| {
                    list.iter().any(|w| tempest_core::arch::gardener::is_gardener_worktree(&w.path))
                })
            })
            .map(|repo| repo.path.clone())
            .collect();
        if repos.is_empty() {
            if !self.gardening.is_empty() {
                self.gardening.clear();
                cx.notify();
            }
            return;
        }
        cx.spawn(async move |this, cx| {
            let found: HashMap<String, GardeningInfo> = cx
                .background_executor()
                .spawn(async move {
                    repos
                        .into_iter()
                        .map(|repo| (repo.clone(), GardeningInfo::read(&repo)))
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.gardening != found {
                    this.gardening = found;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_sidebar_info(&mut self, cx: &mut Context<Self>) {
        self.refresh_gardening(cx);
        self.refresh_all_host_sidebar_infos(true, cx);
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let scan_gen = self.next_sidebar_info_gen();
        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let infos = cx
                .background_executor()
                .spawn(async move {
                    let targets = manager.lock().sidebar_targets();
                    read_sidebar_targets(&tools, targets)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.apply_sidebar_infos(scan_gen, infos);
                this.let_go_of_others_prs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn worktree_order(&self) -> WorktreeOrder {
        self.config.worktree_order.unwrap_or_default()
    }

    pub(super) fn manual_worktree_order(&self, group_key: &str) -> &[String] {
        self.session.as_ref().map_or(&[], |session| session.worktree_order(group_key))
    }

    pub(super) fn ordered_worktree_items_for<'a, T>(
        &self,
        group_key: &str,
        items: &'a [T],
        path_of: impl Fn(&T) -> &str,
    ) -> Vec<&'a T> {
        tempest_core::worktree::ordered_worktree_items(
            items,
            self.worktree_order(),
            self.manual_worktree_order(group_key),
            path_of,
            |path| {
                self.sidebar_info
                    .get(path)
                    .map_or((None, None), |info| (info.created_at_ms, info.last_modified_at_ms))
            },
        )
    }

    #[cfg(test)]
    pub(super) fn ordered_worktrees_for<'a>(
        &self,
        repo_path: &str,
        worktrees: &'a [Worktree],
    ) -> Vec<&'a Worktree> {
        self.ordered_worktree_items_for(repo_path, worktrees, |w| w.path.as_str())
    }

    /// All worktree paths (local and/or linked SSH host worktrees) belonging to
    /// `group_key`, which is either a local repository path or an unlinked SSH
    /// host repository path (`ssh://<machine><path>`).
    fn worktree_paths_for_group(&self, group_key: &str) -> Option<Vec<String>> {
        if let Some(repo) = self.repos.iter().find(|r| r.path == group_key) {
            let mut paths: Vec<String> = self
                .worktrees
                .get(&repo.id)
                .map(|list| {
                    list.iter()
                        .filter(|w| w.repo_path == repo.path)
                        .map(|w| w.path.clone())
                        .collect()
                })
                .unwrap_or_default();
            for linked in self.host_folders.repos_linked_to(&repo.path) {
                for folder in self.host_folders.worktrees_of(linked) {
                    paths.push(folder.worktree_path());
                }
            }
            paths.extend(
                self.cloud_worktrees.of_repo(&repo.path).map(|session| session.worktree_path()),
            );
            return Some(paths);
        }
        let host_repo = self.host_folders.repos.iter().find(|r| {
            r.local_repo.is_none()
                && tempest_core::hosts::host_path(&r.machine, &r.path).as_deref() == Some(group_key)
        })?;
        Some(
            self.host_folders
                .worktrees_of(host_repo)
                .into_iter()
                .map(|folder| folder.worktree_path())
                .collect(),
        )
    }

    /// Reorder a dragged worktree (local or SSH host) inside its repository
    /// group when manual ordering is active.
    pub(super) fn reorder_worktree(
        &mut self,
        group_key: &str,
        dragged_path: &str,
        target_path: &str,
        place_after: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.worktree_order() != WorktreeOrder::Manual {
            return false;
        }
        // Re-check live visibility against the shared session so a hide/unhide
        // from another window mid-drag cannot drop across the visible/hidden boundary.
        if self.is_worktree_hidden(dragged_path) != self.is_worktree_hidden(target_path) {
            return false;
        }
        let Some(member_paths) = self.worktree_paths_for_group(group_key) else {
            return false;
        };
        if !member_paths.iter().any(|p| p == dragged_path)
            || !member_paths.iter().any(|p| p == target_path)
        {
            return false;
        }
        let current_order: Vec<String> = tempest_core::worktree::ordered_worktree_items(
            &member_paths,
            WorktreeOrder::Manual,
            self.manual_worktree_order(group_key),
            |p| p.as_str(),
            |_| (None, None),
        )
        .into_iter()
        .cloned()
        .collect();
        let Some(next) = tempest_core::worktree::reorder_worktree_paths(
            &current_order,
            dragged_path,
            target_path,
            place_after,
        ) else {
            return false;
        };
        if let Some(session) = &mut self.session {
            session.set_worktree_order(group_key, next);
        }
        self.schedule_save(cx);
        cx.notify();
        true
    }

    pub(super) fn toggle_repo(&mut self, repo_id: &str, cx: &mut Context<Self>) {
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

    pub(super) fn record_omlx_session(
        &mut self,
        kind: &str,
        session_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.omlx_sessions.record(kind, session_id) {
            if self.omlx_sessions_loaded {
                self.save_omlx_sessions(cx);
            } else {
                self.omlx_sessions_dirty = true;
            }
        }
    }

    pub(super) fn is_omlx_session(&self, kind: PaneTabKind, session_id: &str) -> bool {
        let kind_str = match kind {
            PaneTabKind::Claude => "claude",
            PaneTabKind::Codex => "codex",
            PaneTabKind::Pi => "pi",
            PaneTabKind::Vibe => "vibe",
            _ => return false,
        };
        self.omlx_sessions.contains(kind_str, session_id)
    }

    pub(super) fn save_omlx_sessions(&mut self, cx: &mut Context<Self>) {
        self.omlx_sessions_saves = self.omlx_sessions_saves.wrapping_add(1);
        let generation = self.omlx_sessions_saves;
        let written = self.omlx_sessions_written.clone();
        let store = self.omlx_sessions.clone();
        let paths = self.paths.clone();
        cx.background_executor()
            .spawn(async move {
                let mut guard = written.lock();
                if generation <= *guard {
                    return;
                }
                if let Err(err) = store.save(&paths) {
                    eprintln!("tempest: could not save omlx-sessions.json: {err}");
                    return;
                }
                *guard = generation;
            })
            .detach();
    }

    pub(super) fn refresh_omlx_availability(&mut self, cx: &mut Context<Self>) {
        self.omlx_probe_gen = self.omlx_probe_gen.wrapping_add(1);
        let probe_gen = self.omlx_probe_gen;
        let configured = self.config.omlx_path.clone();
        let expected_path = configured.clone();
        cx.spawn(async move |this, cx| {
            let available = cx
                .background_executor()
                .spawn(async move {
                    PathResolver::default().resolve_omlx(configured.as_deref()).is_ok()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.omlx_probe_gen != probe_gen || this.config.omlx_path != expected_path {
                    return;
                }
                if this.omlx_available != available {
                    this.omlx_available = available;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn expand_repo(&mut self, repo_id: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.repos.iter_mut().find(|repo| repo.id == repo_id) else {
            return;
        };
        if repo.is_expanded {
            return;
        }
        repo.is_expanded = true;
        if let Some(session) = &mut self.session {
            session.set_repo_collapsed(repo_id, false);
        }
        self.schedule_save(cx);
        cx.notify();
    }
}

impl Drop for AppCore {
    fn drop(&mut self) {
        self.kill_port_forwards_on_drop();
    }
}
