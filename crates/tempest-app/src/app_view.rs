//! The main window: a sidebar of repositories and worktrees beside the
//! selected worktree's panes.
//!
//! This view owns the UI's copy of the repository and worktree lists, the
//! pane tree of every worktree opened so far, and every terminal. The
//! [`WorktreeManager`] is only touched from background tasks. Terminals
//! live in a map for as long as their tab exists, so switching tabs or
//! worktrees never restarts one; a terminal that is not rendered costs
//! parsing only.

mod agent_forwards;
mod agents;
mod architecture;
mod browser;
mod change_review;
mod chrome;
mod claude_cloud;
mod cloud_worktrees;
mod computer;
pub(crate) mod core;
mod core_install;
mod cutover;
mod dialogs;
pub(crate) mod diff_comments;
pub(crate) use core::{AppCore, WindowInit, window_options_for_saved};
pub(crate) use dialogs::about_key_bindings;
mod fan_out;
mod files;
mod find;
mod history;
mod host_folder_picker;
mod host_repos;
mod hosts;
#[cfg(test)]
mod language_tests;
mod layout;
mod linear;
mod linear_auto;
mod move_to_host;
#[cfg(test)]
mod multi_window_tests;
mod phone;
mod port_forwards;
mod pr;
mod pr_auto_review;
mod pr_monitor;
mod pr_triage;
mod pr_watch;
mod ptrack;
mod run;
mod scheduled_work;
mod session_manager;
mod settings;
mod status;
#[cfg(test)]
pub(crate) mod test_support;
mod ticket_hosts;
mod updates;
mod vcs;
mod worktree_links;
mod worktree_manager;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use tempest_core::agents::terminal_context_env;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputEvent;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, CursorStyle, DisplayId, DragMoveEvent,
    Entity, FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent,
    MouseUpEvent, PathPromptOptions, Pixels, Point, Render, SharedString, Task, Window,
    WindowBounds, WindowOptions, anchored, canvas, deferred, div, point, prelude::*, px, relative,
    size,
};
use tempest_core::commands::{CHORD_TIMEOUT_MS, KeyOutcome};
use tempest_core::config::{
    IssueTracker, PathResolver, Paths, PerTracker, RepoSettings, WorktreeOrder,
};
use tempest_core::pane::{EditorType, Pane, PaneNode, PaneTab, default_worktree_tab};
use tempest_core::scrollback_store::{ScrollbackRecord, ScrollbackStore};
use tempest_core::session_state::{SessionStateStore, WindowFrameState};
use tempest_core::types::PaneTabKind;
use tempest_core::worktree::{SourceRepo, Worktree, WorktreeManager};
use tempest_hc::HcTerminal;
use tempest_term::hosted::{self, OpenSpec, PreLaunchLock, SessionHost};
use tempest_term::osc::ProgressState;
use tempest_term::{SpawnOptions, TermSize, Terminal};

use crate::editor_view::{EditorView, EditorViewEvent, FormatSettings};
use crate::lsp::LspContext;
use crate::palette::{Palette, PaletteAction, WorktreeChoice, WorktreePr};
use crate::terminal_view::{TerminalView, TerminalViewEvent};
use crate::theme;

const SIDEBAR_REFRESH: Duration = Duration::from_secs(15);
const SAVE_DELAY: Duration = Duration::from_millis(500);
const SCROLLBACK_SAVE_INTERVAL: Duration = Duration::from_secs(30);
/// How many lines of each terminal are kept for the next launch.
const SCROLLBACK_LINES: usize = 200;

/// Commands that act on what PR Review covers, and so put it away first.
const COVERED_COMMANDS: &[&str] = &[
    "vcs-view",
    "vcs.add-comment",
    "vcs.comments-tray",
    "vcs.send-comments",
    "vcs.stage-hunk",
    "vcs.unstage-hunk",
    "vcs.discard-hunk",
    "vcs.restore-discarded",
    "vcs.stage-lines",
    "vcs.unstage-lines",
    "vcs.discard-lines",
    "vcs.next-hunk",
    "vcs.prev-hunk",
    "worktree-manager",
    "fan-out.compare",
    "session-manager",
    "scheduled-work",
    "claude-cloud",
    "change-review.open",
    "architecture.open",
    "pr-triage",
    "help.keymap",
    "history",
    "new-browser",
    "open-repo-in-browser",
    "view-pr-in-browser",
    "session-panel.toggle",
    "run-script",
    "run-pane.toggle",
    "new-claude",
    "new-claude-omlx",
    "new-pi",
    "new-pi-omlx",
    "new-codex",
    "new-codex-omlx",
    "new-antigravity",
    "new-vibe",
    "new-vibe-omlx",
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
    "palette.worktrees",
    "run-script",
    "palette.recent-files",
    "open-settings",
    "console-log",
    "review-stats.export",
    "run-pane.toggle",
    "find-in-files",
    "replace-in-files",
    "vcs-view",
    "vcs.refresh",
    "vcs.add-comment",
    "vcs.comments-tray",
    "vcs.send-comments",
    "vcs.stage-hunk",
    "vcs.unstage-hunk",
    "vcs.discard-hunk",
    "vcs.restore-discarded",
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
    "claude-cloud",
    "change-review.open",
    "architecture.open",
    "pr-triage",
    "change-review.run",
    "change-review.show-last",
    "open-with-neovim",
    "open-with-monaco",
    "attention.next",
    "notifications.toggle-silence",
    "pr-auto-review.toggle",
    "ticket-pickup.toggle",
    "new-claude",
    "new-claude-omlx",
    "new-pi",
    "new-pi-omlx",
    "new-codex",
    "new-codex-omlx",
    "new-antigravity",
    "new-vibe",
    "new-vibe-omlx",
    "new-shell",
    "close-tab",
    "tab.move-to-new-window",
    "window.new",
    "window.close",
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
    "editor.git-annotate",
    "sidebar.workspaces",
    "sidebar.attention",
    "sidebar.files",
    "toggle-sidebar",
    "add-repo",
    "clone-repo",
    "create-repo",
    "add-host",
    "host.forward-port",
    "worktree.move-to-host",
    "install-herdr-core",
    "check-for-updates",
    "about",
    "dashboard-view",
    "pr-triage",
    "terminal-view",
    "open-plan",
    "open-user-claude-settings",
    "open-workspace-claude-settings",
];

fn is_available(command_id: &str) -> bool {
    AVAILABLE_COMMANDS.contains(&command_id)
}

/// The normalized chord for a key press, in the registry's spelling.
/// The chord a key press stands for in the keymap, where `cmd` is the
/// command key: ⌘ on macOS; Ctrl or Super elsewhere, unless the press is a
/// control character that `yield_ctrl` keeps for a terminal program or Vim.
fn chord_from_event(event: &KeyDownEvent, yield_ctrl: bool) -> Option<String> {
    let keystroke = &event.keystroke;
    let modifiers = keystroke.modifiers;
    let ctrl_is_command = !cfg!(target_os = "macos")
        && modifiers.control
        && !(yield_ctrl && tempest_ui::keys::is_control_character(keystroke));
    chord_with(event, modifiers.platform || ctrl_is_command, modifiers.control && !ctrl_is_command)
}

/// The chord a key press makes taken literally, Ctrl as Ctrl: off macOS,
/// tried when the press as a command chord is bound to nothing, so that
/// bindings written with `ctrl` (Signature Help's `ctrl+shift+space`)
/// still work there.
fn literal_chord_from_event(event: &KeyDownEvent) -> Option<String> {
    let modifiers = event.keystroke.modifiers;
    (!cfg!(target_os = "macos") && modifiers.control)
        .then(|| chord_with(event, modifiers.platform, true))
        .flatten()
}

fn chord_with(event: &KeyDownEvent, cmd: bool, ctrl: bool) -> Option<String> {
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
    tempest_core::keystroke::chord(&key.to_lowercase(), cmd, ctrl, modifiers.alt, modifiers.shift)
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
pub(crate) struct Loaded {
    manager: WorktreeManager,
    pub(crate) session: SessionStateStore,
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
    cloud_worktrees: tempest_core::cloud_worktrees::CloudWorktrees,
    moved_worktrees: tempest_core::move_to_host::MovedWorktreesStore,
    issue_links: worktree_links::IssueLinksOnDisk,
    launches_on_record: linear_auto::LaunchesOnRecord,
    pr_checkouts: worktree_links::PrCheckoutsOnDisk,
    diff_comments: tempest_core::diff_comments::DiffCommentStore,
    diff_comments_warning: Option<String>,
    review_sessions: tempest_core::pr::review_sessions::ReviewSessions,
    omlx_sessions: tempest_core::agents::OmlxSessionStore,
    /// Sessions an earlier Tempest's daemon still keeps.
    previous: Vec<tempest_core::previous_sessions::PreviousDaemon>,
    /// herdr-core is not on this machine.
    core_missing: bool,
    /// Recorded multi-agent fan-out runs.
    fan_out_runs: Vec<tempest_core::fan_out::FanOutRun>,
    /// This build has what computer use needs.
    computer_included: bool,
}

/// On first run of a development build, start from a copy of the installed
/// Tempest's settings and repository list, never touching the originals.
const PENDING_INSTALLED_OMLX_KEY_MARKER: &str = ".pending-installed-omlx-key-migration";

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
        let src = installed.join(file);
        let dst = paths.root().join(file);
        if file == "config.json" {
            // Migrate any legacy plaintext `changeReviewLocalOmlx.apiKey` from
            // the installed profile into Keychain before copying the scrubbed
            // config into the development profile so the dev profile can
            // authenticate immediately without duplicating plaintext (F10/F15).
            // If Keychain is locked on first launch, write a secret-free marker
            // recording only the seeded endpoint so a later dev launch retries
            // migration ONLY for this seeded profile & endpoint, never for
            // independent dev profiles or after deliberate Keychain deletion (F6/F8).
            if src.is_file() {
                let installed_cfg = tempest_core::config::AppConfig::load_from(&src);
                if let Some(legacy_key) =
                    installed_cfg.legacy_change_review_local_omlx_api_key.as_deref()
                {
                    let migrated = tempest_core::secrets::MacKeychain::from_env()
                        .and_then(|keychain| {
                            tempest_core::secrets::migrate_legacy_omlx_api_key(
                                &keychain,
                                Some(legacy_key),
                            )
                        })
                        .is_ok();
                    if !migrated && !installed_cfg.change_review_local_omlx_endpoint_invalid() {
                        let marker = paths.root().join(PENDING_INSTALLED_OMLX_KEY_MARKER);
                        let _ = tempest_core::config::write_atomic(
                            &marker,
                            installed_cfg.change_review_local_omlx_endpoint().as_bytes(),
                        );
                    }
                }
            }
            let _ = tempest_core::config::copy_config_scrubbed(&src, &dst);
        } else {
            let _ = std::fs::copy(src, dst);
        }
    }
}

/// Retry migrating a legacy plaintext `changeReviewLocalOmlx.apiKey` from the
/// installed Tempest profile into Keychain ONLY when a first-launch dev seed
/// wrote `marker_path` AND both the live dev config on disk and the installed
/// config still point at the seeded endpoint.
///
/// Transient read/parse failures on the marker, dev config, or installed config
/// leave the marker intact so a future launch can still complete migration
/// instead of silently cancelling it after falling back to defaults.
fn retry_pending_installed_omlx_key_migration(
    dev_config_path: &std::path::Path,
    marker_path: &std::path::Path,
    installed_cfg_path: &std::path::Path,
    store: &dyn tempest_core::secrets::SecretStore,
) {
    // Only open a genuine regular file so a FIFO, socket, or symlink at the
    // marker path can never block development startup.
    if !std::fs::symlink_metadata(marker_path).is_ok_and(|m| m.file_type().is_file()) {
        return;
    }
    let seeded_endpoint = match std::fs::read_to_string(marker_path) {
        Ok(raw) => {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                let _ = std::fs::remove_file(marker_path);
                return;
            }
            trimmed
        }
        Err(_) => return,
    };
    let dev_cfg = match tempest_core::config::AppConfig::try_load_from(dev_config_path) {
        Ok(cfg) => cfg,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(marker_path);
            return;
        }
        Err(_) => return,
    };
    let dev_still_matches = !dev_cfg.change_review_local_omlx_endpoint_invalid()
        && dev_cfg.change_review_local_omlx_endpoint() == seeded_endpoint;
    if !dev_still_matches {
        let _ = std::fs::remove_file(marker_path);
        return;
    }
    let installed_cfg = match tempest_core::config::AppConfig::try_load_from(installed_cfg_path) {
        Ok(cfg) => cfg,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(marker_path);
            return;
        }
        Err(_) => return,
    };
    let installed_matches = !installed_cfg.change_review_local_omlx_endpoint_invalid()
        && installed_cfg.change_review_local_omlx_endpoint() == seeded_endpoint;
    if !installed_matches {
        let _ = std::fs::remove_file(marker_path);
        return;
    }
    if let Some(installed_key) = installed_cfg.legacy_change_review_local_omlx_api_key.as_deref() {
        if tempest_core::secrets::migrate_legacy_omlx_api_key(store, Some(installed_key)).is_ok() {
            let _ = std::fs::remove_file(marker_path);
        }
    } else {
        let _ = std::fs::remove_file(marker_path);
    }
}

pub(crate) fn load(paths: Paths, live: bool) -> Loaded {
    if live {
        seed_from_installed_tempest(&paths);
    }
    let mut session = SessionStateStore::new(&paths);
    session.load();
    let load_paths = paths.clone();
    let mut manager =
        WorktreeManager::load(paths, PathResolver::default(), &|id| session.is_repo_collapsed(id));
    // Migrate any legacy plaintext `changeReviewLocalOmlx.apiKey` into Keychain
    // on live startup using a single-pass compare-and-swap (CAS) so Keychain I/O
    // never holds `config.json.lock` across a blocking unlock prompt (F10), a
    // concurrently replaced key on disk is never cleared unmigrated (F1/F7), and
    // an already-scrubbed disk config still clears the manager's copy (F3).
    if live && let Ok(keychain) = tempest_core::secrets::MacKeychain::from_env() {
        if manager.config().legacy_change_review_local_omlx_api_key.is_some()
            && load_paths.config_file().is_file()
        {
            let snapshot = tempest_core::config::AppConfig::load(&load_paths);
            if let Some(candidate_key) = snapshot.legacy_change_review_local_omlx_api_key {
                if let Ok(wrote_new_entry) = tempest_core::secrets::migrate_legacy_omlx_api_key(
                    &keychain,
                    Some(&candidate_key),
                ) {
                    let cas =
                        tempest_core::config::AppConfig::update_locked(&load_paths, |fresh| {
                            if fresh.legacy_change_review_local_omlx_api_key.as_deref()
                                == Some(candidate_key.as_str())
                            {
                                fresh.clear_legacy_change_review_local_omlx_api_key();
                                Ok::<_, std::io::Error>((true, true))
                            } else {
                                Ok::<_, std::io::Error>((false, false))
                            }
                        });
                    match cas {
                        Ok((_, true)) => manager.clear_legacy_change_review_local_omlx_api_key(),
                        Ok((fresh, false))
                            if fresh.legacy_change_review_local_omlx_api_key.is_none() =>
                        {
                            manager.clear_legacy_change_review_local_omlx_api_key();
                        }
                        Ok((fresh, false))
                            if wrote_new_entry
                                && fresh.legacy_change_review_local_omlx_api_key.is_some() =>
                        {
                            // Roll back our stale write ONLY if Keychain still
                            // holds `candidate_key` so a subsequent launch
                            // migrates the replacement key on disk (F3/F7).
                            tempest_core::secrets::rollback_legacy_omlx_api_key(
                                &keychain,
                                &candidate_key,
                            );
                        }
                        _ => {}
                    }
                }
            } else {
                manager.clear_legacy_change_review_local_omlx_api_key();
            }
        }
        // F9/F12 & F6/F8: retry migrating the installed profile's legacy key
        // ONLY when a first-launch dev seed actually failed to migrate (marker
        // present) AND the dev profile still points at the seeded endpoint.
        // Delete the marker once migration succeeds, the installed key is gone,
        // or the dev endpoint changed so deliberate deletions and independent
        // dev profiles are never affected.
        let marker_path = load_paths.root().join(PENDING_INSTALLED_OMLX_KEY_MARKER);
        if !tempest_core::config::is_release()
            && std::env::var_os(tempest_core::config::CONFIG_DIR_ENV).is_none()
        {
            let installed_cfg_path =
                tempest_core::config::home_dir().join(".config/tempest/config.json");
            retry_pending_installed_omlx_key_migration(
                &load_paths.config_file(),
                &marker_path,
                &installed_cfg_path,
                &keychain,
            );
        }
    }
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
    let host_folders = tempest_core::hosts::HostFolders::load_to_keep(&load_paths);
    let cloud_worktrees = tempest_core::cloud_worktrees::CloudWorktrees::load(&load_paths);
    let moved_worktrees = tempest_core::move_to_host::MovedWorktreesStore::load(&load_paths);
    let fan_out_runs = tempest_core::fan_out::FanOutStore::load(&load_paths).runs;
    let issue_links = worktree_links::IssueLinksOnDisk::read(&load_paths);
    let launches_on_record = linear_auto::LaunchesOnRecord::read(&load_paths);
    let pr_checkouts = worktree_links::PrCheckoutsOnDisk::read(&load_paths);
    let (diff_comments, diff_comments_warning) =
        tempest_core::diff_comments::DiffCommentStore::load_checked(
            tempest_core::diff_comments::DiffCommentStore::file(&load_paths),
        );
    let review_sessions = tempest_core::pr::review_sessions::ReviewSessions::load(
        &tempest_core::pr::review_sessions::ReviewSessions::file(&load_paths),
    );
    let omlx_sessions = tempest_core::agents::OmlxSessionStore::load(&load_paths);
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
        computer_included: live && tempest_computer::is_included(),
    }
}

/// Connect to herdr-core, which hosts terminals so they outlive the app.
/// `None` (terminals then live in this process and end with it) when `hc`
/// is not installed, cannot be reached, or `TEMPEST_NO_DAEMON=1`. Tests never
/// get one here: it would be the user's own.
fn connect_session_host() -> Option<SessionHost> {
    if cfg!(test) || std::env::var("TEMPEST_NO_DAEMON").is_ok_and(|value| value == "1") {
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
/// Whether a hosted terminal runs a script of a Run pane (on another
/// machine): it is never a pane's tab.
fn is_run_terminal(terminal: &HcTerminal) -> bool {
    terminal.labels.get(tempest_hc::labels::KIND).map(String::as_str) == Some(run::RUN_KIND)
}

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
    /// Process-wide shared state (`AppCore`) observed by every Tempest window.
    pub(super) core: Entity<AppCore>,
    /// Stable identifier for this window, persisted in `session-state.json`.
    pub(super) window_id: String,
    /// GPUI handle for this window, used for cross-window routing and singleton
    /// overlays (such as Settings).
    pub(super) window_handle: AnyWindowHandle,
    /// True when this window holds popped-out tabs in its `WindowRecord.detached_tree`
    /// rather than owning `core.trees[selected]`.
    pub(super) detached: bool,
    /// Set once a detached window's close confirmation has been approved.
    closing_confirmed: bool,
    focus: FocusHandle,
    /// The Worktree or Session Manager, shown in place of the worktree's
    /// panes while open.
    managing: Option<worktree_manager::Managing>,
    /// Compare Agent Runs overlay view, shown in place of the worktree's panes while open.
    fan_out_view: Option<Entity<crate::fan_out_view::FanOutView>>,
    /// Monotonic counter incremented on every Keep start, run switch, or Compare
    /// close in this window so stale queued Keep completions never fire across run switches.
    keep_generation: u64,
    /// Scheduled Work, shown in place of the worktree's panes while open.
    scheduled_work: Option<Entity<crate::scheduled_work_view::ScheduledWorkView>>,
    /// Claude Cloud & Managed Agents view, shown in place of the worktree's panes while open.
    claude_cloud: Option<Entity<tempest_panels::claude_cloud_view::ClaudeCloudView>>,
    /// Change Reviews view, shown in place of the worktree's panes while open.
    change_reviews: Option<Entity<crate::change_review_view::ChangeReviewView>>,
    /// Architecture view, shown in place of the worktree's panes while open.
    architecture: Option<Entity<crate::architecture_view::ArchitectureView>>,
    selected: Option<String>,
    /// The pane with keyboard focus, by worktree path.
    focused_panes: HashMap<String, String>,
    /// Bumped on every chord start, so a stale timeout does nothing.
    chord_generation: u64,
    palette: Option<Palette>,
    sidebar_visible: bool,
    /// The pane shown alone, by worktree path.
    maximized_panes: HashMap<String, String>,
    divider_drag: Option<DividerDrag>,
    /// Candidate tab drag recorded on left mouse-down; promoted while GPUI has an active drag.
    tab_drag_candidate: Option<DraggedTab>,
    tab_drag_active: bool,
    dialog: Option<dialogs::DialogState>,
    about: Option<dialogs::AboutModal>,
    context_menu: Option<dialogs::ContextMenu>,
    cloud_menu: Option<cloud_worktrees::CloudMenu>,
    host_menu: Option<hosts::HostMenu>,
    /// The menu shown by right-clicking a repository, and where.
    repo_menu: Option<(gpui_kit::Point<Pixels>, SourceRepo)>,
    /// The menu shown by right-clicking a tab, and where.
    tab_menu: Option<TabMenu>,
    /// A message to show until dismissed, such as a failed prepare script.
    notice: core::NoticeSlot,
    /// Move keyboard focus to the current tab on the next render.
    refocus: bool,
    /// Terminal tab `(worktree, tab_id)` awaiting delayed creation (e.g. host
    /// connecting or probing helpers) so it takes focus once ready, provided
    /// the user has not moved focus away from the app's fallback handle.
    pending_terminal_focus: Option<(String, String)>,
    /// Find in Files, when it is open.
    find: Option<find::FindPanel>,
    find_searches: find::FindSearches,
    /// The worktrees showing their VCS view in place of their panes.
    vcs_mode: HashSet<String>,
    git_views: HashMap<String, Entity<crate::vcs_view::GitView>>,
    jj_views: HashMap<String, Entity<crate::jj_view::JjView>>,
    /// The PR Review view, made the first time it is shown.
    pr_review: Option<Entity<crate::pr_review_view::PrReviewView>>,
    /// Whether PR Review covers the window: everything right of the
    /// activity bar, sidebar, toolbar, Session panel and Run pane included.
    pr_review_open: bool,
    /// Whether PR Review was showing at the last paint.
    pr_review_shown: bool,
    /// The PR Triage view, made the first time it is shown.
    pr_triage: Option<Entity<crate::pr_triage_view::PrTriageView>>,
    /// Whether PR Triage covers the window.
    pr_triage_open: bool,
    /// Whether PR Triage was showing at the last paint.
    pr_triage_shown: bool,
    /// The Session panel, once it has been shown, and whether it is showing.
    session_panel: Option<Entity<crate::session_panel::SessionPanel>>,
    session_panel_visible: bool,
    /// Where the pointer was when the Run pane's top edge was last moved.
    run_pane_drag: Option<Pixels>,
    /// How wide the sidebar and the session panel are, and the edge of
    /// one of them being dragged with where the pointer last was.
    sidebar_width: f32,
    session_panel_width: f32,
    edge_drag: Option<(Edge, Pixels)>,
    /// The file tree's place for the keys, and the entry they are on (a
    /// full path).
    tree_focus: FocusHandle,
    tree_cursor: Option<String>,
    /// Ignored files are shown in the tree like any other, not dimmed.
    show_ignored: bool,
    /// The repositories whose hidden worktrees are being shown.
    hidden_shown: std::collections::HashSet<String>,
    /// Worktrees whose multi-PR indicator is expanded in the left sidebar.
    expanded_pr_worktrees: HashSet<String>,
    /// The settings are showing in this window (singleton across process).
    settings_open: bool,
    /// Which page and search query Settings shows.
    settings_state: Option<Entity<gpui_kit::component::setting::SettingsState>>,
    /// Where a new environment variable for an agent is typed.
    env_inputs: Option<settings::EnvInputs>,
    /// Where a personal Linear API key is pasted (Settings → Linear).
    linear_key_input: Option<Entity<gpui_kit::component::input::InputState>>,
    /// Optional custom Claude MCP server name (Settings → Linear).
    linear_claude_server_input: Option<Entity<gpui_kit::component::input::InputState>>,
    /// Global additional instructions for automatic ticket pickup (Settings →
    /// Linear, Settings → ptrack).
    pickup_instructions_inputs:
        PerTracker<Option<Entity<gpui_kit::component::input::TextareaState>>>,
    /// Where a ptrack server and its API key are typed (Settings → ptrack).
    ptrack_inputs: Option<ptrack::PtrackInputs>,
    /// Where an Anthropic Managed Agents API key is pasted (Settings → Claude Cloud).
    claude_cloud_key_input: Option<Entity<gpui_kit::component::input::InputState>>,
    /// Where each agent's extra arguments are typed.
    argument_inputs: Option<settings::ArgumentInputs>,
    pr_auto_review_inputs: Option<pr_auto_review::PrAutoReviewSettingsInputs>,
    /// The command whose shortcut the next key press sets.
    recording_key: Option<&'static str>,
    /// The agent tab the panel was last about, by worktree.
    session_panel_tabs: HashMap<String, String>,
    /// A pull request PR Review is to show the changes of when it next comes up.
    pending_review: Option<(String, String, u64)>,
    pending_review_summary: Option<(String, String, u64)>,
    /// What the sidebar shows.
    sidebar_mode: SidebarMode,
    /// The menu open on a file or folder, if any.
    file_menu: Option<files::FileMenu>,
    /// A terminal whose tab was asked to come forward, on the next render.
    focus_request: Option<String>,
    /// Width of each split as last painted, to turn drag distances into ratios.
    split_widths: Rc<RefCell<HashMap<String, Pixels>>>,
    /// How wide each pane's tab bar was when last drawn, by pane id, so its
    /// tabs can be made narrow enough to fit it.
    tab_bar_widths: Rc<RefCell<HashMap<String, Pixels>>>,
    _tasks: Vec<Task<()>>,
}

struct TabMenu {
    position: Point<Pixels>,
    pane_id: String,
    tab_id: String,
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
    /// The app on a given data directory, with its own [`AppCore`]. When not
    /// `live` it keeps to itself, for tests: no session daemon, no copy of an
    /// installed Tempest's settings, no usage lookups and no first-run dialog.
    #[cfg(test)]
    pub(crate) fn with_paths(
        paths: Paths,
        live: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let core = cx.new(|cx| AppCore::new(paths, live, cx));
        Self::with_core(core, WindowInit::initial(), window, cx)
    }

    /// Create a Tempest window backed by an existing shared [`AppCore`].
    pub(crate) fn with_core(
        core: Entity<AppCore>,
        init: WindowInit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let window_handle = window.window_handle();
        let window_id = init.id.clone();

        // Repaint whenever shared process-wide state changes.
        cx.observe(&core, |this, _, cx| {
            this.sync_move_dialog_wait(cx);
            this.sync_pr_review_monitor_context(cx);
            this.sync_worktree_palette(cx);
            cx.notify();
        })
        .detach();

        // Activation updates attention visibility (with fresh overlay-aware
        // visible terminals) and active-window routing.
        cx.observe_window_activation(window, |this, window, cx| {
            this.release_hidden_terminals(window.is_window_active(), cx);
            cx.notify();
        })
        .detach();

        // Track window frame and display UUID for session persistence and
        // cross-window tab drag hit-testing.
        cx.observe_window_bounds(window, |this, window, cx| {
            let frame = core::frame_from_window_bounds(window.window_bounds());
            let display_uuid =
                window.display(cx).and_then(|d| d.uuid().ok()).map(|u| u.to_string());
            let id = this.window_id.clone();
            this.core.update(cx, |core, cx| {
                core.update_window_frame(&id, frame, display_uuid, cx);
            });
        })
        .detach();

        // Closing the last window quits as today; closing one of several closes
        // only this window (asking first only if a detached window holds dirty
        // editors or busy terminals that would be stopped).
        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.handle_window_should_close(window, cx)).unwrap_or(true)
        });

        // Unregister when the window's view is released (idempotent if already
        // unregistered by `handle_window_should_close` / `request_close_window`).
        cx.on_release(|this, cx| {
            let window_id = this.window_id.clone();
            let handle = this.window_handle;
            this.core.update(cx, |core, cx| {
                if core.settings_window == Some(handle) {
                    core.settings_window = None;
                }
                core.unregister_window(&window_id, cx);
            });
        })
        .detach();

        let (default_sw, default_spw, default_spv, core_loaded) = {
            let c = core.read(cx);
            (
                c.default_sidebar_width,
                c.default_session_panel_width,
                c.default_session_panel_visible,
                c.loaded,
            )
        };
        let sidebar_visible = init.sidebar_visible.unwrap_or(!init.detached);
        let sidebar_width = init.sidebar_width.unwrap_or(default_sw);
        let session_panel_visible = init.session_panel_visible.unwrap_or(default_spv);
        let session_panel_width = init.session_panel_width.unwrap_or(default_spw);

        let frame = core::frame_from_window_bounds(window.window_bounds());
        let display_uuid = window.display(cx).and_then(|d| d.uuid().ok()).map(|u| u.to_string());
        let record = core::WindowRecord {
            id: window_id.clone(),
            handle: window_handle,
            view: cx.entity().downgrade(),
            worktree: init.worktree.clone(),
            detached: init.detached,
            detached_tree: init.detached_tree.clone(),
            frame: Some(frame),
            display_uuid,
            sidebar_visible,
            sidebar_width,
            session_panel_visible,
            session_panel_width,
            extra: init.extra,
            is_active: window.is_window_active(),
            visible_terminals: Vec::new(),
            focused_pane: None,
            fan_out_view_open: false,
            last_active_seq: 0,
        };
        core.update(cx, |core, cx| {
            if let Some(wt) = &init.worktree
                && !init.detached
                && core_loaded
            {
                core.ensure_worktree_tree(wt, cx);
            }
            core.register_window(record, cx);
        });

        let selected = init.worktree;
        let refocus = selected.is_some();
        let pending_tab_focus = init.pending_tab_focus;
        let mut focused_panes = HashMap::new();
        if let (Some(wt), Some((pane_id, tab_id, line))) = (&selected, pending_tab_focus) {
            focused_panes.insert(wt.clone(), pane_id.clone());
            let editor = core.read(cx).editors.get(&tab_id).cloned();
            if let (Some(line), Some(editor)) = (line, editor) {
                editor.update(cx, |ed, cx| {
                    ed.rebind_window(window, cx);
                    ed.go_to_line(line, window, cx);
                });
            }
        }

        Self {
            core,
            window_id,
            window_handle,
            detached: init.detached,
            closing_confirmed: false,
            focus,
            managing: None,
            fan_out_view: None,
            keep_generation: 0,
            scheduled_work: None,
            claude_cloud: None,
            change_reviews: None,
            architecture: None,
            selected,
            focused_panes,
            chord_generation: 0,
            palette: None,
            sidebar_visible,
            maximized_panes: HashMap::new(),
            divider_drag: None,
            tab_drag_candidate: None,
            tab_drag_active: false,
            dialog: None,
            about: None,
            context_menu: None,
            cloud_menu: None,
            host_menu: None,
            repo_menu: None,
            tab_menu: None,
            notice: core::NoticeSlot::default(),
            refocus,
            pending_terminal_focus: None,
            find: None,
            find_searches: Default::default(),
            vcs_mode: HashSet::new(),
            git_views: HashMap::new(),
            jj_views: HashMap::new(),
            pr_review: None,
            pr_review_open: false,
            pr_review_shown: false,
            pr_triage: None,
            pr_triage_open: false,
            pr_triage_shown: false,
            session_panel: None,
            session_panel_visible,
            run_pane_drag: None,
            sidebar_width,
            session_panel_width,
            edge_drag: None,
            tree_focus: cx.focus_handle(),
            tree_cursor: None,
            show_ignored: false,
            hidden_shown: Default::default(),
            expanded_pr_worktrees: HashSet::new(),
            settings_open: false,
            settings_state: None,
            env_inputs: None,
            linear_key_input: None,
            linear_claude_server_input: None,
            pickup_instructions_inputs: PerTracker::default(),
            ptrack_inputs: None,
            claude_cloud_key_input: None,
            argument_inputs: None,
            pr_auto_review_inputs: None,
            recording_key: None,
            session_panel_tabs: HashMap::new(),
            pending_review: None,
            pending_review_summary: None,
            sidebar_mode: SidebarMode::Worktrees,
            file_menu: None,
            focus_request: None,
            split_widths: Rc::default(),
            tab_bar_widths: Rc::default(),
            _tasks: Vec::new(),
        }
    }

    pub(super) fn apply_loaded_defaults(&mut self, cx: &mut Context<Self>) {
        let (sw, spw, spv) = {
            let core = self.core.read(cx);
            (
                core.default_sidebar_width,
                core.default_session_panel_width,
                core.default_session_panel_visible,
            )
        };
        self.sidebar_width = sw;
        self.session_panel_width = spw;
        self.session_panel_visible = spv;
        self.sync_window_record(cx);
        cx.notify();
    }

    pub(super) fn apply_restored_window_spec(
        &mut self,
        spec: WindowInit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_id = self.window_id.clone();
        self.window_id = spec.id.clone();
        if let Some(vis) = spec.sidebar_visible {
            self.sidebar_visible = vis;
        }
        if let Some(w) = spec.sidebar_width {
            self.sidebar_width = w;
        }
        if let Some(vis) = spec.session_panel_visible {
            self.session_panel_visible = vis;
        }
        if let Some(w) = spec.session_panel_width {
            self.session_panel_width = w;
        }
        self.detached = spec.detached;
        let new_id = self.window_id.clone();
        self.core.update(cx, |core, _| {
            if let Some(record) = core.window_by_id_mut(&old_id) {
                record.id = new_id;
                record.detached = spec.detached;
                record.detached_tree = spec.detached_tree.clone();
                record.sidebar_visible = self.sidebar_visible;
                record.sidebar_width = self.sidebar_width;
                record.session_panel_visible = self.session_panel_visible;
                record.session_panel_width = self.session_panel_width;
                record.extra = spec.extra;
            }
            if let (Some(wt), Some(tree)) = (spec.worktree.as_ref(), spec.detached_tree.as_ref()) {
                for term_id in tree
                    .all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter().filter_map(|t| t.terminal_id.as_ref()))
                {
                    core.tab_terminals.insert((wt.clone(), term_id.clone()));
                }
            }
        });
        if spec.detached {
            self.selected = spec.worktree;
            self.sync_window_record(cx);
            self.focus_current_tab(window, cx);
            cx.notify();
        } else if let Some(path) = spec.worktree {
            self.select_worktree(&path, window, cx);
        } else {
            self.sync_window_record(cx);
            cx.notify();
        }
    }

    pub(super) fn sync_all_vcs_comments(&self, cx: &mut Context<Self>) {
        for worktree in
            self.git_views.keys().chain(self.jj_views.keys()).cloned().collect::<Vec<_>>()
        {
            self.sync_vcs_comments(&worktree, cx);
        }
    }

    pub(super) fn rebind_host_after_reconnect(
        &mut self,
        client: tempest_hc::HcClient,
        cx: &mut Context<Self>,
    ) {
        self.refocus = true;
        let git_views: Vec<_> = self.git_views.values().cloned().collect();
        for view in git_views {
            view.update(cx, |view, cx| view.rebind_host(client.clone(), cx));
        }
        cx.notify();
    }

    pub(super) fn sync_window_record(&self, cx: &mut Context<Self>) {
        let id = self.window_id.clone();
        let selected = self.selected.clone();
        let focused_pane = selected.as_deref().and_then(|p| self.focused_panes.get(p).cloned());
        let sidebar_visible = self.sidebar_visible;
        let sidebar_width = self.sidebar_width;
        let session_panel_visible = self.session_panel_visible;
        let session_panel_width = self.session_panel_width;
        let fan_out_view_open = self.fan_out_view.is_some();
        self.core.update(cx, |core, cx| {
            if let Some(w) = core.window_by_id_mut(&id) {
                w.worktree = selected;
                w.focused_pane = focused_pane;
                w.fan_out_view_open = fan_out_view_open;
            }
            core.update_window_ui_state(
                &id,
                sidebar_visible,
                sidebar_width,
                session_panel_visible,
                session_panel_width,
                cx,
            );
        });
    }

    /// Handle a window close button press or `window.close` command.
    /// Closing the last window quits; closing one of several closes only it.
    fn handle_window_should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing_confirmed {
            let id = self.window_id.clone();
            self.core.update(cx, |core, cx| core.unregister_window(&id, cx));
            return true;
        }
        let window_count = self.core.read(cx).window_count();
        if window_count <= 1 {
            self.request_quit(window, cx);
            return false;
        }
        if !self.detached {
            let id = self.window_id.clone();
            self.core.update(cx, |core, cx| core.unregister_window(&id, cx));
            return true;
        }
        // Detached window: closing it closes its tabs, so ask first if any tab
        // has unsaved editor changes or a running terminal that closing would stop.
        let Some(tree) =
            self.core.read(cx).window_tree_cloned(&self.window_id).map(|(_, _, tree)| tree)
        else {
            let id = self.window_id.clone();
            self.core.update(cx, |core, cx| core.unregister_window(&id, cx));
            return true;
        };
        let (dirty_editors, busy_terminals) = {
            let core = self.core.read(cx);
            let mut dirty = 0usize;
            let mut busy = 0usize;
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if core.editors.get(&tab.id).is_some_and(|e| e.read(cx).is_dirty()) {
                        dirty += 1;
                    }
                    if let Some(term_id) = &tab.terminal_id
                        && let Some(wt) = &self.selected
                    {
                        let running = if core.host.is_some() {
                            core.hosted.contains_key(term_id)
                        } else {
                            core.terminals
                                .get(&(wt.clone(), term_id.clone()))
                                .is_some_and(|tv| tv.read(cx).exit_code().is_none())
                        };
                        if running {
                            busy += 1;
                        }
                    }
                }
            }
            (dirty, busy)
        };
        if dirty_editors == 0 && busy_terminals == 0 {
            let id = self.window_id.clone();
            self.core.update(cx, |core, cx| core.unregister_window(&id, cx));
            return true;
        }
        let mut reasons = Vec::new();
        if dirty_editors > 0 {
            reasons.push(format!(
                "{dirty_editors} editor{} with unsaved changes",
                if dirty_editors == 1 { "" } else { "s" }
            ));
        }
        if busy_terminals > 0 {
            reasons.push(format!(
                "{busy_terminals} running terminal{}",
                if busy_terminals == 1 { "" } else { "s" }
            ));
        }
        let detail = format!("This window has {}.", reasons.join(" and "));
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            "Close this window?",
            Some(&detail),
            &["Close Window", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update_in(cx, |this, window, cx| {
                    // If other windows closed while the confirmation sheet was open,
                    // this is now the last window: route through application quit so
                    // Tempest does not stay alive with zero windows.
                    if this.core.read(cx).window_count() <= 1 {
                        this.request_quit(window, cx);
                        return;
                    }
                    this.closing_confirmed = true;
                    let id = this.window_id.clone();
                    this.core.update(cx, |core, cx| core.unregister_window(&id, cx));
                    window.remove_window();
                });
            }
        })
        .detach();
        false
    }

    pub(super) fn restore_pending_windows_or_select(
        &mut self,
        fallback: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let planned = self.core.update(cx, |core, _| {
            let saved = core.pending_windows_restore.take()?;
            let known: Vec<String> = core
                .worktrees
                .values()
                .flatten()
                .map(|w| w.path.clone())
                .chain(core.host_worktree_paths())
                .collect();
            Some(core.plan_windows_restore(&saved, &known))
        });
        if let Some((first_spec, rest_specs)) = planned {
            if let Some(spec) = first_spec {
                self.apply_restored_window_spec(spec, window, cx);
            } else if let Some(path) = fallback {
                self.select_worktree(&path, window, cx);
            }
            for (init, saved_state) in rest_specs {
                let opts = core::window_options_for_saved(
                    saved_state.frame.as_ref(),
                    saved_state.display_uuid.as_deref(),
                    cx,
                );
                let fallback_state = saved_state.clone();
                let core_entity = self.core.clone();
                cx.defer(move |cx| {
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
                });
            }
        } else if let Some(path) = fallback {
            self.select_worktree(&path, window, cx);
        }
        self.core.update(cx, |core, cx| {
            if let Some(pending) = core.pending_notification_terminal.take() {
                core.focus_terminal_from_notification(pending, cx);
            }
        });
    }

    fn request_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.handle_window_should_close(window, cx) {
            window.remove_window();
        }
    }

    pub(super) fn run_startup_smoke_aids(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Development aid: type into the focused terminal a moment after
        // startup. `\n` in TEMPEST_DEBUG_TYPE presses return.
        if let Ok(text) = std::env::var("TEMPEST_DEBUG_TYPE") {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(1500)).await;
                let _ = this.update(cx, |this, cx| {
                    let selected = this.selected.clone();
                    let terminal = selected
                        .zip(
                            this.current_pane(cx)
                                .and_then(|pane| pane.selected_tab())
                                .and_then(|tab| tab.terminal_id.clone()),
                        )
                        .and_then(|key| this.core.read(cx).terminals.get(&key).cloned())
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
                        if let Some(repo_id) =
                            self.core.read(cx).repos.first().map(|repo| repo.id.clone())
                        {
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
                    let browsers: Vec<_> = this.core.read(cx).browsers.values().cloned().collect();
                    for view in browsers {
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
                let browser = this.update(cx, |this, cx| {
                    let tab = this.current_pane(cx)?.selected_tab()?;
                    this.core.read(cx).browsers.get(&tab.id).cloned()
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
                        let tab = this.current_pane(cx)?.selected_tab()?.clone();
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

    // --- Session persistence delegators ---

    fn save_tree(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.save_tree(worktree_path, cx));
    }

    pub(super) fn ensure_worktree_tree(&mut self, path: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.ensure_worktree_tree(path, cx));
    }

    #[cfg(test)]
    pub(super) fn refresh_worktrees(&mut self, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.refresh_worktrees(cx));
    }

    // --- Worktrees and panes ---

    fn select_worktree(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        // One-owner rule: if another primary window already owns `path`, bring
        // that window forward instead of duplicating the worktree here.
        let existing_owner = self
            .core
            .read(cx)
            .primary_window_for(path)
            .filter(|w| w.id != self.window_id)
            .map(|w| w.handle);
        if let Some(handle) = existing_owner {
            let _ = handle.update(cx, |_, other_window, _| other_window.activate_window());
            return;
        }
        // If this was a detached window, ensure the original worktree's primary
        // tree is hydrated FIRST while `detached_tree` is still intact in
        // `core.windows` (so `ensure_worktree_tree`'s `drop_closed_terminals`
        // never drops detached tabs), then take and merge the detached tabs.
        if self.detached {
            let win_id = self.window_id.clone();
            self.core.update(cx, |core, cx| {
                let orig_wt = core.window_by_id(&win_id).and_then(|w| w.worktree.clone());
                if let Some(orig_wt) = orig_wt {
                    core.ensure_worktree_tree(&orig_wt, cx);
                    let dtree = core.window_by_id_mut(&win_id).and_then(|w| {
                        w.detached = false;
                        w.detached_tree.take()
                    });
                    if let Some(dtree) = dtree
                        && let Some(primary) = core.trees.get(&orig_wt).cloned()
                    {
                        let merged = merge_detached_tabs(primary, dtree);
                        core.trees.insert(orig_wt.clone(), merged);
                        core.save_tree(&orig_wt, cx);
                    }
                } else if let Some(w) = core.window_by_id_mut(&win_id) {
                    w.detached = false;
                    w.detached_tree = None;
                }
            });
            self.detached = false;
        }
        // Going to a worktree is going to see it, not an overlay view.
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        self.file_menu = None;
        self.tab_menu = None;
        self.ensure_worktree_tree(path, cx);
        self.selected = Some(path.to_owned());
        let win_id = self.window_id.clone();
        self.core.update(cx, |core, cx| {
            if let Some(w) = core.window_by_id_mut(&win_id) {
                w.worktree = Some(path.to_owned());
                w.detached = false;
                w.detached_tree = None;
            }
            if let Some(session) = &mut core.session {
                session.set_selected_worktree_path(path);
            }
            core.sync_session_windows(cx);
            core.schedule_save(cx);
        });
        self.save_layout(cx);
        // Close Find/Replace on worktree switches so old worktree targets can
        // never be replaced under the newly selected worktree.
        self.close_find_panel();
        if self.sidebar_mode == SidebarMode::Files {
            self.show_files(cx);
        }
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    pub(super) fn current_tree<'a>(&'a self, cx: &'a App) -> Option<(&'a str, &'a PaneNode)> {
        let path = self.selected.as_deref()?;
        let core = self.core.read(cx);
        if self.detached {
            let tree = core.window_by_id(&self.window_id)?.detached_tree.as_ref()?;
            Some((path, tree))
        } else {
            Some((path, core.trees.get(path)?))
        }
    }

    pub(super) fn active_tree<'a>(&'a self, cx: &'a App) -> Option<&'a PaneNode> {
        self.current_tree(cx).map(|(_, tree)| tree)
    }

    /// The focused pane of the selected worktree, or its first pane.
    pub(super) fn current_pane<'a>(&'a self, cx: &'a App) -> Option<&'a Pane> {
        let (path, tree) = self.current_tree(cx)?;
        self.focused_panes
            .get(path)
            .and_then(|id| tree.find_pane(id))
            .or_else(|| tree.all_panes().into_iter().next())
    }

    /// Replace the active tree of this window (primary or detached) and persist it.
    fn set_tree(&mut self, tree: PaneNode, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let win_id = self.window_id.clone();
        let detached = self.detached;
        self.core.update(cx, |core, cx| {
            if detached {
                if let Some(w) = core.window_by_id_mut(&win_id) {
                    w.detached_tree = Some(tree);
                }
                core.drop_closed_terminals(cx);
                core.sync_session_windows(cx);
            } else {
                core.trees.insert(path.clone(), tree);
                core.drop_closed_terminals(cx);
                core.save_tree(&path, cx);
            }
        });
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    /// Whether a full-window modal (Settings, a dialog, or About) currently
    /// covers the workspace panes and Run pane.
    pub(super) fn has_blocking_overlay(&self) -> bool {
        self.settings_open || self.dialog.is_some() || self.about.is_some()
    }

    /// Report this window's visible terminals to [`AppCore`], which retains
    /// hosted terminals visible in ANY open window and marks attention seen
    /// only for the active (key) window.
    fn release_hidden_terminals(&mut self, window_active: bool, cx: &mut Context<Self>) {
        let visible_ids: Vec<String> = match self.current_tree(cx) {
            // PR Review, Worktree Manager, Compare Agent Runs and Scheduled
            // Work cover every pane, the Git view the worktree's.
            _ if self.pr_review_open
                || self.pr_triage_open
                || self.managing.is_some()
                || self.fan_out_view.is_some()
                || self.scheduled_work.is_some()
                || self.claude_cloud.is_some()
                || self.change_reviews.is_some()
                || self.architecture.is_some() =>
            {
                Vec::new()
            }
            Some((path, _)) if self.vcs_mode.contains(path) => Vec::new(),
            Some((path, tree)) => {
                let maximized = self.maximized_panes.get(path).and_then(|id| tree.find_pane(id));
                let panes = maximized.map(|pane| vec![pane]).unwrap_or_else(|| tree.all_panes());
                panes
                    .into_iter()
                    .filter_map(|pane| pane.selected_tab()?.terminal_id.clone())
                    // A cloud session in front is being looked at.
                    .chain(self.selected_cloud().map(str::to_owned))
                    .collect()
            }
            None => Vec::new(),
        };
        let mut visible = visible_ids;
        if let Some(run_terminal) = self.visible_run_terminal(cx) {
            visible.push(run_terminal);
        }
        visible.sort();
        visible.dedup();
        let id = self.window_id.clone();
        let focused_pane =
            self.selected.as_deref().and_then(|p| self.focused_panes.get(p).cloned());
        let fan_out_open = self.fan_out_view.is_some();
        self.core.update(cx, |core, cx| {
            core.set_window_focused_pane(&id, focused_pane);
            core.set_window_fan_out_open(&id, fan_out_open);
            core.update_window_visibility(&id, window_active, visible, cx);
        });
    }

    fn terminal_for(
        &mut self,
        tab: &PaneTab,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        self.core.update(cx, |core, cx| core.terminal_for(tab, worktree_path, cx))
    }

    fn focus_current_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Nor behind Settings, PR Review, Scheduled Work, or Claude Cloud, which have inputs of their own.
        if self.settings_open
            || self.palette.is_some()
            || self.pr_review_open
            || self.scheduled_work.is_some()
            || self.claude_cloud.is_some()
            || self.change_reviews.is_some()
            || self.architecture.is_some()
        {
            return;
        }
        if self.pr_triage_open {
            if let Some(view) = &self.pr_triage {
                view.focus_handle(cx).focus(window, cx);
            } else {
                self.focus.focus(window, cx);
            }
            return;
        }
        // Nothing behind a manager or Compare Agent Runs may take the keys.
        if self.managing.is_some() || self.fan_out_view.is_some() {
            self.focus.focus(window, cx);
            return;
        }
        let selected_tab = self.current_pane(cx).and_then(|pane| pane.selected_tab()).cloned();
        let editor =
            selected_tab.as_ref().and_then(|tab| self.core.read(cx).editors.get(&tab.id).cloned());
        if let Some(editor) = editor {
            self.pending_terminal_focus = None;
            editor.update(cx, |editor, cx| editor.focus(window, cx));
            return;
        }
        // A browser's page, or its address field while it has no page.
        // Rebind onto `window` first so a moved tab reparents its WKWebView
        // before taking focus.
        let browser =
            selected_tab.as_ref().and_then(|tab| self.core.read(cx).browsers.get(&tab.id).cloned());
        if let Some(browser) = browser {
            self.pending_terminal_focus = None;
            browser.update(cx, |browser, cx| {
                browser.rebind_window(window, cx);
                browser.focus(window, cx);
            });
            return;
        }
        let target = self.selected.clone().zip(selected_tab).map(|(path, tab)| {
            let view = self.terminal_for(&tab, &path, cx);
            (path, tab, view)
        });
        match target {
            Some((_, _, Some(view))) => {
                self.pending_terminal_focus = None;
                view.read(cx).focus_handle().focus(window, cx);
            }
            Some((path, tab, None)) if tab.needs_terminal() => {
                self.pending_terminal_focus = Some((path, tab.id));
                self.focus.focus(window, cx);
            }
            _ => {
                self.pending_terminal_focus = None;
                self.focus.focus(window, cx);
            }
        }
    }

    /// Select `(pane_id, tab_id)` and clear any covering full-window view
    /// (PR Review, Git/jj VCS view, modals, or another maximized pane) so the
    /// tab is immediately visible on screen.
    pub(super) fn reveal_tab(
        &mut self,
        pane_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        if let Some(wt) = self.selected.clone() {
            self.vcs_mode.remove(&wt);
            if self.maximized_panes.get(&wt).is_some_and(|max| max != pane_id) {
                self.maximized_panes.remove(&wt);
            }
        }
        self.select_tab(pane_id, tab_id, window, cx);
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
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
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
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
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
        let has_pane =
            self.current_tree(cx).is_some_and(|(_, tree)| tree.find_pane(pane_id).is_some());
        if !has_pane {
            return;
        }
        // Unsaved changes are not thrown away without asking.
        let dirty_editor = self
            .core
            .read(cx)
            .editors
            .get(tab_id)
            .filter(|editor| editor.read(cx).is_dirty())
            .cloned();
        if let Some(editor) = dirty_editor {
            let name = editor.read(cx).file_name();
            let answer = window.prompt(
                gpui_kit::PromptLevel::Warning,
                &format!("Save changes to {name}?"),
                Some("Your changes will be lost if you do not save them."),
                &["Save", "Don't Save", "Cancel"],
                cx,
            );
            let (pane_id, tab_id) = (pane_id.to_owned(), tab_id.to_owned());
            let prompt_rev = editor.read(cx).dirty_revision();
            cx.spawn_in(window, async move |this, cx| {
                let close = match answer.await {
                    Ok(0) => {
                        let saved = match editor
                            .update_in(cx, |editor, window, cx| editor.save(window, cx))
                        {
                            Ok(saving) => saving.await,
                            Err(_) => false,
                        };
                        // Do not close if the user typed new unsaved edits while saving.
                        saved && !editor.read_with(cx, |ed, _| ed.is_dirty())
                    }
                    Ok(1) => {
                        // Honor "Don't Save" only if no newer unsaved edit arrived
                        // after the confirmation dialog opened.
                        editor.read_with(cx, |ed, _| ed.dirty_revision()) == prompt_rev
                    }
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
        let Some(tree) = self.current_tree(cx).map(|(_, t)| t.clone()) else {
            return;
        };
        // Revalidate that `(pane_id, tab_id)` still belongs to this window before
        // closing anything (e.g. if the tab moved to another window during an async save).
        let still_here =
            tree.find_pane(pane_id).is_some_and(|p| p.tabs.iter().any(|t| t.id == tab_id));
        if !still_here {
            return;
        }
        if self.detached {
            let total_tabs: usize = tree.all_panes().iter().map(|p| p.tabs.len()).sum();
            if total_tabs <= 1 {
                if self.core.read(cx).window_count() <= 1 {
                    self.request_quit(window, cx);
                    return;
                }
                self.closing_confirmed = true;
                let id = self.window_id.clone();
                self.core.update(cx, |core, cx| {
                    core.unregister_window(&id, cx);
                });
                window.remove_window();
                return;
            }
        }
        let tree = tree_without_tab(&tree, pane_id, tab_id);
        self.set_tree(tree, window, cx);
    }

    /// Pop `tab_id` out of this window into a new detached window.
    fn move_tab_to_new_window(
        &mut self,
        pane_id: &str,
        tab_id: &str,
        options: Option<WindowOptions>,
        cx: &mut Context<Self>,
    ) {
        let win_id = self.window_id.clone();
        let moved = self.core.update(cx, |core, cx| {
            core.move_tab_to_new_window(&win_id, pane_id, tab_id, options, cx)
        });
        if !moved {
            self.notice.set("Open another tab first to move a tab to its own window.".to_owned());
            cx.notify();
        } else {
            self.refocus = true;
            cx.notify();
        }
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
                } else if let Some(chord) = chord_from_event(event, false) {
                    self.recording_key = None;
                    self.set_keybinding(command, Some(Some(chord)), cx);
                }
                cx.stop_propagation();
                return;
            }
            // The settings take the keyboard; Escape puts them away.
            if event.keystroke.key == "escape" {
                self.close_settings(cx);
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
        if event.keystroke.key == "escape"
            && !event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.shift
            && let Some(view) = self.change_reviews.clone()
        {
            let closed_preview = view.update(cx, |view, cx| view.close_preview(cx));
            if !closed_preview {
                self.close_change_reviews(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if let Some(selected) = self.selected.clone()
            && self.vcs_mode.contains(&selected)
            && let Some(view) = self.git_views.get(&selected).cloned()
            && view.read(cx).is_restore_modal_open()
        {
            if event.keystroke.key == "escape"
                && !event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
                && !event.keystroke.modifiers.shift
            {
                view.update(cx, |view, cx| {
                    view.dismiss_restore_modal(cx);
                });
            }
            // Keep the Restore Discarded Changes overlay strictly modal so
            // global/Git shortcuts (such as Stage/Discard Hunk) never leak
            // through to the underlying diff view while it is open.
            cx.stop_propagation();
            return;
        }
        // Off macOS, Ctrl with a letter in a terminal, or in the editor
        // with Vim on, is a control character for the program or Vim;
        // and the terminal's Copy, Paste and Find are its own.
        let in_terminal = !cfg!(target_os = "macos")
            && window
                .context_stack()
                .iter()
                .any(|context| context.contains(crate::terminal_view::KEY_CONTEXT));
        if in_terminal && tempest_ui::keys::terminal_command(&event.keystroke).is_some() {
            return;
        }
        let editor = self.active_editor(window, cx);
        let in_editor = editor.is_some();
        let yield_ctrl = in_terminal
            || (!cfg!(target_os = "macos")
                && editor.is_some_and(|editor| editor.read(cx).vim_has_keyboard(window, cx)));
        let Some(chord) = chord_from_event(event, yield_ctrl) else {
            return;
        };
        let mut outcome = self.core.update(cx, |core, _| core.keymap.press_in(&chord, in_editor));
        if outcome == KeyOutcome::Unbound
            && let Some(literal) =
                literal_chord_from_event(event).filter(|literal| *literal != chord)
        {
            outcome = self.core.update(cx, |core, _| core.keymap.press_in(&literal, in_editor));
        }
        match outcome {
            KeyOutcome::Unbound => {}
            KeyOutcome::Aborted => cx.stop_propagation(),
            KeyOutcome::Pending => {
                cx.stop_propagation();
                self.chord_generation += 1;
                let generation = self.chord_generation;
                cx.spawn(async move |this, cx| {
                    let timeout = Duration::from_millis(CHORD_TIMEOUT_MS);
                    cx.background_executor().timer(timeout).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.chord_generation == generation {
                            this.core.update(cx, |core, _| core.keymap.clear_pending());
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
            || self.pr_review_open
            || self.pr_triage_open
            || self.managing.is_some()
            || self.fan_out_view.is_some()
            || self.scheduled_work.is_some()
            || self.claude_cloud.is_some()
            || self.change_reviews.is_some()
            || self.architecture.is_some()
        {
            return None;
        }
        if self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) {
            return None;
        }
        let core = self.core.read(cx);
        let pane_editor = self
            .current_pane(cx)
            .and_then(|pane| pane.selected_tab())
            .and_then(|tab| core.editors.get(&tab.id).cloned());
        if let Some(editor) =
            pane_editor.filter(|editor| editor.read(cx).is_text_focused(window, cx))
        {
            return Some(editor);
        }
        core.editors.values().find(|editor| editor.read(cx).is_text_focused(window, cx)).cloned()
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
            || self.pr_review_open
            || self.pr_triage_open
            || self.managing.is_some()
            || self.fan_out_view.is_some()
            || self.scheduled_work.is_some()
            || self.claude_cloud.is_some()
            || self.change_reviews.is_some()
            || self.architecture.is_some()
        {
            return None;
        }
        if let Some(editor) = self.active_editor(window, cx) {
            return Some(editor);
        }
        if self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) {
            return None;
        }
        let tab_id =
            self.current_pane(cx).and_then(|pane| pane.selected_tab()).map(|t| t.id.clone())?;
        self.core.read(cx).editors.get(&tab_id).cloned()
    }

    pub(crate) fn run_command(
        &mut self,
        command_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_review_override =
            matches!(command_id, "change-review.run" | "change-review.show-last")
                && self.change_reviews.as_ref().is_some_and(|view| {
                    view.read(cx)
                        .target_worktree_for_review()
                        .is_some_and(|wt| tempest_core::cloud_worktrees::is_local_path(&wt))
                });
        if !local_review_override
            && (self.refused_on_host(command_id, cx) || self.refused_on_cloud(command_id, cx))
        {
            return;
        }
        // What a command shows in the worktree's place, its sidebar or Run
        // pane would be hidden behind PR Review. ⌘5 with no worktree
        // shows nothing.
        let was_reviewing = self.pr_review_open
            && (command_id == "close-tab"
                || (COVERED_COMMANDS.contains(&command_id)
                    && !(command_id == "vcs-view" && self.selected.is_none())));
        if was_reviewing {
            self.set_pr_review_open(false, window, cx);
            // ⌘W puts PR Review away; it must not close a tab hidden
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
        if self.claude_cloud.is_some() {
            match command_id {
                "close-tab" => return self.close_claude_cloud(window, cx),
                "vcs.refresh" => {
                    if let Some(view) = self.claude_cloud.clone() {
                        view.update(cx, |view, cx| view.refresh(cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        if self.architecture.is_some() {
            match command_id {
                "close-tab" => return self.close_architecture(window, cx),
                "vcs.refresh" => {
                    if let Some(view) = self.architecture.clone() {
                        view.update(cx, |view, cx| view.reload(cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        if self.change_reviews.is_some() {
            match command_id {
                "close-tab" => return self.close_change_reviews(window, cx),
                "vcs.refresh" => {
                    if let Some(view) = self.change_reviews.clone() {
                        view.update(cx, |view, cx| view.refresh(cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        if self.pr_triage_open {
            match command_id {
                "close-tab" => {
                    self.set_pr_triage_open(false, window, cx);
                    return;
                }
                "vcs.refresh" => {
                    if let Some(view) = self.pr_triage.clone() {
                        view.update(cx, |view, cx| view.refresh(cx));
                    }
                    return;
                }
                _ => {}
            }
        }
        let was_triaging = self.pr_triage_open && !pr_triage::keeps_pr_triage(command_id);
        if was_triaging {
            self.set_pr_triage_open(false, window, cx);
        }
        // What a command shows in the worktree's place would be hidden
        // behind the Worktree or Session Manager, Compare Agent Runs, Scheduled Work, Claude Cloud, or Change Reviews.
        let was_managing = (!worktree_manager::keeps_worktree_manager(command_id)
            && self.managing.take().is_some())
            || (!fan_out::keeps_fan_out_view(command_id) && self.fan_out_view.take().is_some())
            || (!scheduled_work::keeps_scheduled_work(command_id)
                && self.scheduled_work.take().is_some())
            || (!claude_cloud::keeps_claude_cloud(command_id)
                && self.claude_cloud.take().is_some())
            || (!change_review::keeps_change_reviews(command_id)
                && self.change_reviews.take().is_some())
            || (!architecture::keeps_architecture(command_id)
                && self.architecture.take().is_some());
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
            // Kept for tempest2's id (and smoke runs): it shows PR
            // Review rather than toggling it.
            "pr-dashboard" => self.set_pr_review_open(true, window, cx),
            "view-pr-in-browser" => self.view_pr_in_browser(window, cx),
            // In a host folder there is no Session panel to push from, so
            // Create pushes to the pull request it has, if it has one.
            "pr.create" if self.selected_host().is_some() => {
                self.open_or_update_pr(false, window, cx)
            }
            "pr.create" => self.open_pr_dialog(false, window, cx),
            "pr.link" => self.open_link_pr(window, cx),
            "pr.review" => self.open_review_pr(window, cx),
            // Out of PR Review or the Worktree Manager into a panel it was
            // hiding: that is the panel asked for, so it stays.
            "session-panel.toggle"
                if (was_managing || was_reviewing || was_triaging)
                    && self.session_panel_visible =>
            {
                cx.notify()
            }
            "session-panel.toggle" => {
                self.session_panel_visible = !self.session_panel_visible;
                self.sync_window_record(cx);
                self.save_layout(cx);
                cx.notify();
            }
            "palette.files" => self.open_file_palette(None, window, cx),
            "palette.worktrees" => self.open_worktree_palette(window, cx),
            "run-script" => self.open_script_palette(window, cx),
            // For smoke runs: the settings of the first repository.
            "debug.repo-settings" => {
                if let Some(repo) = self.core.read(cx).repos.first().cloned() {
                    self.open_repo_settings(repo, window, cx);
                }
            }
            "debug.manage-scripts" => {
                if let Some(repo) = self.core.read(cx).repos.first().cloned() {
                    self.open_manage_scripts(repo, window, cx);
                }
            }
            "palette.recent-files" => self.open_recent_palette(window, cx),
            "open-settings" => {
                if self.settings_open {
                    self.close_settings(cx);
                } else {
                    // Settings stays a single window across the process: if open
                    // in another window, bring that window forward instead.
                    let existing = self
                        .core
                        .read(cx)
                        .settings_window
                        .filter(|handle| *handle != self.window_handle);
                    if let Some(handle) = existing {
                        let activated = handle.update(cx, |_, other_win, _| {
                            other_win.activate_window();
                        });
                        if activated.is_ok() {
                            return;
                        }
                    }
                    self.settings_open = true;
                    let handle = self.window_handle;
                    self.core.update(cx, |core, _| {
                        core.settings_window = Some(handle);
                    });
                    if self.env_inputs.is_none() {
                        let page_ix = std::env::var("TEMPEST_SETTINGS_PAGE")
                            .ok()
                            .and_then(|wanted| settings::page_index_for(&wanted))
                            .filter(|ix| {
                                *ix != settings::COMPUTER_USE_PAGE
                                    || self.core.read(cx).computer.available
                            })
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
                        let config = self.core.read(cx).config.clone();
                        self.argument_inputs =
                            Some(settings::ArgumentInputs::new(&config, window, cx));
                        self.env_inputs = Some(settings::EnvInputs::new(window, cx));
                        self.linear_key_input = Some(linear::key_input(window, cx));
                        self.linear_claude_server_input =
                            Some(linear::claude_server_input(window, cx));
                        for tracker in IssueTracker::ALL {
                            self.pickup_instructions_inputs[tracker] =
                                Some(linear::instructions_input(tracker, &config, window, cx));
                        }
                        self.ptrack_inputs = Some(ptrack::PtrackInputs::new(window, cx));
                        self.claude_cloud_key_input = Some(claude_cloud::api_key_input(window, cx));
                        self.pr_auto_review_inputs =
                            Some(settings::new_pr_auto_review_inputs(window, cx));
                    } else {
                        self.show_pickup_instructions(window, cx);
                        let (ep, invalid) = {
                            let cfg = &self.core.read(cx).config;
                            (
                                cfg.change_review_local_omlx
                                    .as_ref()
                                    .and_then(|c| c.endpoint.clone())
                                    .unwrap_or_default(),
                                cfg.change_review_local_omlx_endpoint_invalid,
                            )
                        };
                        if !invalid {
                            self.refresh_local_omlx_endpoint_input(None, &ep, window, cx);
                        }
                    }
                    // Each time Settings opens: the sign-in or CLI settings may
                    // have changed (the command line, a Keychain unlocked since).
                    self.load_linear_connection_for_settings(window, cx);
                    self.load_ptrack_connection(window, cx);
                    self.sync_change_review_backend_from_disk(window, cx);
                    self.core.update(cx, |core, cx| {
                        core.load_claude_cloud_status(cx);
                    });
                    cx.notify();
                }
            }
            "run-pane.toggle"
                if (was_managing || was_reviewing || was_triaging)
                    && self
                        .selected
                        .as_ref()
                        .is_some_and(|path| self.core.read(cx).run_pane_visible(path)) =>
            {
                cx.notify()
            }
            "run-pane.toggle" => self.toggle_run_pane(cx),
            "console-log" => self.core.update(cx, |core, cx| core.open_console_log_window(cx)),
            "find-in-files" => self.toggle_find(window, cx),
            "replace-in-files" => self.toggle_replace(window, cx),
            "vcs-view" if self.selected.is_none() => {}
            // Out of PR Review or the Worktree Manager into a VCS view
            // it was hiding: that is the view asked for, so it stays.
            "vcs-view"
                if (was_managing || was_reviewing || was_triaging)
                    && self.selected.as_ref().is_some_and(|path| self.vcs_mode.contains(path)) =>
            {
                cx.notify()
            }
            "vcs-view" => self.toggle_vcs_view(window, cx),
            "vcs.refresh" => self.refresh_vcs_view(cx),
            "vcs.add-comment" => self.command_add_diff_comment(window, cx),
            "vcs.comments-tray" => self.command_toggle_comments_tray(window, cx),
            "vcs.send-comments" => self.command_send_diff_comments(window, cx),
            "vcs.restore-discarded" => self.command_vcs_restore_discarded(window, cx),
            "vcs.stage-hunk" | "vcs.unstage-hunk" | "vcs.discard-hunk" | "vcs.stage-lines"
            | "vcs.unstage-lines" | "vcs.discard-lines" | "vcs.next-hunk" | "vcs.prev-hunk" => {
                self.command_vcs_hunk(command_id, window, cx)
            }
            "worktree-manager" => self.toggle_worktree_manager(window, cx),
            "fan-out.start" => self.open_fan_out_dialog(None, window, cx),
            "fan-out.compare" => self.toggle_fan_out_view(window, cx),
            "change-review.open" => self.toggle_change_reviews(window, cx),
            "architecture.open" => self.toggle_architecture(window, cx),
            "change-review.run" => self.review_changes(window, cx),
            "change-review.show-last" => self.show_last_change_review(window, cx),
            "review-stats.export" => self.export_review_stats(cx),
            "session-manager" => self.toggle_session_manager(window, cx),
            "scheduled-work" => self.toggle_scheduled_work(window, cx),
            "claude-cloud" => self.toggle_claude_cloud(window, cx),
            "open-with-neovim" => self.open_file_palette(Some(EditorType::Neovim), window, cx),
            "open-with-monaco" => self.open_file_palette(Some(EditorType::BuiltIn), window, cx),
            "attention.next" => self.go_to_next_waiting(window, cx),
            "notifications.toggle-silence" => {
                self.core.update(cx, |core, cx| core.toggle_silence(cx));
            }
            "pr-auto-review.toggle" => {
                self.toggle_pr_auto_review_global(window, cx);
            }
            "ticket-pickup.toggle" => {
                let enable = self.core.read(cx).auto_pickup_disabled();
                self.set_auto_pickup_enabled(enable, cx);
            }
            "new-shell" => {
                if let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) {
                    let tab = default_worktree_tab(Some(PaneTabKind::Shell));
                    self.add_tab(&pane_id, tab, window, cx);
                }
            }
            "new-claude" | "new-pi" | "new-codex" | "new-antigravity" | "new-vibe" => {
                let kind = match command_id {
                    "new-pi" => PaneTabKind::Pi,
                    "new-codex" => PaneTabKind::Codex,
                    "new-antigravity" => PaneTabKind::Antigravity,
                    "new-vibe" => PaneTabKind::Vibe,
                    _ => PaneTabKind::Claude,
                };
                if let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) {
                    let tab = default_worktree_tab(Some(kind));
                    self.add_tab(&pane_id, tab, window, cx);
                }
            }
            "new-claude-omlx" | "new-pi-omlx" | "new-codex-omlx" | "new-vibe-omlx" => {
                let kind = match command_id {
                    "new-pi-omlx" => PaneTabKind::Pi,
                    "new-codex-omlx" => PaneTabKind::Codex,
                    "new-vibe-omlx" => PaneTabKind::Vibe,
                    _ => PaneTabKind::Claude,
                };
                self.open_tab_of_kind_with_omlx(kind, false, true, false, window, cx);
            }
            "close-tab" => self.close_current_tab(window, cx),
            "tab.move-to-new-window" => {
                if let Some((pane_id, tab_id)) = self
                    .current_pane(cx)
                    .and_then(|pane| Some((pane.id.clone(), pane.selected_tab_id.clone()?)))
                {
                    self.move_tab_to_new_window(&pane_id, &tab_id, None, cx);
                }
            }
            "window.new" => {
                self.core.update(cx, |core, cx| {
                    let next = core.next_free_worktree();
                    core.open_new_window(WindowInit::blank(next), None, cx);
                });
            }
            "window.close" => self.request_close_window(window, cx),
            "split-pane" => self.split_pane(window, cx),
            "focus-next" | "focus-right" => self.focus_adjacent_pane(1, window, cx),
            "focus-prev" | "focus-left" => self.focus_adjacent_pane(-1, window, cx),
            "toggle-maximize" => self.toggle_maximize(window, cx),
            "reset-ratios" => {
                if let Some((_, tree)) = self.current_tree(cx) {
                    let tree = tree.resetting_ratios();
                    self.set_tree(tree, window, cx);
                }
            }
            "editor.find-references"
            | "editor.rename"
            | "editor.go-to-symbol"
            | "editor.signature-help"
            | "editor.format-document"
            | "editor.format-selection"
            | "editor.git-annotate" => {
                if let Some(editor) = self.target_editor(window, cx) {
                    editor.update(cx, |editor, cx| {
                        editor.run_command(command_id, window, cx);
                    });
                }
            }
            "sidebar.workspaces" => {
                self.set_pr_review_open(false, window, cx);
                self.sidebar_visible = true;
                self.sidebar_mode = SidebarMode::Worktrees;
                cx.notify();
            }
            "sidebar.attention" => {
                // The same command again goes back to the worktrees.
                let showing = self.sidebar_visible
                    && self.sidebar_mode == SidebarMode::Attention
                    && !self.pr_review_open
                    && !was_triaging
                    && !was_managing;
                self.set_pr_review_open(false, window, cx);
                self.set_pr_triage_open(false, window, cx);
                self.sidebar_mode =
                    if showing { SidebarMode::Worktrees } else { SidebarMode::Attention };
                self.sidebar_visible = true;
                cx.notify();
            }
            "sidebar.files" => {
                self.set_pr_review_open(false, window, cx);
                self.set_pr_triage_open(false, window, cx);
                self.sidebar_mode = SidebarMode::Files;
                self.sidebar_visible = true;
                self.show_files(cx);
            }
            "toggle-sidebar" if (was_managing || was_triaging) && self.sidebar_visible => {
                cx.notify()
            }
            "toggle-sidebar" => {
                self.sidebar_visible = !self.sidebar_visible;
                self.sync_window_record(cx);
                cx.notify();
            }
            "add-repo" => self.add_repo(cx),
            "clone-repo" => self.open_clone_repo(window, cx),
            "create-repo" => self.open_create_repo(window, cx),
            "add-host" => self.open_add_host(window, cx),
            "host.forward-port" => self.open_forward_host_port_dialog(window, cx),
            "worktree.move-to-host" => self.open_move_selected_worktree_to_host(window, cx),
            "install-herdr-core" => self.ask_core_install(window, cx),
            "check-for-updates" => self.check_for_updates_now(window, cx),
            "about" => self.open_about(window, cx),
            "dashboard-view" => {
                let open = !self.pr_review_open;
                self.set_pr_review_open(open, window, cx)
            }
            "pr-triage" => self.toggle_pr_triage(window, cx),
            // Back from PR Review, PR Triage, or the Git or jj view to the worktree's tabs.
            "terminal-view" => {
                self.set_pr_review_open(false, window, cx);
                self.set_pr_triage_open(false, window, cx);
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
        self.attach_palette(palette, window, cx);
    }

    fn toggle_worktree_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.as_ref().is_some_and(|palette| palette.worktrees.is_some()) {
            self.palette = None;
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        self.open_worktree_palette(window, cx);
    }

    fn open_worktree_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let worktrees = self.collect_listed_worktrees(cx);
        self.palette = None;
        let palette = Palette::new_worktrees(worktrees, window, cx);
        self.attach_palette(palette, window, cx);
    }

    /// Keep an already-open Worktree Search palette in sync when shared sidebar
    /// state (worktrees, branches, PRs, issues, hosts) updates in the background.
    fn sync_worktree_palette(&mut self, cx: &mut Context<Self>) {
        if !self.palette.as_ref().is_some_and(|palette| palette.worktrees.is_some()) {
            return;
        }
        let fresh = self.collect_listed_worktrees(cx);
        if let Some(palette) = &mut self.palette {
            palette.set_worktrees(fresh, cx);
        }
    }

    fn attach_palette(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) {
        cx.subscribe_in(&palette.input, window, |this, _, event: &InputEvent, window, cx| {
            match event {
                InputEvent::Change => {
                    if let Some(palette) = &mut this.palette {
                        palette.selected = 0;
                        palette.scroll.scroll_to_item(0);
                        palette.refresh_worktree_matches(cx);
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

    fn local_worktree_choice(
        core: &core::AppCore,
        repo: &SourceRepo,
        repo_display_name: &str,
        worktree: &Worktree,
        hidden: bool,
        selected: Option<&str>,
    ) -> WorktreeChoice {
        // Treat an existing `sidebar_info` entry as authoritative so a detached
        // HEAD (`bookmark_name == None`) never falls back to a stale discovered head.
        let branch = match core.sidebar_info.get(&worktree.path) {
            Some(info) => info.bookmark_name.clone(),
            None => {
                core.discovered_branch_heads.get(&worktree.path).and_then(|branch| branch.clone())
            }
        };
        let prs = core
            .sidebar_open_prs(&worktree.path)
            .into_iter()
            .map(|pr| WorktreePr { number: pr.number, is_draft: pr.is_draft })
            .collect();
        let linked_issue = core.issue_links.get(&worktree.path);
        let activity = core
            .worktree_activity(&worktree.path)
            .filter(|activity| *activity != tempest_core::attention::Activity::Idle);
        WorktreeChoice {
            path: worktree.path.clone(),
            label: worktree.label().to_owned(),
            name: worktree.name.clone(),
            repo_id: Some(repo.id.clone()),
            repo_name: repo_display_name.to_owned(),
            branch,
            host_path: None,
            prs,
            issue_label: linked_issue.map(tempest_core::issue::LinkedIssue::label),
            issue_number: linked_issue.map(|issue| issue.number),
            host_machine: None,
            hidden,
            is_current: selected == Some(worktree.path.as_str()),
            activity,
        }
    }

    fn host_worktree_choice(
        core: &core::AppCore,
        repo_id: Option<String>,
        repo_name: &str,
        folder: &tempest_core::hosts::HostFolder,
        hidden: bool,
        selected: Option<&str>,
    ) -> WorktreeChoice {
        let wt_path = folder.worktree_path();
        // Repo worktrees have authoritative `folder.branch`; plain folders
        // keep `branch: None` so fall back to any branch discovered by PR scans.
        let branch = if folder.repo.is_some() {
            folder.branch.clone()
        } else {
            folder.branch.clone().or_else(|| {
                core.discovered_branch_heads.get(&wt_path).and_then(|branch| branch.clone())
            })
        };
        let host_path = (folder.repo.is_none() || branch.is_none()).then(|| folder.path.clone());
        let prs = core
            .sidebar_open_prs(&wt_path)
            .into_iter()
            .map(|pr| WorktreePr { number: pr.number, is_draft: pr.is_draft })
            .collect();
        let linked_issue = core.issue_links.get(&wt_path);
        let activity = core
            .worktree_activity(&wt_path)
            .filter(|activity| *activity != tempest_core::attention::Activity::Idle);
        WorktreeChoice {
            is_current: selected == Some(wt_path.as_str()),
            path: wt_path,
            label: folder.label().to_owned(),
            name: folder.name.clone(),
            repo_id,
            repo_name: repo_name.to_owned(),
            branch,
            host_path,
            prs,
            issue_label: linked_issue.map(tempest_core::issue::LinkedIssue::label),
            issue_number: linked_issue.map(|issue| issue.number),
            host_machine: Some(folder.machine.clone()),
            hidden,
            activity,
        }
    }

    fn cloud_worktree_choice(
        core: &core::AppCore,
        repo: &SourceRepo,
        repo_name: &str,
        session: &tempest_core::cloud_worktrees::CloudWorktree,
        hidden: bool,
        selected: Option<&str>,
    ) -> WorktreeChoice {
        let path = session.worktree_path();
        WorktreeChoice {
            is_current: selected == Some(path.as_str()),
            label: session.label().to_owned(),
            name: session.session_id.clone(),
            repo_id: Some(repo.id.clone()),
            repo_name: repo_name.to_owned(),
            branch: session.branch.clone(),
            host_path: None,
            prs: Vec::new(),
            issue_label: None,
            issue_number: None,
            host_machine: Some("Claude Cloud".to_owned()),
            hidden,
            activity: core
                .cloud_activity(&path)
                .filter(|activity| *activity != tempest_core::attention::Activity::Idle),
            path,
        }
    }

    /// Compute display names for local repositories: unique names stay as
    /// `repo.name`, while colliding names (e.g. `/clients/api` and
    /// `/internal/api`) include the shortest distinguishing parent suffix.
    fn disambiguated_repo_names(repos: &[SourceRepo]) -> Vec<String> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for repo in repos {
            *counts.entry(repo.name.to_lowercase()).or_insert(0) += 1;
        }
        let segments: Vec<Vec<&str>> = repos
            .iter()
            .map(|repo| repo.path.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>())
            .collect();
        repos
            .iter()
            .enumerate()
            .map(|(idx, repo)| {
                let key = repo.name.to_lowercase();
                if counts.get(&key).copied().unwrap_or(0) <= 1 {
                    return repo.name.clone();
                }
                let mine = &segments[idx];
                if mine.len() <= 1 {
                    return repo.path.clone();
                }
                for depth in 2..=mine.len() {
                    let candidate = mine[mine.len() - depth..].join("/");
                    let unique = repos.iter().enumerate().all(|(other_idx, other)| {
                        if other_idx == idx || other.name.to_lowercase() != key {
                            return true;
                        }
                        let theirs = &segments[other_idx];
                        let other_suffix = theirs[theirs.len().saturating_sub(depth)..].join("/");
                        other_suffix.to_lowercase() != candidate.to_lowercase()
                    });
                    if unique {
                        return candidate;
                    }
                }
                repo.path.clone()
            })
            .collect()
    }

    /// Every worktree currently listed in the sidebar across local repositories
    /// (including collapsed repositories and hidden worktrees) and SSH hosts,
    /// in sidebar display order.
    pub(super) fn collect_listed_worktrees(&self, cx: &App) -> Vec<WorktreeChoice> {
        let core = self.core.read(cx);
        let selected = self.selected.as_deref();
        let repo_display_names = Self::disambiguated_repo_names(&core.repos);
        let mut out = Vec::new();
        let mut seen_paths = HashSet::new();

        for (repo, repo_display_name) in core.repos.iter().zip(&repo_display_names) {
            let worktrees = core.worktrees.get(&repo.id).map(Vec::as_slice).unwrap_or_default();
            let on_hosts: Vec<tempest_core::hosts::HostFolder> = core
                .host_folders
                .repos_linked_to(&repo.path)
                .flat_map(|there| core.host_folders.worktrees_of(there))
                .cloned()
                .collect();

            let mut visible_items: Vec<(String, SidebarWorktreeItem)> = Vec::new();
            let mut hidden_items: Vec<(String, SidebarWorktreeItem)> = Vec::new();
            for worktree in worktrees {
                let target = if core.is_worktree_hidden(&worktree.path) {
                    &mut hidden_items
                } else {
                    &mut visible_items
                };
                target.push((worktree.path.clone(), SidebarWorktreeItem::Local(worktree.clone())));
            }
            for folder in on_hosts {
                let path = folder.worktree_path();
                let target = if core.is_worktree_hidden(&path) {
                    &mut hidden_items
                } else {
                    &mut visible_items
                };
                target.push((path, SidebarWorktreeItem::Host(folder)));
            }
            for session in core.cloud_worktrees.of_repo(&repo.path) {
                let path = session.worktree_path();
                let target = if core.is_worktree_hidden(&path) {
                    &mut hidden_items
                } else {
                    &mut visible_items
                };
                target.push((path, SidebarWorktreeItem::Cloud(session.clone())));
            }
            for (items, is_hidden) in [(&visible_items, false), (&hidden_items, true)] {
                let ordered =
                    core.ordered_worktree_items_for(&repo.path, items, |(path, _)| path.as_str());
                for (_, item) in ordered {
                    match item {
                        SidebarWorktreeItem::Local(worktree) => {
                            if seen_paths.insert(worktree.path.clone()) {
                                out.push(Self::local_worktree_choice(
                                    core,
                                    repo,
                                    repo_display_name,
                                    worktree,
                                    is_hidden,
                                    selected,
                                ));
                            }
                        }
                        SidebarWorktreeItem::Host(folder) => {
                            let wt_path = folder.worktree_path();
                            if !wt_path.is_empty() && seen_paths.insert(wt_path) {
                                out.push(Self::host_worktree_choice(
                                    core,
                                    Some(repo.id.clone()),
                                    repo_display_name,
                                    folder,
                                    is_hidden,
                                    selected,
                                ));
                            }
                        }
                        SidebarWorktreeItem::Cloud(session) => {
                            if seen_paths.insert(session.worktree_path()) {
                                out.push(Self::cloud_worktree_choice(
                                    core,
                                    repo,
                                    repo_display_name,
                                    session,
                                    is_hidden,
                                    selected,
                                ));
                            }
                        }
                    }
                }
            }
        }

        let mut machine_names: Vec<String> =
            core.machines.iter().map(|machine| machine.name.clone()).collect();
        for folder in &core.host_folders.folders {
            if !machine_names.contains(&folder.machine) {
                machine_names.push(folder.machine.clone());
            }
        }
        for name in machine_names {
            let (plain_hidden, plain_shown): (
                Vec<&tempest_core::hosts::HostFolder>,
                Vec<&tempest_core::hosts::HostFolder>,
            ) = core
                .host_folders
                .folders
                .iter()
                .filter(|folder| folder.machine == name && folder.repo.is_none())
                .partition(|folder| core.is_worktree_hidden(&folder.worktree_path()));
            for (folders, is_hidden) in [(plain_shown, false), (plain_hidden, true)] {
                for folder in folders {
                    let wt_path = folder.worktree_path();
                    if !wt_path.is_empty() && seen_paths.insert(wt_path) {
                        out.push(Self::host_worktree_choice(
                            core,
                            None,
                            &folder.machine,
                            folder,
                            is_hidden,
                            selected,
                        ));
                    }
                }
            }
            for host_repo in
                core.host_folders.repos.iter().filter(|host_repo| host_repo.machine == name)
            {
                if self.is_linked_host_repo(host_repo, cx) {
                    continue;
                }
                let group_key = tempest_core::hosts::host_path(&host_repo.machine, &host_repo.path);
                let paired: Vec<(String, &tempest_core::hosts::HostFolder)> = core
                    .host_folders
                    .worktrees_of(host_repo)
                    .into_iter()
                    .map(|folder| (folder.worktree_path(), folder))
                    .collect();
                let ordered: Vec<&tempest_core::hosts::HostFolder> = match group_key.as_deref() {
                    Some(key) => core
                        .ordered_worktree_items_for(key, &paired, |(path, _)| path.as_str())
                        .into_iter()
                        .map(|(_, folder)| *folder)
                        .collect(),
                    None => paired.into_iter().map(|(_, folder)| folder).collect(),
                };
                let (repo_hidden, repo_shown): (
                    Vec<&tempest_core::hosts::HostFolder>,
                    Vec<&tempest_core::hosts::HostFolder>,
                ) = ordered
                    .into_iter()
                    .partition(|folder| core.is_worktree_hidden(&folder.worktree_path()));
                for (folders, is_hidden) in [(repo_shown, false), (repo_hidden, true)] {
                    for folder in folders {
                        let wt_path = folder.worktree_path();
                        if !wt_path.is_empty() && seen_paths.insert(wt_path) {
                            out.push(Self::host_worktree_choice(
                                core,
                                None,
                                &host_repo.name,
                                folder,
                                is_hidden,
                                selected,
                            ));
                        }
                    }
                }
            }
        }

        out
    }

    /// Dismiss any full-window covering view (PR Review, managers, etc.) and
    /// focus the current worktree's active tab.
    fn reveal_selected_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pr_review_open {
            self.set_pr_review_open(false, window, cx);
        }
        if self.pr_triage_open {
            self.set_pr_triage_open(false, window, cx);
        }
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        self.file_menu = None;
        self.tab_menu = None;
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    fn navigate_to_worktree(
        &mut self,
        choice: &WorktreeChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let still_listed = {
            let core = self.core.read(cx);
            core.worktrees.values().flatten().any(|wt| wt.path == choice.path)
                || core.host_folders.find(&choice.path).is_some()
                || core.cloud_worktrees.find(&choice.path).is_some()
        };
        if !still_listed {
            self.focus_current_tab(window, cx);
            cx.notify();
            return;
        }
        let owner = self
            .core
            .read(cx)
            .primary_window_for(&choice.path)
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = owner {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_window, cx| {
                    other_window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.reveal_selected_worktree(other_window, cx);
                    });
                });
            });
            return;
        }
        if self.pr_review_open {
            self.set_pr_review_open(false, window, cx);
        }
        if self.pr_triage_open {
            self.set_pr_triage_open(false, window, cx);
        }
        if let Some(repo_id) = &choice.repo_id {
            self.core.update(cx, |core, cx| core.expand_repo(repo_id, cx));
            if self.is_worktree_hidden(&choice.path, cx) {
                self.hidden_shown.insert(repo_id.clone());
            }
        } else if self.is_worktree_hidden(&choice.path, cx)
            && let Some(hidden_key) = self.host_hidden_section_key(&choice.path, cx)
        {
            self.hidden_shown.insert(hidden_key);
        }
        self.select_worktree(&choice.path, window, cx);
    }

    /// Jump to a PR watch's worktree (and its agent tab when still live),
    /// closing Settings and any covering views first.
    pub(super) fn focus_pr_watch_target(
        &mut self,
        worktree_path: &str,
        agent_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_settings(cx);
        if let Some(tid) = agent_id {
            let terminal_in_worktree = {
                let core = self.core.read(cx);
                core.hosted.get(tid).is_some_and(|h| h.worktree == worktree_path)
                    || core.locate_terminal(tid).is_some_and(|(wt, _, _)| wt == worktree_path)
            };
            if terminal_in_worktree {
                self.focus_terminal(tid.to_owned(), cx);
                return;
            }
        }
        let repo_id = {
            let core = self.core.read(cx);
            if !core.is_listed_worktree(worktree_path) {
                return;
            }
            core.worktrees
                .iter()
                .find_map(|(repo_id, wts)| {
                    wts.iter().any(|wt| wt.path == worktree_path).then(|| repo_id.clone())
                })
                .or_else(|| {
                    core.host_folders
                        .repo_of(worktree_path)
                        .and_then(|host_repo| host_repo.local_repo.as_deref())
                        .and_then(|local| core.repos.iter().find(|r| r.path == local))
                        .map(|repo| repo.id.clone())
                })
        };
        let owner = self
            .core
            .read(cx)
            .primary_window_for(worktree_path)
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = owner {
            let path = worktree_path.to_owned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_window, cx| {
                    other_window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.vcs_mode.remove(&path);
                        app.reveal_selected_worktree(other_window, cx);
                    });
                });
            });
            return;
        }
        self.vcs_mode.remove(worktree_path);
        self.reveal_selected_worktree(window, cx);
        if let Some(repo_id) = repo_id {
            self.core.update(cx, |core, cx| core.expand_repo(&repo_id, cx));
            if self.is_worktree_hidden(worktree_path, cx) {
                self.hidden_shown.insert(repo_id);
            }
        } else if self.is_worktree_hidden(worktree_path, cx)
            && let Some(hidden_key) = self.host_hidden_section_key(worktree_path, cx)
        {
            self.hidden_shown.insert(hidden_key);
        }
        self.select_worktree(worktree_path, window, cx);
    }

    fn render_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (is_local, notice, notice_id, action) = if let Some((local, id)) = self.notice.current()
        {
            (true, local.to_owned(), id, None)
        } else {
            let core = self.core.read(cx);
            let (notice, id) = core.notice.current()?;
            let action = core.active_notice_action().cloned();
            (false, notice.to_owned(), id, action)
        };
        let Some(action) = action else {
            let el = div()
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    if is_local {
                        if this.notice.clear_id(notice_id) {
                            cx.notify();
                        }
                    } else {
                        this.core.update(cx, |core, cx| {
                            if core.clear_notice_id(notice_id) {
                                cx.notify();
                            }
                        });
                    }
                }))
                .child(notice);
            #[cfg(test)]
            let el = el.debug_selector(|| "notice".into());
            return Some(el.into_any_element());
        };
        match action {
            core::NoticeActionKind::PrAutoFix { url, worktree_path, agent_id } => {
                let core = self.core.read(cx);
                let go_worktree = worktree_path.filter(|wt| core.is_listed_worktree(wt));
                let can_view_pr = pr_watch::has_pr_reference(&url);
                let mut actions = div().flex().items_center().justify_end().gap_2();
                if let Some(wt) = go_worktree {
                    let agent = agent_id.clone();
                    let btn = div().child(
                        Button::new("notice-autofix-go-worktree")
                            .outline()
                            .xsmall()
                            .label("Go to Worktree")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.core.update(cx, |core, cx| {
                                    if core.clear_notice_id(notice_id) {
                                        cx.notify();
                                    }
                                });
                                this.focus_pr_watch_target(&wt, agent.as_deref(), window, cx);
                                cx.notify();
                            })),
                    );
                    #[cfg(test)]
                    let btn = btn.debug_selector(|| "notice-autofix-go-worktree".into());
                    actions = actions.child(btn);
                }
                if can_view_pr {
                    let view_url = url.clone();
                    let btn = div().child(
                        Button::new("notice-autofix-view-pr")
                            .outline()
                            .xsmall()
                            .label("View PR")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.core.update(cx, |core, cx| {
                                    if core.clear_notice_id(notice_id) {
                                        cx.notify();
                                    }
                                });
                                this.view_pr_changes(&view_url, window, cx);
                                cx.notify();
                            })),
                    );
                    #[cfg(test)]
                    let btn = btn.debug_selector(|| "notice-autofix-view-pr".into());
                    actions = actions.child(btn);
                }
                let turn_off_url = url;
                let turn_off = div().child(
                    Button::new("notice-autofix-turn-off")
                        .danger()
                        .xsmall()
                        .label("Turn off Auto-fix")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.core.update(cx, |core, cx| {
                                core.disable_pr_auto_fix(&turn_off_url, cx);
                            });
                            cx.notify();
                        })),
                );
                #[cfg(test)]
                let turn_off = turn_off.debug_selector(|| "notice-autofix-turn-off".into());
                actions = actions.child(turn_off);

                let dismiss = div().flex_none().child(
                    Button::new("notice-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Dismiss")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.core.update(cx, |core, cx| {
                                if core.clear_notice_id(notice_id) {
                                    cx.notify();
                                }
                            });
                            cx.notify();
                        })),
                );
                #[cfg(test)]
                let dismiss = dismiss.debug_selector(|| "notice-dismiss".into());

                Some(
                    div()
                        .id("notice")
                        .absolute()
                        .bottom_4()
                        .right_4()
                        .max_w(px(520.))
                        .p_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme::red())
                        .bg(theme::surface0())
                        .text_size(px(12.))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .occlude()
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap_2()
                                .child(div().flex_1().min_w_0().child(notice))
                                .child(dismiss),
                        )
                        .child(actions)
                        .into_any_element(),
                )
            }
        }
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
        let open: HashSet<String> = self
            .current_tree(cx)
            .into_iter()
            .flat_map(|(_, tree)| tree.all_panes())
            .flat_map(|pane| &pane.tabs)
            .flat_map(|tab| [tab.editor_file_path.as_deref(), tab.markdown_file_path.as_deref()])
            .flatten()
            .map(str::to_owned)
            .collect();
        let files: Vec<String> = self
            .core
            .read(cx)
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
        if self.refused_on_cloud("palette.files", cx) {
            return;
        }
        // Show what was found last time at once, and look again.
        let (known, host) = {
            let core = self.core.read(cx);
            (core.file_lists.get(&root).cloned(), core.host.clone())
        };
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
                this.core.update(cx, |core, _| {
                    core.file_lists.insert(root.clone(), files.clone());
                });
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
        let item_count = |palette: &Palette| {
            if palette.files.is_some() {
                palette.file_matches().len()
            } else if palette.worktrees.is_some() {
                palette.cached_worktree_matches().len()
            } else {
                palette.matches(&is_available, cx).len()
            }
        };
        match event.keystroke.key.as_str() {
            "escape" => self.toggle_palette(window, cx),
            "down" => {
                let count = item_count(palette);
                palette.move_selection(1, count);
            }
            "up" => {
                let count = item_count(palette);
                palette.move_selection(-1, count);
            }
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
            side @ ("left" | "right") if palette.files.is_none() && palette.worktrees.is_none() => {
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
            self.current_tree(cx).is_some_and(|(_, tree)| {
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
        if self.palette.as_ref().is_some_and(|palette| palette.worktrees.is_some()) {
            let chosen = self.palette.as_mut().and_then(|palette| {
                palette.refresh_worktree_matches(cx);
                palette.selected_worktree().cloned()
            });
            let Some(choice) = chosen else {
                return;
            };
            self.palette = None;
            self.navigate_to_worktree(&choice, window, cx);
            return;
        }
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
                        // Found as the menu found it: on the login shell's PATH.
                        let program = tempest_core::open_in::spawn_program(
                            program,
                            &tempest_core::config::PathResolver::default(),
                        );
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

    fn is_builtin_editor(&self, tab: &PaneTab, cx: &App) -> bool {
        self.core.read(cx).is_builtin_editor(tab)
    }

    /// Show a file: its tab if it has one in this worktree (in this window or
    /// a detached window on the same worktree), else a new tab in the current
    /// pane. `editor` chooses between the built-in editor and the terminal one;
    /// `None` follows the settings.
    pub(crate) fn open_file(
        &mut self,
        path: &str,
        line: Option<u32>,
        editor: Option<EditorType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file_in_pane(path, line, editor, None, window, cx);
    }

    pub(crate) fn open_file_in_pane(
        &mut self,
        path: &str,
        line: Option<u32>,
        editor: Option<EditorType>,
        preferred_pane: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.core.read(cx).is_path_in_deleting_worktree(path)
            || self
                .selected
                .as_deref()
                .is_some_and(|wt| self.core.read(cx).is_path_in_deleting_worktree(wt))
        {
            self.notice
                .set("Cannot open file: this worktree is currently being deleted.".to_owned());
            cx.notify();
            return;
        }
        // A file is opened to be seen.
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        let Some(worktree_path) = self.selected.clone() else {
            return;
        };
        let file_machine = tempest_core::hosts::parse_host_path(path).map(|(m, _)| m);
        let wt_machine = tempest_core::hosts::parse_host_path(&worktree_path).map(|(m, _)| m);
        if file_machine != wt_machine {
            self.notice.set(format!("Cannot open “{path}” in the currently selected worktree."));
            cx.notify();
            return;
        }
        // Remembered for "Open Recent File".
        self.core.update(cx, |core, cx| {
            if let Some(session) = &mut core.session {
                session.record_recent_file(&worktree_path, path);
                core.schedule_save(cx);
            }
        });
        let on_host = file_machine.is_some();
        // Images always open in their viewer on local worktrees; Markdown opens
        // in its viewer unless an editor or a line was asked for.
        if !on_host && tempest_core::files::is_image_file(path) {
            return self.open_in_viewer_in_pane(path, preferred_pane.as_deref(), window, cx);
        }
        if !on_host
            && editor.is_none()
            && line.is_none()
            && tempest_core::files::is_markdown_file(path)
        {
            return self.open_in_viewer_in_pane(path, preferred_pane.as_deref(), window, cx);
        }
        let builtin = {
            let core = self.core.read(cx);
            let configured_editor = core.config.editor.as_deref().unwrap_or("nvim");
            match editor {
                Some(kind) => kind == EditorType::BuiltIn,
                None => {
                    core.builtin_editor_is_default()
                        || (on_host && matches!(configured_editor, "code" | "zed"))
                }
            }
        };
        // Check this window first.
        let local_existing = self.current_tree(cx).and_then(|(_, tree)| {
            tree.all_panes().into_iter().find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| {
                    tab.kind == PaneTabKind::Editor
                        && self.is_builtin_editor(tab, cx) == builtin
                        && tab.editor_file_path.as_deref() == Some(path)
                })?;
                Some((pane.id.clone(), tab.id.clone()))
            })
        });
        if let Some((pane_id, tab_id)) = local_existing {
            self.reveal_tab(&pane_id, &tab_id, window, cx);
            // Already open: its editor goes to the line asked for.
            if let (Some(line), Some(editor)) =
                (line, self.core.read(cx).editors.get(&tab_id).cloned())
            {
                editor.update(cx, |editor, cx| editor.go_to_line(line, window, cx));
            }
            return;
        }
        // One-owner rule: if this file is already open in ANOTHER window or in
        // the worktree's primary tree (open, parked, or persisted in SessionState),
        // bring that owner forward and jump to the requested line rather than
        // opening a duplicate editor.
        if self.detached {
            self.core.update(cx, |core, cx| {
                core.hydrate_primary_if_persisted_file(&worktree_path, path, builtin, cx);
            });
        }
        let other_existing = self
            .core
            .read(cx)
            .find_open_file_tab(&worktree_path, path, builtin)
            .filter(|(win_id, _, _)| win_id.as_deref() != Some(self.window_id.as_str()));
        if let Some((owner_win_id, pane_id, tab_id)) = other_existing {
            if let Some(owner_win_id) = owner_win_id {
                let target = self
                    .core
                    .read(cx)
                    .window_by_id(&owner_win_id)
                    .map(|w| (w.handle, w.view.clone()));
                if let Some((handle, view)) = target {
                    let editor_entity = self.core.read(cx).editors.get(&tab_id).cloned();
                    let _ = handle.update(cx, |_, other_win, cx| {
                        other_win.activate_window();
                        let _ = view.update(cx, |app, cx| {
                            app.reveal_tab(&pane_id, &tab_id, other_win, cx);
                        });
                        if let (Some(line), Some(editor)) = (line, editor_entity) {
                            editor.update(cx, |editor, cx| editor.go_to_line(line, other_win, cx));
                        }
                    });
                    return;
                }
            } else if self.detached {
                self.core.update(cx, |core, cx| {
                    core.focus_or_open_primary_for_tab(
                        &worktree_path,
                        pane_id,
                        tab_id,
                        line,
                        None,
                        cx,
                    );
                });
                return;
            }
        }
        // Also check if another open window on a DIFFERENT worktree already has
        // an open editor tab for this exact file path (e.g. from an absolute
        // `file://` link or Chat History's "All Projects" view).
        let cross_worktree_owner =
            self.core.read(cx).find_other_window_with_open_file(&self.window_id, path, builtin);
        if let Some((handle, view, pane_id, tab_id)) = cross_worktree_owner {
            let editor_entity = self.core.read(cx).editors.get(&tab_id).cloned();
            let _ = handle.update(cx, |_, other_win, cx| {
                other_win.activate_window();
                let _ = view.update(cx, |app, cx| {
                    app.reveal_tab(&pane_id, &tab_id, other_win, cx);
                });
                if let (Some(line), Some(editor)) = (line, editor_entity) {
                    editor.update(cx, |editor, cx| editor.go_to_line(line, other_win, cx));
                }
            });
            return;
        }
        let valid_preferred = preferred_pane.filter(|id| {
            self.current_tree(cx).is_some_and(|(_, tree)| tree.find_pane(id).is_some())
        });
        let Some(pane_id) =
            valid_preferred.or_else(|| self.current_pane(cx).map(|pane| pane.id.clone()))
        else {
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

    /// Resolve a file link or file path clicked in an agent chat (terminal,
    /// Run pane, Chat History, AI Context, or Claude Cloud) off the main thread
    /// and open it in the editor.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_clicked_file(
        &mut self,
        file: tempest_core::file_links::FileRef,
        mut search_roots: Vec<String>,
        remote_cwd: Option<String>,
        source_tab_id: Option<String>,
        from_terminal: bool,
        leave_vcs: bool,
        builtin_only: bool,
        allow_sandbox_strip: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tempest_core::file_links::{ResolvedFile, is_local_hostname, resolve_local_file};

        let origin_selected = self.selected.clone().filter(|s| !s.is_empty());
        search_roots.retain(|r| !r.is_empty());
        // Only fall back to `origin_selected` when the caller supplied no roots
        // of its own (e.g. a History transcript without a recorded `cwd`), so
        // viewing another project's session in "All Projects" never silently
        // substitutes the selected project's file for a missing session file.
        if search_roots.is_empty()
            && let Some(ref sel) = origin_selected
        {
            search_roots.push(sel.clone());
        }

        let explicit_host = tempest_core::hosts::parse_host_path(&file.path)
            .map(|(m, _)| (m.to_owned(), String::new()));
        let hint_machine = explicit_host.as_ref().map(|(m, _)| m.clone()).or_else(|| {
            search_roots
                .first()
                .and_then(|r| tempest_core::hosts::parse_host_path(r))
                .map(|(m, _)| m.to_owned())
        });

        // Honour any non-local `file://<host>/...` authority: if it names this
        // Mac, force local resolution; if it names a known Tempest SSH machine,
        // probe that machine; otherwise refuse rather than opening a same-named
        // local or wrong-host file.
        let mut uri_forces_local = false;
        let mut uri_host_context: Option<(String, String)> = None;
        if let Some(uri_host) = file.host.as_deref() {
            if is_local_hostname(uri_host) {
                uri_forces_local = true;
            } else if let Some(machine) =
                self.core.read(cx).resolve_uri_host_machine(uri_host, hint_machine.as_deref())
            {
                let remote_wt = search_roots
                    .iter()
                    .filter_map(|r| tempest_core::hosts::parse_host_path(r))
                    .find(|(m, _)| *m == machine)
                    .map(|(_, wt)| wt.to_owned())
                    .unwrap_or_default();
                uri_host_context = Some((machine, remote_wt));
            } else {
                self.notice.set(format!(
                    "Cannot open “{}”: host “{uri_host}” is not connected in Tempest.",
                    file.path
                ));
                cx.notify();
                return;
            }
        }

        let primary_root_is_local = uri_forces_local
            || search_roots
                .first()
                .is_some_and(|r| !r.is_empty() && !tempest_core::hosts::is_host_path(r));

        let host_context = if uri_forces_local {
            None
        } else {
            uri_host_context.or(explicit_host).or_else(|| {
                if primary_root_is_local {
                    None
                } else {
                    search_roots
                        .first()
                        .and_then(|r| tempest_core::hosts::parse_host_path(r))
                        .map(|(m, wt)| (m.to_owned(), wt.to_owned()))
                }
            })
        };

        let host_client = host_context
            .as_ref()
            .and_then(|_| self.core.read(cx).host.as_ref().map(|h| h.client().clone()));
        let line = file.line;

        cx.spawn_in(window, async move |this, cx| {
            let outcome: Result<ResolvedFile, String> = cx
                .background_executor()
                .spawn(async move {
                    if let Some((machine, remote_wt)) = host_context {
                        let Some(client) = host_client else {
                            return Err(
                                "Files on another machine need herdr-core (hc), which is not running here."
                                    .to_owned(),
                            );
                        };
                        let clean_cwd = if file.host.is_some() {
                            None
                        } else {
                            remote_cwd.as_deref().map(|cwd| {
                                tempest_core::hosts::parse_host_path(cwd)
                                    .map_or(cwd, |(_, p)| p)
                            })
                        };
                        return Ok(tempest_host_fs::HostFs::new(client, machine)
                            .resolve_file_link(&file, clean_cwd, &remote_wt));
                    }
                    Ok(resolve_local_file(&file, &search_roots, allow_sandbox_strip))
                })
                .await;

            let _ = this.update_in(cx, |app, window, cx| match outcome {
                Err(message) | Ok(ResolvedFile::Error(message)) => {
                    app.notice.set(message);
                    cx.notify();
                }
                Ok(ResolvedFile::Found(full_path)) => {
                    let editor = builtin_only.then_some(EditorType::BuiltIn);
                    if leave_vcs
                        && let Some(ref orig) = origin_selected
                    {
                        app.vcs_mode.remove(orig);
                    }
                    let target_is_host = tempest_core::hosts::is_host_path(&full_path);
                    let desired_wt = if target_is_host {
                        let Some(wt) = app
                            .core
                            .read(cx)
                            .host_worktree_for_path(&full_path, origin_selected.as_deref())
                        else {
                            app.notice.set(format!(
                                "Cannot open “{full_path}”: add a folder on that SSH host in Tempest first."
                            ));
                            cx.notify();
                            return;
                        };
                        Some(wt)
                    } else if let Some(orig) =
                        origin_selected
                            .as_ref()
                            .filter(|s| tempest_core::cloud_worktrees::is_local_path(s))
                    {
                        Some(orig.clone())
                    } else {
                        app.core.read(cx).local_worktree_for_path(&full_path)
                    };

                    if let Some(wt) = desired_wt
                        && app.selected.as_deref() != Some(wt.as_str())
                    {
                        let other_owner = app
                            .core
                            .read(cx)
                            .primary_window_for(&wt)
                            .filter(|w| w.id != app.window_id)
                            .map(|w| (w.handle, w.view.clone()));
                        if let Some((handle, view)) = other_owner {
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, other_win, cx| {
                                    other_win.activate_window();
                                    let _ = view.update(cx, |other_app, cx| {
                                        if leave_vcs {
                                            other_app.vcs_mode.remove(&wt);
                                        }
                                        other_app.open_file(&full_path, line, editor, other_win, cx);
                                    });
                                });
                            });
                            return;
                        }
                        if !app.detached {
                            app.select_worktree(&wt, window, cx);
                        }
                    }
                    let preferred_pane =
                        if from_terminal && app.selected == origin_selected {
                            app.preferred_pane_beside_tab(source_tab_id.as_deref(), cx)
                        } else {
                            None
                        };
                    app.open_file_in_pane(&full_path, line, editor, preferred_pane, window, cx);
                }
                Ok(ResolvedFile::Directory(dir_path)) => {
                    app.notice.set(format!("“{dir_path}” is a folder, not a file."));
                    cx.notify();
                }
                Ok(ResolvedFile::Ambiguous { name, count }) => {
                    app.notice.set(format!(
                        "“{name}” matches {count} files in this worktree; use Go to File (⌘P) to choose one."
                    ));
                    cx.notify();
                }
                Ok(ResolvedFile::NotFound(raw)) => {
                    app.notice.set(format!("File not found: {raw}"));
                    cx.notify();
                }
            });
        })
        .detach();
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
        if self.core.read(cx).is_path_in_deleting_worktree(path)
            || self.core.read(cx).is_path_in_deleting_worktree(&request.workspace_path)
        {
            self.notice
                .set("Cannot open file: this worktree is currently being deleted.".to_owned());
            cx.notify();
            return;
        }
        let tab_kind = match agent_kind {
            AgentKind::Claude => PaneTabKind::Claude,
            AgentKind::Codex => PaneTabKind::Codex,
            AgentKind::Pi => PaneTabKind::Pi,
            AgentKind::Antigravity => PaneTabKind::Antigravity,
            AgentKind::Vibe => PaneTabKind::Vibe,
        };
        let session_changes = SessionChangesRef {
            agent_kind: tab_kind,
            session_id: request.session_id.clone(),
            worktree_path: request.workspace_path.clone(),
        };

        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        if let Some(worktree) = self.selected.clone() {
            self.core.update(cx, |core, cx| {
                if let Some(session) = &mut core.session {
                    session.record_recent_file(&worktree, path);
                    core.schedule_save(cx);
                }
            });
        }
        let Some((worktree_path, tree)) =
            self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
        // Reuse an existing built-in editor tab for this file (preferring one
        // already marking session changes) so we never have two independent
        // editors/save-locks/LSP writers for the same path.
        let existing = tree
            .all_panes()
            .into_iter()
            .find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| {
                    tab.kind == PaneTabKind::Editor
                        && self.is_builtin_editor(tab, cx)
                        && tab.editor_file_path.as_deref() == Some(path)
                        && tab.session_changes.is_some()
                })?;
                Some((pane.id.clone(), tab.id.clone()))
            })
            .or_else(|| {
                tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane.tabs.iter().find(|tab| {
                        tab.kind == PaneTabKind::Editor
                            && self.is_builtin_editor(tab, cx)
                            && tab.editor_file_path.as_deref() == Some(path)
                    })?;
                    Some((pane.id.clone(), tab.id.clone()))
                })
            });
        if let Some((pane_id, tab_id)) = existing {
            let updated_ref = session_changes.clone();
            let target_tab_id = tab_id.clone();
            let next = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                if let Some(tab) = pane.tabs.iter_mut().find(|t| t.id == target_tab_id) {
                    tab.session_changes = Some(updated_ref.clone());
                }
                pane
            });
            self.set_tree(next, window, cx);
            self.select_tab(&pane_id, &tab_id, window, cx);
            let (editor, baseline) = {
                let core = self.core.read(cx);
                (core.editors.get(&tab_id).cloned(), core.session_baseline(request))
            };
            if let Some(editor) = editor {
                editor.update(cx, |editor, cx| editor.set_session_baseline(baseline, cx));
            }
            return;
        }
        // Check if another window (detached or primary, open, parked, or persisted)
        // already holds this built-in editor.
        if self.detached {
            self.core.update(cx, |core, cx| {
                core.hydrate_primary_if_persisted_file(&worktree_path, path, true, cx);
            });
        }
        let other_existing = self
            .core
            .read(cx)
            .find_open_file_tab(&worktree_path, path, true)
            .filter(|(win_id, _, _)| win_id.as_deref() != Some(self.window_id.as_str()));
        if let Some((owner_win_id, pane_id, tab_id)) = other_existing {
            if let Some(owner_win_id) = owner_win_id {
                let (target, editor, baseline) = {
                    let core = self.core.read(cx);
                    (
                        core.window_by_id(&owner_win_id).map(|w| (w.handle, w.view.clone())),
                        core.editors.get(&tab_id).cloned(),
                        core.session_baseline(request),
                    )
                };
                if let Some((handle, view)) = target {
                    let _ = handle.update(cx, |_, other_win, cx| {
                        other_win.activate_window();
                        let _ = view.update(cx, |app, cx| {
                            app.select_tab(&pane_id, &tab_id, other_win, cx);
                        });
                        if let Some(editor) = editor {
                            editor
                                .update(cx, |editor, cx| editor.set_session_baseline(baseline, cx));
                        }
                    });
                    return;
                }
            } else if self.detached {
                let baseline = self.core.read(cx).session_baseline(request);
                self.core.update(cx, |core, cx| {
                    core.focus_or_open_primary_for_tab(
                        &worktree_path,
                        pane_id,
                        tab_id,
                        None,
                        Some(baseline),
                        cx,
                    );
                });
                return;
            }
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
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
    fn render_keymap_help(&self, cx: &App) -> AnyElement {
        use tempest_core::commands::{COMMANDS, CommandCategory, effective_keystroke_for};
        use tempest_core::keystroke::format_keystroke;
        let overrides = self.core.read(cx).keybinding_overrides.clone();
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
                let keys =
                    effective_keystroke_for(command.id, overrides.as_ref()).map(format_keystroke);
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

    /// Repository settings applying to `worktree_path`: for local worktrees
    /// its own repository, and for a host worktree belonging to a linked
    /// `HostRepo`, the linked local repository's settings.
    fn repo_settings_for_worktree(
        core: &AppCore,
        worktree_path: &str,
    ) -> Option<tempest_core::config::RepoSettings> {
        if tempest_core::hosts::is_host_path(worktree_path) {
            let folder = core.host_folders.find(worktree_path)?;
            let repo_path = folder.repo.as_deref()?;
            let host_repo = core
                .host_folders
                .repos
                .iter()
                .find(|r| r.machine == folder.machine && r.path == repo_path)?;
            let local_repo = host_repo.local_repo.as_deref()?;
            return Some(core.repo_settings.get(local_repo).cloned().unwrap_or_default());
        }
        core.worktrees.values().flatten().find(|worktree| worktree.path == worktree_path).map(
            |worktree| core.repo_settings.get(&worktree.repo_path).cloned().unwrap_or_default(),
        )
    }

    /// How an editor in the current worktree reaches language servers:
    /// nothing if they are switched off, globally or for the repository.
    fn lsp_context(&self, cx: &App) -> Option<LspContext> {
        let worktree_path = self.selected.clone()?;
        let core = self.core.read(cx);
        if core.config.lsp_disabled == Some(true) {
            return None;
        }
        if tempest_core::hosts::is_host_path(&worktree_path) {
            core.host.as_ref()?;
            core.host_folders.find(&worktree_path)?;
        } else {
            core.worktrees.values().flatten().find(|worktree| worktree.path == worktree_path)?;
        }
        let disabled = Self::repo_settings_for_worktree(core, &worktree_path)
            .is_some_and(|settings| settings.disable_lsp == Some(true));
        if disabled {
            return None;
        }
        Some(LspContext { registry: core.lsp.clone()?, workspace_path: worktree_path })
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
        let (state, memory) = {
            let core = self.core.read(cx);
            (core.lsp_states.get(&id)?.clone(), core.lsp_memory.get(&id).cloned())
        };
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
                        .font_family(tempest_ui::theme::mono_font())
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
                    move |this, _, _, cx| {
                        if let Some(lsp) = this.core.read(cx).lsp.clone() {
                            let id = restart_id.clone();
                            std::thread::spawn(move || lsp.restart(&id));
                        }
                    },
                )))
                .child(link("lsp-stop", "Stop").on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(lsp) = this.core.read(cx).lsp.clone() {
                        let id = stop_id.clone();
                        std::thread::spawn(move || lsp.stop(&id));
                    }
                })))
                .into_any_element(),
        )
    }

    /// The formatting settings for files of the current worktree.
    fn format_settings(&self, cx: &App) -> Option<FormatSettings> {
        let worktree_path = self.selected.clone()?;
        let core = self.core.read(cx);
        let repo = Self::repo_settings_for_worktree(core, &worktree_path);
        Some(FormatSettings { config: core.config.clone(), repo, worktree_path })
    }

    /// Make sure every editor tab on screen has its editor, and let go of
    /// those whose tabs have closed across ALL windows.
    fn sync_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Drop editors whose tabs are gone from EVERY primary tree and detached window.
        let closed_any = self.core.update(cx, |core, cx| {
            let open: HashSet<String> = core
                .all_trees()
                .into_iter()
                .flat_map(|(_, tree)| tree.all_panes())
                .flat_map(|pane| pane.tabs.iter())
                .filter(|tab| core.is_builtin_editor(tab))
                .map(|tab| tab.id.clone())
                .collect();
            let closing: Vec<String> =
                core.editors.keys().filter(|tab_id| !open.contains(*tab_id)).cloned().collect();
            if closing.is_empty() {
                return false;
            }
            for tab_id in &closing {
                core.record_editor_tab_view_state(tab_id, cx);
            }
            core.editors.retain(|tab_id, _| open.contains(tab_id));
            true
        });
        if closed_any {
            self.save_layout(cx);
        }
        let visible: Vec<PaneTab> = {
            let core = self.core.read(cx);
            match self.current_tree(cx) {
                Some((_, tree)) => tree
                    .all_panes()
                    .into_iter()
                    .filter_map(|pane| pane.selected_tab())
                    .filter(|tab| {
                        core.is_builtin_editor(tab) && !core.editors.contains_key(&tab.id)
                    })
                    .cloned()
                    .collect(),
                None => Vec::new(),
            }
        };
        for tab in visible {
            let Some(path) = tab.editor_file_path.clone() else {
                continue;
            };
            let (saved_view_state, host, session_baseline) = {
                let core = self.core.read(cx);
                let session_baseline = tab.session_changes.as_ref().and_then(|sc| {
                    use tempest_history::insights::service::{AgentKind, Request};
                    let agent_kind = match sc.agent_kind {
                        PaneTabKind::Claude => AgentKind::Claude,
                        PaneTabKind::Codex => AgentKind::Codex,
                        PaneTabKind::Pi => AgentKind::Pi,
                        PaneTabKind::Antigravity => AgentKind::Antigravity,
                        PaneTabKind::Vibe => AgentKind::Vibe,
                        _ => return None,
                    };
                    Some(core.session_baseline(Request {
                        workspace_path: sc.worktree_path.clone(),
                        agent_kind: Some(agent_kind),
                        session_id: sc.session_id.clone(),
                    }))
                });
                (core.editor_view_states.get(&path).cloned(), core.host.clone(), session_baseline)
            };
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
            let format = self.format_settings(cx);
            let editor = if let Some((machine, remote_path)) =
                tempest_core::hosts::parse_host_path(&path)
            {
                let (machine, remote_path) = (machine.to_owned(), remote_path.to_owned());
                let lsp = self.lsp_context(cx);
                match host {
                    Some(host) => {
                        let host_fs = crate::host_fs::HostFs::new(host.client().clone(), machine);
                        cx.new(|cx| {
                            EditorView::new_remote(
                                path.clone(),
                                host_fs,
                                remote_path,
                                line,
                                view_state,
                                lsp,
                                format,
                                session_baseline,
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
                let lsp = self.lsp_context(cx);
                let (worktree_registry, owner_wt, initial_guards) = self
                    .core
                    .read(cx)
                    .worktree_guard_context_for_local_file(self.selected.as_deref(), &path);
                let ed = cx.new(|cx| {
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
                });
                ed.update(cx, |ed, _| {
                    ed.set_worktree_guard_context(worktree_registry, owner_wt, initial_guards);
                });
                ed
            };
            // Subscribe on `AppCore` so moving an editor tab to another window
            // and closing the original window never breaks dirty/save/navigation events.
            let tab_id = tab.id.clone();
            let editor_clone = editor.clone();
            self.core.update(cx, |core, cx| {
                let tab_id_for_sub = tab_id.clone();
                cx.subscribe(
                    &editor_clone,
                    move |core, _, event: &EditorViewEvent, cx| match event {
                        EditorViewEvent::DirtyChanged => cx.notify(),
                        EditorViewEvent::Saved => {
                            if let Some(root) = core
                                .window_for_tab(&tab_id_for_sub)
                                .and_then(|w| w.worktree.clone())
                                && tempest_core::hosts::is_host_path(&root)
                            {
                                core.read_file_badges(&root, cx);
                            }
                        }
                        EditorViewEvent::ViewStateChanged => {
                            core.record_editor_tab_view_state(&tab_id_for_sub, cx);
                            core.schedule_layout_write(cx);
                        }
                        EditorViewEvent::OpenFile { path, line } => {
                            let target = core
                                .window_for_tab(&tab_id_for_sub)
                                .map(|w| (w.handle, w.view.clone()));
                            let Some((handle, view)) = target else {
                                return;
                            };
                            let path = path.clone();
                            let line = *line;
                            let tab_id = tab_id_for_sub.clone();
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, cx| {
                                    let _ = view.update(cx, |app, cx| {
                                        let still_visible =
                                            app.current_tree(cx).is_some_and(|(_, tree)| {
                                                tree.all_panes().into_iter().any(|pane| {
                                                    pane.selected_tab()
                                                        .is_some_and(|t| t.id == tab_id)
                                                })
                                            });
                                        if still_visible {
                                            app.open_file(
                                                &path,
                                                line,
                                                Some(EditorType::BuiltIn),
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                });
                            });
                        }
                    },
                )
                .detach();
                core.editors.insert(tab_id, editor_clone);
            });
            self.refocus = true;
        }
    }

    // --- Pane commands ---

    fn close_current_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane_id, tab_id)) = self
            .current_pane(cx)
            .and_then(|pane| Some((pane.id.clone(), pane.selected_tab_id.clone()?)))
        else {
            return;
        };
        self.close_tab(&pane_id, &tab_id, window, cx);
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
        self.tab_drag_candidate = None;
        self.tab_drag_active = false;
        self.core.update(cx, |core, _| {
            core.cross_window_drag_target = None;
        });
        if before_tab == Some(dragged.tab_id.as_str()) {
            return;
        }
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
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
        let tree = tree.moving_tab(&dragged.tab_id, &dragged.pane_id, to_pane, at);
        self.focused_panes.insert(path.clone(), to_pane.to_owned());
        self.maximized_panes.remove(&path);
        self.set_tree(tree, window, cx);
    }

    fn split_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = match self.selected_cloud() {
            Some(_) => PaneTabKind::Claude,
            None => PaneTabKind::Shell,
        };
        self.split_pane_with(default_worktree_tab(Some(kind)), window, cx);
    }

    /// A new pane beside the one in front, holding a tab.
    fn split_pane_with(&mut self, tab: PaneTab, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
        let Some(anchor) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            return;
        };
        let new_pane = Pane::new(Some(tab));
        let tree = tree.adding_pane(&new_pane, &anchor);
        self.focused_panes.insert(path.clone(), new_pane.id.clone());
        self.maximized_panes.remove(&path);
        self.set_tree(tree, window, cx);
    }

    /// Make an empty pane beside the one in front and go to it, for what
    /// is opened next.
    fn open_pane_beside(&mut self, before: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
        let Some(anchor) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            return;
        };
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
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
        // With one pane maximized there is nowhere to go.
        if self.maximized_panes.contains_key(&path) {
            return;
        }
        let panes = tree.all_panes();
        let current = self.current_pane(cx).map(|pane| pane.id.clone());
        let index =
            panes.iter().position(|pane| Some(pane.id.as_str()) == current.as_deref()).unwrap_or(0);
        let next =
            panes[(index as isize + step).rem_euclid(panes.len() as isize) as usize].id.clone();
        self.focused_panes.insert(path, next);
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    fn toggle_maximize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if self.maximized_panes.remove(&path).is_none()
            && let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone())
        {
            self.maximized_panes.insert(path, pane_id);
        }
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    /// Show the plan the Claude session in front is working to, if it has
    /// written one. The transcript is read off the main thread.
    fn open_current_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(worktree), Some(tab)) = (
            self.selected.clone(),
            self.current_pane(cx).and_then(|pane| pane.selected_tab()).cloned(),
        ) else {
            return;
        };
        if tempest_core::hosts::is_host_path(&worktree) {
            return;
        }
        let (PaneTabKind::Claude, Some(session)) = (tab.kind, tab.session_id.clone()) else {
            self.notice.set("Open Current Plan is for a Claude tab with a session.".to_owned());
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
                    this.notice.set("This session has not written a plan.".to_owned());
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
                        this.notice.set(format!("Could not create {path}: {error}"));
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
        let Some(manager) = self.core.read(cx).manager.clone() else {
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
                    let settings = manager.repo_settings(&repo.path);
                    Ok::<_, tempest_core::vcs::VcsError>((repo, worktrees, settings))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A folder that is not a repository is ignored, as in tempest2.
                if let Ok((repo, worktrees, settings)) = added {
                    this.core.update(cx, |core, cx| {
                        core.show_added_repo(repo, worktrees, settings, cx);
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // --- Dividers & cross-window tab drag ---

    /// Global screen position of a point in `window`'s local coordinate space,
    /// using actual CoreGraphics global display origins so side-by-side monitors
    /// never collapse onto `(0, 0)`.
    fn global_cursor_pos(window: &Window, pos: Point<Pixels>, cx: &App) -> Point<Pixels> {
        let display_rects = resolve_display_rects(cx);
        let disp_uuid = window.display(cx).and_then(|d| d.uuid().ok()).map(|u| u.to_string());
        let (dx, dy) = disp_uuid
            .as_deref()
            .and_then(|uuid| display_rects.iter().find(|r| r.uuid.as_deref() == Some(uuid)))
            .map(|r| (r.x, r.y))
            .unwrap_or_else(|| {
                let o = window.display(cx).map(|d| d.bounds().origin).unwrap_or_default();
                (f32::from(o.x), f32::from(o.y))
            });
        let origin = window.bounds().origin;
        point(
            px(dx + f32::from(origin.x) + f32::from(pos.x)),
            px(dy + f32::from(origin.y) + f32::from(pos.y)),
        )
    }

    /// Find the frontmost *other* open Tempest window whose cached frame contains
    /// `cursor_global`. Returns `(window_id, handle, worktree)`.
    fn hit_test_other_window(
        &self,
        cursor_global: Point<Pixels>,
        cx: &App,
    ) -> Option<(String, AnyWindowHandle, Option<String>)> {
        let core = self.core.read(cx);
        let display_rects = resolve_display_rects(cx);
        let candidates: Vec<_> = core
            .windows
            .iter()
            .filter(|w| w.id != self.window_id)
            .filter_map(|w| {
                let frame = w.frame.as_ref()?;
                Some((
                    w.last_active_seq,
                    w.id.clone(),
                    w.handle,
                    w.worktree.clone(),
                    w.display_uuid.clone(),
                    frame.clone(),
                ))
            })
            .collect();
        hit_test_window_frames(
            f32::from(cursor_global.x),
            f32::from(cursor_global.y),
            &candidates,
            &display_rects,
        )
    }

    /// Build `WindowOptions` placing a torn-off detached window near `cursor_global`
    /// on the display that actually contains it in global coordinates.
    fn detached_window_options_at(cursor_global: Point<Pixels>, cx: &App) -> WindowOptions {
        let display_rects = resolve_display_rects(cx);
        let primary_id = cx.primary_display().map(|d| d.id());
        let (display_id, local_origin) = detached_frame_for_cursor(
            f32::from(cursor_global.x),
            f32::from(cursor_global.y),
            &display_rects,
            primary_id,
        );
        let rect = Bounds::new(
            point(px(local_origin.x), px(local_origin.y)),
            size(px(local_origin.width), px(local_origin.height)),
        );
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(rect)),
            display_id,
            app_id: Some(tempest_core::config::app_id().to_owned()),
            ..gpui_kit::component::TitleBar::window_options()
        }
    }

    /// Drag-wide capture listener (fires even after the pointer leaves this
    /// window's hitbox) so cross-window drop targets highlight live and fast
    /// drags out of the window always mark `tab_drag_active`.
    fn on_tab_drag_move(
        &mut self,
        event: &DragMoveEvent<DraggedTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dragged = event.drag(cx).clone();
        self.tab_drag_candidate = Some(dragged);
        self.tab_drag_active = true;
        let pos = event.event.position;
        let bounds = window.bounds();
        let margin = px(12.);
        let outside = pos.x < -margin
            || pos.y < -margin
            || pos.x > bounds.size.width + margin
            || pos.y > bounds.size.height + margin;
        let next_target = if outside {
            let cursor = Self::global_cursor_pos(window, pos, cx);
            self.hit_test_other_window(cursor, cx)
                .filter(|(_, _, wt)| wt.is_none() || *wt == self.selected)
                .map(|(_, handle, _)| handle)
        } else {
            None
        };
        if self.core.read(cx).cross_window_drag_target != next_target {
            self.core.update(cx, |core, cx| {
                core.cross_window_drag_target = next_target;
                cx.notify();
            });
        }
    }

    fn drag_divider(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Cross-window tab drag feedback while dragging a tab outside this window.
        if self.tab_drag_candidate.is_some() {
            if cx.has_active_drag() {
                self.tab_drag_active = true;
                let bounds = window.bounds();
                let margin = px(12.);
                let outside = event.position.x < -margin
                    || event.position.y < -margin
                    || event.position.x > bounds.size.width + margin
                    || event.position.y > bounds.size.height + margin;
                let next_target = if outside {
                    let cursor = Self::global_cursor_pos(window, event.position, cx);
                    self.hit_test_other_window(cursor, cx)
                        .filter(|(_, _, wt)| wt.is_none() || *wt == self.selected)
                        .map(|(_, handle, _)| handle)
                } else {
                    None
                };
                if self.core.read(cx).cross_window_drag_target != next_target {
                    self.core.update(cx, |core, cx| {
                        core.cross_window_drag_target = next_target;
                        cx.notify();
                    });
                }
            } else if event.pressed_button != Some(MouseButton::Left) {
                self.tab_drag_candidate = None;
                self.tab_drag_active = false;
                if self.core.read(cx).cross_window_drag_target.is_some() {
                    self.core.update(cx, |core, cx| {
                        core.cross_window_drag_target = None;
                        cx.notify();
                    });
                }
            }
        }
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
        if let Some(path) = self.selected.clone() {
            let win_id = self.window_id.clone();
            let detached = self.detached;
            self.core.update(cx, |core, cx| {
                if detached {
                    if let Some(w) = core.window_by_id_mut(&win_id)
                        && let Some(tree) = w.detached_tree.as_ref()
                    {
                        w.detached_tree =
                            Some(tree.dragging_divider(&split_id, index, delta as f64));
                        cx.notify();
                    }
                } else if let Some(tree) = core.trees.get(&path) {
                    let tree = tree.dragging_divider(&split_id, index, delta as f64);
                    core.trees.insert(path, tree);
                    cx.notify();
                }
            });
            cx.notify();
        }
    }

    fn end_divider_drag(&mut self, cx: &mut Context<Self>) {
        self.tab_drag_candidate = None;
        self.tab_drag_active = false;
        if self.core.read(cx).cross_window_drag_target.is_some() {
            self.core.update(cx, |core, cx| {
                core.cross_window_drag_target = None;
                cx.notify();
            });
        }
        if self.run_pane_drag.take().is_some() | self.edge_drag.take().is_some() {
            self.sync_window_record(cx);
            self.save_layout(cx);
        }
        if self.divider_drag.take().is_some()
            && let Some(path) = self.selected.clone()
        {
            if self.detached {
                self.core.update(cx, |core, cx| core.sync_session_windows(cx));
            } else {
                self.save_tree(&path, cx);
            }
        }
    }

    /// Handle releasing the mouse outside this window: drop a dragged tab onto
    /// another open Tempest window or tear it out into a new detached window.
    fn on_mouse_up_outside(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = std::mem::take(&mut self.tab_drag_active) || cx.has_active_drag();
        let candidate = self.tab_drag_candidate.take();
        if self.core.read(cx).cross_window_drag_target.is_some() {
            self.core.update(cx, |core, cx| {
                core.cross_window_drag_target = None;
                cx.notify();
            });
        }
        self.end_divider_drag(cx);
        let Some(dragged) = candidate.filter(|_| was_active) else {
            return;
        };
        let bounds = window.bounds();
        let margin = px(12.);
        let outside = event.position.x < -margin
            || event.position.y < -margin
            || event.position.x > bounds.size.width + margin
            || event.position.y > bounds.size.height + margin;
        if !outside {
            return;
        }
        let cursor = Self::global_cursor_pos(window, event.position, cx);
        if let Some((target_id, _, target_wt)) = self.hit_test_other_window(cursor, cx) {
            if target_wt.is_none() || target_wt == self.selected {
                let src_id = self.window_id.clone();
                self.core.update(cx, |core, cx| {
                    core.move_tab_between_windows(
                        &src_id,
                        &dragged.pane_id,
                        &dragged.tab_id,
                        &target_id,
                        None,
                        None,
                        None,
                        cx,
                    );
                });
            } else {
                self.notice.set(
                    "Tabs can only be dragged into a window showing the same worktree.".to_owned(),
                );
                cx.notify();
            }
            return;
        }
        let opts = Self::detached_window_options_at(cursor, cx);
        self.move_tab_to_new_window(&dragged.pane_id, &dragged.tab_id, Some(opts), cx);
    }

    fn toggle_repo(&mut self, repo_id: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.toggle_repo(repo_id, cx));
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

    /// Toggle automatic ticket pickup for `repo`, or explain how to set
    /// it up when it has not been configured yet.
    pub(super) fn toggle_repo_linear_auto_pickup(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.core.read(cx).linear_auto_toggle_state(&repo.path) {
            linear_auto::LinearAutoToggleState::Unconfigured => {
                self.open_dialog(dialogs::Dialog::LinearAutoNotConfigured { repo }, window, cx);
            }
            linear_auto::LinearAutoToggleState::Disabled => {
                let result = self.core.update(cx, |core, cx| {
                    core.set_repo_linear_auto_pickup(repo.path.clone(), true, cx)
                });
                if let Err(error) = result {
                    self.open_repo_settings_tracker(repo, window, cx);
                    self.fail_dialog(error, cx);
                }
            }
            linear_auto::LinearAutoToggleState::Enabled { .. } => {
                let _ = self.core.update(cx, |core, cx| {
                    core.set_repo_linear_auto_pickup(repo.path.clone(), false, cx)
                });
            }
        }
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
        let (loaded, repos, worktrees_map, worktree_order) = {
            let core = self.core.read(cx);
            (
                core.manager.is_some(),
                core.repos.clone(),
                core.worktrees.clone(),
                core.worktree_order(),
            )
        };
        let manual_order = worktree_order == WorktreeOrder::Manual;
        let view = cx.entity().downgrade();
        let searching_worktrees =
            self.palette.as_ref().is_some_and(|palette| palette.worktrees.is_some());
        list = list.child(
            div()
                .px_2()
                .h(px(22.))
                .flex()
                .items_center()
                .gap_0p5()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme::overlay())
                .child(div().flex_1().min_w_0().truncate().child("WORKTREES"))
                .child(
                    div().debug_selector(|| "sidebar-worktree-search".to_owned()).child(
                        Button::new("sidebar-worktree-search")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Search)
                            .toggled(searching_worktrees)
                            .tooltip("Search Worktrees")
                            .accessibility_label("Search Worktrees")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_worktree_palette(window, cx);
                            })),
                    ),
                )
                .child(
                    div().debug_selector(|| "sidebar-worktree-order".to_owned()).child(
                        Button::new("sidebar-worktree-order")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowUpDown)
                            .label(worktree_order.label())
                            .tooltip(format!("Order worktrees: {}", worktree_order.label()))
                            .dropdown_menu(move |mut menu, _, _| {
                                for choice in WorktreeOrder::ALL {
                                    let view = view.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(choice.label())
                                            .checked(choice == worktree_order)
                                            .on_click(move |_, window, cx| {
                                                let view = view.clone();
                                                window.defer(cx, move |_, cx| {
                                                    let _ = view.update(cx, |this, cx| {
                                                        this.set_worktree_order(choice, cx);
                                                    });
                                                });
                                            }),
                                    );
                                }
                                menu
                            }),
                    ),
                ),
        );
        if !loaded {
            list = list.child(div().p_2().text_color(theme::overlay()).child("Loading…"));
        } else if repos.is_empty() {
            list =
                list.child(div().p_2().text_color(theme::overlay()).child("No repositories yet."));
        }
        for (index, repo) in repos.iter().enumerate() {
            let repo_id = repo.id.clone();
            let worktrees = worktrees_map.get(&repo.id).map(Vec::as_slice).unwrap_or_default();
            let listed = {
                let core = self.core.read(cx);
                let host_count: usize = core
                    .host_folders
                    .repos_linked_to(&repo.path)
                    .map(|there| core.host_folders.worktrees_of(there).len())
                    .sum();
                worktrees.len() + host_count + core.cloud_worktrees.of_repo(&repo.path).count()
            };
            let (linear_auto_badge, linear_toggle) = {
                let core = self.core.read(cx);
                let badge =
                    core.repo_settings.get(&repo.path).and_then(RepoSettings::auto_pickup).map(
                        |(tracker, cfg)| {
                            let active = core.taken_ticket_places(repo);
                            let max = cfg.effective_max_concurrent();
                            let has_err = core
                                .linear_auto
                                .status
                                .get(&repo.path)
                                .is_some_and(linear_auto::RepoPickupStatus::has_errors);
                            let paused = core.auto_pickup_paused(tracker);
                            (active, max, has_err, paused)
                        },
                    );
                let toggle = linear_auto_toggle_presentation(
                    core.repo_tracker(&repo.path),
                    core.linear_auto_toggle_state(&repo.path),
                );
                (badge, toggle)
            };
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
                            this.clear_sidebar_menus();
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
                    .when(!repo.is_expanded && listed > 0, |row| {
                        row.child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme::overlay())
                                .child(listed.to_string()),
                        )
                    })
                    .children(linear_auto_badge.map(|(active, max, has_err, paused)| {
                        let color = if has_err {
                            theme::red()
                        } else if paused {
                            theme::overlay()
                        } else {
                            theme::blue()
                        };
                        let text = if paused {
                            "Auto (paused)".to_owned()
                        } else {
                            format!("Auto {active}/{max}")
                        };
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(10.))
                            .text_color(color)
                            .child(text)
                    }))
                    .child({
                        let repo_for_click = repo.clone();
                        let repo_for_right_click = repo.clone();
                        let selector_id = repo.id.clone();
                        let hover_color = linear_toggle.hover_color;
                        let tooltip = linear_toggle.tooltip;
                        div()
                            .id(SharedString::from(format!("linear-auto-toggle-{}", repo.id)))
                            .debug_selector(move || {
                                format!("repo-linear-auto-toggle-{selector_id}")
                            })
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .text_color(linear_toggle.color)
                            .when(!linear_toggle.always_visible, |button| {
                                button
                                    .invisible()
                                    .group_hover(group.clone(), |style| style.visible())
                            })
                            .hover(move |style| style.bg(theme::surface1()).text_color(hover_color))
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.clear_sidebar_menus();
                                    this.open_repo_settings_tracker(
                                        repo_for_right_click.clone(),
                                        window,
                                        cx,
                                    );
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.toggle_repo_linear_auto_pickup(
                                    repo_for_click.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child(Icon::new(linear_toggle.icon).with_size(px(12.)))
                    })
                    .child({
                        let repo_id = repo.id.clone();
                        div()
                            .id(SharedString::from(format!("new-worktree-{}", repo.id)))
                            .debug_selector({
                                let id = repo.id.clone();
                                move || format!("new-worktree-{id}")
                            })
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
            // Partition all worktree types under this repository into visible
            // and hidden, ordering local, linked SSH host, and cloud worktrees
            // together in each section.
            let (local_hidden, local_shown): (Vec<&Worktree>, Vec<&Worktree>) =
                worktrees.iter().partition(|worktree| self.is_worktree_hidden(&worktree.path, cx));
            // The Gardener's worktrees get a group of their own below the rest.
            let (gardening, local_shown): (Vec<&Worktree>, Vec<&Worktree>) =
                local_shown.into_iter().partition(|worktree| {
                    tempest_core::arch::gardener::is_gardener_worktree(&worktree.path)
                });
            let on_hosts: Vec<_> = {
                let kept = &self.core.read(cx).host_folders;
                kept.repos_linked_to(&repo.path)
                    .flat_map(|there| kept.worktrees_of(there))
                    .cloned()
                    .collect()
            };
            let mut visible_items: Vec<(String, SidebarWorktreeItem)> =
                Vec::with_capacity(local_shown.len() + on_hosts.len());
            let mut hidden_items: Vec<(String, SidebarWorktreeItem)> =
                Vec::with_capacity(local_hidden.len());
            for worktree in local_shown {
                visible_items
                    .push((worktree.path.clone(), SidebarWorktreeItem::Local(worktree.clone())));
            }
            for worktree in local_hidden {
                hidden_items
                    .push((worktree.path.clone(), SidebarWorktreeItem::Local(worktree.clone())));
            }
            for folder in on_hosts {
                let path = folder.worktree_path();
                let target = if self.is_worktree_hidden(&path, cx) {
                    &mut hidden_items
                } else {
                    &mut visible_items
                };
                target.push((path, SidebarWorktreeItem::Host(folder)));
            }
            for session in self.core.read(cx).cloud_worktrees.of_repo(&repo.path) {
                let path = session.worktree_path();
                let target = if self.is_worktree_hidden(&path, cx) {
                    &mut hidden_items
                } else {
                    &mut visible_items
                };
                target.push((path, SidebarWorktreeItem::Cloud(session.clone())));
            }
            let ordered_visible: Vec<SidebarWorktreeItem> = {
                let core = self.core.read(cx);
                core.ordered_worktree_items_for(&repo.path, &visible_items, |(path, _)| {
                    path.as_str()
                })
                .into_iter()
                .map(|(_, item)| item.clone())
                .collect()
            };
            for item in &ordered_visible {
                match item {
                    SidebarWorktreeItem::Local(worktree) => {
                        list = list.child(self.render_worktree_row(
                            worktree,
                            &repo.path,
                            manual_order,
                            cx,
                        ));
                    }
                    SidebarWorktreeItem::Host(folder) => {
                        list = list.child(self.render_host_folder(
                            folder,
                            true,
                            px(26.),
                            Some(&repo.path),
                            manual_order,
                            cx,
                        ));
                    }
                    SidebarWorktreeItem::Cloud(session) => {
                        list = list.child(self.render_cloud_worktree(
                            session,
                            &repo.path,
                            manual_order,
                            cx,
                        ));
                    }
                }
            }
            if !gardening.is_empty() {
                list = list.child(self.render_gardening_group(&repo.path, &gardening, cx));
            }
            let ordered_hidden: Vec<SidebarWorktreeItem> = {
                let core = self.core.read(cx);
                core.ordered_worktree_items_for(&repo.path, &hidden_items, |(path, _)| {
                    path.as_str()
                })
                .into_iter()
                .map(|(_, item)| item.clone())
                .collect()
            };
            if ordered_hidden.is_empty() {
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
                    .child(format!("Hidden  {}", ordered_hidden.len())),
            );
            if open {
                for item in &ordered_hidden {
                    let row = match item {
                        SidebarWorktreeItem::Local(worktree) => self
                            .render_worktree_row(worktree, &repo.path, manual_order, cx)
                            .into_any_element(),
                        SidebarWorktreeItem::Host(folder) => self.render_host_folder(
                            folder,
                            true,
                            px(26.),
                            Some(&repo.path),
                            manual_order,
                            cx,
                        ),
                        SidebarWorktreeItem::Cloud(session) => {
                            self.render_cloud_worktree(session, &repo.path, manual_order, cx)
                        }
                    };
                    list = list.child(div().opacity(0.6).child(row));
                }
            }
        }

        let list = list.children(self.render_hosts(cx));
        div().size_full().flex().flex_col().child(list).into_any_element()
    }

    /// Dismiss any open sidebar context menu so only one can show at a time.
    pub(super) fn clear_sidebar_menus(&mut self) {
        self.context_menu = None;
        self.cloud_menu = None;
        self.host_menu = None;
        self.repo_menu = None;
    }

    /// Key used in `hidden_shown` for an unlinked SSH host repo or plain host
    /// folder section when revealing a hidden host worktree.
    fn host_hidden_section_key(&self, worktree_path: &str, cx: &App) -> Option<String> {
        let core = self.core.read(cx);
        let folder = core.host_folders.find(worktree_path)?;
        match &folder.repo {
            Some(repo) => Some(format!("host-repo-{}-{repo}", folder.machine)),
            None => Some(format!("host-plain-{}", folder.machine)),
        }
    }

    /// Whether a worktree has been put out of the way in the sidebar.
    pub(crate) fn is_worktree_hidden(&self, worktree_path: &str, cx: &App) -> bool {
        self.core.read(cx).is_worktree_hidden(worktree_path)
    }

    /// Put a worktree out of the way in the sidebar, or bring it back.
    /// It goes on as before: only where it is listed changes.
    pub(crate) fn set_worktree_hidden(
        &mut self,
        worktree_path: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| core.set_worktree_hidden(worktree_path, hidden, cx));
        cx.notify();
    }

    /// Change how worktrees under each repository are ordered in the sidebar.
    pub(super) fn set_worktree_order(&mut self, order: WorktreeOrder, cx: &mut Context<Self>) {
        self.change_config(|config| config.worktree_order = Some(order), cx);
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
        let moved = self.core.update(cx, |core, cx| {
            core.reorder_worktree(group_key, dragged_path, target_path, place_after, cx)
        });
        if moved {
            cx.notify();
        }
        moved
    }

    /// Top or bottom half of a worktree row while a worktree drag is active:
    /// accepts only another worktree from the same repository group and
    /// visibility section, and draws an insertion bar along the edge where it
    /// will land.
    pub(super) fn worktree_drop_zone(
        &self,
        selector_key: &str,
        group_key: &str,
        worktree_path: &str,
        place_after: bool,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let selector_id = selector_key.to_owned();
        let can_core = self.core.clone();
        let can_group = group_key.to_owned();
        let can_path = worktree_path.to_owned();
        let drop_group = group_key.to_owned();
        let drop_path = worktree_path.to_owned();
        div()
            .debug_selector(move || {
                format!(
                    "worktree-drop-{}-{selector_id}",
                    if place_after { "after" } else { "before" }
                )
            })
            .absolute()
            .left_0()
            .right_0()
            .h(relative(0.5))
            .map(|zone| if place_after { zone.bottom_0() } else { zone.top_0() })
            .can_drop(move |dragged, _, cx| {
                dragged.downcast_ref::<DraggedWorktree>().is_some_and(|d| {
                    if d.group_key != can_group || d.worktree_path == can_path {
                        return false;
                    }
                    let core = can_core.read(cx);
                    core.is_worktree_hidden(&d.worktree_path) == core.is_worktree_hidden(&can_path)
                })
            })
            .drag_over::<DraggedWorktree>(move |style, _, _, _| {
                if place_after {
                    style.border_b_2().border_color(theme::blue())
                } else {
                    style.border_t_2().border_color(theme::blue())
                }
            })
            .on_drop(cx.listener(move |this, dragged: &DraggedWorktree, _, cx| {
                cx.stop_propagation();
                if dragged.group_key == drop_group {
                    this.reorder_worktree(
                        &dragged.group_key,
                        &dragged.worktree_path,
                        &drop_path,
                        place_after,
                        cx,
                    );
                }
            }))
    }

    /// Open a pull request or issue clicked in the left sidebar: plain click opens it
    /// in a Tempest browser tab (switching to or activating that worktree's
    /// window); Command-click (Ctrl-click on Linux) opens it in the OS default
    /// browser without disturbing the current worktree.
    pub(super) fn open_sidebar_link(
        &mut self,
        worktree_path: &str,
        url: &str,
        event: &gpui_kit::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(safe) = tempest_core::pr::checks::safe_http_url(url) else {
            return;
        };
        if tempest_ui::keys::command_held(&event.modifiers()) {
            cx.open_url(safe);
            return;
        }
        let owner = self
            .core
            .read(cx)
            .primary_window_for(worktree_path)
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()));
        if let Some((handle, view)) = owner {
            let path = worktree_path.to_owned();
            let url = safe.to_owned();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_window, cx| {
                    other_window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.open_sidebar_link_in_browser_here(&path, &url, other_window, cx);
                    });
                });
            });
            return;
        }
        self.open_sidebar_link_in_browser_here(worktree_path, safe, window, cx);
    }

    fn open_sidebar_link_in_browser_here(
        &mut self,
        worktree_path: &str,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_deref() != Some(worktree_path) {
            self.select_worktree(worktree_path, window, cx);
        } else {
            self.managing = None;
            self.fan_out_view = None;
            self.scheduled_work = None;
            self.claude_cloud = None;
            self.change_reviews = None;
            self.architecture = None;
        }
        if self.pr_review_open {
            self.set_pr_review_open(false, window, cx);
        }
        if self.pr_triage_open {
            self.set_pr_triage_open(false, window, cx);
        }
        self.vcs_mode.remove(worktree_path);
        self.open_in_browser_tab(url, window, cx);
    }

    fn sidebar_pr_tooltip(pr: &pr_watch::SidebarPr) -> String {
        let cmd = if cfg!(target_os = "macos") { "⌘-click" } else { "Ctrl-click" };
        let draft = if pr.is_draft { " (Draft)" } else { "" };
        if pr.title.is_empty() {
            format!("PR #{}{draft} — Click to open, {cmd} for default browser", pr.number)
        } else {
            format!(
                "PR #{}{draft}: {} — Click to open, {cmd} for default browser",
                pr.number, pr.title
            )
        }
    }

    /// The tag naming a worktree's linked issue, under its name in the left
    /// sidebar. It opens the issue, unless its address is not a web address.
    fn render_sidebar_issue_tag(
        &self,
        worktree_id: &str,
        worktree_path: &str,
        issue: &tempest_core::issue::LinkedIssue,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tag_id = format!("worktree-issue-{worktree_id}");
        let sel_id = tag_id.clone();
        let tag = div()
            .id(SharedString::from(tag_id))
            .debug_selector(move || sel_id.clone())
            .flex_none()
            .px_1()
            .rounded_sm()
            .bg(theme::surface0())
            .text_size(px(10.))
            .text_color(theme::blue())
            .child(issue.label());
        if tempest_core::pr::checks::safe_http_url(&issue.url).is_none() {
            return tag.into_any_element();
        }
        let cmd = if cfg!(target_os = "macos") { "⌘-click" } else { "Ctrl-click" };
        let title = tempest_core::issue::one_line(&issue.title);
        let title = if title.is_empty() { title } else { format!(": {title}") };
        let tip = format!("{}{title} — Click to open, {cmd} for default browser", issue.label());
        let wt_path = worktree_path.to_owned();
        let url = issue.url.clone();
        tag.cursor_pointer()
            .hover(|style| style.bg(theme::surface1()))
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                cx.stop_propagation();
                this.open_sidebar_link(&wt_path, &url, event, window, cx);
            }))
            .into_any_element()
    }

    /// Compact pull request badge for a worktree row in the left sidebar:
    /// shows `#N` for a single open PR (click to open in Tempest, Command-click
    /// for OS default browser) or `N PRs` when multiple open PRs exist (click
    /// to reveal/hide them below the row).
    fn render_sidebar_pr_badge(
        &self,
        worktree_id: &str,
        worktree_path: &str,
        open_prs: &[pr_watch::SidebarPr],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if open_prs.is_empty() {
            return None;
        }
        if open_prs.len() == 1 {
            let pr = &open_prs[0];
            let color = if pr.is_draft { theme::overlay() } else { theme::green() };
            let badge_id = format!("worktree-pr-{worktree_id}");
            let sel_id = badge_id.clone();
            let tip = Self::sidebar_pr_tooltip(pr);
            let wt_path = worktree_path.to_owned();
            let pr_url = pr.url.clone();
            return Some(
                div()
                    .id(SharedString::from(badge_id))
                    .debug_selector(move || sel_id.clone())
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(theme::surface1())
                    .text_size(px(10.))
                    .text_color(color)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_sidebar_link(&wt_path, &pr_url, event, window, cx);
                    }))
                    .child(Icon::new(IconName::GitPullRequest).with_size(px(10.)).text_color(color))
                    .child(format!("#{}", pr.number))
                    .into_any_element(),
            );
        }
        let expanded = self.expanded_pr_worktrees.contains(worktree_path);
        let color =
            if open_prs.iter().all(|pr| pr.is_draft) { theme::overlay() } else { theme::green() };
        let badge_id = format!("worktree-prs-{worktree_id}");
        let sel_id = badge_id.clone();
        let tip = format!(
            "{} open PRs — Click to {}",
            open_prs.len(),
            if expanded { "hide" } else { "reveal all" }
        );
        let wt_path = worktree_path.to_owned();
        Some(
            div()
                .id(SharedString::from(badge_id))
                .debug_selector(move || sel_id.clone())
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .px_1p5()
                .rounded_sm()
                .border_1()
                .border_color(theme::surface1())
                .when(expanded, |el| el.bg(theme::surface1()))
                .text_size(px(10.))
                .text_color(color)
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface1()))
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if !this.expanded_pr_worktrees.remove(&wt_path) {
                        this.expanded_pr_worktrees.insert(wt_path.clone());
                    }
                    cx.notify();
                }))
                .child(Icon::new(IconName::GitPullRequest).with_size(px(10.)).text_color(color))
                .child(format!("{} PRs", open_prs.len()))
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .with_size(px(9.))
                    .text_color(theme::overlay()),
                )
                .into_any_element(),
        )
    }

    /// Expanded list of all open pull requests under a worktree row when it has
    /// multiple open PRs and the user clicked the multi-PR indicator.
    fn render_sidebar_expanded_prs(
        &self,
        worktree_id: &str,
        worktree_path: &str,
        open_prs: &[pr_watch::SidebarPr],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if open_prs.len() <= 1 || !self.expanded_pr_worktrees.contains(worktree_path) {
            return None;
        }
        let container_sel = format!("worktree-prs-list-{worktree_id}");
        let mut list = div()
            .debug_selector(move || container_sel.clone())
            .mt_0p5()
            .pl_1p5()
            .border_l_2()
            .border_color(theme::surface1())
            .flex()
            .flex_col()
            .gap_0p5();
        for (index, pr) in open_prs.iter().enumerate() {
            let color = if pr.is_draft { theme::overlay() } else { theme::green() };
            let item_id = format!("worktree-pr-item-{worktree_id}-{index}-{}", pr.number);
            let sel_id = format!("worktree-pr-item-{worktree_id}-{}", pr.number);
            let tip = Self::sidebar_pr_tooltip(pr);
            let wt_path = worktree_path.to_owned();
            let pr_url = pr.url.clone();
            let row = div()
                .id(SharedString::from(item_id))
                .debug_selector(move || sel_id.clone())
                .h(px(18.))
                .px_1()
                .rounded_sm()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(11.))
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface1()))
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_sidebar_link(&wt_path, &pr_url, event, window, cx);
                }))
                .child(
                    Icon::new(IconName::GitPullRequest)
                        .with_size(px(10.))
                        .flex_none()
                        .text_color(color),
                )
                .child(div().flex_none().text_color(color).child(format!("#{}", pr.number)))
                .when(!pr.title.is_empty(), |row| {
                    row.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme::subtext1())
                            .child(pr.title.clone()),
                    )
                })
                .when(pr.title.is_empty() && pr.is_draft, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child("draft"),
                    )
                });
            list = list.child(row);
        }
        Some(list.into_any_element())
    }

    /// A worktree under its repository: a dot for how its agents are
    /// doing, its title (or failing one its name) and what has changed, and
    /// under them its branch.
    fn render_worktree_row(
        &self,
        worktree: &Worktree,
        group_key: &str,
        manual_order: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.selected.as_deref() == Some(worktree.path.as_str());
        let (info, activity, linked_issue, open_in_other_window, moved_to_host, open_prs) = {
            let core = self.core.read(cx);
            (
                core.sidebar_info.get(&worktree.path).cloned(),
                core.worktree_activity(&worktree.path),
                core.issue_links.get(&worktree.path).cloned(),
                core.primary_window_for(&worktree.path).is_some_and(|w| w.id != self.window_id),
                core.moved_worktrees.get(&worktree.path).cloned(),
                core.sidebar_open_prs(&worktree.path),
            )
        };
        let path = worktree.path.clone();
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
        let stats =
            info.as_ref().and_then(|info| info.diff_stats).filter(|stats| stats.files_changed > 0);
        // Under a title, a worktree with no branch to show still says which
        // one it is, by its folder.
        let branch = info
            .as_ref()
            .and_then(|info| info.bookmark_name.clone())
            .map(|branch| (IconName::GitBranch, branch))
            .or_else(|| {
                worktree.title.is_some().then(|| (IconName::Folder, worktree.name.clone()))
            });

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
                    this.clear_sidebar_menus();
                    this.context_menu = Some(dialogs::ContextMenu {
                        position: event.position,
                        worktree: worktree.clone(),
                    });
                    cx.notify();
                })
            })
            .when(manual_order, |row| {
                let dragged = DraggedWorktree {
                    group_key: group_key.to_owned(),
                    worktree_path: worktree.path.clone(),
                    label: worktree.label().to_owned(),
                };
                row.on_drag(dragged, |dragged, _, _, cx| {
                    let label = dragged.label.clone();
                    cx.new(|_| crate::terminal_view::DraggedFileLabel(label))
                })
                .when(cx.has_active_drag(), |row| {
                    row.child(self.worktree_drop_zone(
                        &worktree.id,
                        group_key,
                        &worktree.path,
                        false,
                        cx,
                    ))
                    .child(self.worktree_drop_zone(
                        &worktree.id,
                        group_key,
                        &worktree.path,
                        true,
                        cx,
                    ))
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
                            .when(open_in_other_window, |row| {
                                row.child(
                                    Icon::new(IconName::ExternalLink)
                                        .with_size(px(10.))
                                        .text_color(theme::overlay()),
                                )
                            })
                            .when(!open_prs.is_empty(), |row| {
                                row.children(self.render_sidebar_pr_badge(
                                    &worktree.id,
                                    &worktree.path,
                                    &open_prs,
                                    cx,
                                ))
                            })
                            .when(open_prs.is_empty(), |row| {
                                let stats_id = worktree.id.clone();
                                row.children(stats.map(|stats| {
                                    // In a box of their own, apart from the name.
                                    div()
                                        .debug_selector(move || {
                                            format!("worktree-diff-stats-{stats_id}")
                                        })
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
                                }))
                            }),
                    )
                    .when(branch.is_some() || linked_issue.is_some(), |col| {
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
                                    let (id, path) = (&worktree.id, &worktree.path);
                                    self.render_sidebar_issue_tag(id, path, &issue, cx)
                                })),
                        )
                    })
                    .children(self.render_sidebar_expanded_prs(
                        &worktree.id,
                        &worktree.path,
                        &open_prs,
                        cx,
                    ))
                    .children(self.render_sidebar_run_badge(&worktree.path, cx))
                    .children(moved_to_host.map(|moved| {
                        let jump_path = worktree.path.clone();
                        let worktree_id = worktree.id.clone();
                        let badge_id = format!("worktree-moved-{worktree_id}");
                        let sel_id = badge_id.clone();
                        div()
                            .id(SharedString::from(badge_id))
                            .debug_selector(move || sel_id.clone())
                            .mt_0p5()
                            .h(px(16.))
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .border_1()
                            .border_color(theme::surface1())
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(10.))
                            .text_color(theme::blue())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::surface1()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.jump_to_moved_host_worktree(&jump_path, window, cx);
                            }))
                            .child(Icon::new(IconName::Server).with_size(px(10.)))
                            .child(format!("Moved to {}", moved.machine))
                    })),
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
        let selected_index =
            pane.tabs.iter().position(|tab| Some(&tab.id) == pane.selected_tab_id.as_ref());
        let measured = self.tab_bar_widths.borrow().get(&pane.id).copied();
        let minimums = tab_minimums(
            measured.map(|width| f32::from(width) - NEW_TAB_ROOM),
            pane.tabs.len(),
            selected_index.is_some(),
        );
        // Remember how wide the bar is; when that changes, draw again so
        // the tabs fit it.
        let measure = {
            let widths = self.tab_bar_widths.clone();
            let (pane_id, view) = (pane.id.clone(), cx.entity_id());
            canvas(
                move |bounds, _, cx| {
                    let old = widths.borrow_mut().insert(pane_id, bounds.size.width);
                    if old != Some(bounds.size.width) {
                        // Deferred: a notification while drawing is lost.
                        cx.defer(move |cx| cx.notify(view));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        };
        let mut tab_bar = div()
            .id(SharedString::from(format!("tab-bar-{}", pane.id)))
            .debug_selector({
                let id = pane.id.clone();
                move || format!("tab-bar-{id}")
            })
            .h(px(28.))
            .flex_none()
            .flex()
            .items_center()
            // Tabs shrink to share the bar rather than run off its end.
            .min_w_0()
            .overflow_hidden()
            .relative()
            .child(measure)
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
            let tab_kind = tab.kind;
            let minimum = if selected { minimums.selected } else { minimums.other };
            let frame = TabFrame::for_minimum(minimum, selected);
            tab_bar = tab_bar.child(
                div()
                    .id(SharedString::from(format!("tab-{}", tab.id)))
                    .debug_selector({
                        let id = tab.id.clone();
                        move || format!("tab-{id}")
                    })
                    .group("tab")
                    .h_full()
                    // A tab shrinks when the bar is full, its label giving
                    // way first; the one in front keeps room for its close
                    // button, the others for their icon, while there is room.
                    .flex_shrink(1.)
                    .min_w(px(minimum))
                    .overflow_hidden()
                    .px(px(frame.padding))
                    .flex()
                    .items_center()
                    .gap(px(frame.gap))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .relative()
                    .when(frame.border, |tab| tab.border_r_1())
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
                    .tooltip({
                        let label = tab.label.clone();
                        move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(label.clone())
                                .build(window, cx)
                        }
                    })
                    .when(frame.icon, |tab| {
                        tab.child(
                            Icon::new(chrome::tab_icon(tab_kind))
                                .with_size(px(13.))
                                .flex_none()
                                .text_color(match (selected, on_dark) {
                                    (true, true) => theme::on_terminal(true),
                                    (true, false) => theme::subtext(),
                                    (false, _) => theme::overlay(),
                                }),
                        )
                    })
                    .on_mouse_down(MouseButton::Left, {
                        let candidate = DraggedTab {
                            pane_id: pane.id.clone(),
                            tab_id: tab.id.clone(),
                            label: tab.label.clone(),
                        };
                        cx.listener(move |this, _, _, _| {
                            this.tab_drag_candidate = Some(candidate.clone());
                            this.tab_drag_active = false;
                        })
                    })
                    .on_mouse_down(MouseButton::Right, {
                        let (pane_id, tab_id) = (pane.id.clone(), tab.id.clone());
                        cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.clear_sidebar_menus();
                            this.file_menu = None;
                            this.tab_menu = Some(TabMenu {
                                position: event.position,
                                pane_id: pane_id.clone(),
                                tab_id: tab_id.clone(),
                            });
                            cx.notify();
                        })
                    })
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
                    // Tabs are dragged to reorder them, to another pane, between
                    // windows, or out of the window into a new window.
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
                    // What follows the icon gives way as one, the label
                    // first, so the close button is never pushed out.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .flex_shrink(1.)
                            .overflow_hidden()
                            .children(self.core.read(cx).tab_activity(tab).map(|activity| {
                                div()
                                    .size(px(6.))
                                    .flex_none()
                                    .rounded_full()
                                    .bg(agents::activity_color(activity))
                            }))
                            .children(
                                self.core
                                    .read(cx)
                                    .editors
                                    .get(&tab.id)
                                    .filter(|editor| editor.read(cx).is_dirty())
                                    .map(|_| {
                                        div().flex_none().text_color(theme::subtext()).child("●")
                                    }),
                            )
                            .child(
                                div().min_w_0().flex_shrink(1.).truncate().child(tab.label.clone()),
                            )
                            // What the file has gained and lost since the last commit.
                            .children(
                                self.core
                                    .read(cx)
                                    .editors
                                    .get(&tab.id)
                                    .map(|editor| editor.read(cx).change_summary())
                                    .filter(|summary| *summary != (0, 0))
                                    .map(|(added, removed)| {
                                        div()
                                            .flex()
                                            .flex_none()
                                            .gap_1()
                                            .text_size(px(10.))
                                            .child(
                                                div()
                                                    .text_color(theme::green())
                                                    .child(format!("+{added}")),
                                            )
                                            .child(
                                                div()
                                                    .text_color(theme::red())
                                                    .child(format!("−{removed}")),
                                            )
                                    }),
                            )
                            .children(
                                tab.terminal_id
                                    .as_ref()
                                    .and_then(|id| self.core.read(cx).progress.get(id).copied())
                                    .map(|(state, value)| {
                                        let (text, color) = match state {
                                            ProgressState::Error => {
                                                (format!("{value}%"), theme::red())
                                            }
                                            ProgressState::Pause => {
                                                (format!("{value}%"), theme::overlay())
                                            }
                                            ProgressState::Indeterminate => {
                                                ("…".to_owned(), theme::blue())
                                            }
                                            _ => (format!("{value}%"), theme::blue()),
                                        };
                                        div()
                                            .flex_none()
                                            .text_size(px(10.))
                                            .text_color(color)
                                            .child(text)
                                    }),
                            )
                            .children(self.core.read(cx).browsers.get(&tab.id).and_then(|view| {
                                let view = view.read(cx);
                                match view.control_state() {
                                    tempest_core::browser::control::ControlState::AgentDriving(
                                        _,
                                    ) => Some(
                                        div()
                                            .flex_none()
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
                                            .flex_none()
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
                                            .flex_none()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(theme::surface1())
                                            .text_size(px(10.))
                                            .text_color(theme::subtext())
                                            .child("You"),
                                    ),
                                    _ => None,
                                }
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("close-{}", tab.id)))
                            .debug_selector({
                                let id = tab.id.clone();
                                move || format!("close-{id}")
                            })
                            .size(px(16.))
                            .flex_none()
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
            Some(tab) if self.is_builtin_editor(tab, cx) => {
                match self.core.read(cx).editors.get(&tab.id).cloned() {
                    Some(editor) => div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(div().flex_1().overflow_hidden().child(editor))
                        .children(self.render_lsp_status(tab, worktree_path, cx))
                        .into_any_element(),
                    None => div().into_any_element(),
                }
            }
            Some(tab) if tab.kind == PaneTabKind::KeymapHelp => self.render_keymap_help(cx),
            Some(tab)
                if matches!(
                    tab.kind,
                    PaneTabKind::Browser | PaneTabKind::MarkdownViewer | PaneTabKind::ImageViewer
                ) =>
            {
                match self.core.read(cx).browsers.get(&tab.id).cloned() {
                    Some(view) => view.into_any_element(),
                    None => div().into_any_element(),
                }
            }
            Some(tab) if tab.kind == PaneTabKind::HistoryViewer => {
                match self.core.read(cx).history_views.get(&tab.id).cloned() {
                    Some(view) => view.into_any_element(),
                    None => div().into_any_element(),
                }
            }
            Some(tab) => match self.terminal_for(tab, worktree_path, cx) {
                Some(terminal) => terminal.into_any_element(),
                None => {
                    let core = self.core.read(cx);
                    let message = if core.reconnecting {
                        "Reconnecting to herdr-core…".to_owned()
                    } else {
                        let launching = tab.terminal_id.as_ref().is_some_and(|id| {
                            core.launching.contains(&(worktree_path.to_owned(), id.clone()))
                        });
                        if let Some(error) = core.tab_errors.get(&tab.id) {
                            error.clone()
                        } else if launching {
                            format!("Starting {}…", tab.label)
                        } else if let Some(wait) = core.host_waiting_message(worktree_path, tab) {
                            wait
                        } else {
                            format!("{} tabs are not available in this build yet.", tab.label)
                        }
                    };
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme::overlay())
                        .child(message)
                        .into_any_element()
                }
            },
            None => div().into_any_element(),
        };

        let shows_terminal = pane.selected_tab().is_none_or(PaneTab::needs_terminal);
        // Active background `AgentDriving` tabs stay painted behind GPUI's
        // content in their pane for a short idle window so screenshots of
        // unselected tabs remain live without stealing focus (`docs/phase0-spikes.md`).
        let selected_id = pane.selected_tab().map(|t| t.id.as_str());
        let hidden_live_browsers: Vec<Entity<crate::browser_view::BrowserView>> = {
            let core = self.core.read(cx);
            pane.tabs
                .iter()
                .filter(|tab| {
                    tab.kind == PaneTabKind::Browser && Some(tab.id.as_str()) != selected_id
                })
                .filter_map(|tab| core.browsers.get(&tab.id))
                .filter(|view| view.read(cx).should_paint_behind())
                .cloned()
                .collect()
        };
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

    fn render_tab_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.tab_menu.as_ref()?;
        let can_pop_out = self.current_tree(cx).is_some_and(|(_, tree)| {
            tree.all_panes().iter().map(|p| p.tabs.len()).sum::<usize>() > 1
        });
        let is_editor_tab = self.current_tree(cx).is_some_and(|(_, tree)| {
            tree.find_pane(&menu.pane_id)
                .and_then(|pane| pane.tabs.iter().find(|tab| tab.id == menu.tab_id))
                .is_some_and(|tab| self.is_builtin_editor(tab, cx))
        });
        let editor_for_tab = self.core.read(cx).editors.get(&menu.tab_id).cloned();
        let (annotate_pane, annotate_tab) = (menu.pane_id.clone(), menu.tab_id.clone());
        let (move_pane, move_tab) = (menu.pane_id.clone(), menu.tab_id.clone());
        let (close_pane, close_tab) = (menu.pane_id.clone(), menu.tab_id.clone());
        let mut list = div()
            .min_w(px(190.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.tab_menu = None;
                cx.notify();
            }));
        if is_editor_tab || editor_for_tab.is_some() {
            let label = if editor_for_tab.as_ref().is_some_and(|e| e.read(cx).is_blame_open()) {
                "Close Git Annotate"
            } else {
                "Annotate with Git Blame"
            };
            list = list
                .child(
                    div()
                        .id("tab-menu-git-annotate")
                        .px_3()
                        .py_1p5()
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface1()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.tab_menu = None;
                            if let Some(editor) = &editor_for_tab {
                                editor.update(cx, |editor, cx| editor.toggle_git_annotate(cx));
                            } else {
                                this.select_tab(&annotate_pane, &annotate_tab, window, cx);
                                if let Some(editor) =
                                    this.core.read(cx).editors.get(&annotate_tab).cloned()
                                {
                                    editor.update(cx, |editor, cx| editor.toggle_git_annotate(cx));
                                }
                            }
                            cx.notify();
                        }))
                        .child(label),
                )
                .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()));
        }
        let list = list
            .child(
                div()
                    .id("tab-menu-move-new-window")
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .when(can_pop_out, |el| {
                        el.cursor_pointer().hover(|style| style.bg(theme::surface1())).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.tab_menu = None;
                                this.move_tab_to_new_window(&move_pane, &move_tab, None, cx);
                            }),
                        )
                    })
                    .when(!can_pop_out, |el| el.text_color(theme::overlay()))
                    .child("Move Tab to New Window"),
            )
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(
                div()
                    .id("tab-menu-close")
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tab_menu = None;
                        this.close_tab(&close_pane, &close_tab, window, cx);
                    }))
                    .child("Close Tab"),
            );
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    /// The window right of the activity bar when neither PR Review nor
    /// the Worktree Manager is covering it: the sidebar, the worktree's
    /// panes (or its Git view) with its toolbar and Run pane, and the
    /// Session panel.
    fn render_worktree_body(
        &mut self,
        body: gpui_kit::Div,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let current = self.current_tree(cx).map(|(path, tree)| (path.to_owned(), tree.clone()));
        let vcs = self.selected.clone().filter(|path| self.vcs_mode.contains(path));
        let main: AnyElement = match current {
            Some(_) if vcs.is_some() => self.render_vcs_view(&vcs.unwrap_or_default(), cx),
            Some((path, tree)) => {
                // Forget the tab bars of panes no longer drawn here; one
                // shown again is measured afresh.
                let panes = tree.all_panes();
                self.tab_bar_widths
                    .borrow_mut()
                    .retain(|id, _| panes.iter().any(|pane| &pane.id == id));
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
                .child(if self.core.read(cx).manager.is_some() { "Select a worktree" } else { "" })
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
                .children(
                    self.render_worktree_toolbar(cx)
                        .or_else(|| self.render_host_toolbar(cx))
                        .or_else(|| self.render_cloud_toolbar(cx)),
                )
                .children(self.render_host_helpers_banner(cx))
                .child(div().flex_1().min_h_0().w_full().overflow_hidden().child(main))
                .children(run_pane),
        )
        .children(
            self.session_panel
                .clone()
                .filter(|_| self.session_panel_visible && self.selected_cloud().is_none())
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
        self.tab_drag_candidate = None;
        self.tab_drag_active = false;
        self.core.update(cx, |core, _| {
            core.cross_window_drag_target = None;
        });
        let Some((path, tree)) = self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
        // A pane's only tab is already a pane of its own beside nothing.
        let alone = tree.find_pane(&dragged.pane_id).is_none_or(|pane| pane.tabs.len() <= 1);
        if tree.find_pane(beside).is_none() || (alone && dragged.pane_id == beside) {
            return;
        }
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

impl AppCore {
    /// What an editor needs to mark a session's changes.
    fn session_baseline(
        &self,
        request: tempest_history::insights::service::Request,
    ) -> crate::editor_view::SessionBaselineContext {
        crate::editor_view::SessionBaselineContext {
            host: self.host_session(&request.workspace_path),
            history: self.history.clone(),
            service: self.insights_service.clone(),
            request,
        }
    }

    pub(super) fn terminal_for(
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
        let on_cloud = tempest_core::cloud_worktrees::is_cloud_path(worktree_path);
        let repo_path = worktree
            .map(|worktree| worktree.repo_path.clone())
            .or_else(|| self.cloud_repo_path(worktree_path));
        let repo = repo_path.and_then(|path| self.repos.iter().find(|repo| repo.path == path));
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
        // What a cloud session's terminal shows runs on another machine, and
        // has no use for either.
        if !attaching_existing && !on_cloud {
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
        let cwd = if on_cloud {
            self.cloud_repo_path(worktree_path)
                .unwrap_or_else(|| tempest_core::config::home_dir().to_string_lossy().into_owned())
        } else {
            tab.shell_cwd.clone().unwrap_or_else(|| worktree_path.to_owned())
        };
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
                    restored: tab.scrollback_content.clone(),
                    attach_only: false,
                    expected_machine_id: None,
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
                if !self.live && self.test_zdotdir.is_none() && tab.kind == PaneTabKind::Shell {
                    Terminal::headless(tab.scrollback_content.clone(), size)
                } else {
                    let command = if self.live || self.test_zdotdir.is_some() {
                        launch.command
                    } else {
                        test_shell_command(launch.command)
                    };
                    if let Some(zdotdir) = &self.test_zdotdir {
                        launch
                            .env
                            .insert("ZDOTDIR".to_owned(), zdotdir.to_string_lossy().into_owned());
                    }
                    let options = SpawnOptions {
                        command,
                        env: launch.env.into_iter().collect(),
                        cwd: Some(PathBuf::from(cwd)),
                        restored_scrollback: tab.scrollback_content.clone(),
                        ..Default::default()
                    };
                    let (terminal, events, pending) = Terminal::spawn_deferred(options, size);
                    cx.background_executor().spawn(async move { pending.start() }).detach();
                    (terminal, events)
                }
                #[cfg(not(test))]
                {
                    let options = SpawnOptions {
                        command: launch.command,
                        env: launch.env.into_iter().collect(),
                        cwd: Some(PathBuf::from(cwd)),
                        restored_scrollback: tab.scrollback_content.clone(),
                        ..Default::default()
                    };
                    let (terminal, events, pending) = Terminal::spawn_deferred(options, size);
                    cx.background_executor().spawn(async move { pending.start() }).detach();
                    (terminal, events)
                }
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
}

/// Merge every tab from a detached window's pane tree back into the first pane
/// of its worktree's primary tree (skipping any duplicate tab ids).
fn merge_detached_tabs(primary: PaneNode, detached: PaneNode) -> PaneNode {
    let Some(target_pane_id) = primary.all_panes().first().map(|p| p.id.clone()) else {
        return detached;
    };
    let existing_ids: HashSet<String> =
        primary.all_panes().into_iter().flat_map(|p| p.tabs.iter().map(|t| t.id.clone())).collect();
    let incoming: Vec<PaneTab> = detached
        .all_panes()
        .into_iter()
        .flat_map(|p| p.tabs.iter().cloned())
        .filter(|t| !existing_ids.contains(&t.id))
        .collect();
    if incoming.is_empty() {
        return primary;
    }
    primary.updating_pane(&target_pane_id, &|pane| {
        let mut pane = pane.clone();
        if let Some(last) = incoming.last() {
            pane.selected_tab_id = Some(last.id.clone());
        }
        pane.tabs.extend(incoming.clone());
        pane
    })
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

/// A worktree row (local or SSH host) being dragged to reorder it inside its
/// repository group.
#[derive(Clone, Debug)]
pub(super) struct DraggedWorktree {
    pub(super) group_key: String,
    pub(super) worktree_path: String,
    pub(super) label: String,
}

/// One visible worktree row under a local repository heading: either a local
/// checkout, a linked SSH host worktree, or a Claude Cloud session.
#[derive(Clone)]
enum SidebarWorktreeItem {
    Local(Worktree),
    Host(tempest_core::hosts::HostFolder),
    Cloud(tempest_core::cloud_worktrees::CloudWorktree),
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

/// A tree without the PR Review (`PrDashboard`) tabs an earlier build
/// kept: PR Review covers the window now, and is not a tab.
fn without_pr_review_tabs(mut tree: PaneNode) -> PaneNode {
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
    use PaneTabKind::{Antigravity, Claude, Codex, Pi, Shell, Vibe};
    let kind = default.filter(|kind| matches!(kind, Claude | Pi | Codex | Antigravity | Vibe));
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
        self.sync_pr_review(window, cx);
        self.sync_pr_triage(window, cx);
        self.sync_worktree_manager(cx);
        self.sync_fan_out_view(cx);
        self.sync_scheduled_work(cx);
        self.sync_change_reviews(cx);
        if std::mem::take(&mut self.refocus) {
            self.focus_current_tab(window, cx);
        } else if let Some((want_path, want_tab)) = self.pending_terminal_focus.clone() {
            let still_selected = self.selected.as_deref() == Some(want_path.as_str())
                && self
                    .current_pane(cx)
                    .and_then(|pane| pane.selected_tab())
                    .is_some_and(|tab| tab.id == want_tab);
            if still_selected && self.focus.is_focused(window) {
                self.focus_current_tab(window, cx);
            } else {
                self.pending_terminal_focus = None;
            }
        }
        self.release_hidden_terminals(window.is_window_active(), cx);
        let find = self.render_find(window, cx);
        let palette = self.palette.as_ref().map(|palette| {
            let left = (window.viewport_size().width - px(560.)) / 2.;
            // A click on a row chooses it, as Enter does the selected one.
            // A file row stands for the file drawn in it, in this palette:
            // the list may have been replaced before the click comes.
            let shown_files: Vec<String> =
                palette.file_matches().iter().map(|found| found.file.clone()).collect();
            let shown_worktrees: Vec<String> = (0..palette.cached_worktree_matches().len())
                .filter_map(|index| palette.cached_worktree_path(index).map(str::to_owned))
                .collect();
            let files = palette.files.is_some();
            let worktrees = palette.worktrees.is_some();
            let drawn_in = palette.input.entity_id();
            let mut pick = |index: usize| -> crate::palette::OnClick {
                let file = shown_files.get(index).cloned();
                let worktree = shown_worktrees.get(index).cloned();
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
                    } else if worktrees {
                        palette.refresh_worktree_matches(cx);
                        let now = (0..palette.cached_worktree_matches().len())
                            .position(|at| palette.cached_worktree_path(at) == worktree.as_deref());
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
            } else if palette.worktrees.is_some() {
                palette.render_worktrees(&mut pick).into_any_element()
            } else {
                let matches = palette.matches(&is_available, cx);
                let query = palette.input.read(cx).value().to_string();
                let overrides = self.core.read(cx).keybinding_overrides.clone();
                palette.render(&matches, &query, overrides.as_ref(), &mut pick).into_any_element()
            };
            deferred(anchored().position(point(left, px(90.))).child(list)).with_priority(1)
        });

        let review = self.pr_review.clone().filter(|_| self.pr_review_open);
        let triage = self.pr_triage.clone().filter(|_| self.pr_triage_open);
        let covering = review
            .map(IntoElement::into_any_element)
            .or_else(|| triage.map(IntoElement::into_any_element))
            .or_else(|| self.managing.as_ref().map(worktree_manager::Managing::element))
            .or_else(|| self.fan_out_view.clone().map(IntoElement::into_any_element))
            .or_else(|| self.scheduled_work.clone().map(IntoElement::into_any_element))
            .or_else(|| self.claude_cloud.clone().map(IntoElement::into_any_element))
            .or_else(|| self.change_reviews.clone().map(IntoElement::into_any_element))
            .or_else(|| self.architecture.clone().map(IntoElement::into_any_element));
        let body = div().flex_1().min_h_0().w_full().flex().child(self.render_activity_bar(cx));
        let body = match covering {
            // PR Review and the Worktree Manager cover all but the
            // activity bar, which still leads back out of them.
            Some(cover) => body
                .child(div().flex_1().min_w_0().min_h_0().h_full().overflow_hidden().child(cover)),
            None => self.render_worktree_body(body, cx),
        };
        let is_drag_target =
            self.core.read(cx).cross_window_drag_target == Some(self.window_handle);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .text_color(theme::text())
            .when(is_drag_target, |el| el.border_2().border_color(theme::blue()))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key))
            .on_drag_move(cx.listener(Self::on_tab_drag_move))
            .on_mouse_move(cx.listener(Self::drag_divider))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.end_divider_drag(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up_outside))
            .child(self.render_title_bar(cx))
            .children(self.render_computer_bar(cx))
            .child(body)
            .child(self.render_status_bar(cx))
            .children(self.render_debug_card(cx))
            .children(self.render_settings(cx))
            .children(palette)
            .children(find)
            .children(self.render_context_menu(cx))
            .children(self.render_cloud_menu(cx))
            .children(self.render_host_menu(cx))
            .children(self.render_repo_menu(cx))
            .children(self.render_file_menu(cx))
            .children(self.render_tab_menu(cx))
            .children(self.render_notice(cx))
            .children(self.render_dialog(cx))
            .children(self.render_about(window, cx))
    }
}

/// Visual presentation for a repository's sidebar auto-pickup toggle.
#[derive(Clone, Debug)]
struct LinearAutoTogglePresentation {
    icon: IconName,
    color: gpui_kit::Hsla,
    hover_color: gpui_kit::Hsla,
    tooltip: SharedString,
    always_visible: bool,
}

/// Icon, colour, tooltip, and visibility for a repository's auto-pickup
/// toggle, which is for the tracker the repository has chosen.
fn linear_auto_toggle_presentation(
    tracker: IssueTracker,
    state: linear_auto::LinearAutoToggleState,
) -> LinearAutoTogglePresentation {
    match state {
        linear_auto::LinearAutoToggleState::Enabled { globally_paused: true, .. } => {
            LinearAutoTogglePresentation {
                icon: IconName::Zap,
                color: theme::overlay(),
                hover_color: theme::text(),
                tooltip: format!("Automatic {tracker} ticket pickup paused globally — click to disable for this repository (right-click for settings)").into(),
                always_visible: true,
            }
        }
        linear_auto::LinearAutoToggleState::Enabled { globally_paused: false, has_error: true } => {
            LinearAutoTogglePresentation {
                icon: IconName::Zap,
                color: theme::red(),
                hover_color: theme::red(),
                tooltip: format!("Automatic {tracker} ticket pickup enabled (error) — click to disable (right-click for settings)").into(),
                always_visible: true,
            }
        }
        linear_auto::LinearAutoToggleState::Enabled {
            globally_paused: false,
            has_error: false,
        } => LinearAutoTogglePresentation {
            icon: IconName::Zap,
            color: theme::blue(),
            hover_color: theme::blue(),
            tooltip: format!("Automatic {tracker} ticket pickup enabled — click to disable (right-click for settings)").into(),
            always_visible: true,
        },
        linear_auto::LinearAutoToggleState::Disabled => LinearAutoTogglePresentation {
            icon: IconName::ZapOff,
            color: theme::overlay(),
            hover_color: theme::text(),
            tooltip: format!("Automatic {tracker} ticket pickup disabled — click to enable (right-click for settings)").into(),
            always_visible: true,
        },
        linear_auto::LinearAutoToggleState::Unconfigured => LinearAutoTogglePresentation {
            icon: IconName::ZapOff,
            color: theme::overlay(),
            hover_color: theme::text(),
            tooltip: "Automatic ticket pickup not configured — click to set up".into(),
            always_visible: false,
        },
    }
}

#[cfg(test)]
impl AppView {
    pub(crate) fn is_about_open(&self) -> bool {
        self.about.is_some()
    }

    pub(crate) fn core_entity(&self) -> Entity<AppCore> {
        self.core.clone()
    }

    pub(crate) fn core_notice(&self, cx: &App) -> Option<String> {
        self.core.read(cx).notice.clone_text()
    }
}

/// Avoid sourcing the user's login/interactive startup files (`~/.zprofile`,
/// `~/.zshrc`, etc.) when non-live harness tests spawn local shells, scripts,
/// or stand-in agent binaries. Production runs (and `tempest-core` command
/// builder tests) still use the real `-l` / `-lic` login shells.
#[cfg(test)]
pub(super) fn test_shell_command(mut command: Vec<String>) -> Vec<String> {
    let shell = tempest_core::shell::login_shell();
    if command.first().map(String::as_str) == Some(shell) {
        let zsh = tempest_core::shell::is_zsh(shell);
        match (command.get(1).map(String::as_str), zsh) {
            (Some("-lic"), true) => command[1] = "-fc".to_owned(),
            (Some("-l"), true) => command[1] = "-f".to_owned(),
            // bash and the rest read nothing when neither login nor interactive.
            (Some("-lic"), false) => command[1] = "-c".to_owned(),
            (Some("-l"), false) => {
                command.remove(1);
            }
            _ => {}
        }
    }
    command
}

/// One display's rectangle in global top-left desktop coordinates.
#[derive(Clone, Debug)]
pub(super) struct GlobalDisplayRect {
    pub(super) id: Option<DisplayId>,
    pub(super) uuid: Option<String>,
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) width: f32,
    pub(super) height: f32,
}

impl GlobalDisplayRect {
    fn contains(&self, px_x: f32, px_y: f32) -> bool {
        px_x >= self.x
            && px_x < self.x + self.width
            && px_y >= self.y
            && px_y < self.y + self.height
    }
}

fn resolve_display_rects(cx: &App) -> Vec<GlobalDisplayRect> {
    let global_by_uuid = crate::native::global_display_bounds();
    cx.displays()
        .into_iter()
        .map(|d| {
            let uuid = d.uuid().ok().map(|u| u.to_string());
            let gb = uuid.as_deref().and_then(|u| global_by_uuid.get(u).copied());
            let bounds = d.bounds();
            let (x, y, width, height) = gb.unwrap_or((
                f32::from(bounds.origin.x),
                f32::from(bounds.origin.y),
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
            ));
            GlobalDisplayRect { id: Some(d.id()), uuid, x, y, width, height }
        })
        .collect()
}

pub(super) type HitTestWindowCandidate =
    (u64, String, AnyWindowHandle, Option<String>, Option<String>, WindowFrameState);

pub(super) fn hit_test_window_frames(
    cursor_x: f32,
    cursor_y: f32,
    candidates: &[HitTestWindowCandidate],
    displays: &[GlobalDisplayRect],
) -> Option<(String, AnyWindowHandle, Option<String>)> {
    candidates
        .iter()
        .filter_map(|(seq, id, handle, wt, display_uuid, frame)| {
            let (dx, dy) = display_uuid
                .as_deref()
                .and_then(|uuid| displays.iter().find(|d| d.uuid.as_deref() == Some(uuid)))
                .map(|d| (d.x, d.y))
                .unwrap_or((0.0, 0.0));
            let left = dx + frame.x;
            let top = dy + frame.y;
            if cursor_x >= left
                && cursor_x <= left + frame.width
                && cursor_y >= top
                && cursor_y <= top + frame.height
            {
                Some((*seq, id.clone(), *handle, wt.clone()))
            } else {
                None
            }
        })
        .max_by_key(|(seq, _, _, _)| *seq)
        .map(|(_, id, handle, wt)| (id, handle, wt))
}

pub(super) fn detached_frame_for_cursor(
    cursor_x: f32,
    cursor_y: f32,
    displays: &[GlobalDisplayRect],
    primary_id: Option<DisplayId>,
) -> (Option<DisplayId>, WindowFrameState) {
    let matched = displays.iter().find(|d| d.contains(cursor_x, cursor_y));
    let fallback = primary_id
        .and_then(|pid| displays.iter().find(|d| d.id == Some(pid)))
        .or_else(|| displays.first());
    if let Some(disp) = matched.or(fallback) {
        let lx = (cursor_x - disp.x) - 180.0;
        let ly = (cursor_y - disp.y) - 24.0;
        let dw = disp.width.max(640.0);
        let dh = disp.height.max(480.0);
        let w = 1100.0_f32.min(dw);
        let h = 760.0_f32.min(dh);
        let x = lx.clamp(0.0, (dw - w).max(0.0));
        let y = ly.clamp(0.0, (dh - h).max(0.0));
        (
            disp.id,
            WindowFrameState { x, y, width: w, height: h, maximized: false, fullscreen: false },
        )
    } else {
        (
            None,
            WindowFrameState {
                x: (cursor_x - 180.0).max(0.0),
                y: (cursor_y - 24.0).max(0.0),
                width: 1100.0,
                height: 760.0,
                maximized: false,
                fullscreen: false,
            },
        )
    }
}

/// Room the New Tab button takes at the end of a tab bar, with its margins.
const NEW_TAB_ROOM: f32 = 32.;
/// The narrowest the tab in front gets: its padding, icon and close button.
const SELECTED_TAB_MIN: f32 = 70.;
/// The narrowest the other tabs get while there is room: padding and icon.
const OTHER_TAB_MIN: f32 = 40.;

/// How a tab is laid out at its minimum width. A tab is never drawn
/// narrower than its padding and border, so narrow minimums shed those
/// (and, for the tab in front, the icon and gaps, to keep the close button).
#[derive(Clone, Copy, Debug, PartialEq)]
struct TabFrame {
    padding: f32,
    gap: f32,
    border: bool,
    icon: bool,
}

impl TabFrame {
    fn for_minimum(minimum: f32, selected: bool) -> Self {
        let usual = Self { padding: 12., gap: 8., border: true, icon: true };
        if selected {
            return if minimum >= SELECTED_TAB_MIN {
                usual
            } else {
                // Just the close button, with what is left of the label.
                Self { padding: 4., gap: 0., icon: false, ..usual }
            };
        }
        match minimum {
            m if m >= OTHER_TAB_MIN => usual,
            // Padding and border with the 13px icon.
            m if m >= 22. => Self { padding: 4., ..usual },
            m if m >= 1. => Self { padding: 0., ..usual },
            _ => Self { padding: 0., border: false, ..usual },
        }
    }

    /// The narrowest the layout lets a tab with this frame be.
    #[cfg(test)]
    fn floor(self) -> f32 {
        self.padding * 2. + if self.border { 1. } else { 0. }
    }
}

/// The narrowest a pane's tabs may become.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TabMinimums {
    selected: f32,
    other: f32,
}

/// How narrow tabs may become so that `count` of them fit in `room`
/// (the bar's width less the New Tab button; `None` before it is
/// measured). Past the usual minimums, the tabs not in front give way.
fn tab_minimums(room: Option<f32>, count: usize, has_selected: bool) -> TabMinimums {
    let usual = TabMinimums { selected: SELECTED_TAB_MIN, other: OTHER_TAB_MIN };
    let Some(room) = room.filter(|_| count > 0) else {
        return usual;
    };
    let room = room.max(0.);
    let selected = if has_selected { SELECTED_TAB_MIN.min(room) } else { 0. };
    let others = count - usize::from(has_selected);
    if others == 0 || selected + others as f32 * OTHER_TAB_MIN <= room {
        return TabMinimums { selected, ..usual };
    }
    TabMinimums { selected, other: ((room - selected) / others as f32).floor().max(0.) }
}

#[cfg(test)]
mod tests {
    use super::test_support::app_on_repo;
    use super::*;
    use gpui_kit::TestAppContext;

    #[test]
    fn linear_auto_toggle_presentation_matches_all_states() {
        use linear_auto::LinearAutoToggleState;

        let enabled = linear_auto_toggle_presentation(
            IssueTracker::Ptrack,
            LinearAutoToggleState::Enabled { globally_paused: false, has_error: false },
        );
        assert_eq!(enabled.icon.path().as_ref(), "icons/zap.svg");
        assert_eq!(enabled.color, theme::blue());
        assert!(enabled.always_visible);
        assert!(enabled.tooltip.contains("Automatic ptrack ticket pickup enabled"));
        assert!(enabled.tooltip.contains("click to disable"));

        let errored = linear_auto_toggle_presentation(
            IssueTracker::Ptrack,
            LinearAutoToggleState::Enabled { globally_paused: false, has_error: true },
        );
        assert_eq!(errored.icon.path().as_ref(), "icons/zap.svg");
        assert_eq!(errored.color, theme::red());
        assert!(errored.always_visible);
        assert!(errored.tooltip.contains("error"));

        let paused = linear_auto_toggle_presentation(
            IssueTracker::Ptrack,
            LinearAutoToggleState::Enabled { globally_paused: true, has_error: false },
        );
        assert_eq!(paused.icon.path().as_ref(), "icons/zap.svg");
        assert_eq!(paused.color, theme::overlay());
        assert!(paused.always_visible);
        assert!(paused.tooltip.contains("paused globally"));

        let disabled =
            linear_auto_toggle_presentation(IssueTracker::Ptrack, LinearAutoToggleState::Disabled);
        assert_eq!(disabled.icon.path().as_ref(), "icons/zap-off.svg");
        assert_eq!(disabled.color, theme::overlay());
        assert!(disabled.always_visible);
        assert!(disabled.tooltip.contains("click to enable"));

        let unconfigured = linear_auto_toggle_presentation(
            IssueTracker::Ptrack,
            LinearAutoToggleState::Unconfigured,
        );
        assert_eq!(unconfigured.icon.path().as_ref(), "icons/zap-off.svg");
        assert_eq!(unconfigured.color, theme::overlay());
        assert!(!unconfigured.always_visible);
        assert!(unconfigured.tooltip.contains("not configured"));
    }

    #[gpui_kit::test]
    fn the_plus_of_a_pane_opens_what_is_chosen_in_that_pane(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let first = view.read_with(cx, |app, cx| app.current_pane(cx).unwrap().id.clone());
        // A second pane, which is then the one in front.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, true, window, cx)
        });
        view.read_with(cx, |app, cx| assert_ne!(app.current_pane(cx).unwrap().id, first));
        // Chosen from the first pane's plus, it opens there, in front.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_in_pane(&first, PaneTabKind::HistoryViewer, false, window, cx)
        });
        view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            let pane = tree.find_pane(&first).unwrap();
            assert_eq!(pane.tabs.len(), 2);
            assert_eq!(pane.selected_tab().unwrap().kind, PaneTabKind::HistoryViewer);
            assert_eq!(app.current_pane(cx).unwrap().id, first);
        });
    }

    #[test]
    fn dashboard_tabs_of_an_earlier_build_are_not_restored() {
        let review = || default_worktree_tab(Some(PaneTabKind::PrDashboard));
        let shell = default_worktree_tab(Some(PaneTabKind::Shell));
        let mut pane = Pane::new(Some(review()));
        pane.tabs.push(shell.clone());
        pane.selected_tab_id = Some(pane.tabs[0].id.clone());
        let alone = Pane::new(Some(review()));
        let tree = PaneNode::Leaf(pane.clone()).adding_pane(&alone, &pane.id);
        let tree = without_pr_review_tabs(tree);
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
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).quitting));
        assert!(!cx.simulate_close(), "the window closes only with the app");
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).quitting, "closing the window asks to quit")
        });
    }

    #[gpui_kit::test]
    fn a_worktree_is_put_out_of_the_way_and_brought_back(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.worktree.clone();
        view.read_with(cx, |app, cx| assert!(!app.is_worktree_hidden(&path, cx)));
        view.update(cx, |app, cx| app.set_worktree_hidden(&path, true, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.is_worktree_hidden(&path, cx));
            // Hidden is only where it is listed: it is still the one in front.
            assert_eq!(app.selected.as_deref(), Some(path.as_str()));
        });
        view.update(cx, |app, cx| app.set_worktree_hidden(&path, false, cx));
        view.read_with(cx, |app, cx| assert!(!app.is_worktree_hidden(&path, cx)));
    }

    #[gpui_kit::test]
    fn the_sides_of_a_pane_still_belong_to_what_it_shows(cx: &mut TestAppContext) {
        // The places a dragged tab can be dropped lie over the pane's
        // left and right quarters; a click there must still reach the
        // terminal underneath.
        let (_scratch, view, cx) = app_on_repo(cx);
        cx.run_until_parked();
        let terminal =
            view.read_with(cx, |app, cx| app.core.read(cx).terminals.values().next().cloned());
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

    #[test]
    fn a_tab_frame_never_needs_more_than_its_minimum() {
        for tenth in 0..1000 {
            let minimum = tenth as f32 / 10.;
            assert!(TabFrame::for_minimum(minimum, false).floor() <= minimum, "{minimum}");
            // The tab in front keeps its close button down to the narrowest
            // a pane may be (60px, less the New Tab button).
            if minimum >= 25. {
                let frame = TabFrame::for_minimum(minimum, true);
                assert!(frame.floor() + 16. <= minimum, "{minimum}: {frame:?}");
            }
        }
    }

    #[gpui_kit::test]
    fn tabs_shrink_to_fit_the_bar(cx: &mut TestAppContext) {
        // However many tabs are open, each one stays within the bar
        // rather than running off its right end, and so do the close
        // button of the tab in front and the New Tab button.
        let (_scratch, view, cx) = app_on_repo(cx);
        cx.run_until_parked();
        let size = cx.update(|window, _| window.viewport_size());
        let full = (size.width, size.height);
        // The last round is in a bar barely wider than the narrowest pane.
        for (count, narrow) in [(30, false), (100, false), (400, false), (400, true)] {
            if narrow {
                let pane_id =
                    view.read_with(cx, |app, cx| app.current_pane(cx).unwrap().id.clone());
                let left = cx.debug_bounds(format!("tab-bar-{pane_id}").leak()).unwrap().left();
                cx.simulate_resize(gpui_kit::size(left + px(64.), full.1));
                cx.run_until_parked();
            }
            let (pane_id, tab_ids, selected) = view.update_in(cx, |app, window, cx| {
                let pane_id = app.current_pane(cx).unwrap().id.clone();
                while app.current_pane(cx).unwrap().tabs.len() < count {
                    let label = format!("A tab with a rather long name, number {count}");
                    let tab = PaneTab::new(PaneTabKind::KeymapHelp, label);
                    app.add_tab(&pane_id, tab, window, cx);
                }
                let pane = app.current_pane(cx).unwrap();
                let tabs = pane.tabs.iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
                (pane_id, tabs, pane.selected_tab_id.clone().unwrap())
            });
            cx.run_until_parked();
            let bar =
                cx.debug_bounds(format!("tab-bar-{pane_id}").leak()).expect("the tab bar is drawn");
            let mut previous_right = bar.left();
            for id in &tab_ids {
                let tab = cx.debug_bounds(format!("tab-{id}").leak()).expect("each tab is drawn");
                assert!(tab.left() >= previous_right, "tabs do not overlap");
                assert!(tab.right() <= bar.right(), "tab {id} runs past the bar: {tab:?} {bar:?}");
                previous_right = tab.right();
            }
            let tab = cx.debug_bounds(format!("tab-{selected}").leak()).unwrap();
            let close = cx.debug_bounds(format!("close-{selected}").leak()).unwrap();
            assert!(close.right() <= tab.right(), "{count} tabs: {close:?} is cut off {tab:?}");
            // There is still room after them for the New Tab button.
            assert!(previous_right + px(20.) <= bar.right(), "{previous_right:?} {bar:?}");
        }
    }

    #[test]
    fn tab_minimums_give_way_only_when_the_tabs_would_not_fit() {
        let usual = TabMinimums { selected: SELECTED_TAB_MIN, other: OTHER_TAB_MIN };
        // Not measured yet, or room to spare: the usual minimums.
        assert_eq!(tab_minimums(None, 50, true), usual);
        assert_eq!(tab_minimums(Some(1000.), 10, true), usual);
        // Too many: the tab in front keeps its room, the others share the rest.
        assert_eq!(tab_minimums(Some(470.), 21, true), TabMinimums { selected: 70., other: 20. });
        assert_eq!(tab_minimums(Some(400.), 20, false), TabMinimums { selected: 0., other: 20. });
        // A bar narrower than one tab.
        assert_eq!(tab_minimums(Some(50.), 3, true), TabMinimums { selected: 50., other: 0. });
        assert_eq!(tab_minimums(Some(-10.), 1, true), TabMinimums { selected: 0., other: 40. });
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
        let tab_id = view.read_with(cx, |app, cx| {
            app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone()
        });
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
        let first = view.read_with(cx, |app, cx| app.current_pane(cx).unwrap().id.clone());
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, true, window, cx)
        });
        let second = view.read_with(cx, |app, cx| app.current_pane(cx).unwrap().id.clone());
        let layout = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes()
                    .iter()
                    .map(|pane| pane.tabs.iter().map(|tab| tab.kind).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
        };
        let tab = |kind: PaneTabKind, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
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
        view.read_with(cx, |app, cx| {
            let pane = app.current_pane(cx).unwrap();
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

    #[gpui_kit::test]
    fn worktrees_can_be_ordered_by_creation_date_last_modified_or_manual(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo, eventually};
        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        std::thread::sleep(Duration::from_millis(25));
        let alpha = add_second_worktree(&scratch, "alpha", &view, cx);
        std::thread::sleep(Duration::from_millis(25));
        let beta = add_second_worktree(&scratch, "beta", &view, cx);

        let id_of = |path: &str, cx: &mut gpui_kit::VisualTestContext| -> String {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .worktrees
                    .values()
                    .flatten()
                    .find(|w| w.path == path)
                    .expect("worktree listed")
                    .id
                    .clone()
            })
        };
        let visual_order = |paths: &[&str], cx: &mut gpui_kit::VisualTestContext| -> Vec<String> {
            let mut entries: Vec<(f32, String)> = paths
                .iter()
                .map(|path| {
                    let id = id_of(path, cx);
                    let selector: &'static str = format!("worktree-{id}").leak();
                    let y =
                        f32::from(cx.debug_bounds(selector).expect("worktree row drawn").origin.y);
                    (y, (*path).to_owned())
                })
                .collect();
            entries.sort_by(|a, b| a.0.total_cmp(&b.0));
            entries.into_iter().map(|(_, path)| path).collect()
        };

        // Wait until all three worktrees have timestamps populated off the main thread.
        eventually(cx, "sidebar timestamps populated", |cx| {
            view.read_with(cx, |app, cx| {
                let info = &app.core.read(cx).sidebar_info;
                [&default_wt, &alpha, &beta].iter().all(|p| {
                    info.get(*p).is_some_and(|i| {
                        i.created_at_ms.is_some() && i.last_modified_at_ms.is_some()
                    })
                })
            })
        });

        // Order by creation date: newest created first (beta -> alpha -> default).
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::Created, cx));
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&default_wt, &alpha, &beta], cx),
            vec![beta.clone(), alpha.clone(), default_wt.clone()]
        );

        // Wait briefly, edit a file inside alpha, then switch to Last modified.
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(std::path::Path::new(&alpha).join("notes.txt"), "edited in alpha\n")
            .unwrap();
        let before_beta_mtime = view.read_with(cx, |app, cx| {
            app.core.read(cx).sidebar_info.get(&beta).and_then(|i| i.last_modified_at_ms).unwrap()
        });
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::LastModified, cx));
        eventually(cx, "alpha last_modified_at_ms updated after file edit", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .sidebar_info
                    .get(&alpha)
                    .and_then(|i| i.last_modified_at_ms)
                    .is_some_and(|t| t > before_beta_mtime)
            })
        });
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&default_wt, &alpha, &beta], cx)[0],
            alpha,
            "editing a file in alpha should move it to the top in Last modified order"
        );

        // Verify config.json persists worktreeOrder.
        eventually(cx, "worktreeOrder persisted to config.json", |_| {
            tempest_core::config::AppConfig::load(&Paths::new(&scratch.config)).worktree_order
                == Some(WorktreeOrder::LastModified)
        });
    }

    #[gpui_kit::test]
    fn manual_order_supports_drag_drop_reordering_and_disables_it_in_auto_modes(
        cx: &mut TestAppContext,
    ) {
        use super::test_support::{add_second_worktree, app_on_repo, eventually};
        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let alpha = add_second_worktree(&scratch, "alpha", &view, cx);
        let beta = add_second_worktree(&scratch, "beta", &view, cx);
        cx.run_until_parked();

        let id_of = |path: &str, cx: &mut gpui_kit::VisualTestContext| -> String {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .worktrees
                    .values()
                    .flatten()
                    .find(|w| w.path == path)
                    .expect("worktree listed")
                    .id
                    .clone()
            })
        };
        let row_bounds = |path: &str, cx: &mut gpui_kit::VisualTestContext| -> Bounds<Pixels> {
            let id = id_of(path, cx);
            let selector: &'static str = format!("worktree-{id}").leak();
            cx.debug_bounds(selector).expect("worktree row drawn")
        };
        let visual_order = |cx: &mut gpui_kit::VisualTestContext| -> Vec<String> {
            let mut entries: Vec<(f32, String)> = [&default_wt, &alpha, &beta]
                .iter()
                .map(|path| (f32::from(row_bounds(path, cx).origin.y), (*path).clone()))
                .collect();
            entries.sort_by(|a, b| a.0.total_cmp(&b.0));
            entries.into_iter().map(|(_, path)| path).collect()
        };

        // Default mode is Manual; drop zones are not mounted while idle.
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).worktree_order(), WorktreeOrder::Manual);
        });
        assert_eq!(visual_order(cx), vec![default_wt.clone(), alpha.clone(), beta.clone()]);
        let default_id = id_of(&default_wt, cx);
        let before_default_sel: &'static str = format!("worktree-drop-before-{default_id}").leak();
        assert!(cx.debug_bounds(before_default_sel).is_none());

        // Drag beta onto the top half of default -> [beta, default, alpha].
        let beta_center = row_bounds(&beta, cx).center();
        let default_box = row_bounds(&default_wt, cx);
        let default_top = point(
            default_box.origin.x + default_box.size.width * 0.5,
            default_box.origin.y + default_box.size.height * 0.25,
        );
        cx.simulate_mouse_down(beta_center, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(
            default_top,
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(
            cx.debug_bounds(before_default_sel).is_some(),
            "drop zones appear during manual drag"
        );
        cx.simulate_mouse_up(default_top, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds(before_default_sel).is_none());
        assert_eq!(visual_order(cx), vec![beta.clone(), default_wt.clone(), alpha.clone()]);

        // Drag beta onto the bottom half of alpha -> [default, alpha, beta].
        let beta_center = row_bounds(&beta, cx).center();
        let alpha_box = row_bounds(&alpha, cx);
        let alpha_bottom = point(
            alpha_box.origin.x + alpha_box.size.width * 0.5,
            alpha_box.origin.y + alpha_box.size.height * 0.75,
        );
        cx.simulate_mouse_down(beta_center, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(
            alpha_bottom,
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.run_until_parked();
        cx.simulate_mouse_up(alpha_bottom, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(visual_order(cx), vec![default_wt.clone(), alpha.clone(), beta.clone()]);

        // Drag alpha before default -> [alpha, default, beta], and verify persistence.
        let alpha_center = row_bounds(&alpha, cx).center();
        let default_box = row_bounds(&default_wt, cx);
        let default_top = point(
            default_box.origin.x + default_box.size.width * 0.5,
            default_box.origin.y + default_box.size.height * 0.25,
        );
        cx.simulate_mouse_down(alpha_center, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(
            default_top,
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.run_until_parked();
        cx.simulate_mouse_up(default_top, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(visual_order(cx), vec![alpha.clone(), default_wt.clone(), beta.clone()]);

        // Advance past the save debounce and verify manual order persists in session-state.json.
        cx.executor().advance_clock(SAVE_DELAY + Duration::from_millis(50));
        eventually(cx, "manual worktree order saved to session-state.json", |_| {
            let mut store = SessionStateStore::new(&Paths::new(&scratch.config));
            store.load();
            store.worktree_order(&default_wt) == [alpha.clone(), default_wt.clone(), beta.clone()]
        });

        // Switch to Created: drag-and-drop is disabled (no drop zones, dragging does nothing).
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::Created, cx));
        cx.run_until_parked();
        let order_in_created = visual_order(cx);
        let first_center = row_bounds(&order_in_created[0], cx).center();
        let last_box = row_bounds(&order_in_created[2], cx);
        let last_bottom = point(
            last_box.origin.x + last_box.size.width * 0.5,
            last_box.origin.y + last_box.size.height * 0.75,
        );
        cx.simulate_mouse_down(first_center, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(
            last_bottom,
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(
            cx.debug_bounds(before_default_sel).is_none(),
            "drop zones must not appear outside Manual mode"
        );
        cx.simulate_mouse_up(last_bottom, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(visual_order(cx), order_in_created);

        // Switching back to Manual restores the saved manual order untouched.
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::Manual, cx));
        cx.run_until_parked();
        assert_eq!(visual_order(cx), vec![alpha.clone(), default_wt.clone(), beta.clone()]);

        // Cross-repo / mismatched-repo reorder calls are rejected.
        let moved = view
            .update(cx, |app, cx| app.reorder_worktree("/other/repo", &alpha, &beta, false, cx));
        assert!(!moved);
        let moved_wrong_mode = view.update(cx, |app, cx| {
            app.set_worktree_order(WorktreeOrder::LastModified, cx);
            app.reorder_worktree(&default_wt, &beta, &alpha, false, cx)
        });
        assert!(!moved_wrong_mode);
    }

    #[gpui_kit::test]
    fn worktree_ordering_and_manual_order_sync_across_windows(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo, eventually};
        let (scratch, win1, cx1) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let alpha = add_second_worktree(&scratch, "alpha", &win1, cx1);
        let beta = add_second_worktree(&scratch, "beta", &win1, cx1);
        cx1.run_until_parked();

        // Open a second window sharing the same AppCore.
        let core = win1.read_with(cx1, |app, _| app.core.clone());
        let repo_id = core.read_with(cx1, |core, _| core.repos[0].id.clone());
        win1.update_in(cx1, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx1, "second window opens", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let (handle2, win2) = core.read_with(cx1, |core, _| {
            let w = &core.windows[1];
            (w.handle, w.view.upgrade().expect("second window view"))
        });

        // Reorder in window 1 and verify both windows immediately observe beta -> default -> alpha.
        win1.update(cx1, |app, cx| {
            assert!(app.reorder_worktree(&default_wt, &beta, &default_wt, false, cx));
        });
        cx1.run_until_parked();

        let expected = vec![beta.clone(), default_wt.clone(), alpha.clone()];
        let ordered_in = |view: &Entity<AppView>, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let list = core.worktrees.get(&repo_id).unwrap();
                core.ordered_worktrees_for(&default_wt, list)
                    .into_iter()
                    .map(|w| w.path.clone())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(ordered_in(&win1, cx1), expected);
        assert_eq!(ordered_in(&win2, cx1), expected);

        // Verify window 2's painted sidebar reflects the new vertical order too.
        let (beta_id, default_id, alpha_id) = core.read_with(cx1, |core, _| {
            let find = |p: &str| {
                core.worktrees.values().flatten().find(|w| w.path == p).unwrap().id.clone()
            };
            (find(&beta), find(&default_wt), find(&alpha))
        });
        let mut cx2 = gpui_kit::VisualTestContext::from_window(handle2, cx);
        cx2.run_until_parked();
        let y_of = |id: &str, cx: &mut gpui_kit::VisualTestContext| -> f32 {
            let selector: &'static str = format!("worktree-{id}").leak();
            f32::from(cx.debug_bounds(selector).expect("row drawn in window 2").origin.y)
        };
        let y_beta = y_of(&beta_id, &mut cx2);
        let y_default = y_of(&default_id, &mut cx2);
        let y_alpha = y_of(&alpha_id, &mut cx2);
        assert!(
            y_beta < y_default && y_default < y_alpha,
            "window 2 should render beta ({y_beta}) < default ({y_default}) < alpha ({y_alpha})"
        );

        // Switching order mode in window 1 updates window 2 as well.
        win1.update(&mut cx2, |app, cx| app.set_worktree_order(WorktreeOrder::LastModified, cx));
        cx2.run_until_parked();
        win2.read_with(&cx2, |app, cx| {
            assert_eq!(app.core.read(cx).worktree_order(), WorktreeOrder::LastModified);
        });
    }

    #[gpui_kit::test]
    fn sidebar_scan_generations_monotonic_mtime_and_mid_drag_hide_guard(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo};
        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let alpha = add_second_worktree(&scratch, "alpha", &view, cx);
        let beta = add_second_worktree(&scratch, "beta", &view, cx);
        cx.run_until_parked();

        let core = view.read_with(cx, |app, _| app.core.clone());

        // 1. Stale sidebar scan (lower generation) must not overwrite newer scan results,
        //    and a newer scan with a lower last_modified_at_ms (e.g. reverted tracked file)
        //    must keep the previously observed maximum modification time.
        core.update(cx, |core, _| {
            let base_ms =
                core.sidebar_info.get(&alpha).and_then(|i| i.last_modified_at_ms).unwrap_or(0)
                    + 10_000;
            let older_gen = core.next_sidebar_info_gen();
            let newer_gen = core.next_sidebar_info_gen();
            let newer_info = tempest_core::worktree::SidebarInfo {
                bookmark_name: Some("alpha-new".into()),
                created_at_ms: Some(1_000),
                last_modified_at_ms: Some(base_ms + 5_000),
                ..Default::default()
            };
            let stale_info = tempest_core::worktree::SidebarInfo {
                bookmark_name: Some("alpha-stale".into()),
                created_at_ms: Some(1_000),
                last_modified_at_ms: Some(base_ms + 2_000),
                ..Default::default()
            };
            core.apply_sidebar_infos(
                newer_gen,
                vec![(alpha.clone(), super::core::SidebarInfoUpdate::Full(newer_info))],
            );
            core.apply_sidebar_infos(
                older_gen,
                vec![(alpha.clone(), super::core::SidebarInfoUpdate::Full(stale_info))],
            );
            let stored = core.sidebar_info.get(&alpha).unwrap();
            assert_eq!(stored.bookmark_name.as_deref(), Some("alpha-new"));
            assert_eq!(stored.last_modified_at_ms, Some(base_ms + 5_000));

            // Subsequent scan after reverting a tracked file back to HEAD (older mtime) keeps max.
            let after_revert_gen = core.next_sidebar_info_gen();
            let reverted_info = tempest_core::worktree::SidebarInfo {
                bookmark_name: Some("alpha-new".into()),
                created_at_ms: Some(1_000),
                last_modified_at_ms: Some(base_ms + 2_000),
                ..Default::default()
            };
            core.apply_sidebar_infos(
                after_revert_gen,
                vec![(alpha.clone(), super::core::SidebarInfoUpdate::Full(reverted_info))],
            );
            assert_eq!(
                core.sidebar_info.get(&alpha).and_then(|i| i.last_modified_at_ms),
                Some(base_ms + 5_000)
            );
        });

        // 2. Hiding a worktree mid-drag prevents reordering across the visible/hidden boundary.
        view.update(cx, |app, cx| {
            app.set_worktree_hidden(&alpha, true, cx);
            assert!(
                !app.reorder_worktree(&default_wt, &alpha, &beta, true, cx),
                "reordering a hidden worktree onto a visible one must be rejected"
            );
            assert!(
                !app.reorder_worktree(&default_wt, &beta, &alpha, false, cx),
                "reordering a visible worktree onto a hidden one must be rejected"
            );
        });
    }

    #[gpui_kit::test]
    fn ssh_host_worktrees_support_all_three_ordering_modes_and_drag_drop(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo, eventually};
        use tempest_core::hosts::{HostFolder, HostRepo};

        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        std::thread::sleep(Duration::from_millis(40));
        let alpha = add_second_worktree(&scratch, "alpha", &view, cx);
        cx.run_until_parked();

        eventually(cx, "local timestamps populated", |cx| {
            view.read_with(cx, |app, cx| {
                let info = &app.core.read(cx).sidebar_info;
                [&default_wt, &alpha].iter().all(|p| {
                    info.get(*p).is_some_and(|i| {
                        i.created_at_ms.is_some() && i.last_modified_at_ms.is_some()
                    })
                })
            })
        });
        let (default_created, alpha_created, alpha_modified) = view.read_with(cx, |app, cx| {
            let info = &app.core.read(cx).sidebar_info;
            (
                info[&default_wt].created_at_ms.unwrap(),
                info[&alpha].created_at_ms.unwrap(),
                info[&alpha].last_modified_at_ms.unwrap(),
            )
        });
        assert!(alpha_created > default_created);

        // Add a linked SSH host repo (with two worktrees) and an unlinked SSH host repo (with two worktrees).
        let remote_one = "ssh://box/srv/wt/remote-one".to_owned();
        let remote_two = "ssh://box/srv/wt/remote-two".to_owned();
        let unlinked_group = "ssh://box/srv/other".to_owned();
        let unlinked_main = "ssh://box/srv/other".to_owned();
        let unlinked_feat = "ssh://box/srv/other-feat".to_owned();

        let core = view.read_with(cx, |app, _| app.core.clone());
        core.update(cx, |core, cx| {
            core.host_folders.add_repo(HostRepo {
                machine: "box".into(),
                path: "/srv/app".into(),
                name: "app".into(),
                local_repo: Some(default_wt.clone()),
                origin: None,
                managed: false,
            });
            for (path, name, branch) in [
                ("/srv/wt/remote-one", "remote-one", "feat/one"),
                ("/srv/wt/remote-two", "remote-two", "feat/two"),
            ] {
                core.host_folders.folders.push(HostFolder {
                    machine: "box".into(),
                    path: path.into(),
                    name: name.into(),
                    title: None,
                    repo: Some("/srv/app".into()),
                    branch: Some(branch.into()),
                });
            }
            core.host_folders.add_repo(HostRepo {
                machine: "box".into(),
                path: "/srv/other".into(),
                name: "other".into(),
                local_repo: None,
                origin: None,
                managed: false,
            });
            for (path, name, branch) in
                [("/srv/other", "other", "main"), ("/srv/other-feat", "other-feat", "feat")]
            {
                core.host_folders.folders.push(HostFolder {
                    machine: "box".into(),
                    path: path.into(),
                    name: name.into(),
                    title: None,
                    repo: Some("/srv/other".into()),
                    branch: Some(branch.into()),
                });
            }
            // Place SSH worktree timestamps relative to the real local worktree timestamps:
            // - remote_one created strictly between default and alpha, modified newest overall
            // - remote_two created newest overall, modified second-newest
            let mid_created = default_created + (alpha_created - default_created) / 2;
            let scan_gen = core.next_sidebar_info_gen();
            let ts = |created: i64, modified: i64| super::core::SidebarInfoUpdate::TimestampsOnly {
                created_at_ms: Some(created),
                last_modified_at_ms: Some(modified),
            };
            core.apply_sidebar_infos(
                scan_gen,
                vec![
                    (remote_one.clone(), ts(mid_created, alpha_modified + 10_000)),
                    (remote_two.clone(), ts(alpha_created + 10_000, alpha_modified + 5_000)),
                    // Unlinked group: Created = unlinked_feat > unlinked_main
                    //                 LastModified = unlinked_main > unlinked_feat
                    (unlinked_main.clone(), ts(1_000, 5_000)),
                    (unlinked_feat.clone(), ts(2_000, 4_000)),
                ],
            );
            cx.notify();
        });
        cx.run_until_parked();

        let id_of = |path: &str, cx: &mut gpui_kit::VisualTestContext| -> String {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .worktrees
                    .values()
                    .flatten()
                    .find(|w| w.path == path)
                    .expect("local worktree listed")
                    .id
                    .clone()
            })
        };
        let row_bounds = |path: &str, cx: &mut gpui_kit::VisualTestContext| -> Bounds<Pixels> {
            let selector: &'static str = if tempest_core::hosts::is_host_path(path) {
                format!("host-folder-{path}").leak()
            } else {
                let id = id_of(path, cx);
                format!("worktree-{id}").leak()
            };
            cx.debug_bounds(selector).expect("worktree row drawn")
        };
        let visual_order = |paths: &[&str], cx: &mut gpui_kit::VisualTestContext| -> Vec<String> {
            let mut entries: Vec<(f32, String)> = paths
                .iter()
                .map(|path| (f32::from(row_bounds(path, cx).origin.y), (*path).to_owned()))
                .collect();
            entries.sort_by(|a, b| a.0.total_cmp(&b.0));
            entries.into_iter().map(|(_, path)| path).collect()
        };

        // 1. Creation date interleaves linked SSH worktrees with local ones, and sorts unlinked host repos.
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::Created, cx));
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&default_wt, &alpha, &remote_one, &remote_two], cx),
            vec![remote_two.clone(), alpha.clone(), remote_one.clone(), default_wt.clone()]
        );
        assert_eq!(
            visual_order(&[&unlinked_main, &unlinked_feat], cx),
            vec![unlinked_feat.clone(), unlinked_main.clone()]
        );

        // 2. Last modified reorders both linked and unlinked SSH worktrees.
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::LastModified, cx));
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&default_wt, &alpha, &remote_one, &remote_two], cx),
            vec![remote_one.clone(), remote_two.clone(), alpha.clone(), default_wt.clone()]
        );
        assert_eq!(
            visual_order(&[&unlinked_main, &unlinked_feat], cx),
            vec![unlinked_main.clone(), unlinked_feat.clone()]
        );

        // 3. Manual mode supports dragging a linked SSH worktree above a local worktree via mouse.
        view.update(cx, |app, cx| app.set_worktree_order(WorktreeOrder::Manual, cx));
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&default_wt, &alpha, &remote_one, &remote_two], cx),
            vec![default_wt.clone(), alpha.clone(), remote_one.clone(), remote_two.clone()]
        );

        let remote_two_center = row_bounds(&remote_two, cx).center();
        let default_box = row_bounds(&default_wt, cx);
        let default_top = point(
            default_box.origin.x + default_box.size.width * 0.5,
            default_box.origin.y + default_box.size.height * 0.25,
        );
        let drop_before_remote_sel: &'static str =
            format!("worktree-drop-before-{remote_one}").leak();
        cx.simulate_mouse_down(
            remote_two_center,
            MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        cx.simulate_mouse_move(
            default_top,
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(
            cx.debug_bounds(drop_before_remote_sel).is_some(),
            "SSH worktree rows mount drop zones during manual drag"
        );
        cx.simulate_mouse_up(default_top, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&default_wt, &alpha, &remote_one, &remote_two], cx),
            vec![remote_two.clone(), default_wt.clone(), alpha.clone(), remote_one.clone()]
        );

        // 4. Dragging inside an unlinked SSH host repo reorders its worktrees, and cross-group fails.
        let feat_center = row_bounds(&unlinked_feat, cx).center();
        let main_box = row_bounds(&unlinked_main, cx);
        let main_top = point(
            main_box.origin.x + main_box.size.width * 0.5,
            main_box.origin.y + main_box.size.height * 0.25,
        );
        cx.simulate_mouse_down(feat_center, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.simulate_mouse_move(main_top, Some(MouseButton::Left), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        cx.simulate_mouse_up(main_top, MouseButton::Left, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            visual_order(&[&unlinked_main, &unlinked_feat], cx),
            vec![unlinked_feat.clone(), unlinked_main.clone()]
        );
        let cross_group = view.update(cx, |app, cx| {
            app.reorder_worktree(&default_wt, &unlinked_feat, &default_wt, false, cx)
        });
        assert!(
            !cross_group,
            "cannot reorder a worktree from an unlinked host repo into a local repo"
        );

        // 5. Persist mixed local + SSH manual order and unlinked host repo order in session-state.json.
        cx.executor().advance_clock(SAVE_DELAY + Duration::from_millis(50));
        eventually(cx, "mixed local and SSH manual order saved to session-state.json", |_| {
            let mut store = SessionStateStore::new(&Paths::new(&scratch.config));
            store.load();
            store.worktree_order(&default_wt)
                == [remote_two.clone(), default_wt.clone(), alpha.clone(), remote_one.clone()]
                && store.worktree_order(&unlinked_group)
                    == [unlinked_feat.clone(), unlinked_main.clone()]
        });
    }

    #[gpui_kit::test]
    fn sidebar_pr_badge_replaces_diff_stats_and_opens_browser_or_default_browser(
        cx: &mut TestAppContext,
    ) {
        use super::test_support::{add_second_worktree, app_on_repo};
        use tempest_core::pr::detail::{BranchPr, PrState};
        use tempest_core::pr::review;
        use tempest_core::vcs::DiffStats;

        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let alpha = add_second_worktree(&scratch, "alpha", &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        let (default_id, alpha_id) = core.read_with(cx, |core, _| {
            let id_of = |p: &str| {
                core.worktrees.values().flatten().find(|w| w.path == p).unwrap().id.clone()
            };
            (id_of(&default_wt), id_of(&alpha))
        });

        let stats = DiffStats { additions: 12, deletions: 4, files_changed: 2 };
        core.update(cx, |core, cx| {
            for wt in [&default_wt, &alpha] {
                core.sidebar_info.entry(wt.clone()).or_default().diff_stats = Some(stats);
            }
            cx.notify();
        });
        cx.run_until_parked();

        let default_stats_sel: &'static str = format!("worktree-diff-stats-{default_id}").leak();
        let alpha_stats_sel: &'static str = format!("worktree-diff-stats-{alpha_id}").leak();
        let alpha_pr_sel: &'static str = format!("worktree-pr-{alpha_id}").leak();

        // With no open PRs, both worktrees show line diff stats.
        assert!(cx.debug_bounds(default_stats_sel).is_some(), "default worktree shows diff stats");
        assert!(cx.debug_bounds(alpha_stats_sel).is_some(), "alpha shows diff stats initially");
        assert!(cx.debug_bounds(alpha_pr_sel).is_none(), "no PR badge before open PR");

        // Once alpha has an open PR, the PR badge replaces its diff stats.
        let pr_url = "https://github.com/acme/demo/pull/42";
        core.update(cx, |core, cx| {
            core.sidebar_info.entry(alpha.clone()).or_default().bookmark_name =
                Some("alpha".into());
            core.discovered_branch_prs.insert(
                alpha.clone(),
                pr_watch::DiscoveredBranchPrs {
                    head: Some("alpha".into()),
                    scanned_at: std::time::Instant::now(),
                    prs: vec![BranchPr {
                        number: 42,
                        url: pr_url.into(),
                        title: "Fix sidebar PR indicator".into(),
                        state: PrState::Open,
                    }],
                    is_review_checkout: false,
                },
            );
            cx.notify();
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds(default_stats_sel).is_some(),
            "worktree without PR keeps diff stats"
        );
        assert!(cx.debug_bounds(alpha_stats_sel).is_none(), "open PR replaces diff stats on alpha");
        let badge = cx.debug_bounds(alpha_pr_sel).expect("single open PR badge rendered");

        // Command-click opens in the OS default browser without switching worktrees.
        let cmd_mod = if cfg!(target_os = "macos") {
            gpui_kit::Modifiers { platform: true, ..gpui_kit::Modifiers::default() }
        } else {
            gpui_kit::Modifiers { control: true, ..gpui_kit::Modifiers::default() }
        };
        cx.simulate_click(badge.center(), cmd_mod);
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(pr_url));
        view.read_with(cx, |app, _| {
            assert_eq!(
                app.selected.as_deref(),
                Some(default_wt.as_str()),
                "Command-click leaves selected worktree unchanged"
            );
        });

        // Plain click selects alpha and opens the PR in a Tempest browser tab.
        cx.simulate_click(badge.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(alpha.as_str()));
            let tab = app.current_pane(cx).and_then(|p| p.selected_tab()).expect("selected tab");
            assert_eq!(tab.kind, PaneTabKind::Browser);
            assert_eq!(tab.browser_url.as_deref(), Some(pr_url));
        });

        // Once the PR is merged, the PR badge disappears and diff stats return.
        let merged = review::parse_detail(
            &serde_json::json!({
                "number": 42,
                "title": "Fix sidebar PR indicator",
                "state": "MERGED",
                "isDraft": false,
                "url": pr_url,
                "headRefName": "alpha",
                "baseRefName": "main",
                "isCrossRepository": false,
            })
            .to_string(),
            "acme",
            "demo",
        )
        .unwrap();
        core.update(cx, |core, cx| {
            core.pr_statuses.insert(pr_url.into(), (std::time::Instant::now(), Some(merged)));
            cx.notify();
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds(alpha_pr_sel).is_none(), "merged PR badge hidden");
        assert!(cx.debug_bounds(alpha_stats_sel).is_some(), "diff stats restored after merge");
    }

    #[gpui_kit::test]
    fn sidebar_issue_tag_opens_the_issue(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo};
        use tempest_core::issue::{IssueSource, LinkedIssue};

        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let alpha = add_second_worktree(&scratch, "alpha", &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let alpha_id = core.read_with(cx, |core, _| {
            core.worktrees.values().flatten().find(|w| w.path == alpha).unwrap().id.clone()
        });
        let tag_sel: &'static str = format!("worktree-issue-{alpha_id}").leak();
        let issue_url = "https://linear.app/tempest-rs/issue/TEM-50";
        let link = |url: &str, cx: &mut gpui_kit::VisualTestContext| {
            let issue = LinkedIssue {
                source: IssueSource::Linear,
                number: 50,
                title: "Linear Ticket Should Be a Link".into(),
                url: url.into(),
                repo_slug: None,
                identifier: Some("TEM-50".into()),
            };
            core.update(cx, |core, cx| {
                core.issue_links.insert(alpha.clone(), issue);
                cx.notify();
            });
            cx.run_until_parked();
        };

        link(issue_url, cx);
        let tag = cx.debug_bounds(tag_sel).expect("issue tag rendered");

        // Command-click opens the default browser without switching worktrees.
        let cmd_mod = if cfg!(target_os = "macos") {
            gpui_kit::Modifiers { platform: true, ..gpui_kit::Modifiers::default() }
        } else {
            gpui_kit::Modifiers { control: true, ..gpui_kit::Modifiers::default() }
        };
        cx.simulate_click(tag.center(), cmd_mod);
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(issue_url));
        view.read_with(cx, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(default_wt.as_str()));
        });

        // Plain click selects the worktree and opens the issue in a browser tab.
        cx.simulate_click(tag.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(alpha.as_str()));
            let tab = app.current_pane(cx).and_then(|p| p.selected_tab()).expect("selected tab");
            assert_eq!(tab.kind, PaneTabKind::Browser);
            assert_eq!(tab.browser_url.as_deref(), Some(issue_url));
        });

        // With no web address to open, a click on the tag is a click on the row.
        link("file:///etc/passwd", cx);
        view.update_in(cx, |app, window, cx| app.select_worktree(&default_wt, window, cx));
        cx.run_until_parked();
        let tag = cx.debug_bounds(tag_sel).expect("issue tag rendered without a link");
        cx.simulate_click(tag.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(alpha.as_str()));
            let browser_tabs = app.current_tree(cx).unwrap().1.all_panes();
            let browser_tabs = browser_tabs.iter().flat_map(|pane| pane.tabs.iter());
            assert_eq!(browser_tabs.filter(|tab| tab.kind == PaneTabKind::Browser).count(), 1);
        });
    }

    #[gpui_kit::test]
    fn sidebar_multiple_prs_expand_reveal_click_and_cmd_click(cx: &mut TestAppContext) {
        use super::test_support::app_on_repo;
        use tempest_core::pr::detail::{BranchPr, PrState};
        use tempest_core::pr::review;
        use tempest_core::vcs::DiffStats;

        let (scratch, view, cx) = app_on_repo(cx);
        let wt = scratch.worktree.clone();
        let core = view.read_with(cx, |app, _| app.core.clone());
        let wt_id = core.read_with(cx, |core, _| {
            core.worktrees.values().flatten().find(|w| w.path == wt).unwrap().id.clone()
        });

        let url_101 = "https://github.com/acme/demo/pull/101";
        let url_102 = "https://github.com/acme/demo/pull/102";
        let url_99 = "https://github.com/acme/demo/pull/99";
        let detail_102 = review::parse_detail(
            &serde_json::json!({
                "number": 102,
                "title": "Draft follow-up",
                "state": "OPEN",
                "isDraft": true,
                "url": url_102,
                "headRefName": "main",
                "baseRefName": "main",
                "isCrossRepository": false,
            })
            .to_string(),
            "acme",
            "demo",
        )
        .unwrap();
        let detail_99 = review::parse_detail(
            &serde_json::json!({
                "number": 99,
                "title": "Already merged",
                "state": "MERGED",
                "isDraft": false,
                "url": url_99,
                "headRefName": "main",
                "baseRefName": "main",
                "isCrossRepository": false,
            })
            .to_string(),
            "acme",
            "demo",
        )
        .unwrap();

        core.update(cx, |core, cx| {
            let info = core.sidebar_info.entry(wt.clone()).or_default();
            info.diff_stats = Some(DiffStats { additions: 5, deletions: 1, files_changed: 1 });
            info.bookmark_name = Some("main".into());
            core.discovered_branch_prs.insert(
                wt.clone(),
                pr_watch::DiscoveredBranchPrs {
                    head: Some("main".into()),
                    scanned_at: std::time::Instant::now(),
                    prs: vec![BranchPr {
                        number: 101,
                        url: url_101.into(),
                        title: "Main open PR".into(),
                        state: PrState::Open,
                    }],
                    is_review_checkout: false,
                },
            );
            core.panel_prs.insert(wt.clone(), vec![url_102.into(), url_99.into()]);
            core.pr_statuses.insert(url_102.into(), (std::time::Instant::now(), Some(detail_102)));
            core.pr_statuses.insert(url_99.into(), (std::time::Instant::now(), Some(detail_99)));
            cx.notify();
        });
        cx.run_until_parked();

        let stats_sel: &'static str = format!("worktree-diff-stats-{wt_id}").leak();
        let single_sel: &'static str = format!("worktree-pr-{wt_id}").leak();
        let multi_sel: &'static str = format!("worktree-prs-{wt_id}").leak();
        let list_sel: &'static str = format!("worktree-prs-list-{wt_id}").leak();
        let item_101_sel: &'static str = format!("worktree-pr-item-{wt_id}-101").leak();
        let item_102_sel: &'static str = format!("worktree-pr-item-{wt_id}-102").leak();
        let item_99_sel: &'static str = format!("worktree-pr-item-{wt_id}-99").leak();

        assert!(cx.debug_bounds(stats_sel).is_none(), "diff stats replaced by multi-PR badge");
        assert!(cx.debug_bounds(single_sel).is_none(), "multi-PR badge used instead of single");
        let multi = cx.debug_bounds(multi_sel).expect("multi-PR badge rendered");
        assert!(cx.debug_bounds(list_sel).is_none(), "PR list collapsed initially");

        // Click the multi-PR indicator to reveal all open PRs (and omit merged #99).
        cx.simulate_click(multi.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds(list_sel).is_some(), "PR list expanded");
        let item_101 = cx.debug_bounds(item_101_sel).expect("#101 revealed");
        let item_102 = cx.debug_bounds(item_102_sel).expect("#102 revealed");
        assert!(cx.debug_bounds(item_99_sel).is_none(), "merged #99 not shown");

        // Plain-click #101 -> opens in Tempest browser tab.
        cx.simulate_click(item_101.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let tab = app.current_pane(cx).and_then(|p| p.selected_tab()).expect("selected tab");
            assert_eq!(tab.kind, PaneTabKind::Browser);
            assert_eq!(tab.browser_url.as_deref(), Some(url_101));
        });

        // Command-click #102 -> opens in OS default browser.
        let cmd_mod = if cfg!(target_os = "macos") {
            gpui_kit::Modifiers { platform: true, ..gpui_kit::Modifiers::default() }
        } else {
            gpui_kit::Modifiers { control: true, ..gpui_kit::Modifiers::default() }
        };
        cx.simulate_click(item_102.center(), cmd_mod);
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(url_102));

        // Clicking the multi-PR badge again collapses the list.
        let multi = cx.debug_bounds(multi_sel).expect("multi-PR badge still rendered");
        cx.simulate_click(multi.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds(list_sel).is_none(), "PR list collapsed again");

        // Expand again, then dismiss #101 -> collapses to single #102 badge.
        cx.simulate_click(multi.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds(list_sel).is_some());
        view.update(cx, |app, cx| app.dismiss_pr(url_101, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds(multi_sel).is_none(), "single PR left no longer shows multi badge");
        assert!(cx.debug_bounds(list_sel).is_none(), "expanded list disappears for single PR");
        assert!(cx.debug_bounds(single_sel).is_some(), "single PR badge shown for #102");
    }

    #[gpui_kit::test]
    fn sidebar_pr_click_routes_to_owning_window_in_multi_window(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo, eventually};
        use tempest_core::pr::detail::{BranchPr, PrState};

        let (scratch, win1, cx1) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let alpha = add_second_worktree(&scratch, "alpha", &win1, cx1);
        let core = win1.read_with(cx1, |app, _| app.core.clone());

        win1.update_in(cx1, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx1, "second window opens", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let (handle2, win2) = core.read_with(cx1, |core, _| {
            let w = &core.windows[1];
            (w.handle, w.view.upgrade().expect("second window view"))
        });
        {
            let mut cx2 = gpui_kit::VisualTestContext::from_window(handle2, cx);
            win2.update_in(&mut cx2, |app, window, cx| app.select_worktree(&alpha, window, cx));
            cx2.run_until_parked();
        }
        let cx1 = &mut gpui_kit::VisualTestContext::from_window(
            core.read_with(cx, |core, _| core.windows[0].handle),
            cx,
        );

        let alpha_id = core.read_with(cx1, |core, _| {
            core.worktrees.values().flatten().find(|w| w.path == alpha).unwrap().id.clone()
        });
        let pr_url = "https://github.com/acme/demo/pull/77";
        core.update(cx1, |core, cx| {
            core.sidebar_info.entry(alpha.clone()).or_default().bookmark_name =
                Some("alpha".into());
            core.discovered_branch_prs.insert(
                alpha.clone(),
                pr_watch::DiscoveredBranchPrs {
                    head: Some("alpha".into()),
                    scanned_at: std::time::Instant::now(),
                    prs: vec![BranchPr {
                        number: 77,
                        url: pr_url.into(),
                        title: "Multi-window PR".into(),
                        state: PrState::Open,
                    }],
                    is_review_checkout: false,
                },
            );
            cx.notify();
        });
        cx1.run_until_parked();

        let alpha_pr_sel: &'static str = format!("worktree-pr-{alpha_id}").leak();
        let badge = cx1.debug_bounds(alpha_pr_sel).expect("alpha PR badge drawn in window 1");

        // Plain-click in window 1 keeps window 1 on default_wt and opens the PR tab in window 2.
        cx1.simulate_click(badge.center(), gpui_kit::Modifiers::default());
        cx1.run_until_parked();

        win1.read_with(cx1, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(default_wt.as_str()));
        });
        win2.read_with(cx1, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(alpha.as_str()));
            let tab = app.current_pane(cx).and_then(|p| p.selected_tab()).expect("window 2 tab");
            assert_eq!(tab.kind, PaneTabKind::Browser);
            assert_eq!(tab.browser_url.as_deref(), Some(pr_url));
        });
    }

    #[gpui_kit::test]
    fn sidebar_worktree_search_navigates_by_name_branch_pr_and_issue(cx: &mut TestAppContext) {
        use super::test_support::{add_second_worktree, app_on_repo};
        use tempest_core::issue::{IssueSource, LinkedIssue};
        use tempest_core::pr::detail::{BranchPr, PrState};

        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let wt_search = add_second_worktree(&scratch, "tem-47-worktree-search", &view, cx);

        // Add a second repository with its own worktree to verify cross-repo search.
        let repo2_dir = scratch.repo.parent().unwrap().join("repo-two");
        std::fs::create_dir_all(&repo2_dir).unwrap();
        let git_in = |dir: &std::path::Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?} failed");
        };
        git_in(&repo2_dir, &["init", "-q", "-b", "main"]);
        std::fs::write(repo2_dir.join("README.md"), "repo two\n").unwrap();
        git_in(&repo2_dir, &["add", "."]);
        git_in(&repo2_dir, &["commit", "-q", "-m", "init"]);
        let repo2_wt_dir = scratch.repo.parent().unwrap().join("repo-two-oauth");
        git_in(
            &repo2_dir,
            &["worktree", "add", "-q", "-b", "feature/oauth-flow", &repo2_wt_dir.to_string_lossy()],
        );
        let repo2_path = repo2_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let repo2_oauth = repo2_wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let (repo2, repo2_wts) = {
                    let mut mgr = core.manager.as_ref().unwrap().lock();
                    let repo2 = mgr.add_repo(&repo2_path).expect("add second repo");
                    let wts = mgr.worktrees(&repo2.id);
                    (repo2, wts)
                };
                core.repos.push(repo2.clone());
                core.worktrees.insert(repo2.id, repo2_wts);
                cx.notify();
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.repos.len(), 2);
            assert!(core.worktrees.values().flatten().any(|w| w.path == repo2_oauth));
        });

        // Attach metadata: custom title + Linear issue TEM-47 + PR #139 on wt_search,
        // and GitHub issue #88 + PR #204 + branch on repo2_oauth.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                for list in core.worktrees.values_mut() {
                    for wt in list.iter_mut() {
                        if wt.path == wt_search {
                            wt.title = Some("Worktree Search".into());
                        }
                    }
                }
                core.sidebar_info.entry(wt_search.clone()).or_default().bookmark_name =
                    Some("tem-47-worktree-search".into());
                core.sidebar_info.entry(repo2_oauth.clone()).or_default().bookmark_name =
                    Some("feature/oauth-flow".into());
                core.issue_links.insert(
                    wt_search.clone(),
                    LinkedIssue {
                        source: IssueSource::Linear,
                        number: 47,
                        title: "Worktree Search".into(),
                        url: "https://linear.app/tempest-rs/issue/TEM-47".into(),
                        repo_slug: None,
                        identifier: Some("TEM-47".into()),
                    },
                );
                core.issue_links.insert(
                    repo2_oauth.clone(),
                    LinkedIssue {
                        source: IssueSource::Github,
                        number: 88,
                        title: "OAuth flow".into(),
                        url: "https://github.com/acme/repo-two/issues/88".into(),
                        repo_slug: Some("acme/repo-two".into()),
                        identifier: None,
                    },
                );
                core.discovered_branch_prs.insert(
                    wt_search.clone(),
                    pr_watch::DiscoveredBranchPrs {
                        head: Some("tem-47-worktree-search".into()),
                        scanned_at: std::time::Instant::now(),
                        prs: vec![BranchPr {
                            number: 139,
                            url: "https://github.com/acme/repo/pull/139".into(),
                            title: "Add worktree search".into(),
                            state: PrState::Open,
                        }],
                        is_review_checkout: false,
                    },
                );
                core.discovered_branch_prs.insert(
                    repo2_oauth.clone(),
                    pr_watch::DiscoveredBranchPrs {
                        head: Some("feature/oauth-flow".into()),
                        scanned_at: std::time::Instant::now(),
                        prs: vec![BranchPr {
                            number: 204,
                            url: "https://github.com/acme/repo-two/pull/204".into(),
                            title: "OAuth".into(),
                            state: PrState::Open,
                        }],
                        is_review_checkout: false,
                    },
                );
                cx.notify();
            });
        });
        cx.run_until_parked();

        // Click the magnifying glass icon in the WORKTREES sidebar header.
        let search_btn =
            cx.debug_bounds("sidebar-worktree-search").expect("magnifying glass icon rendered");
        cx.simulate_click(search_btn.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(
                app.palette.as_ref().is_some_and(|p| p.worktrees.is_some()),
                "clicking magnifying glass opens worktree search palette"
            );
        });

        // Clicking it again toggles the palette closed.
        cx.simulate_click(search_btn.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.palette.is_none()));

        // Helper: open via magnifying glass, type query, press Enter.
        let search_and_enter = |query: &str, cx: &mut gpui_kit::VisualTestContext| {
            let btn = cx.debug_bounds("sidebar-worktree-search").expect("search button");
            cx.simulate_click(btn.center(), gpui_kit::Modifiers::default());
            cx.run_until_parked();
            cx.simulate_input(query);
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };

        // 1. Search by branch name across repos -> navigates to repo2_oauth.
        search_and_enter("oauth-flow", cx);
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(repo2_oauth.as_str()));
        });

        // 2. Search by PR number (#139) -> navigates to wt_search.
        search_and_enter("#139", cx);
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt_search.as_str()));
        });

        // 3. Search by GitHub issue number (#88) -> navigates back to repo2_oauth.
        search_and_enter("#88", cx);
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(repo2_oauth.as_str()));
        });

        // 4. Search by Linear ticket identifier (TEM-47) -> navigates to wt_search.
        search_and_enter("TEM-47", cx);
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt_search.as_str()));
        });

        // 5. Search by worktree name ("default") with arrow keys and Escape / no-match Enter.
        let btn = cx.debug_bounds("sidebar-worktree-search").expect("search button");
        cx.simulate_click(btn.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        // No match keeps palette open on Enter; Escape closes without navigating.
        cx.simulate_input("no-such-worktree-xyz");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_some(), "empty match Enter keeps palette open");
            assert_eq!(app.selected.as_deref(), Some(wt_search.as_str()));
        });
        // Left/Right arrow keys stay in the input and do not split panes or close the palette.
        cx.simulate_keystrokes("left");
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_some(), "left/right arrows do not trigger command pane split");
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt_search.as_str()));
        });

        // 6. Use Down/Up arrows to select the second match for "default" (repo-two's default).
        cx.simulate_click(btn.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        cx.simulate_input("default");
        cx.run_until_parked();
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(repo2_path.as_str()));
        });

        // 7. Click a result row directly to navigate to default_wt.
        cx.simulate_click(btn.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        cx.simulate_input("repo default");
        cx.run_until_parked();
        let first_row = cx.debug_bounds("palette-worktree-0").expect("first worktree row drawn");
        cx.simulate_click(first_row.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(default_wt.as_str()));
        });
    }

    #[gpui_kit::test]
    fn worktree_search_reveals_collapsed_repo_hidden_worktree_and_host_folder(
        cx: &mut TestAppContext,
    ) {
        use super::test_support::{add_second_worktree, app_on_repo};
        use tempest_core::hosts::{HostFolder, HostRepo};

        let (scratch, view, cx) = app_on_repo(cx);
        let default_wt = scratch.worktree.clone();
        let hidden_wt = add_second_worktree(&scratch, "secret-branch", &view, cx);
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());

        // Hide `hidden_wt`, collapse the repo, and register an SSH host repository worktree.
        let host_repo = HostRepo {
            machine: "buildbox".into(),
            path: "/srv/remote-repo".into(),
            name: "remote-repo".into(),
            local_repo: None,
            origin: None,
            managed: false,
        };
        let host_folder = HostFolder {
            machine: "buildbox".into(),
            path: "/srv/remote-wt".into(),
            name: "remote-wt".into(),
            title: None,
            repo: Some("/srv/remote-repo".into()),
            branch: Some("fix/remote-cache".into()),
        };
        let host_path = host_folder.worktree_path();
        view.update(cx, |app, cx| {
            app.set_worktree_hidden(&hidden_wt, true, cx);
            app.toggle_repo(&repo_id, cx);
            app.core.update(cx, |core, cx| {
                core.host_folders.repos.push(host_repo);
                core.host_folders.folders.push(host_folder);
                core.machines.push(tempest_hc::Machine {
                    id: "m1".into(),
                    name: "buildbox".into(),
                    target: "me@buildbox".into(),
                    state: "connected".into(),
                    ..Default::default()
                });
                cx.notify();
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).repos[0].is_expanded);
            assert!(!app.hidden_shown.contains(&repo_id));
            assert_eq!(app.selected.as_deref(), Some(default_wt.as_str()));
        });

        // Search via command palette command ("palette.worktrees") for the hidden worktree
        // inside the collapsed repo: navigating expands the repo and opens the Hidden section.
        view.update_in(cx, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx.run_until_parked();
        cx.simulate_input("secret-branch");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(hidden_wt.as_str()));
            assert!(
                app.core.read(cx).repos[0].is_expanded,
                "collapsed repo expanded on navigation"
            );
            assert!(app.hidden_shown.contains(&repo_id), "hidden drawer opened on navigation");
        });

        // Search for the SSH host worktree by its remote branch name.
        view.update_in(cx, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx.run_until_parked();
        cx.simulate_input("remote-cache");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.is_none());
            assert_eq!(app.selected.as_deref(), Some(host_path.as_str()));
        });
    }

    #[gpui_kit::test]
    fn worktree_search_handles_detached_head_plain_ssh_branch_and_draft_pr(
        cx: &mut TestAppContext,
    ) {
        use super::test_support::{add_second_worktree, app_on_repo};
        use tempest_core::hosts::HostFolder;
        use tempest_core::pr::detail::{BranchPr, PrState};

        let (scratch, view, cx) = app_on_repo(cx);
        let detached_wt = add_second_worktree(&scratch, "scratch-wt", &view, cx);

        let plain_client = HostFolder {
            machine: "buildbox".into(),
            path: "/srv/client/api".into(),
            name: "api".into(),
            title: None,
            repo: None,
            branch: None,
        };
        let plain_internal = HostFolder {
            machine: "buildbox".into(),
            path: "/srv/internal/api".into(),
            name: "api".into(),
            title: None,
            repo: None,
            branch: None,
        };
        let client_path = plain_client.worktree_path();
        let internal_path = plain_internal.worktree_path();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // Detached HEAD in sidebar_info must override stale discovered_branch_heads.
                core.sidebar_info.entry(detached_wt.clone()).or_default().bookmark_name = None;
                core.discovered_branch_heads
                    .insert(detached_wt.clone(), Some("stale-payments-branch".into()));
                // Draft PR on default worktree must preserve `is_draft: true`.
                core.sidebar_info.entry(scratch.worktree.clone()).or_default().bookmark_name =
                    Some("main".into());
                core.discovered_branch_prs.insert(
                    scratch.worktree.clone(),
                    pr_watch::DiscoveredBranchPrs {
                        head: Some("main".into()),
                        scanned_at: std::time::Instant::now(),
                        prs: vec![BranchPr {
                            number: 202,
                            url: "https://github.com/acme/repo/pull/202".into(),
                            title: "WIP draft".into(),
                            state: PrState::Draft,
                        }],
                        is_review_checkout: false,
                    },
                );
                // Plain SSH folders with identical basenames, one with a discovered branch.
                core.host_folders.folders.push(plain_client);
                core.host_folders.folders.push(plain_internal);
                core.discovered_branch_heads
                    .insert(client_path.clone(), Some("feature/plain-oauth".into()));
                core.machines.push(tempest_hc::Machine {
                    id: "m1".into(),
                    name: "buildbox".into(),
                    target: "me@buildbox".into(),
                    state: "connected".into(),
                    ..Default::default()
                });
                cx.notify();
            });
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let listed = app.collect_listed_worktrees(cx);
            let detached = listed.iter().find(|c| c.path == detached_wt).expect("detached listed");
            assert_eq!(detached.branch, None, "detached HEAD must not fall back to stale branch");

            let default =
                listed.iter().find(|c| c.path == scratch.worktree).expect("default listed");
            assert_eq!(default.prs, [WorktreePr { number: 202, is_draft: true }]);

            let client = listed.iter().find(|c| c.path == client_path).expect("client listed");
            assert_eq!(client.branch.as_deref(), Some("feature/plain-oauth"));
            assert_eq!(client.host_path.as_deref(), Some("/srv/client/api"));

            let internal =
                listed.iter().find(|c| c.path == internal_path).expect("internal listed");
            assert_eq!(internal.host_path.as_deref(), Some("/srv/internal/api"));
        });

        // Searching for the stale branch of the detached checkout finds nothing.
        view.update_in(cx, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx.run_until_parked();
        cx.simulate_input("stale-payments-branch");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.palette.as_ref().unwrap().cached_worktree_matches().is_empty());
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        // Searching by discovered branch on a plain SSH folder navigates to it.
        view.update_in(cx, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx.run_until_parked();
        cx.simulate_input("plain-oauth");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(client_path.as_str()));
        });

        // Searching by remote folder path disambiguates same-named plain SSH folders.
        view.update_in(cx, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx.run_until_parked();
        cx.simulate_input("internal");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(internal_path.as_str()));
        });
    }

    #[gpui_kit::test]
    fn worktree_search_live_updates_disambiguates_local_repos_and_reveals_other_window(
        cx: &mut TestAppContext,
    ) {
        use super::test_support::{add_second_worktree, app_on_repo, eventually};
        use tempest_core::pr::detail::{BranchPr, PrState};

        let (scratch, win1, cx1) = app_on_repo(cx);
        let alpha = add_second_worktree(&scratch, "alpha", &win1, cx1);
        let core = win1.read_with(cx1, |app, _| app.core.clone());

        // 1. Live updates while Worktree Search is already open: newly discovered PR
        // becomes searchable without reopening, and dismissing it removes it.
        win1.update_in(cx1, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx1.run_until_parked();
        cx1.simulate_input("#515");
        cx1.run_until_parked();
        win1.read_with(cx1, |app, _| {
            assert!(app.palette.as_ref().unwrap().cached_worktree_matches().is_empty());
        });

        let pr_url = "https://github.com/acme/demo/pull/515";
        core.update(cx1, |core, cx| {
            core.sidebar_info.entry(alpha.clone()).or_default().bookmark_name =
                Some("alpha".into());
            core.discovered_branch_prs.insert(
                alpha.clone(),
                pr_watch::DiscoveredBranchPrs {
                    head: Some("alpha".into()),
                    scanned_at: std::time::Instant::now(),
                    prs: vec![BranchPr {
                        number: 515,
                        url: pr_url.into(),
                        title: "Live PR".into(),
                        state: PrState::Open,
                    }],
                    is_review_checkout: false,
                },
            );
            cx.notify();
        });
        cx1.run_until_parked();
        win1.read_with(cx1, |app, _| {
            let palette = app.palette.as_ref().unwrap();
            assert_eq!(palette.cached_worktree_matches().len(), 1);
            assert_eq!(palette.selected_worktree().map(|c| c.path.as_str()), Some(alpha.as_str()));
        });

        win1.update(cx1, |app, cx| app.dismiss_pr(pr_url, cx));
        cx1.run_until_parked();
        win1.read_with(cx1, |app, _| {
            assert!(
                app.palette.as_ref().unwrap().cached_worktree_matches().is_empty(),
                "dismissed PR disappears from an already-open palette"
            );
        });
        cx1.simulate_keystrokes("escape");
        cx1.run_until_parked();

        // 2. Duplicate local repository names are disambiguated by parent directory.
        let make_repo = |parent: &str| {
            let dir = scratch.repo.parent().unwrap().join(parent).join("api");
            std::fs::create_dir_all(&dir).unwrap();
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.email", "t@example.com"],
                &["config", "user.name", "T"],
            ] {
                assert!(
                    std::process::Command::new("git")
                        .args(args)
                        .current_dir(&dir)
                        .status()
                        .unwrap()
                        .success()
                );
            }
            std::fs::write(dir.join("README.md"), parent).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["add", "."])
                    .current_dir(&dir)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                std::process::Command::new("git")
                    .args(["commit", "-q", "-m", "init"])
                    .current_dir(&dir)
                    .status()
                    .unwrap()
                    .success()
            );
            dir.canonicalize().unwrap().to_string_lossy().into_owned()
        };
        let clients_api = make_repo("clients");
        let internal_api = make_repo("internal");
        core.update(cx1, |core, cx| {
            let mgr = core.manager.as_ref().unwrap().clone();
            for path in [&clients_api, &internal_api] {
                let mut locked = mgr.lock();
                let repo = locked.add_repo(path).expect("add duplicate-named repo");
                let wts = locked.worktrees(&repo.id);
                drop(locked);
                core.repos.push(repo.clone());
                core.worktrees.insert(repo.id, wts);
            }
            cx.notify();
        });
        cx1.run_until_parked();
        win1.read_with(cx1, |app, cx| {
            let listed = app.collect_listed_worktrees(cx);
            let unique_repo = listed.iter().find(|c| c.path == scratch.worktree).unwrap();
            assert_eq!(unique_repo.repo_name, "repo", "unique repo names stay unprefixed");
            let clients = listed.iter().find(|c| c.path == clients_api).unwrap();
            let internal = listed.iter().find(|c| c.path == internal_api).unwrap();
            assert_eq!(clients.repo_name, "clients/api");
            assert_eq!(internal.repo_name, "internal/api");
        });
        win1.update_in(cx1, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx1.run_until_parked();
        cx1.simulate_input("clients/api");
        cx1.run_until_parked();
        cx1.simulate_keystrokes("enter");
        cx1.run_until_parked();
        win1.read_with(cx1, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(clients_api.as_str()));
        });

        // 3. Navigating to a worktree owned by another window clears its covering view.
        win1.update_in(cx1, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx1, "second window opens", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let (handle2, win2) = core.read_with(cx1, |core, _| {
            let w = &core.windows[1];
            (w.handle, w.view.upgrade().expect("second window view"))
        });
        {
            let mut cx2 = gpui_kit::VisualTestContext::from_window(handle2, cx);
            win2.update_in(&mut cx2, |app, window, cx| {
                app.select_worktree(&alpha, window, cx);
                app.run_command("worktree-manager", window, cx);
            });
            cx2.run_until_parked();
            win2.read_with(&cx2, |app, _| {
                assert!(app.managing.is_some(), "window 2 is showing Worktree Manager");
            });
        }
        let cx1 = &mut gpui_kit::VisualTestContext::from_window(
            core.read_with(cx, |core, _| core.windows[0].handle),
            cx,
        );
        win1.update_in(cx1, |app, window, cx| app.run_command("palette.worktrees", window, cx));
        cx1.run_until_parked();
        cx1.simulate_input("alpha");
        cx1.run_until_parked();
        cx1.simulate_keystrokes("enter");
        cx1.run_until_parked();
        win2.read_with(cx1, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(alpha.as_str()));
            assert!(
                app.managing.is_none(),
                "navigating from another window dismisses the owning window's covering view"
            );
        });
    }

    #[test]
    fn pending_installed_omlx_key_migration_checks_live_dev_config_and_survives_transient_read_errors()
     {
        struct MemStore(std::sync::Mutex<std::collections::HashMap<String, String>>);
        impl tempest_core::secrets::SecretStore for MemStore {
            fn get(
                &self,
                name: &str,
            ) -> Result<Option<String>, tempest_core::secrets::SecretError> {
                Ok(self.0.lock().unwrap().get(name).cloned())
            }
            fn set(
                &self,
                name: &str,
                value: &str,
            ) -> Result<(), tempest_core::secrets::SecretError> {
                self.0.lock().unwrap().insert(name.to_owned(), value.to_owned());
                Ok(())
            }
            fn delete(&self, name: &str) -> Result<(), tempest_core::secrets::SecretError> {
                self.0.lock().unwrap().remove(name);
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dev_cfg = dir.path().join("dev-config.json");
        let marker = dir.path().join(super::PENDING_INSTALLED_OMLX_KEY_MARKER);
        let installed_cfg = dir.path().join("installed-config.json");

        // F1: if the dev config on disk moved to endpoint B before the retry runs,
        // the marker must be cleared and endpoint A's installed key must NOT be imported.
        std::fs::write(&marker, "http://127.0.0.1:9101").unwrap();
        std::fs::write(
            &dev_cfg,
            r#"{"changeReviewLocalOmlx":{"endpoint":"http://127.0.0.1:9102"}}"#,
        )
        .unwrap();
        std::fs::write(
            &installed_cfg,
            r#"{"changeReviewLocalOmlx":{"endpoint":"http://127.0.0.1:9101","apiKey":"key-a"}}"#,
        )
        .unwrap();
        let store1 = MemStore(std::sync::Mutex::new(Default::default()));
        super::retry_pending_installed_omlx_key_migration(
            &dev_cfg,
            &marker,
            &installed_cfg,
            &store1,
        );
        assert!(!marker.exists(), "marker must be cleared once dev endpoint diverges");
        assert_eq!(
            store1.0.lock().unwrap().get("OMLX_API_KEY"),
            None,
            "diverged dev config on disk must never import stale installed key"
        );

        // F2: if the installed config is transiently unreadable/malformed on one launch,
        // the marker must NOT be deleted; once readable again, migration must succeed.
        std::fs::write(&marker, "http://127.0.0.1:9101").unwrap();
        std::fs::write(
            &dev_cfg,
            r#"{"changeReviewLocalOmlx":{"endpoint":"http://127.0.0.1:9101"}}"#,
        )
        .unwrap();
        std::fs::write(&installed_cfg, "{truncated").unwrap();
        let store2 = MemStore(std::sync::Mutex::new(Default::default()));
        super::retry_pending_installed_omlx_key_migration(
            &dev_cfg,
            &marker,
            &installed_cfg,
            &store2,
        );
        assert!(
            marker.exists(),
            "transient installed-config parse/read error must keep marker for next launch"
        );
        assert_eq!(store2.0.lock().unwrap().get("OMLX_API_KEY"), None);

        // Restore valid installed config -> retry migrates the key and clears the marker.
        std::fs::write(
            &installed_cfg,
            r#"{"changeReviewLocalOmlx":{"endpoint":"http://127.0.0.1:9101","apiKey":"key-a"}}"#,
        )
        .unwrap();
        super::retry_pending_installed_omlx_key_migration(
            &dev_cfg,
            &marker,
            &installed_cfg,
            &store2,
        );
        assert!(!marker.exists(), "marker must be removed after successful migration");
        assert_eq!(store2.0.lock().unwrap().get("OMLX_API_KEY").map(String::as_str), Some("key-a"));

        // Non-regular marker paths (e.g. a directory, FIFO, or symlink) must be
        // skipped without opening them.
        std::fs::create_dir(&marker).unwrap();
        let store3 = MemStore(std::sync::Mutex::new(Default::default()));
        super::retry_pending_installed_omlx_key_migration(
            &dev_cfg,
            &marker,
            &installed_cfg,
            &store3,
        );
        assert!(marker.is_dir(), "non-regular marker path must be left untouched");
        assert_eq!(store3.0.lock().unwrap().get("OMLX_API_KEY"), None);
    }
}
