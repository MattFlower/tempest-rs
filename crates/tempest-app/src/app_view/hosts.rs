//! Other machines, reached over ssh: herdr-core's `machine`s, the folders
//! on them that the user works in, and the terminals, agents, files and Git
//! views that run there. A folder on a host is a worktree whose path is
//! `ssh://<machine>/<path there>` (`tempest_core::hosts`); local-only features
//! (`LOCAL_ONLY`) are refused there.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::setting::{
    NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage,
};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, Hsla, MouseButton, Pixels, Point, SharedString, WeakEntity,
    Window, anchored, deferred, div, px,
};
use parking_lot::Mutex;
use tempest_core::agents::{
    CHANGE_REVIEW_ENV, GIVEN_ENV_NAMES, HOST_AGENT_ARGS_ENV, HOST_FOLDER_ENV, HOST_MACHINE_ENV,
    HostAgentArgs, MCP_TOOLS_ENV,
};
use tempest_core::config::{McpToolConfig, PathResolver};
use tempest_core::host_helpers::{
    HostHelperPaths, HostHelpersStatus, describe_install_source, helpers_cache_dir,
    resolve_helper_binaries, validate_remote_session_id,
};
use tempest_core::host_os::HostOs;
use tempest_core::host_worktrees::{self, HostRemoval, HostRunner};
use tempest_core::hosts::{self, HostFolder};
use tempest_core::pane::PaneTab;
use tempest_core::placement::{
    DEFAULT_MAX_LIVE_AGENTS, DEFAULT_MAX_LOAD_PER_CORE, DEFAULT_MAX_WORKING_AGENTS, PlacementConfig,
};
use tempest_core::secrets::MacKeychain;
use tempest_core::types::PaneTabKind;
use tempest_hc::{HcTerminal, Machine};
use tempest_history::HostSession;
use tempest_term::hosted::{OpenSpec, SessionHost};
use tempest_term::{TermSize, TerminalEvent};

use super::agents;
use super::chrome::tab_icon;
use super::core::AppCore;
use super::dialogs::Dialog;
use super::host_repos::{BoundHcRunner, HcRunner};
use super::ticket_hosts::HostDeletion;
use super::{AppView, TerminalView, TerminalViewEvent};
use crate::session_panel::{HostWork, PanelHost};
use crate::{host_fs, theme};

/// The menu shown by right-clicking a folder or worktree on an SSH host.
pub(super) struct HostMenu {
    pub position: Point<Pixels>,
    pub path: String,
}

/// UI state of `tempest` and `tempest-hook` helper binaries on one SSH host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HostHelperUiState {
    Checking,
    Status(HostHelpersStatus),
    Installing,
    Error(String),
}

impl HostHelperUiState {
    pub(super) fn status(&self) -> Option<&HostHelpersStatus> {
        match self {
            Self::Status(status) => Some(status),
            _ => None,
        }
    }

    /// What the host runs, as its helpers' check found.
    pub(super) fn os(&self) -> Option<HostOs> {
        self.status().and_then(HostHelpersStatus::os)
    }

    pub(super) fn remote_home(&self) -> Option<&str> {
        self.status().map(HostHelpersStatus::home)
    }

    fn subtitle(&self) -> String {
        match self {
            Self::Checking => "checking helpers…".to_owned(),
            Self::Installing => "installing helpers…".to_owned(),
            Self::Status(HostHelpersStatus::Ready { version, .. }) => {
                format!("helpers {version}")
            }
            Self::Status(HostHelpersStatus::Missing { .. }) => "no helpers".to_owned(),
            Self::Status(status @ HostHelpersStatus::VersionMismatch { .. }) => {
                let found = status.installed_summary().unwrap_or_else(|| "mismatch".to_owned());
                format!("helpers {found} (outdated)")
            }
            Self::Status(HostHelpersStatus::Unsupported { os, arch, .. }) => {
                format!("helpers unsupported ({os}/{arch})")
            }
            Self::Error(_) => "helper check failed".to_owned(),
        }
    }
}

/// Unique Keychain variable names configured in Settings -> Environment across
/// all agents (names only, never values).
fn configured_key_names(config: &tempest_core::config::AppConfig) -> Vec<String> {
    let mut names = Vec::new();
    for list in [
        &config.claude_env_var_names,
        &config.codex_env_var_names,
        &config.pi_env_var_names,
        &config.antigravity_env_var_names,
        &config.vibe_env_var_names,
    ]
    .into_iter()
    .flatten()
    {
        for name in list {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    names
}

/// How often herdr-core is asked which machines it has a line to.
const MACHINES_EVERY: Duration = Duration::from_secs(3);
/// How long a question put to another machine may take.
const ASK_WITHIN: Duration = Duration::from_secs(20);

/// What can be opened in a folder on a host: what runs there, and the
/// views that need nothing of the folder's files.
const HOST_ITEMS: [(&str, PaneTabKind, bool); 13] = [
    ("Terminal", PaneTabKind::Shell, false),
    ("Claude", PaneTabKind::Claude, false),
    ("Claude (Continue)", PaneTabKind::Claude, true),
    ("Pi", PaneTabKind::Pi, false),
    ("Pi (Continue)", PaneTabKind::Pi, true),
    ("Codex", PaneTabKind::Codex, false),
    ("Codex (Continue)", PaneTabKind::Codex, true),
    ("Antigravity", PaneTabKind::Antigravity, false),
    ("Antigravity (Continue)", PaneTabKind::Antigravity, true),
    ("Mistral Vibe", PaneTabKind::Vibe, false),
    ("Mistral Vibe (Continue)", PaneTabKind::Vibe, true),
    ("Browser", PaneTabKind::Browser, false),
    ("Chat History", PaneTabKind::HistoryViewer, false),
];

/// The commands that are still local-only on a host folder.
const LOCAL_ONLY: [&str; 12] = [
    "change-review.run",
    "change-review.show-last",
    // Checks the pull request out into a new worktree on this Mac.
    "pr.review",
    "replace-in-files",
    "open-plan",
    "open-workspace-claude-settings",
    "fan-out.start",
    "worktree.move-to-host",
    "new-claude-omlx",
    "new-pi-omlx",
    "new-codex-omlx",
    "new-vibe-omlx",
];

fn state_color(machine: Option<&Machine>) -> Hsla {
    match machine.map(|machine| machine.state.as_str()) {
        Some("connected") => theme::green(),
        Some("connecting") => theme::yellow(),
        Some("needs_login") => theme::mauve(),
        _ => theme::red(),
    }
}

/// A machine's line in a few words.
pub(super) fn state_words(machine: &Machine) -> String {
    match machine.state.as_str() {
        "connected" => "Connected".to_owned(),
        "connecting" => "Connecting…".to_owned(),
        "needs_login" => "Needs a password or a code".to_owned(),
        _ => {
            let why = machine.why.as_deref().map(tempest_core::hosts::shown_reason);
            why.unwrap_or_else(|| "Out of reach".to_owned())
        }
    }
}

/// What to say when a host could not be added, and whether copying
/// herdr-core there would help.
fn add_failure(error: &tempest_hc::HcError, target: &str) -> (String, bool) {
    match error.kind() {
        Some("hc_missing") => (
            format!(
                "{target} has no herdr-core (hc), which keeps the terminals there. Tempest can copy it over."
            ),
            true,
        ),
        Some("incompatible") => (
            format!(
                "The herdr-core on {target} is too old for this one. Tempest can replace it; what runs there keeps running."
            ),
            true,
        ),
        Some("already_added") => (format!("{target} is already one of the hosts."), false),
        Some("name_taken") => ("Another host already has that name.".to_owned(), false),
        _ => (tempest_core::hosts::shown_reason(&error.to_string()), false),
    }
}

impl AppCore {
    /// The sessions in a worktree on a host, and how to ask that host.
    pub(super) fn host_session(&self, worktree: &str) -> Option<HostSession> {
        let (machine, folder) = hosts::parse_host_path(worktree)?;
        let known = self.machines.iter().find(|known| known.name == machine);
        let known = known.map(|known| format!("{}\0{}", known.target, known.id));
        let files = host_fs::HostFs::new(self.host.as_ref()?.client().clone(), machine);
        Some(HostSession {
            machine: machine.to_owned(),
            identity: format!("{machine}\0{}", known.unwrap_or_default()),
            folder: folder.to_owned(),
            service: self.remote_insights.clone(),
            check_id: validate_remote_session_id,
            run: Arc::new(move |script, args| files.run_script(script, args)),
        })
    }

    /// What the Session panel asks about a worktree on a host.
    pub(super) fn panel_host(&self, worktree: &str) -> Option<PanelHost> {
        let session = self.host_session(worktree)?;
        let client = self.host.as_ref()?.client().clone();
        let git = host_fs::RemoteGit::new(client, &session.machine, &session.folder);
        let work = move || {
            let (branch, diff) = git.branch_and_changes()?;
            Ok(HostWork { branch, diff })
        };
        let basics = session.clone();
        Some(PanelHost {
            insights: Arc::new(move |request| session.insights(request)),
            basics: Arc::new(move |request| basics.basics(request)),
            work: Arc::new(work),
        })
    }

    /// Take a host for one that said it runs Linux, whatever it does run.
    #[cfg(test)]
    pub(super) fn pretend_linux(&mut self, machine: &str, home: &str) {
        let target = tempest_core::host_helpers::HostTarget::LinuxX86_64;
        let status = HostHelpersStatus::Missing { target, home: home.to_owned() };
        self.host_helpers.insert(machine.to_owned(), HostHelperUiState::Status(status));
    }

    /// Take a host for one that runs the same system as this machine.
    #[cfg(test)]
    pub(super) fn pretend_local(&mut self, machine: &str, home: &str) {
        let target = tempest_core::host_helpers::HostTarget::local()
            .unwrap_or(tempest_core::host_helpers::HostTarget::DarwinAarch64);
        let status = HostHelpersStatus::Missing { target, home: home.to_owned() };
        self.host_helpers.insert(machine.to_owned(), HostHelperUiState::Status(status));
    }

    /// The paths of the folders on hosts, as worktrees.
    pub(super) fn host_worktree_paths(&self) -> Vec<String> {
        self.host_folders.folders.iter().map(HostFolder::worktree_path).collect()
    }

    /// The SSH target recorded by herdr-core for `machine`, if known.
    pub(super) fn machine_target(&self, machine: &str) -> Option<&str> {
        self.machines.iter().find(|m| m.name == machine).map(|m| m.target.as_str())
    }

    pub(super) fn machine_id(&self, machine: &str) -> Option<&str> {
        self.machines
            .iter()
            .find(|m| m.name == machine)
            .map(|m| m.id.as_str())
            .filter(|id| !id.is_empty())
    }

    /// Whether Keychain forwarding is currently enabled for `machine` and bound
    /// to its exact live SSH target.
    pub(super) fn forward_keys_allowed(&self, machine: &str) -> bool {
        let Some(target) = self.machine_target(machine) else {
            return false;
        };
        self.host_folders.forward_keys_for(machine, target)
    }

    /// Whether `machine`'s name now belongs to a different machine than the one
    /// its saved folders or repositories were kept for.
    pub(super) fn host_is_another_machine(&self, machine: &str) -> bool {
        self.machines
            .iter()
            .find(|m| m.name == machine)
            .is_some_and(|m| self.host_folders.is_another_machine(machine, &m.target, &m.id))
    }

    /// Whether herdr-core's current machine for `machine` matches the identity
    /// recorded for its saved folders/repositories (or none is recorded yet).
    pub(super) fn machine_matches_saved(&self, machine: &str) -> bool {
        self.machines
            .iter()
            .find(|m| m.name == machine)
            .is_some_and(|m| self.host_folders.matches_saved_machine(machine, &m.target, &m.id))
    }

    /// Build a [`BoundHcRunner`] pinned to `machine`'s current target and core
    /// id, refusing if saved folders/repositories belong to another machine.
    pub(super) fn bound_host_runner(&self, machine: &str) -> Result<BoundHcRunner, String> {
        let host = self.host.clone().ok_or_else(|| {
            "Tempest is running without herdr-core, so it cannot reach other machines.".to_owned()
        })?;
        BoundHcRunner::for_host(
            HcRunner { host, machine: machine.to_owned() },
            &self.machines,
            &self.host_folders,
        )
    }

    /// What there is to know here of a worktree on a host that is to be deleted.
    pub(super) fn host_deletion(
        &self,
        folder: HostFolder,
        repo: String,
        by_git: String,
    ) -> HostDeletion {
        let path = folder.worktree_path();
        let local_repo = self
            .host_folders
            .repo_at(&folder.machine, &repo)
            .and_then(|repo| repo.local_repo.clone());
        let settings = local_repo.as_ref().and_then(|local| self.repo_settings.get(local)).cloned();
        HostDeletion {
            linked: self.issue_links.get(&path).cloned(),
            local_repo,
            settings: settings.unwrap_or_default(),
            trackers: self.trackers.clone(),
            paths: self.paths.clone(),
            asked_at: Instant::now(),
            folder,
            repo,
            path,
            by_git,
        }
    }

    /// Delete a worktree on a host for an agent in it that asked for that
    /// ([`AppCore::archive_asked`]), with `there`, its terminals. Its branch is
    /// kept. As one here it gets its tabs back if it is kept after all, as when
    /// something would be lost that `removal` does not allow for.
    pub(super) fn archive_host_worktree(
        &mut self,
        folder: HostFolder,
        runner: Arc<dyn HostRunner + Send + Sync>,
        by_git: String,
        removal: HostRemoval,
        there: Vec<HcTerminal>,
        cx: &mut Context<Self>,
    ) {
        let (Some(repo), Some(host)) = (folder.repo.clone(), self.host.clone()) else {
            return;
        };
        // Before its tabs go, and what is known of its issue with them.
        let deletion = self.host_deletion(folder, repo, by_git);
        self.set_worktree_aside(&deletion.path, cx);
        cx.spawn(async move |this, cx| {
            let (deletion, deleted) = cx
                .background_executor()
                .spawn(async move {
                    // Also those without a tab, before it is looked at once more.
                    for terminal in &there {
                        let _ = host.end(terminal);
                    }
                    let deleted = deletion.run(&*runner, removal, None);
                    (deletion, deleted)
                })
                .await;
            let Ok(windows) = this.update(cx, |this, _| {
                let first = this.active_or_first_window().map(|window| window.id.clone());
                let mut windows: Vec<_> = this.windows.iter().collect();
                windows.sort_by_key(|window| Some(&window.id) != first.as_ref());
                windows.iter().map(|it| (it.handle, it.view.clone())).collect::<Vec<_>>()
            }) else {
                return;
            };
            // Any window can show it. One can have been closed just now.
            let mut ended = Some((deletion, deleted));
            for (handle, view) in windows {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |app, cx| {
                        if let Some((deletion, deleted)) = ended.take() {
                            app.host_worktree_archived(deletion, deleted, window, cx);
                        }
                    })
                });
            }
        })
        .detach();
        cx.notify();
    }
    /// Apply a fresh machine list from herdr-core (used by both the periodic
    /// watcher and immediate `refresh_machines` calls): revokes Keychain
    /// forwarding if a machine name was rebound to a different SSH target,
    /// updates `self.machines`, and runs full reconnect recovery for any newly
    /// connected machine.
    pub(super) fn apply_machines_update(&mut self, machines: Vec<Machine>, cx: &mut Context<Self>) {
        self.machines_answered(cx);
        let mut identity_changed = false;
        let mut newly_another = Vec::new();
        for machine in &machines {
            let was_another = self.host_is_another_machine(&machine.name);
            if self.host_folders.has_saved_paths(&machine.name) {
                if self.host_folders.machine_identity(&machine.name).is_none() {
                    let prev = self.machines.iter().find(|prev| prev.name == machine.name);
                    let prev_differs = prev.is_some_and(|prev| {
                        prev.target != machine.target
                            || (!prev.id.is_empty()
                                && !machine.id.is_empty()
                                && prev.id != machine.id)
                    });
                    let legacy_target = self
                        .host_folders
                        .host_settings
                        .get(&machine.name)
                        .and_then(|s| {
                            s.forward_keys_target.as_deref().or(s.forward_agent_target.as_deref())
                        })
                        .filter(|old| *old != machine.target)
                        .map(str::to_owned);
                    if let Some(prev) = prev.filter(|_| prev_differs) {
                        if !prev.id.is_empty() {
                            identity_changed |= self.host_folders.bind_machine(
                                &machine.name,
                                &prev.target,
                                &prev.id,
                            );
                        } else {
                            identity_changed |= self
                                .host_folders
                                .record_legacy_target_if_unbound(&machine.name, &prev.target);
                        }
                    } else if let Some(old_target) = legacy_target {
                        identity_changed |= self
                            .host_folders
                            .record_legacy_target_if_unbound(&machine.name, &old_target);
                    } else if !machine.id.is_empty() && !machine.target.is_empty() {
                        identity_changed |= self.host_folders.bind_machine(
                            &machine.name,
                            &machine.target,
                            &machine.id,
                        );
                    }
                } else if !machine.id.is_empty()
                    && self.host_folders.machine_identity(&machine.name).is_some_and(|saved| {
                        saved.id.is_empty() && saved.matches(&machine.target, &machine.id)
                    })
                {
                    identity_changed |=
                        self.host_folders.bind_machine(&machine.name, &machine.target, &machine.id);
                }
            }
            let now_another =
                self.host_folders.is_another_machine(&machine.name, &machine.target, &machine.id);
            if now_another && !was_another {
                newly_another.push(machine.name.clone());
            }
        }
        let mut revoked = Vec::new();
        let mut agent_revoked = Vec::new();
        for machine in &machines {
            if self
                .host_folders
                .revoke_forward_keys_if_target_changed(&machine.name, &machine.target)
            {
                self.bump_host_launch_epoch(&machine.name);
                revoked.push(machine.name.clone());
            }
            if self
                .host_folders
                .revoke_forward_agent_if_target_changed(&machine.name, &machine.target)
            {
                host_fs::set_agent_socket(&machine.name, None);
                agent_revoked.push(machine.name.clone());
            }
        }
        if identity_changed || !revoked.is_empty() || !agent_revoked.is_empty() {
            self.save_host_folders(cx);
        }
        if !newly_another.is_empty() {
            self.show_notice(
                format!(
                    "{} is now the name of another machine. Its saved folders will not be synced to it until you remove them from the sidebar.",
                    newly_another.join(", ")
                ),
                cx,
            );
        }
        if !revoked.is_empty() {
            self.show_notice(
                format!(
                    "Disabled Keychain key forwarding for {} because its SSH target changed. Re-enable in Settings → SSH Hosts if you trust the new target.",
                    revoked.join(", ")
                ),
                cx,
            );
        }
        if !agent_revoked.is_empty() {
            self.show_notice(
                format!(
                    "Stopped forwarding your SSH agent to {} because its SSH target changed. Turn it on again in Settings → SSH Hosts if you trust the new target.",
                    agent_revoked.join(", ")
                ),
                cx,
            );
        }
        if machines == self.machines {
            if identity_changed || !revoked.is_empty() || !newly_another.is_empty() {
                cx.notify();
            }
            return;
        }
        let mut target_changed = Vec::new();
        for now in &machines {
            if self.machines.iter().any(|prev| {
                prev.name == now.name
                    && (prev.target != now.target
                        || (!prev.id.is_empty() && !now.id.is_empty() && prev.id != now.id))
            }) {
                target_changed.push(now.name.clone());
            }
        }
        for machine in &target_changed {
            self.host_helpers.remove(machine);
            host_fs::clear_codex_host_trust_cache(machine);
            self.bump_host_probe_gen(machine);
            self.bump_host_launch_epoch(machine);
            self.on_machine_removed_forwards(machine, cx);
        }
        let newly_removed: Vec<String> = self
            .machines
            .iter()
            .filter(|prev| !machines.iter().any(|now| now.name == prev.name))
            .map(|m| m.name.clone())
            .collect();
        let newly_disconnected: Vec<String> = self
            .machines
            .iter()
            .filter(|prev| {
                prev.is_connected()
                    && !target_changed.contains(&prev.name)
                    && machines.iter().any(|now| now.name == prev.name && !now.is_connected())
            })
            .map(|m| m.name.clone())
            .collect();
        let newly_connected: Vec<String> = machines
            .iter()
            .filter(|now| {
                now.is_connected()
                    && (target_changed.contains(&now.name)
                        || !self
                            .machines
                            .iter()
                            .any(|prev| prev.name == now.name && prev.is_connected()))
            })
            .map(|m| m.name.clone())
            .collect();
        self.machines = machines;
        for machine in newly_removed {
            self.on_machine_removed_forwards(&machine, cx);
        }
        for machine in newly_disconnected {
            self.on_host_disconnected_forwards(&machine, cx);
        }
        for machine in newly_connected {
            self.on_machine_connected(&machine, cx);
        }
        cx.notify();
    }

    /// For how long Automatic chooses a host by what herdr-core said of its
    /// machines: over a look that fails or is slow to be answered, but not for as
    /// long as a call may wait for its answer.
    pub(super) const MACHINES_RECENT_FOR: Duration = Duration::from_secs(10);

    /// herdr-core has just said which machines it has a line to: Automatic goes
    /// by that until it has said nothing more for [`Self::MACHINES_RECENT_FOR`].
    pub(super) fn machines_answered(&mut self, cx: &mut Context<Self>) {
        let lapse = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Self::MACHINES_RECENT_FOR).await;
            let _ = this.update(cx, |this, cx| this.forget_machines_answer(cx));
        });
        if self.machines_recent.replace(lapse).is_none() {
            cx.notify();
        }
    }

    /// Nobody can say now which machines there is a line to.
    pub(super) fn forget_machines_answer(&mut self, cx: &mut Context<Self>) {
        if self.machines_recent.take().is_some() {
            cx.notify();
        }
    }

    /// Whether herdr-core said not long ago which machines there is a line to,
    /// and the connection it did so over is still up. That can have closed
    /// before `session_host_lost` hears of it.
    pub(super) fn knows_connections(&self) -> bool {
        self.machines_recent.is_some() && self.host.as_ref().is_none_or(SessionHost::is_connected)
    }

    /// Take what herdr-core said when asked for its machines over the connection
    /// that was `generation` (`host_generation`). It counts for nothing once that
    /// one is given up, even if it is still open: it would bring back what
    /// [`Self::forget_machines_answer`] did away with. Nor once that one has
    /// closed, which can be before `session_host_lost` hears of it: then agent
    /// forwards stop at once too. Returns whether there is an answer to go by.
    pub(super) fn take_machines_answer(
        &mut self,
        generation: u64,
        answer: Result<Vec<Machine>, tempest_hc::HcError>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.host_generation != generation {
            return false;
        }
        let is_up = !self.reconnecting && self.host.as_ref().is_some_and(SessionHost::is_connected);
        match answer {
            Ok(machines) if is_up => {
                self.apply_machines_update(machines, cx);
                return true;
            }
            // The call found that the connection has ended.
            Err(tempest_hc::HcError::Disconnected) => {
                self.forget_machines_answer(cx);
                self.machines_unverified(cx);
            }
            _ if !is_up => self.machines_unverified(cx),
            // It was only slow, or refused to say.
            _ => {}
        }
        false
    }

    /// herdr-core cannot be asked which hosts are connected: agent forwards stop,
    /// also those still starting, until a regular look is answered.
    pub(super) fn machines_unverified(&mut self, cx: &mut Context<Self>) {
        self.machines_verified = false;
        self.supervise_agent_forwards(cx);
    }

    /// [`Self::take_machines_answer`] for the regular look, which also tells
    /// whether herdr-core can be asked. One over a connection that another has
    /// replaced says nothing of that.
    pub(super) fn take_polled_machines(
        &mut self,
        generation: u64,
        answer: Result<Vec<Machine>, tempest_hc::HcError>,
        cx: &mut Context<Self>,
    ) {
        let taken = self.take_machines_answer(generation, answer, cx);
        if self.host_generation == generation {
            self.machines_verified = taken;
        }
    }

    /// Keep asking herdr-core which machines it has, and whether it has
    /// a line to each. Runs once per process on `AppCore`.
    pub(super) fn watch_machines(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut ticks = 0u32;
            loop {
                // The connection of the moment: after herdr-core has been
                // reconnected to, the one from before answers nothing.
                let Ok((host, generation)) =
                    this.update(cx, |this, _| (this.host.clone(), this.host_generation))
                else {
                    return;
                };
                if host.is_none() {
                    // No herdr-core: no host can be said to be connected.
                    let alive = this.update(cx, |this, cx| {
                        this.forget_machines_answer(cx);
                        this.machines_unverified(cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                }
                if let Some(host) = host {
                    let answer = cx
                        .background_executor()
                        .spawn(async move { host.client().machines() })
                        .await;
                    ticks = ticks.wrapping_add(1);
                    let alive = this.update(cx, |this, cx| {
                        this.take_polled_machines(generation, answer, cx);
                        this.supervise_agent_forwards(cx);
                        // Worktrees made or removed on a host outside
                        // Tempest: a window asks its git for them.
                        if ticks.is_multiple_of(super::host_repos::SYNC_EVERY_TICKS) {
                            for machine in this.machines.iter().filter(|m| m.is_connected()) {
                                if this.host_folders.matches_saved_machine(
                                    &machine.name,
                                    &machine.target,
                                    &machine.id,
                                ) {
                                    this.pending_host_syncs
                                        .entry(machine.name.clone())
                                        .or_insert(false);
                                }
                            }
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        return;
                    }
                }
                cx.background_executor().timer(MACHINES_EVERY).await;
            }
        })
        .detach();
    }

    /// Refresh open remote file trees, Git views, failed remote editors,
    /// transient agent launch errors, failed remote page fetches, and helper
    /// status when a machine connects or reconnects.
    fn on_machine_connected(&mut self, machine: &str, cx: &mut Context<Self>) {
        host_fs::clear_codex_host_trust_cache(machine);
        // A script whose ending could not reach the machine ends now.
        self.end_left_runs(cx);
        let saved_matches = self.machine_matches_saved(machine);
        if saved_matches {
            // Clear any tab errors on this host so tabs that hit a transient
            // disconnect retry cleanly now that the host is reachable again.
            let mut host_tab_ids: Vec<String> = self
                .trees
                .iter()
                .filter(|(path, _)| hosts::parse_host_path(path).is_some_and(|(m, _)| m == machine))
                .flat_map(|(_, tree)| tree.all_panes())
                .flat_map(|pane| pane.tabs.iter())
                .map(|tab| tab.id.clone())
                .collect();
            for win in &self.windows {
                if win
                    .worktree
                    .as_deref()
                    .and_then(hosts::parse_host_path)
                    .is_some_and(|(m, _)| m == machine)
                    && let Some(tree) = &win.detached_tree
                {
                    host_tab_ids.extend(
                        tree.all_panes()
                            .into_iter()
                            .flat_map(|pane| pane.tabs.iter())
                            .map(|tab| tab.id.clone()),
                    );
                }
            }
            for tab_id in host_tab_ids {
                self.tab_errors.remove(&tab_id);
            }
            self.retry_failed_remote_shows(Some(machine), cx);
        }
        if let Some(target) = self.machine_target(machine).map(str::to_owned) {
            self.on_host_reconnected_forwards(machine, &target, cx);
        }
        self.probe_host_helpers(machine, cx);
        if !saved_matches {
            return;
        }
        let host_trees: Vec<String> = self
            .file_trees
            .keys()
            .filter(|path| hosts::parse_host_path(path).is_some_and(|(m, _)| m == machine))
            .cloned()
            .collect();
        for worktree in host_trees {
            self.refresh_host_tree(&worktree, cx);
        }
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let machine_owned = machine.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let Some(view) = view.upgrade() else {
                    continue;
                };
                let git_views: Vec<_> = view
                    .read(cx)
                    .git_views
                    .iter()
                    .filter(|(path, _)| {
                        hosts::parse_host_path(path).is_some_and(|(m, _)| m == machine_owned)
                    })
                    .map(|(_, gv)| gv.clone())
                    .collect();
                for gv in git_views {
                    gv.update(cx, |gv, cx| gv.refresh(cx));
                }
            }
        });
        self.pending_editor_retries.insert(machine.to_owned());
        // If it has repositories, their worktrees are asked for by a window.
        self.pending_host_syncs.insert(machine.to_owned(), true);
        self.refresh_host_sidebar_info(machine, cx);
    }

    /// Retry failed remote editors for any host whose reconnect was observed
    /// without a `Window`.
    pub(super) fn drain_pending_editor_retries(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_editor_retries.is_empty() {
            return;
        }
        let pending: Vec<String> = self.pending_editor_retries.drain().collect();
        let editors: Vec<_> = self.editors.values().cloned().collect();
        for machine in pending {
            for editor in &editors {
                editor.update(cx, |editor, cx| editor.retry_if_failed_on(&machine, window, cx));
            }
        }
    }

    /// Ask again now: after a host was added, dialled or forgotten.
    pub(super) fn refresh_machines(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let generation = self.host_generation;
        cx.spawn(async move |this, cx| {
            let answer =
                cx.background_executor().spawn(async move { host.client().machines() }).await;
            let _ = this.update(cx, |this, cx| {
                this.take_machines_answer(generation, answer, cx);
            });
        })
        .detach();
    }

    /// Bump the helper probe generation for `machine` (only on install/update
    /// or host removal, never on Keychain consent changes).
    pub(super) fn bump_host_probe_gen(&mut self, machine: &str) {
        let entry = self.host_probe_gen.entry(machine.to_owned()).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    /// Read-only probe for `tempest` and `tempest-hook` on `machine`.
    /// Never installs or modifies anything on the host.
    pub(super) fn probe_host_helpers(&mut self, machine: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        if matches!(
            self.host_helpers.get(machine),
            Some(HostHelperUiState::Installing | HostHelperUiState::Checking)
        ) {
            return;
        }
        let machine = machine.to_owned();
        let expected_target = self.machine_target(&machine).map(str::to_owned);
        let probe_gen = self.host_probe_gen.get(&machine).copied().unwrap_or(0);
        let prev_status =
            self.host_helpers.get(&machine).and_then(HostHelperUiState::status).cloned();
        self.host_helpers.insert(machine.clone(), HostHelperUiState::Checking);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let asked = machine.clone();
            let probed = cx
                .background_executor()
                .spawn(async move {
                    host_fs::probe_host_helpers(host.client(), &asked, env!("CARGO_PKG_VERSION"))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if matches!(this.host_helpers.get(&machine), Some(HostHelperUiState::Installing)) {
                    return;
                }
                let now_gen = this.host_probe_gen.get(&machine).copied().unwrap_or(0);
                if now_gen != probe_gen
                    || this.machine_target(&machine) != expected_target.as_deref()
                {
                    // A helper install/update, SSH target change, or host removal
                    // superseded this probe.
                    return;
                }
                match probed {
                    Ok(status) => {
                        let changed = prev_status.as_ref() != Some(&status);
                        this.host_helpers
                            .insert(machine.clone(), HostHelperUiState::Status(status));
                        if changed {
                            this.bump_host_launch_epoch(&machine);
                        }
                    }
                    Err(error) => {
                        this.host_helpers.insert(machine, HostHelperUiState::Error(error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Shared atomic generation counter for `machine`, mirrored with
    /// `host_launch_epoch` so in-flight `SessionHost::open` threads can abort
    /// credential-bearing runs if consent is revoked after `open()`.
    pub(super) fn host_launch_epoch_atom(&mut self, machine: &str) -> std::sync::Arc<AtomicU64> {
        let current = self.host_launch_epoch.get(machine).copied().unwrap_or(0);
        self.host_launch_epoch_atoms
            .entry(machine.to_owned())
            .or_insert_with(|| std::sync::Arc::new(AtomicU64::new(current)))
            .clone()
    }

    /// Invalidate any cached or in-flight host agent launch commands for
    /// `machine` so stale Keychain consent or stale helper state can never be
    /// dispatched later.
    pub(super) fn bump_host_launch_epoch(&mut self, machine: &str) {
        let entry = self.host_launch_epoch.entry(machine.to_owned()).or_insert(0);
        *entry = entry.wrapping_add(1);
        let next = *entry;
        if let Some(atom) = self.host_launch_epoch_atoms.get(machine) {
            atom.store(next, Ordering::SeqCst);
        }
        let stale: Vec<(String, String)> = self
            .prepared_epochs
            .iter()
            .filter(|(_, (m, _))| m == machine)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.prepared.remove(&key);
            self.prepared_epochs.remove(&key);
        }
    }

    pub(super) fn save_host_folders(&mut self, cx: &mut Context<Self>) {
        self.save_host_folders_with_feedback(None, cx);
    }

    pub(super) fn set_host_title(&mut self, path: &str, title: &str, cx: &mut Context<Self>) {
        if self.host_folders.set_title(path, title) {
            self.save_host_folders(cx);
            cx.notify();
        }
    }

    /// Save `host_folders` off the main thread, and do `then` there once they
    /// are on disk. It is not done if they could not be saved.
    pub(super) fn save_host_folders_then(
        &mut self,
        then: impl FnOnce() + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.write_host_folders(None, then, cx);
    }

    /// Save `host_folders` off the main thread. When `forward_keys_change` is
    /// `Some((machine, enabled))` and saving fails, surfaces a visible notice
    /// (and rolls back an attempted enable; a failed disable stays off in
    /// memory for safety while warning that it did not persist to disk).
    pub(super) fn save_host_folders_with_feedback(
        &mut self,
        forward_keys_change: Option<(String, bool)>,
        cx: &mut Context<Self>,
    ) {
        self.write_host_folders(forward_keys_change, || {}, cx);
    }

    fn write_host_folders(
        &mut self,
        forward_keys_change: Option<(String, bool)>,
        then: impl FnOnce() + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        // Each save writes the whole file, on another thread. They are
        // numbered so that an earlier one, arriving late, does not put
        // back what a later one took out. Tests have several such files.
        static ASKED: AtomicU64 = AtomicU64::new(0);
        static WRITTEN: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());
        let number = ASKED.fetch_add(1, Ordering::SeqCst) + 1;
        let (folders, paths) = (self.host_folders.clone(), self.paths.clone());
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move {
                    let mut written = WRITTEN.lock();
                    let written_here = written.entry(paths.root().to_owned()).or_default();
                    if *written_here <= number {
                        folders.save(&paths).map_err(|error| error.to_string())?;
                        *written_here = number;
                    }
                    drop(written);
                    then();
                    Ok::<_, String>(())
                })
                .await;
            if let Err(error) = saved {
                eprintln!("tempest: could not save the folders on hosts: {error}");
                let _ = this.update(cx, |this, cx| {
                    match forward_keys_change {
                        Some((machine, true)) => {
                            // Never leave an unpersisted enable active.
                            this.host_folders.set_forward_keys(&machine, false);
                            this.bump_host_launch_epoch(&machine);
                            this.show_notice(
                                format!(
                                    "Could not save Keychain forwarding setting for {machine}: {error}"
                                ),
                                cx,
                            );
                        }
                        Some((machine, false)) => {
                            // Keep disabled in memory for safety, but warn loudly that
                            // disk still holds the old grant until saved.
                            this.show_notice(
                                format!(
                                    "Disabled Keychain forwarding for {machine} for this session, but could not save to disk (may revert after restart): {error}"
                                ),
                                cx,
                            );
                        }
                        None => {
                            this.show_notice(
                                format!("Could not save SSH host settings: {error}"),
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Status message shown while a host shell or agent tab is waiting for its
    /// SSH host to connect or finish probing helpers.
    pub(super) fn host_waiting_message(&self, worktree: &str, tab: &PaneTab) -> Option<String> {
        if tab.kind != PaneTabKind::Shell && !tab.kind.is_agent() {
            return None;
        }
        let (machine, _) = hosts::parse_host_path(worktree)?;
        if let Some(known) = self.machines.iter().find(|m| m.name == machine) {
            if !known.is_connected() {
                let redacted =
                    Machine { why: known.why.as_deref().map(hosts::shown_reason), ..known.clone() };
                Some(hosts::shown_reason(&tempest_term::hosted::waiting_line(&redacted)))
            } else {
                Some(format!("Starting {}…", tab.label))
            }
        } else if self.knows_connections() {
            Some(hosts::shown_reason(&format!(
                "{machine} is not one of the hosts any more. Add it again in Settings, SSH Hosts."
            )))
        } else {
            Some(hosts::shown_reason(&format!("Waiting for {machine}…")))
        }
    }

    /// The terminal of a tab in a folder on a host. Terminal editors start
    /// immediately; shells wait for the host connection and helper probe so
    /// matching helpers are placed on `PATH`, and coding agents prepare hooks,
    /// MCP config, session resume checks, and opt-in Keychain env vars off the
    /// main thread.
    pub(super) fn host_terminal_for(
        &mut self,
        tab: &PaneTab,
        id: &str,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        let (machine, there) = hosts::parse_host_path(worktree_path)?;
        let Some(host) = self.host.clone() else {
            let message =
                "A terminal on another machine needs herdr-core (hc), which is not running here."
                    .to_owned();
            self.tab_errors.entry(tab.id.clone()).or_insert_with(|| message.clone());
            if self.pending_launch_comments.get(id).is_some_and(|p| p.worktree == worktree_path) {
                self.fail_pending_launch_comments(id, message.clone(), cx);
            }
            if self.pending_check_fix_launches.get(id).is_some_and(|p| p.worktree == worktree_path)
            {
                self.fail_pending_check_fix_launch(id, message.clone(), cx);
            }
            self.fail_pending_move_handover(worktree_path, id, message, cx);
            return None;
        };
        // Where the shell last was, if it said; else the folder.
        let cwd = tab.shell_cwd.clone().unwrap_or_else(|| there.to_owned());
        let mut attach_only = false;
        let mut expected_machine_id: Option<String> = None;
        let mut expected_machine_target: Option<String> = None;
        let mut launch_guard: Option<(std::sync::Arc<AtomicU64>, u64)> = None;
        let launch_key = (worktree_path.to_owned(), id.to_owned());
        let (kind, command, mut env, labels) = match tab.kind {
            PaneTabKind::Shell => {
                let connected = self.machines.iter().any(|m| m.name == machine && m.is_connected());
                if !connected {
                    // Wait until the machine connects and its helper status is
                    // known so matching helpers are placed on `PATH`.
                    return None;
                }
                let live_shell = self
                    .hosted
                    .get(id)
                    .is_some_and(|h| h.worktree == worktree_path && h.kind == "shell");
                let command = match self.host_helpers.get(machine) {
                    Some(HostHelperUiState::Status(HostHelpersStatus::Ready { home, .. })) => {
                        self.shell_probe_retried.remove(&launch_key);
                        HostHelperPaths::from_home(home)
                            .and_then(|paths| {
                                hosts::host_shell_command(&paths, env!("CARGO_PKG_VERSION"))
                            })
                            .unwrap_or_default()
                    }
                    Some(HostHelperUiState::Checking | HostHelperUiState::Installing) => {
                        if live_shell {
                            attach_only = true;
                            Vec::new()
                        } else {
                            return None;
                        }
                    }
                    None => {
                        if live_shell {
                            attach_only = true;
                            Vec::new()
                        } else {
                            self.probe_host_helpers(machine, cx);
                            return None;
                        }
                    }
                    Some(HostHelperUiState::Error(_)) => {
                        if live_shell {
                            attach_only = true;
                            Vec::new()
                        } else if self.shell_probe_retried.insert(launch_key.clone()) {
                            // Retry once per shell tab so a transient probe
                            // failure does not disable helpers for later tabs.
                            self.probe_host_helpers(machine, cx);
                            return None;
                        } else {
                            self.shell_probe_retried.remove(&launch_key);
                            Vec::new()
                        }
                    }
                    Some(HostHelperUiState::Status(
                        HostHelpersStatus::Missing { .. }
                        | HostHelpersStatus::VersionMismatch { .. }
                        | HostHelpersStatus::Unsupported { .. },
                    )) => {
                        self.shell_probe_retried.remove(&launch_key);
                        Vec::new()
                    }
                };
                let mut env = BTreeMap::from([
                    ("TERM".to_owned(), "xterm-256color".to_owned()),
                    ("COLORTERM".to_owned(), "truecolor".to_owned()),
                    ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
                    ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
                    (HOST_MACHINE_ENV.to_owned(), machine.to_owned()),
                    (HOST_FOLDER_ENV.to_owned(), there.to_owned()),
                ]);
                let resolved_mcp = McpToolConfig::resolved(self.config.mcp_tools.as_ref());
                if let Ok(text) = serde_json::to_string(&resolved_mcp) {
                    env.insert(MCP_TOOLS_ENV.to_owned(), text);
                }
                if let Ok(text) = serde_json::to_string(&HostAgentArgs::from_config(&self.config)) {
                    env.insert(HOST_AGENT_ARGS_ENV.to_owned(), text);
                }
                // For the agents started from this shell with `tempest`.
                let review = self.config.change_review.unwrap_or_default();
                env.insert(CHANGE_REVIEW_ENV.to_owned(), review.key().to_owned());
                ("shell", command, env, BTreeMap::new())
            }
            PaneTabKind::Claude
            | PaneTabKind::Codex
            | PaneTabKind::Pi
            | PaneTabKind::Antigravity
            | PaneTabKind::Vibe => {
                let kind = match tab.kind {
                    PaneTabKind::Claude => "claude",
                    PaneTabKind::Codex => "codex",
                    PaneTabKind::Pi => "pi",
                    PaneTabKind::Antigravity => "antigravity",
                    _ => "vibe",
                };
                let current_epoch = self.host_launch_epoch.get(machine).copied().unwrap_or(0);
                // Confirmed alive on the host by an authoritative lookup: attach
                // only, never spawning a fresh empty-argv shell if it vanishes.
                if self.host_reattach_ready.remove(&launch_key) {
                    attach_only = true;
                    self.on_launch_terminal_started(worktree_path, id, cx);
                    (kind, Vec::new(), BTreeMap::new(), BTreeMap::new())
                } else if let Some((prepared_kind, mut launch)) = self.prepared.remove(&launch_key)
                {
                    let meta = self.prepared_epochs.remove(&launch_key);
                    let valid_epoch = prepared_kind == kind
                        && meta
                            .as_ref()
                            .is_some_and(|(m, ep)| m == machine && *ep == current_epoch);
                    if !valid_epoch {
                        // Consent, helpers, kind, or host state changed since
                        // this command was prepared: drop it and re-prepare cleanly.
                        cx.notify();
                        return None;
                    }
                    // Defense in depth: never dispatch Keychain secrets if
                    // forwarding is not currently authorized for this host's
                    // exact live SSH target.
                    if !self.forward_keys_allowed(machine)
                        && let Some(names) = launch.env.remove(GIVEN_ENV_NAMES)
                    {
                        for var in names.split(',').filter(|s| !s.is_empty()) {
                            launch.env.remove(var);
                        }
                    }
                    // If this tab is a pending Move-to-Host handover, verify the original host
                    // identity, target, launch epoch, and repository link BEFORE dispatching!
                    if let Some((move_repo, move_binding)) = self
                        .pending_move_handovers
                        .get(id)
                        .filter(|h| h.host_worktree == worktree_path)
                        .map(|h| (h.local_repo.clone(), h.binding.clone()))
                    {
                        if let Err(reason) =
                            self.verify_move_host_binding(&move_repo, &move_binding)
                        {
                            self.first_prompts.remove(&launch_key);
                            self.tab_errors.insert(tab.id.clone(), reason.clone());
                            self.fail_pending_move_handover(worktree_path, id, reason, cx);
                            return None;
                        }
                        expected_machine_id = Some(move_binding.machine_id.clone());
                        expected_machine_target = Some(move_binding.target.clone());
                        launch_guard =
                            Some((self.host_launch_epoch_atom(machine), move_binding.launch_epoch));
                    } else {
                        // Bind the `OpenSpec` itself to the exact approved SSH
                        // target and launch epoch atomic so revoking consent or
                        // replacing the alias after `open()` still aborts before
                        // `hc.run()` dispatches credentials.
                        expected_machine_target = self.machine_target(machine).map(str::to_owned);
                        launch_guard = Some((self.host_launch_epoch_atom(machine), current_epoch));
                    }
                    // Keep `first_prompts` until creation is confirmed via
                    // `on_launch_terminal_started` so hiding/cancelling while
                    // connecting never drops the prompt.
                    let labels = agents::launch_labels(tab, kind, &launch);
                    (kind, launch.command, launch.env, labels)
                } else {
                    let connected =
                        self.machines.iter().any(|m| m.name == machine && m.is_connected());
                    if !connected {
                        // Wait until the machine connects rather than starting
                        // an unhooked fallback command without hooks, MCP,
                        // prompt, or exact session verification.
                        return None;
                    }
                    if self.tab_errors.contains_key(&tab.id)
                        || !self.launching.insert(launch_key.clone())
                    {
                        return None;
                    }
                    let machine_owned = machine.to_owned();
                    let remote_folder = there.to_owned();
                    let remote_cwd = cwd;
                    let worktree_owned = worktree_path.to_owned();
                    let folder_name = self
                        .host_folders
                        .find(worktree_path)
                        .map(|f| f.name.clone())
                        .unwrap_or_else(|| {
                            there
                                .rsplit('/')
                                .find(|part| !part.is_empty())
                                .unwrap_or("/")
                                .to_owned()
                        });
                    // Verify Move-to-Host host binding BEFORE reading the hand-off prompt or
                    // preparing launch on the host so a rebound alias or removed link never
                    // receives local transcript excerpts.
                    let mut move_binding_check: Option<(String, String, u64)> = None;
                    let mut require_exact_session = false;
                    let mut expected_session_sha256: Option<String> = None;
                    if let Some((local_repo, binding, exact_req, exact_sha)) = self
                        .pending_move_handovers
                        .get(id)
                        .filter(|h| h.host_worktree == worktree_path)
                        .map(|h| {
                            (
                                h.local_repo.clone(),
                                h.binding.clone(),
                                h.require_exact_session,
                                h.expected_session_sha256.clone(),
                            )
                        })
                    {
                        if let Err(reason) = self.verify_move_host_binding(&local_repo, &binding) {
                            self.launching.remove(&launch_key);
                            self.first_prompts.remove(&launch_key);
                            self.tab_errors.insert(tab.id.clone(), reason.clone());
                            self.fail_pending_move_handover(worktree_path, id, reason, cx);
                            return None;
                        }
                        move_binding_check =
                            Some((binding.machine_id, binding.target, binding.launch_epoch));
                        require_exact_session = exact_req;
                        expected_session_sha256 = exact_sha;
                    }
                    let terminal_id = id.to_owned();
                    let tab_id = tab.id.clone();
                    let resume = tab.resume || tab.session_id.is_some();
                    let session_id = tab.session_id.clone();
                    let use_omlx = tab.use_omlx;
                    let prompt = self.first_prompts.get(&launch_key).cloned();
                    let config = self.config.clone();
                    let approved_target = move_binding_check
                        .as_ref()
                        .map(|(_, t, _)| t.clone())
                        .or_else(|| self.machine_target(machine).map(str::to_owned));
                    let move_expected_id =
                        move_binding_check.as_ref().map(|(mid, _, _)| mid.clone());
                    let forward_keys = self.forward_keys_allowed(machine);
                    let known_helpers =
                        self.host_helpers.get(machine).and_then(HostHelperUiState::status).cloned();
                    let launch_epoch =
                        move_binding_check.as_ref().map(|(_, _, ep)| *ep).unwrap_or(current_epoch);
                    #[cfg(test)]
                    let keychain_service = self.keychain_service.clone();
                    enum PrepOutcome {
                        Reattach,
                        Disconnected,
                        Launch(host_fs::PreparedHostAgent),
                    }
                    cx.spawn(async move |this, cx| {
                        let prep_machine = machine_owned.clone();
                        let prep_id = terminal_id.clone();
                        let prep_worktree = worktree_owned.clone();
                        let built = cx
                            .background_executor()
                            .spawn(async move {
                                // Authoritative post-connect lookup: if the
                                // terminal is already present on this host,
                                // reattach instead of preparing a fresh start.
                                let wanted = BTreeMap::from([(
                                    tempest_hc::labels::TERMINAL.to_owned(),
                                    prep_id.clone(),
                                )]);
                                let (found, machines) = match host.client().list_with_machines(&wanted)
                                {
                                    Ok(pair) => pair,
                                    Err(
                                        tempest_hc::HcError::Disconnected
                                        | tempest_hc::HcError::Timeout(_)
                                        | tempest_hc::HcError::Unavailable(_),
                                    ) => return Ok(PrepOutcome::Disconnected),
                                    Err(error) => {
                                        return Err(format!(
                                            "Could not check terminals on {prep_machine}: {}",
                                            host_fs::hc_error(&prep_machine, error)
                                        ));
                                    }
                                };
                                let Some(live_machine) = machines
                                    .iter()
                                    .find(|m| m.name == prep_machine && m.is_connected())
                                else {
                                    return Ok(PrepOutcome::Disconnected);
                                };
                                // If this launch carries a Move-to-Host hand-off prompt, enforce
                                // the original machine ID and target BEFORE preparing the launch.
                                if let Some(expected_id) = move_expected_id.as_deref()
                                    && (live_machine.id != expected_id
                                        || approved_target.as_deref()
                                            != Some(live_machine.target.as_str()))
                                {
                                    return Err(format!(
                                        "Host '{prep_machine}' registration or target changed before starting the moved agent; hand-off prompt discarded."
                                    ));
                                }
                                // Re-verify against herdr-core's live SSH target
                                // before reading any Keychain secrets, so an
                                // out-of-band machine replacement under the same
                                // name never receives secrets between polls.
                                let forward_keys = forward_keys
                                    && approved_target.as_deref()
                                        == Some(live_machine.target.as_str());
                                let prefix = format!("{prep_machine}/");
                                if found.iter().any(|t| {
                                    t.address.starts_with(&prefix)
                                        && t.labels
                                            .get(tempest_hc::labels::WORKTREE)
                                            .map(String::as_str)
                                            == Some(prep_worktree.as_str())
                                        && t.labels
                                            .get(tempest_hc::labels::KIND)
                                            .map(String::as_str)
                                            == Some(kind)
                                }) {
                                    return Ok(PrepOutcome::Reattach);
                                }
                                let keychain = if forward_keys {
                                    #[cfg(test)]
                                    let store = match keychain_service {
                                        Some(service) => Ok(MacKeychain::new(service)),
                                        None => MacKeychain::from_env(),
                                    };
                                    #[cfg(not(test))]
                                    let store = MacKeychain::from_env();
                                    Some(store.map_err(|error| {
                                        format!("Invalid Keychain configuration: {error}")
                                    })?)
                                } else {
                                    None
                                };
                                let req = host_fs::HostAgentLaunchRequest {
                                    machine: &prep_machine,
                                    remote_folder: &remote_folder,
                                    remote_cwd: &remote_cwd,
                                    worktree_path: &prep_worktree,
                                    folder_name: &folder_name,
                                    terminal_id: &prep_id,
                                    kind,
                                    resume,
                                    session_id: session_id.as_deref(),
                                    require_exact_session,
                                    expected_session_sha256: expected_session_sha256.as_deref(),
                                    prompt: prompt.as_deref(),
                                    config: &config,
                                    forward_keys,
                                    secrets: keychain
                                        .as_ref()
                                        .map(|k| k as &dyn tempest_core::secrets::SecretStore),
                                    known_helpers,
                                };
                                host_fs::prepare_host_agent_launch_with(
                                    host.client(),
                                    &req,
                                    &host_fs::HostAgentOptions {
                                        use_omlx,
                                        approved_target: approved_target.as_deref(),
                                        ..Default::default()
                                    },
                                )
                                .map(PrepOutcome::Launch)
                            })
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            this.launching.remove(&launch_key);
                            match built {
                                Ok(PrepOutcome::Reattach) => {
                                    this.host_reattach_ready.insert(launch_key);
                                }
                                Ok(PrepOutcome::Disconnected) => {
                                    // Transient disconnect between poll and lookup: leave
                                    // `tab_errors` empty and `first_prompts` intact so the
                                    // tab retries automatically when the host reconnects.
                                }
                                Ok(PrepOutcome::Launch(prepared)) => {
                                    // Validate epoch BEFORE updating `host_helpers` or
                                    // `prepared` so a stale preparation can never overwrite
                                    // a newer install/probe or dispatch revoked secrets.
                                    let now_epoch = this
                                        .host_launch_epoch
                                        .get(&machine_owned)
                                        .copied()
                                        .unwrap_or(0);
                                    let has_secrets =
                                        prepared.command.env.contains_key(GIVEN_ENV_NAMES);
                                    if let Some((move_repo, move_binding)) = this
                                        .pending_move_handovers
                                        .get(&terminal_id)
                                        .filter(|h| h.host_worktree == worktree_owned)
                                        .map(|h| (h.local_repo.clone(), h.binding.clone()))
                                    {
                                        if let Err(reason) =
                                            this.verify_move_host_binding(&move_repo, &move_binding)
                                        {
                                            this.first_prompts.remove(&launch_key);
                                            this.tab_errors.insert(tab_id, reason.clone());
                                            this.fail_pending_move_handover(
                                                &worktree_owned,
                                                &terminal_id,
                                                reason,
                                                cx,
                                            );
                                            return;
                                        }
                                        // Record ACTUAL hook availability for THIS launch rather
                                        // than assuming installed helpers guarantee active hooks.
                                        if let Some(handover) =
                                            this.pending_move_handovers.get_mut(&terminal_id)
                                        {
                                            handover.expect_hooks = prepared.command.hooks_active;
                                        }
                                    }
                                    if now_epoch != launch_epoch
                                        || (has_secrets
                                            && !this.forward_keys_allowed(&machine_owned))
                                    {
                                        cx.notify();
                                        return;
                                    }
                                    if let Some(status) = prepared.probed_helpers
                                        && !matches!(
                                            this.host_helpers.get(&machine_owned),
                                            Some(HostHelperUiState::Installing)
                                        )
                                    {
                                        this.host_helpers.insert(
                                            machine_owned.clone(),
                                            HostHelperUiState::Status(status),
                                        );
                                    }
                                    if let Some(reason) = &prepared.command.hooks_disabled_reason {
                                        eprintln!(
                                            "tempest: host {kind} is running without hooks: {reason}"
                                        );
                                    }
                                    this.prepared_epochs
                                        .insert(launch_key.clone(), (machine_owned, launch_epoch));
                                    this.prepared
                                        .insert(launch_key, (kind.to_owned(), prepared.command));
                                }
                                Err(error) => {
                                    eprintln!("tempest: could not start host {kind}: {error}");
                                    this.tab_errors.insert(tab_id, error.clone());
                                    if this
                                        .pending_launch_comments
                                        .get(&terminal_id)
                                        .is_some_and(|p| p.worktree == worktree_owned)
                                    {
                                        this.fail_pending_launch_comments(
                                            &terminal_id,
                                            error.clone(),
                                            cx,
                                        );
                                    }
                                    if this
                                        .pending_check_fix_launches
                                        .get(&terminal_id)
                                        .is_some_and(|p| p.worktree == worktree_owned)
                                    {
                                        this.fail_pending_check_fix_launch(
                                            &terminal_id,
                                            error.clone(),
                                            cx,
                                        );
                                    }
                                    this.first_prompts.remove(&launch_key);
                                    this.fail_pending_move_handover(
                                        &worktree_owned,
                                        &terminal_id,
                                        error,
                                        cx,
                                    );
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                    return None;
                }
            }
            PaneTabKind::Editor => {
                let file_path = tab.editor_file_path.as_deref()?;
                let (file_machine, remote_file) = hosts::parse_host_path(file_path)?;
                if file_machine != machine {
                    return None;
                }
                let editor = self.config.editor.as_deref().unwrap_or("nvim");
                let editor =
                    if matches!(editor, "monaco" | "code" | "zed") { "nvim" } else { editor };
                (
                    "editor",
                    hosts::remote_editor_command(editor, remote_file, tab.editor_line_number)?,
                    BTreeMap::from([
                        ("TERM".to_owned(), "xterm-256color".to_owned()),
                        ("COLORTERM".to_owned(), "truecolor".to_owned()),
                        ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
                        ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
                    ]),
                    BTreeMap::from([(tempest_hc::labels::LABEL.to_owned(), tab.label.clone())]),
                )
            }
            _ => return None,
        };
        if !attach_only && kind != "editor" {
            let target = expected_machine_target
                .clone()
                .or_else(|| self.machine_target(machine).map(str::to_owned));
            if expected_machine_target.is_none() {
                expected_machine_target = target.clone();
            }
            if let Some(target_str) = target
                && let Some(machine_id) = self
                    .machines
                    .iter()
                    .find(|m| m.name == machine && !m.id.is_empty())
                    .map(|m| m.id.clone())
            {
                let token = self.mint_remote_browser_grant(
                    machine,
                    &target_str,
                    &machine_id,
                    worktree_path,
                    id,
                    kind,
                    tab.label.clone(),
                );
                env.insert(tempest_core::browser::protocol::BROWSER_TOKEN_ENV.to_owned(), token);
            }
        }
        // This Mac's ssh-agent, when the user forwards it there: the path
        // stays the same while the forward is started again, so a terminal
        // keeps it.
        if kind != "editor"
            && let Some(socket) = host_fs::agent_socket(machine)
        {
            env.insert(tempest_core::port_forward::agent::SSH_AUTH_SOCK.to_owned(), socket);
        }
        let size = TermSize::new(120, 40);
        let spec = OpenSpec {
            terminal_id: id.to_owned(),
            command,
            cwd: Some(cwd),
            env,
            worktree: worktree_path.to_owned(),
            kind: kind.to_owned(),
            labels,
            machine: Some(machine.to_owned()),
            restored: None,
            attach_only,
            expected_machine_id,
            expected_machine_target,
            launch_guard,
            pre_launch_lock: None,
        };
        let (terminal, events): (_, futures::channel::mpsc::UnboundedReceiver<TerminalEvent>) =
            host.open(spec, size);
        let view = cx.new(|cx| {
            TerminalView::new(terminal, events, cx).with_machine(Some(machine.to_owned()))
        });
        let event_worktree = worktree_path.to_owned();
        let terminal_id = id.to_owned();
        cx.subscribe(&view, move |this, _, event: &TerminalViewEvent, cx| {
            this.on_terminal_event(&event_worktree, &terminal_id, event, cx)
        })
        .detach();
        self.terminals.insert((worktree_path.to_owned(), id.to_owned()), view.clone());
        Some(view)
    }
}

impl AppView {
    /// The machine and the folder there, when the selected worktree is
    /// on a host.
    pub(super) fn selected_host(&self) -> Option<(String, String)> {
        let (machine, there) = hosts::parse_host_path(self.selected.as_deref()?)?;
        Some((machine.to_owned(), there.to_owned()))
    }

    /// Whether a command cannot be carried out for the selected worktree
    /// because it is on a host; says so if it cannot.
    pub(super) fn refused_on_host(&mut self, command_id: &str, cx: &mut Context<Self>) -> bool {
        if self.selected_host().is_none() || !LOCAL_ONLY.contains(&command_id) {
            return false;
        }
        self.notice.set(
            "Not available yet for a folder on another machine: its files are not here.".to_owned(),
        );
        cx.notify();
        true
    }

    #[cfg(test)]
    pub(super) fn forward_keys_allowed(&self, machine: &str, cx: &App) -> bool {
        self.core.read(cx).forward_keys_allowed(machine)
    }

    #[cfg(test)]
    pub(super) fn apply_machines_update(
        &mut self,
        machines: Vec<Machine>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| core.apply_machines_update(machines, cx));
        if let Some(window) = window {
            self.drain_pending_editor_retries(window, cx);
        }
    }

    pub(super) fn drain_pending_editor_retries(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| core.drain_pending_editor_retries(window, cx));
        // And the hosts whose repositories are to be asked for their worktrees.
        let syncs = self.core.update(cx, |core, _| std::mem::take(&mut core.pending_host_syncs));
        for (machine, probe) in syncs {
            self.sync_host_repos(&machine, probe, window, cx);
        }
    }

    pub(super) fn probe_host_helpers(&mut self, machine: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.probe_host_helpers(machine, cx));
    }

    /// Ask the user for consent, then download/copy and install `tempest` and
    /// `tempest-hook` onto `machine` at `~/.local/share/tempest/bin/`.
    pub(super) fn install_host_helpers(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (host, installing, status, approved_target, local_bin_dir, cache_dir) = {
            let core = self.core.read(cx);
            let local_bin_dir = core
                .hook_binary
                .as_deref()
                .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
                .or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .and_then(|e| e.parent().map(std::path::Path::to_path_buf))
                });
            (
                core.host.clone(),
                matches!(core.host_helpers.get(machine), Some(HostHelperUiState::Installing)),
                core.host_helpers.get(machine).and_then(HostHelperUiState::status).cloned(),
                core.machine_target(machine).map(str::to_owned),
                local_bin_dir,
                helpers_cache_dir(&core.paths),
            )
        };
        let Some(host) = host else {
            self.notice.set("herdr-core (hc) is not running.".to_owned());
            cx.notify();
            return;
        };
        if installing {
            return;
        }
        let Some(status) = status else {
            self.probe_host_helpers(machine, cx);
            return;
        };
        let Some(target) = status.target() else {
            self.notice.set(format!("Tempest has no prebuilt helpers for {machine}'s platform."));
            cx.notify();
            return;
        };
        let Some(approved_target) = approved_target else {
            self.notice.set(format!("Cannot install helpers on {machine}: SSH target is unknown."));
            cx.notify();
            return;
        };
        let home = status.home().to_owned();
        let is_update = matches!(status, HostHelpersStatus::VersionMismatch { .. });
        let version = env!("CARGO_PKG_VERSION");
        let machine = machine.to_owned();
        // Resolve the install source description off the main thread so
        // filesystem stats and cache SHA-256 verification never stall GPUI.
        cx.spawn_in(window, async move |this, cx| {
            let desc_bin = local_bin_dir.clone();
            let desc_cache = cache_dir.clone();
            let source_desc = cx
                .background_executor()
                .spawn(async move {
                    describe_install_source(target, version, desc_bin.as_deref(), &desc_cache)
                })
                .await;
            let title = if is_update {
                format!("Update Tempest helpers on {machine}?")
            } else {
                format!("Install Tempest helpers on {machine}?")
            };
            let verb = if is_update { "Update" } else { "Install" };
            let detail = format!(
                "Tempest will place `tempest` and `tempest-hook` (v{version}, {}) into ~/.local/share/tempest/bin/ on {machine} ({approved_target}), {source_desc}.\n\nThis enables activity dots, notifications, session resume, and Tempest's MCP tools for coding agents on {machine}. Agents already running keep running; new agent tabs will use the helpers.",
                target.display_name(),
            );
            let answer = match cx.update(|window, cx| {
                window.prompt(
                    gpui_kit::PromptLevel::Info,
                    &title,
                    Some(&detail),
                    &[verb, "Cancel"],
                    cx,
                )
            }) {
                Ok(answer) => answer,
                Err(_) => return,
            };
            if answer.await != Ok(0) {
                return;
            }
            let still_approved = this
                .update(cx, |this, cx| {
                    let approved = this.core.update(cx, |core, cx| {
                        if core.machine_target(&machine) != Some(approved_target.as_str()) {
                            return false;
                        }
                        core.bump_host_probe_gen(&machine);
                        core.host_helpers.insert(machine.clone(), HostHelperUiState::Installing);
                        cx.notify();
                        true
                    });
                    if !approved {
                        this.notice.set(format!(
                            "Cancelled helper installation for {machine}: its SSH target changed."
                        ));
                        cx.notify();
                        return false;
                    }
                    this.notice.set(format!("Installing Tempest helpers on {machine}…"));
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !still_approved {
                return;
            }
            let asked = machine.clone();
            let check_target = approved_target.clone();
            let installed = cx
                .background_executor()
                .spawn(async move {
                    let resolved = resolve_helper_binaries(
                        target,
                        version,
                        local_bin_dir.as_deref(),
                        &cache_dir,
                    )?;
                    // Re-verify against herdr-core's live SSH target before
                    // every remote install stage so an alias swap during
                    // download, confirmation, or upload aborts cleanly.
                    host_fs::install_host_helpers_for_target(
                        host.client(),
                        &asked,
                        Some(&check_target),
                        &home,
                        &resolved,
                        version,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let notice = this.core.update(cx, |core, cx| {
                    if core.machine_target(&machine) != Some(approved_target.as_str()) {
                        // Alias changed while install was running: discard this
                        // obsolete completion without clobbering the new target's
                        // already-probed or in-progress helper state.
                        if matches!(
                            core.host_helpers.get(&machine),
                            Some(HostHelperUiState::Installing)
                        ) {
                            core.host_helpers.remove(&machine);
                        }
                        cx.notify();
                        return None;
                    }
                    let msg = match installed {
                        Ok(status) => {
                            let ready = status.is_ready();
                            core.host_helpers
                                .insert(machine.clone(), HostHelperUiState::Status(status));
                            core.bump_host_probe_gen(&machine);
                            core.bump_host_launch_epoch(&machine);
                            if ready {
                                format!(
                                    "Installed Tempest helpers (v{version}) on {machine}. New agent tabs on {machine} will report status and have MCP tools."
                                )
                            } else {
                                format!(
                                    "Helpers were copied to {machine}, but the version check did not match v{version}."
                                )
                            }
                        }
                        Err(error) => {
                            core.host_helpers
                                .insert(machine.clone(), HostHelperUiState::Error(error.clone()));
                            format!("Could not install helpers on {machine}: {error}")
                        }
                    };
                    cx.notify();
                    Some(msg)
                });
                if let Some(msg) = notice {
                    this.notice.set(msg);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Turn forwarding this Mac's ssh-agent to `machine` on or off. Off takes
    /// effect at once; on asks first, and binds the grant to `machine`'s
    /// exact current SSH target.
    pub(super) fn toggle_host_forward_agent(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (enabled, target) = {
            let core = self.core.read(cx);
            (
                core.host_folders.host_settings.get(machine).is_some_and(|s| s.forward_agent),
                core.machine_target(machine).map(str::to_owned),
            )
        };
        if enabled {
            self.core.update(cx, |core, cx| core.disallow_agent_forward(machine, cx));
            return;
        }
        let Some(target) = target else {
            self.notice.set(format!(
                "Cannot forward your SSH agent to {machine}: its SSH target is unknown."
            ));
            cx.notify();
            return;
        };
        let detail = format!(
            "While {machine} ({target}) is connected, programs there can use the SSH keys in this Mac's ssh-agent: git can clone, fetch and push with them, in new worktrees, the Git view, and terminals and agents started from now on. The keys themselves never leave this Mac.\n\nAnyone with root access to {machine} could use them too while it is connected. Only enable this for a machine you trust."
        );
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Forward your SSH agent to {machine}?"),
            Some(&detail),
            &["Allow", "Cancel"],
            cx,
        );
        let machine = machine.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            // The id the socket is named after (made now for hosts added
            // with `hc machine add` rather than here), and the host to ask
            // for its home folder.
            let Ok((host, client_id)) = this.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| {
                    let had_id = core.host_folders.client_id.is_some();
                    let _ = core.host_folders.remote_session();
                    if !had_id {
                        core.save_host_folders(cx);
                    }
                    (core.host.clone(), core.host_folders.client_id.clone().unwrap_or_default())
                })
            }) else {
                return;
            };
            let resolved = match host {
                Some(host) => {
                    let asked = machine.clone();
                    cx.background_executor()
                        .spawn(async move {
                            super::agent_forwards::resolve_agent_socket(&host, &asked, &client_id)
                        })
                        .await
                }
                None => Err("herdr-core is not running".to_owned()),
            };
            let _ = this.update(cx, |this, cx| {
                let socket = match resolved {
                    Ok(socket) => socket,
                    Err(error) => {
                        this.notice
                            .set(format!("Could not forward your SSH agent to {machine}: {error}"));
                        cx.notify();
                        return;
                    }
                };
                let ok = this.core.update(cx, |core, cx| {
                    if core.machine_target(&machine) != Some(target.as_str()) {
                        return false;
                    }
                    core.allow_agent_forward(&machine, &target, &socket, cx);
                    true
                });
                if !ok {
                    this.notice.set(format!(
                        "Did not forward your SSH agent to {machine}: its SSH target changed."
                    ));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Toggle whether Keychain agent environment variables may be sent to
    /// `machine`. Turning off takes effect immediately; turning on always
    /// asks for explicit confirmation naming the variables and binds the grant
    /// to `machine`'s exact current SSH target.
    pub(super) fn toggle_host_forward_keys(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (already_enabled, target, names) = {
            let core = self.core.read(cx);
            (
                core.forward_keys_allowed(machine) || core.host_folders.forward_keys(machine),
                core.machine_target(machine).map(str::to_owned),
                configured_key_names(&core.config),
            )
        };
        if already_enabled {
            self.core.update(cx, |core, cx| {
                core.host_folders.set_forward_keys(machine, false);
                core.bump_host_launch_epoch(machine);
                core.save_host_folders_with_feedback(Some((machine.to_owned(), false)), cx);
                cx.notify();
            });
            return;
        }
        let Some(target) = target else {
            self.notice.set(format!(
                "Cannot enable Keychain key forwarding for {machine}: host target is unknown."
            ));
            cx.notify();
            return;
        };
        let detail = if names.is_empty() {
            format!(
                "No Keychain environment variables are configured in Settings → Environment yet. If you allow this, any variables you add there later will be sent in the environment of Claude, Codex, Pi, Antigravity, and Mistral Vibe agents launched on {machine} ({target}).\n\nOnly enable this for a machine you trust."
            )
        } else {
            format!(
                "The values of {} from your Mac's Keychain will be passed in the environment of agents launched on {machine} ({target}) (never stored in files or command lines).\n\nOnly enable this for a machine you trust.",
                names.join(", ")
            )
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Send Keychain keys to {machine}?"),
            Some(&detail),
            &["Allow", "Cancel"],
            cx,
        );
        let machine = machine.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| {
                    let ok = this.core.update(cx, |core, cx| {
                        if core.machine_target(&machine) != Some(target.as_str()) {
                            return false;
                        }
                        core.host_folders.set_forward_keys_for(&machine, Some(&target), true);
                        core.bump_host_launch_epoch(&machine);
                        core.save_host_folders_with_feedback(Some((machine.clone(), true)), cx);
                        cx.notify();
                        true
                    });
                    if !ok {
                        this.notice.set(format!(
                            "Did not enable Keychain forwarding for {machine}: its SSH target changed."
                        ));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// The hosts and their folders, under the repositories in the sidebar.
    pub(super) fn render_hosts(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        // A folder whose machine herdr-core no longer has is still shown,
        // so that it can be taken out.
        let (machines, folders, host_repos) = {
            let core = self.core.read(cx);
            (
                core.machines.clone(),
                core.host_folders.folders.clone(),
                core.host_folders.repos.clone(),
            )
        };
        let mut names: Vec<String> = machines.iter().map(|machine| machine.name.clone()).collect();
        for folder in &folders {
            if !names.contains(&folder.machine) {
                names.push(folder.machine.clone());
            }
        }
        // The heading is there with no hosts too, for its + button.
        rows.push(
            div()
                .mt_3()
                .px_2()
                .h(px(20.))
                .flex()
                .items_center()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme::overlay())
                .child(div().flex_1().child("HOSTS"))
                .child(
                    div().debug_selector(|| "hosts-add-host".to_owned()).child(
                        Button::new("hosts-add-host")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("Add SSH Host…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.run_command("add-host", window, cx)
                            })),
                    ),
                )
                .into_any_element(),
        );
        for name in names {
            let machine = machines.iter().find(|machine| machine.name == name);
            let another = self.core.read(cx).host_is_another_machine(&name);
            let group = SharedString::from(format!("host-row-{name}"));
            let words = if another {
                "Another machine now has this name. Remove the old folders below to use it."
                    .to_owned()
            } else {
                match machine {
                    Some(machine) => state_words(machine),
                    None => "No longer one of the hosts".to_owned(),
                }
            };
            let dot_color = if another { theme::yellow() } else { state_color(machine) };
            let add_to = name.clone();
            rows.push(
                div()
                    .id(SharedString::from(format!("host-{name}")))
                    .group(group.clone())
                    .h(px(28.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .rounded_md()
                    .text_color(theme::subtext())
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                    .tooltip({
                        let words = words.clone();
                        move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(words.clone())
                                .build(window, cx)
                        }
                    })
                    .child(
                        div()
                            .w(px(12.))
                            .flex()
                            .justify_center()
                            .child(div().size(px(7.)).rounded_full().bg(dot_color)),
                    )
                    .child(Icon::new(IconName::Globe).with_size(px(14.)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(name.to_uppercase()),
                    )
                    .when(machine.is_some() && !another, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("host-add-folder-{name}")))
                                .size(px(20.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .text_color(theme::overlay())
                                .invisible()
                                .group_hover(group, |style| style.visible())
                                .hover(|style| {
                                    style.bg(theme::surface1()).text_color(theme::text())
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_add_host_folder(&add_to, window, cx);
                                }))
                                .child(Icon::new(IconName::Plus).with_size(px(12.))),
                        )
                    })
                    .into_any_element(),
            );
            if another {
                rows.push(
                    div()
                        .id(SharedString::from(format!("host-another-machine-{name}")))
                        .debug_selector({
                            let name = name.clone();
                            move || format!("host-another-machine-{name}")
                        })
                        .pl(px(26.))
                        .pr_2()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.))
                        .text_color(theme::yellow())
                        .child(Icon::new(IconName::TriangleAlert).with_size(px(12.)))
                        .child(div().flex_1().child(
                            "Another machine now has this name. Remove old folders to use it.",
                        ))
                        .into_any_element(),
                );
            }
            let (plain_hidden, plain_shown): (Vec<&HostFolder>, Vec<&HostFolder>) = folders
                .iter()
                .filter(|f| f.machine == name && f.repo.is_none())
                .partition(|f| self.is_worktree_hidden(&f.worktree_path(), cx));
            for folder in plain_shown {
                rows.push(self.render_host_folder(folder, false, px(26.), None, false, cx));
            }
            if !plain_hidden.is_empty() {
                let hidden_key = format!("host-plain-{name}");
                let open = self.hidden_shown.contains(&hidden_key);
                let toggle_key = hidden_key.clone();
                rows.push(
                    div()
                        .id(SharedString::from(format!("hidden-{hidden_key}")))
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
                            if !this.hidden_shown.remove(&toggle_key) {
                                this.hidden_shown.insert(toggle_key.clone());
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
                        .child(format!("Hidden  {}", plain_hidden.len()))
                        .into_any_element(),
                );
                if open {
                    for folder in plain_hidden {
                        rows.push(
                            div()
                                .opacity(0.6)
                                .child(self.render_host_folder(
                                    folder,
                                    false,
                                    px(26.),
                                    None,
                                    false,
                                    cx,
                                ))
                                .into_any_element(),
                        );
                    }
                }
            }
            // A repository that is also one of this Mac's is listed there.
            for repo in host_repos.iter().filter(|repo| repo.machine == name) {
                if !self.is_linked_host_repo(repo, cx) {
                    rows.extend(self.render_host_repo(repo, cx));
                }
            }
        }
        rows
    }

    /// Whether a repository on a host is listed with one of this Mac's.
    pub(super) fn is_linked_host_repo(&self, repo: &hosts::HostRepo, cx: &App) -> bool {
        repo.local_repo
            .as_ref()
            .is_some_and(|local| self.core.read(cx).repos.iter().any(|ours| ours.path == *local))
    }

    /// A folder on a host. `tagged` says which machine it is on, for one
    /// listed among a local repository's worktrees. When `drag_group` is `Some`
    /// and `manual_order` is true, the row can be dragged and dropped to
    /// reorder within that repository group.
    pub(super) fn render_host_folder(
        &self,
        folder: &HostFolder,
        tagged: bool,
        indent: gpui_kit::Pixels,
        drag_group: Option<&str>,
        manual_order: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = folder.worktree_path();
        // A worktree says which branch it has out; a plain folder, where it is.
        let under = match (&folder.repo, &folder.branch) {
            (Some(_), Some(branch)) => (IconName::GitBranch, branch.clone()),
            _ => (IconName::Folder, folder.path.clone()),
        };
        let machine_tag = tagged.then(|| folder.machine.clone());
        let selected = self.selected.as_deref() == Some(path.as_str());
        let (activity, open_prs, linked_issue, open_in_other_window) = {
            let core = self.core.read(cx);
            (
                core.worktree_activity(&path)
                    .filter(|activity| *activity != tempest_core::attention::Activity::Idle),
                core.sidebar_open_prs(&path),
                core.issue_links.get(&path).cloned(),
                core.primary_window_for(&path).is_some_and(|w| w.id != self.window_id),
            )
        };
        let group = SharedString::from(format!("host-folder-{path}"));
        let select = path.clone();
        let right_click_path = path.clone();
        div()
            .id(SharedString::from(format!("host-folder-{path}")))
            .debug_selector({
                let path = path.clone();
                move || format!("host-folder-{path}")
            })
            .group(group)
            .relative()
            .pl(indent)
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
                cx.listener(move |this, _, window, cx| this.select_worktree(&select, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    this.clear_sidebar_menus();
                    this.host_menu =
                        Some(HostMenu { position: event.position, path: right_click_path.clone() });
                    cx.notify();
                }),
            )
            .when_some(drag_group.filter(|_| manual_order), |row, group_key| {
                let dragged = super::DraggedWorktree {
                    group_key: group_key.to_owned(),
                    worktree_path: path.clone(),
                    label: folder.label().to_owned(),
                };
                row.on_drag(dragged, |dragged, _, _, cx| {
                    let label = dragged.label.clone();
                    cx.new(|_| crate::terminal_view::DraggedFileLabel(label))
                })
                .when(cx.has_active_drag(), |row| {
                    row.child(self.worktree_drop_zone(&path, group_key, &path, false, cx))
                        .child(self.worktree_drop_zone(&path, group_key, &path, true, cx))
                })
            })
            .child(
                div()
                    .w(px(14.))
                    .h(px(18.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(match activity {
                        Some(activity) => div()
                            .size(px(7.))
                            .rounded_full()
                            .bg(super::agents::activity_color(activity)),
                        None => div()
                            .size(px(7.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::surface1()),
                    }),
            )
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
                            .text_size(px(13.))
                            .gap_2()
                            .text_color(if selected { theme::text() } else { theme::subtext1() })
                            .child(div().flex_1().truncate().child(folder.label().to_owned()))
                            .when(open_in_other_window, |row| {
                                row.child(
                                    Icon::new(IconName::ExternalLink)
                                        .with_size(px(10.))
                                        .text_color(theme::overlay()),
                                )
                            })
                            .children(self.render_sidebar_pr_badge(&path, &path, &open_prs, cx))
                            .children(machine_tag.map(|machine| {
                                // Which machine it is on, among the local ones.
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_1p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme::surface1())
                                    .text_size(px(10.))
                                    .text_color(theme::subtext())
                                    .child(Icon::new(IconName::Globe).with_size(px(9.)))
                                    .child(machine)
                            })),
                    )
                    .child(
                        div()
                            .h(px(16.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(Icon::new(under.0).with_size(px(10.)))
                            .child(div().flex_1().min_w_0().truncate().child(under.1))
                            .children(linked_issue.map(|issue| {
                                self.render_sidebar_issue_tag(&path, &path, &issue, cx)
                            })),
                    )
                    .children(self.render_sidebar_expanded_prs(&path, &path, &open_prs, cx))
                    .children(self.render_sidebar_run_badge(&path, cx)),
            )
            .into_any_element()
    }

    pub(super) fn rename_host_folder(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.core.read(cx).host_folders.find(path).cloned() else {
            return;
        };
        self.open_title_host_folder(folder, window, cx);
    }

    pub(super) fn render_host_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.host_menu.as_ref()?;
        let (folder, is_main, branch, muted) = {
            let core = self.core.read(cx);
            let folder = core.host_folders.find(&menu.path)?.clone();
            let is_main = folder.repo.is_some() && core.host_folders.is_main_checkout(&folder);
            let branch = if folder.repo.is_some() {
                folder.branch.clone()
            } else {
                folder.branch.clone().or_else(|| {
                    core.discovered_branch_heads.get(&menu.path).and_then(|b| b.clone())
                })
            };
            let muted = core.is_worktree_muted(&menu.path);
            (folder, is_main, branch, muted)
        };
        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let line = || div().h(px(1.)).mx_2().my_1().bg(theme::surface1());
        let mut list = div()
            .min_w(px(180.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.host_menu = None;
                cx.notify();
            }));
        if let Some(branch) = branch {
            list = list.child(item("host-menu-copy-branch", "Copy Branch Name", false).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.host_menu = None;
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(branch.clone()));
                    cx.notify();
                }),
            ));
        }
        let hide_target = menu.path.clone();
        let is_hidden = self.is_worktree_hidden(&hide_target, cx);
        list = list.child(
            item(
                "host-menu-hide",
                if is_hidden { "Show in Sidebar" } else { "Hide in Sidebar" },
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.host_menu = None;
                this.set_worktree_hidden(&hide_target, !is_hidden, cx);
            })),
        );
        let mute_target = menu.path.clone();
        list = list.child(
            item(
                "host-menu-mute",
                if muted { "Unmute Notifications" } else { "Mute Notifications" },
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.host_menu = None;
                this.core.update(cx, |core, cx| core.toggle_worktree_muted(&mute_target, cx));
            })),
        );
        let rename_target = menu.path.clone();
        list = list
            .child(line())
            .child(item("host-menu-title", "Rename…", false).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.host_menu = None;
                    this.rename_host_folder(&rename_target, window, cx);
                },
            )))
            .child(line());
        let remove_target = menu.path.clone();
        if folder.repo.is_some() && !is_main {
            list = list.child(item("host-menu-archive", "Archive…", true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.host_menu = None;
                    cx.notify();
                    this.remove_host_worktree(&remove_target, window, cx);
                },
            )));
        } else if is_main {
            list = list.child(
                item("host-menu-remove-repo", "Remove Repository from Sidebar…", true).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.host_menu = None;
                        cx.notify();
                        this.remove_host_folder(&remove_target, window, cx);
                    }),
                ),
            );
        } else {
            list = list.child(item("host-menu-remove", "Remove from Sidebar", true).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.host_menu = None;
                    cx.notify();
                    this.remove_host_folder(&remove_target, window, cx);
                }),
            ));
        }
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    /// The bar above the panes of a folder on a host: what it is, where,
    /// and whether there is a line to it.
    pub(super) fn render_host_toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.selected.clone()?;
        let (machine_name, there) = self.selected_host()?;
        let (folder_name, machine, worktree_forwards, scripts, scripts_repo) = {
            let core = self.core.read(cx);
            // Its scripts come from the settings of the repository here
            // that it is the same project as, when it is linked to one.
            let scripts_repo = core
                .host_folders
                .repo_of(&path)
                .and_then(|repo| repo.local_repo.as_ref())
                .and_then(|local| core.repos.iter().find(|repo| repo.path == *local))
                .cloned();
            (
                core.host_folders.find(&path).map(|f| f.label().to_owned()),
                core.machines.iter().find(|machine| machine.name == machine_name).cloned(),
                core.port_forwards.for_worktree(&path).cloned().collect::<Vec<_>>(),
                core.scripts.get(&path).cloned().unwrap_or_default(),
                scripts_repo,
            )
        };
        let view = cx.entity().downgrade();
        let menu_of = |split: bool| {
            let view = view.clone();
            move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                for (index, (label, kind, resume)) in HOST_ITEMS.into_iter().enumerate() {
                    if index == 9 {
                        menu = menu.separator();
                    }
                    let view = view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label).icon(Icon::new(tab_icon(kind))).on_click(
                            move |_, window, cx| {
                                let view = view.clone();
                                window.defer(cx, move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.open_tab_of_kind(kind, resume, split, window, cx)
                                    });
                                });
                            },
                        ),
                    );
                }
                menu
            }
        };
        let tool = |id: &'static str, icon: IconName, label: &'static str| {
            Button::new(id).ghost().xsmall().icon(icon).label(label).dropdown_caret(true)
        };
        let another = self.core.read(cx).host_is_another_machine(&machine_name);
        let words = if another {
            "Another machine has this name".to_owned()
        } else {
            match &machine {
                Some(machine) => state_words(machine),
                None => "No longer one of the hosts".to_owned(),
            }
        };
        let dot_color = if another { theme::yellow() } else { state_color(machine.as_ref()) };
        let left = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .truncate()
                    .child(folder_name.unwrap_or_else(|| there.clone())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(Icon::new(IconName::Globe).with_size(px(11.)))
                    .child(format!("{machine_name}:{there}")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(div().size(px(7.)).rounded_full().bg(dot_color))
                    .child(div().truncate().child(words)),
            );
        let ports_label = if worktree_forwards.is_empty() {
            "Ports".to_owned()
        } else {
            format!("Ports ({})", worktree_forwards.len())
        };
        let ports_view = view.clone();
        let ports_menu = move |mut menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            let open_dialog = ports_view.clone();
            menu = menu.item(
                PopupMenuItem::new("Forward Port from Host…")
                    .icon(Icon::new(IconName::Globe))
                    .on_click(move |_, window, cx| {
                        let open_dialog = open_dialog.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = open_dialog.update(cx, |this, cx| {
                                this.open_forward_host_port_dialog(window, cx)
                            });
                        });
                    }),
            );
            if !worktree_forwards.is_empty() {
                menu = menu.separator();
                for fwd in &worktree_forwards {
                    let is_active =
                        matches!(fwd.state, tempest_core::port_forward::ForwardState::Active);
                    let label = format!(
                        "{} → {} ({})",
                        fwd.remote_port,
                        fwd.local_url(),
                        fwd.state.display_label()
                    );
                    if is_active {
                        let open_v = ports_view.clone();
                        let open_id = fwd.id.clone();
                        menu =
                            menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                let open_v = open_v.clone();
                                let open_id = open_id.clone();
                                window.defer(cx, move |window, cx| {
                                    let _ = open_v.update(cx, |this, cx| {
                                        this.open_forwarded_in_browser(&open_id, window, cx)
                                    });
                                });
                            }));
                    } else {
                        menu = menu.item(PopupMenuItem::new(label).disabled(true));
                    }
                    let stop_v = ports_view.clone();
                    let stop_id = fwd.id.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("Stop :{}", fwd.remote_port))
                            .icon(Icon::new(IconName::X))
                            .on_click(move |_, _, cx| {
                                let _ = stop_v.update(cx, |this, cx| {
                                    this.core.update(cx, |core, cx| {
                                        core.stop_port_forward(&stop_id, cx);
                                    });
                                    cx.notify();
                                });
                            }),
                    );
                }
            }
            menu
        };
        let right = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                Button::new("host-toolbar-ports")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Globe)
                    .label(ports_label)
                    .dropdown_caret(true)
                    .dropdown_menu(ports_menu),
            )
            .child(tool("host-toolbar-new", IconName::Plus, "New").dropdown_menu(menu_of(false)))
            .child(
                tool("host-toolbar-split", IconName::Columns2, "Split")
                    .dropdown_menu(menu_of(true)),
            )
            .child(super::run::scripts_button(
                "host-toolbar-scripts",
                scripts,
                &view,
                &path,
                scripts_repo,
            ))
            .child(self.session_panel_button("host-toolbar-session-panel", cx));
        Some(
            div()
                .h(px(30.))
                .w_full()
                .flex_none()
                .px_3()
                .flex()
                .items_center()
                .gap_3()
                .bg(theme::mantle())
                .border_b_1()
                .border_color(theme::surface0())
                .child(left)
                .child(div().flex_1())
                .child(right)
                .into_any_element(),
        )
    }

    /// Slim banner under the host toolbar when the user has a coding-agent tab
    /// open on a host whose Tempest helpers are missing, outdated, unsupported,
    /// or installing. Offers to install or update them after consent.
    pub(super) fn render_host_helpers_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.selected.as_deref()?;
        let (machine_name, _) = self.selected_host()?;
        let state = {
            let core = self.core.read(cx);
            let machine = core.machines.iter().find(|m| m.name == machine_name)?;
            if !machine.is_connected() {
                return None;
            }
            let has_agent_tab = self.active_tree(cx).is_some_and(|tree| {
                tree.all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter())
                    .any(|tab| tab.kind.is_agent())
            }) || core.trees.get(path).is_some_and(|tree| {
                tree.all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter())
                    .any(|tab| tab.kind.is_agent())
            });
            if !has_agent_tab {
                return None;
            }
            core.host_helpers.get(&machine_name)?.clone()
        };
        let (icon, message, action): (IconName, String, Option<(&'static str, bool)>) = match &state
        {
            HostHelperUiState::Status(HostHelpersStatus::Ready { .. })
            | HostHelperUiState::Checking => return None,
            HostHelperUiState::Status(HostHelpersStatus::Missing { .. }) => (
                IconName::Info,
                format!(
                    "Agents on {machine_name} are running without status or MCP tools (Tempest helpers are not installed there)."
                ),
                Some(("Install Helpers…", false)),
            ),
            HostHelperUiState::Status(
                status @ HostHelpersStatus::VersionMismatch { expected, .. },
            ) => {
                let found = status.installed_summary().unwrap_or_else(|| "outdated".to_owned());
                (
                    IconName::TriangleAlert,
                    format!(
                        "Tempest helpers on {machine_name} are {found} (this app is {expected}). Agents run without status until updated."
                    ),
                    Some(("Update Helpers…", false)),
                )
            }
            HostHelperUiState::Status(HostHelpersStatus::Unsupported { os, arch, .. }) => (
                IconName::Info,
                format!(
                    "Agents on {machine_name} are running without status (Tempest helpers are not available for {os}/{arch})."
                ),
                None,
            ),
            HostHelperUiState::Installing => (
                IconName::Info,
                format!("Installing Tempest helpers on {machine_name}…"),
                Some(("Installing…", true)),
            ),
            HostHelperUiState::Error(error) => (
                IconName::TriangleAlert,
                format!("Could not verify Tempest helpers on {machine_name}: {error}"),
                Some(("Retry", false)),
            ),
        };
        let is_retry = matches!(state, HostHelperUiState::Error(_));
        let target_machine = machine_name.clone();
        Some(
            div()
                .w_full()
                .flex_none()
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .bg(theme::surface0())
                .border_b_1()
                .border_color(theme::surface1())
                .text_size(px(11.))
                .text_color(theme::subtext1())
                .child(Icon::new(icon).with_size(px(13.)))
                .child(div().flex_1().truncate().child(message))
                .when_some(action, |bar, (label, disabled)| {
                    bar.child(
                        Button::new(SharedString::from(format!(
                            "host-banner-action-{machine_name}"
                        )))
                        .outline()
                        .xsmall()
                        .disabled(disabled)
                        .label(label)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if is_retry {
                                    this.probe_host_helpers(&target_machine, cx);
                                } else {
                                    this.install_host_helpers(&target_machine, window, cx);
                                }
                            },
                        )),
                    )
                })
                .into_any_element(),
        )
    }

    /// Ask which machine to add. The host aliases of `~/.ssh/config` are
    /// offered; anything ssh takes as a destination can be typed.
    pub(super) fn open_add_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.core.read(cx).host.is_none() {
            self.notice.set(
                "Hosts need herdr-core (hc), which keeps terminals running here and there. It is not running."
                    .to_owned(),
            );
            cx.notify();
            return;
        }
        let target =
            cx.new(|cx| InputState::new(window, cx).placeholder("vps, me@10.0.0.7, me@host:2222"));
        self.open_dialog(
            Dialog::AddHost { target, aliases: Vec::new(), install: false },
            window,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let aliases = cx
                .background_executor()
                .spawn(async {
                    let home = tempest_core::config::home_dir();
                    hosts::ssh_config_hosts(&home.join(".ssh/config"), &home)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(state) = &mut this.dialog
                    && let Dialog::AddHost { aliases: shown, .. } = &mut state.dialog
                {
                    *shown = aliases;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Add the machine the dialog names. `install` copies herdr-core
    /// there first, which the user has then just agreed to.
    pub(super) fn submit_add_host(
        &mut self,
        target: String,
        install: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !hosts::is_valid_ssh_destination(&target) {
            return self
                .fail_dialog("Give the host as ssh would take it: a name, or user@host", cx);
        }
        let Some((host, name, session)) = self.core.update(cx, |core, cx| {
            let host = core.host.clone()?;
            // A name no host has, nor any folder still kept for one that
            // herdr-core has since forgotten: its folders must not come to
            // mean another machine.
            let taken: Vec<String> = core
                .machines
                .iter()
                .map(|machine| machine.name.clone())
                .chain(core.host_folders.folders.iter().map(|folder| folder.machine.clone()))
                .collect();
            let name = hosts::free_machine_name(&hosts::machine_name_for(&target), &taken);
            // This installation's own session there, so that another Tempest
            // logging in to the same account neither sees nor ends its terminals.
            let had_id = core.host_folders.client_id.is_some();
            let session = core.host_folders.remote_session();
            if !had_id {
                core.save_host_folders(cx);
            }
            Some((host, name, session))
        }) else {
            return self.fail_dialog("herdr-core is not running", cx);
        };
        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let dialled = target.clone();
            let added = cx
                .background_executor()
                .spawn(async move {
                    if !install {
                        return host
                            .client()
                            .add_machine(&dialled, Some(&name), Some(&session))
                            .map(drop)
                            .map_err(|error| add_failure(&error, &dialled));
                    }
                    install_and_add(&dialled, &name, &session).map_err(|error| (error, false))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match added {
                Ok(()) => {
                    this.core.update(cx, |core, cx| core.refresh_machines(cx));
                    this.close_dialog(window, cx);
                }
                Err((error, can_install)) => {
                    if let Some(state) = &mut this.dialog
                        && let Dialog::AddHost { install, .. } = &mut state.dialog
                    {
                        *install = can_install;
                    }
                    this.fail_dialog(error, cx);
                }
            });
        })
        .detach();
    }

    /// Ask which folder on a host to work in, offering the home directory.
    pub(super) fn open_add_host_folder(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("/home/me/project"));
        self.open_dialog(
            Dialog::AddHostFolder {
                machine: machine.to_owned(),
                path: path.clone(),
                folders: Default::default(),
            },
            window,
            cx,
        );
        // The list under the field follows what is typed.
        cx.subscribe_in(&path, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.follow_host_folder_field(cx);
            }
        })
        .detach();
        let Ok(bound) = self.core.read(cx).bound_host_runner(machine) else {
            return;
        };
        let machine = machine.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let home = cx
                .background_executor()
                .spawn(async move {
                    if bound.verify().is_err() {
                        return None;
                    }
                    // With a `/` after it, so that the reply's trailing white
                    // space, which is dropped, is never part of the path.
                    bound
                        .runner
                        .host
                        .client()
                        .exec(Some(&machine), "printf %s/ \"$HOME\"", None, ASK_WITHIN)
                        .ok()
                })
                .await;
            let Some((true, home)) = home.map(|ran| (ran.succeeded(), ran.text())) else { return };
            if !hosts::is_full_path_there(&home) || !home.ends_with('/') {
                return;
            }
            let _ = path.update_in(cx, |path, window, cx| {
                // Only if nothing has been typed meanwhile.
                if path.value().is_empty() {
                    path.set_value(format!("{}/", home.trim_end_matches('/')), window, cx);
                }
            });
            let _ = this.update(cx, |this, cx| this.follow_host_folder_field(cx));
        })
        .detach();
    }

    /// Add the folder the dialog names, once the machine says it is there.
    pub(super) fn submit_add_host_folder(
        &mut self,
        machine: String,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let windows_only = hosts::is_windows_only_path(&path);
        let path = hosts::typed_path_there(&path);
        if hosts::host_path(&machine, &path).is_none() {
            return self.fail_dialog(
                "Give the folder's full path on that machine, from / (or C:/ on Windows)",
                cx,
            );
        }
        let Some(host) = self.core.read(cx).host.clone() else {
            return self.fail_dialog("herdr-core is not running", cx);
        };
        // The machine the name leads to now, and any paths kept there, are for
        // that machine alone.
        let (bound, alike, known, copies, allow_without_id) = {
            let core = self.core.read(cx);
            let alike = core.host_folders.alike(&machine, &path);
            let known: HashSet<String> =
                core.host_folders.of(&machine).map(|f| f.path.clone()).collect();
            // A main checkout before a worktree.
            let mut copies: Vec<&HostFolder> =
                core.host_folders.of(&machine).filter(|folder| folder.repo.is_some()).collect();
            copies.sort_by_key(|folder| !folder.is_main_checkout());
            let copies: Vec<String> = copies.iter().map(|folder| folder.path.clone()).collect();
            let known_without_id =
                core.machines.iter().find(|known| known.name == machine).is_some_and(|known| {
                    known.id.is_empty() && core.host_folders.machine_identity(&machine).is_none()
                });
            let bound = BoundHcRunner::for_host(
                HcRunner { host: host.clone(), machine: machine.clone() },
                &core.machines,
                &core.host_folders,
            );
            let allow_without_id = known_without_id && alike.is_empty();
            (bound, alike, known, copies, allow_without_id)
        };
        if let Err(error) = &bound
            && !allow_without_id
        {
            return self.fail_dialog(error.clone(), cx);
        }
        let bound_identity =
            bound.as_ref().ok().map(|bound| (bound.target.clone(), bound.id.clone()));
        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (asked, looked) = (machine.clone(), path.clone());
            let there = cx
                .background_executor()
                .spawn(async move {
                    // Verify before sending `looked` or any saved `alike` paths
                    // whenever the machine's identity is bound.
                    if let Ok(bound) = bound.as_ref() {
                        bound.verify()?;
                    } else if !alike.is_empty() {
                        bound.as_ref().map_err(Clone::clone)?.verify()?;
                    }
                    let line = hosts::find_folder_line(&looked, &alike, windows_only);
                    let client = host.client();
                    let ran = client
                        .exec(Some(&asked), &line, None, ASK_WITHIN)
                        .map_err(|error| host_fs::hc_error(&asked, error))?;
                    // Asked of the shell of Git for Windows, if it has no other.
                    if client.known_windows(&asked).is_some() && hosts::is_git_shell_path(&looked) {
                        return Err(format!(
                            "{asked} runs Windows: give the folder's path from its drive, C:/…"
                        ));
                    }
                    if ran.code == Some(hosts::NOT_WINDOWS_PATH_EXIT) {
                        return Err(
                            "Give the folder's full path on that machine, from / (or C:/ on Windows)"
                                .to_owned(),
                        );
                    }
                    if !ran.succeeded() {
                        let shown = tempest_core::redact::without_secrets_in_plain_path(&looked);
                        return Err(format!("{asked} has no folder {shown}"));
                    }
                    let found = hosts::found_folder(&looked, &ran.text());
                    if known.contains(&found) || copies.is_empty() {
                        return Ok((found.clone(), found));
                    }
                    // A working copy that is there by the path of a link to it.
                    let kept = host_worktrees::kept_main(&bound?, &copies, &found)?;
                    Ok((found, kept))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match there {
                Ok((found, kept)) => {
                    let added = this.core.update(cx, |core, cx| {
                        let another = match &bound_identity {
                            Some((target, id)) => {
                                core.host_folders.is_another_machine(&machine, target, id)
                            }
                            None => core.host_is_another_machine(&machine),
                        };
                        if another {
                            return Err(format!(
                                "{machine} is now the name of another machine, so nothing was added. Remove its old folders from the sidebar first."
                            ));
                        }
                        // Another window can have taken it out meanwhile.
                        let is_kept = |folder: &HostFolder| folder.path == kept;
                        let path = match core.host_folders.of(&machine).any(is_kept) {
                            true => &kept,
                            false => &found,
                        };
                        let Some(worktree) = core.host_folders.add(&machine, path) else {
                            return Err("That folder cannot be added".to_owned());
                        };
                        if let Some((target, id)) = &bound_identity {
                            core.host_folders.bind_machine(&machine, target, id);
                        }
                        core.save_host_folders(cx);
                        cx.notify();
                        Ok(worktree)
                    });
                    let worktree = match added {
                        Ok(worktree) => worktree,
                        Err(error) => return this.fail_dialog(error, cx),
                    };
                    this.close_dialog(window, cx);
                    this.select_worktree(&worktree, window, cx);
                    // If it is a repository, its worktrees are listed too.
                    this.sync_host_repos(&machine, true, window, cx);
                    this.core.update(cx, |core, cx| core.refresh_host_sidebar_info(&machine, cx));
                }
                Err(error) => this.fail_dialog(error, cx),
            });
        })
        .detach();
    }

    /// Take a folder on a host out of the sidebar, after asking if it has
    /// tabs: what they run is ended.
    pub(super) fn remove_host_folder(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A repository's working copy: the main checkout takes the
        // repository out of the sidebar, a worktree is deleted there.
        let folders = &self.core.read(cx).host_folders;
        if let Some(folder) = folders.find(path).cloned()
            && let Some(repo) = folder.repo.clone()
        {
            return if folders.is_main_checkout(&folder) {
                self.remove_host_repo(&folder.machine, &repo, window, cx)
            } else {
                self.remove_host_worktree(path, window, cx)
            };
        }
        let (running, dirty_editors, machine, reachable, known_machine) = {
            let core = self.core.read(cx);
            let mut running = core
                .trees
                .get(path)
                .map(|tree| {
                    tree.all_panes()
                        .iter()
                        .flat_map(|pane| pane.tabs.iter())
                        .filter(|tab| tab.terminal_id.is_some())
                        .count()
                })
                .unwrap_or_else(|| {
                    core.hosted.values().filter(|hosted| hosted.worktree == path).count()
                });
            for win in &core.windows {
                if win.detached
                    && win.worktree.as_deref() == Some(path)
                    && let Some(tree) = &win.detached_tree
                {
                    running += tree
                        .all_panes()
                        .iter()
                        .flat_map(|pane| pane.tabs.iter())
                        .filter(|tab| tab.terminal_id.is_some())
                        .count();
                }
            }
            let dirty_editors = core.dirty_editors_for_worktree(path, cx);
            let machine = hosts::parse_host_path(path).map(|(machine, _)| machine.to_owned());
            let reachable = core
                .machines
                .iter()
                .any(|known| Some(&known.name) == machine.as_ref() && known.is_connected());
            let known_machine =
                machine.as_deref().is_some_and(|m| !core.host_is_another_machine(m))
                    && core.machines.iter().any(|known| Some(&known.name) == machine.as_ref());
            (running, dirty_editors, machine, reachable, known_machine)
        };
        let path = path.to_owned();
        if running == 0 && dirty_editors.is_empty() {
            return self.forget_host_folder(&path, window, cx);
        }
        // Its terminals can be ended only while there is a line to the
        // host: taken out now, they would run on there with no tab.
        if running > 0 && !reachable && known_machine {
            self.notice.set(format!(
                "{} is out of reach, so the terminals of this folder cannot be closed. Remove it once the host is connected.",
                machine.unwrap_or_default()
            ));
            cx.notify();
            return;
        }
        let mut details = Vec::new();
        if running > 0 {
            details.push(format!(
                "{running} of its terminals {} still open, and will be closed",
                if running == 1 { "is" } else { "are" }
            ));
        }
        if !dirty_editors.is_empty() {
            details.push(format!(
                "{} editor{} {} unsaved changes that will be discarded",
                dirty_editors.len(),
                if dirty_editors.len() == 1 { "" } else { "s" },
                if dirty_editors.len() == 1 { "has" } else { "have" }
            ));
        }
        let detail = format!("{}. The folder itself is not touched.", details.join("; "));
        let approved_dirty: std::collections::HashMap<gpui_kit::EntityId, u64> =
            dirty_editors.into_iter().map(|(id, _, rev)| (id, rev)).collect();
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            "Remove this folder from the sidebar?",
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update_in(cx, |this, window, cx| {
                    // Revalidate before teardown in case new unsaved edits arrived
                    // while the confirmation sheet was open.
                    let unapproved = this
                        .core
                        .read(cx)
                        .dirty_editors_for_worktree(&path, cx)
                        .into_iter()
                        .any(|(id, _, rev)| approved_dirty.get(&id) != Some(&rev));
                    if unapproved {
                        this.notice.set(
                            "Folder not removed: unsaved changes were made while confirming."
                                .to_owned(),
                        );
                        cx.notify();
                        return;
                    }
                    this.forget_host_folder(&path, window, cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn forget_host_folder(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| {
            core.host_folders.remove(path);
            core.save_host_folders(cx);
        });
        self.forget_remote_worktree(path, window, cx);
    }

    /// Let go of all that is open in a worktree whose files are not on this
    /// Mac (a folder on a host, a cloud session), and go to another.
    pub(super) fn forget_remote_worktree(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let own_id = self.window_id.clone();
        let (other_affected, next) = self.core.update(cx, |core, cx| {
            if let Some(lsp) = core.lsp.clone() {
                let stop_path = path.to_owned();
                std::thread::spawn(move || lsp.stop_workspace(&stop_path));
            }
            core.trees.remove(path);
            let mut close_detached_ids = Vec::new();
            let mut other_affected = Vec::new();
            for win in &mut core.windows {
                if win.worktree.as_deref() != Some(path) {
                    continue;
                }
                if win.detached {
                    win.detached_tree = None;
                    if win.id != own_id {
                        close_detached_ids.push((win.id.clone(), win.handle));
                    }
                } else if win.id != own_id {
                    other_affected.push((win.handle, win.view.clone()));
                }
            }
            for (win_id, handle) in close_detached_ids {
                if core.window_count() > 1 {
                    core.unregister_window(&win_id, cx);
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, w, _| w.remove_window());
                    });
                }
            }
            core.file_trees.remove(path);
            core.file_lists.remove(path);
            core.sidebar_info.remove(path);
            core.forget_pr_worktree_state(path);
            core.unbind_pr_watches_for_worktree(path, cx);
            // Its scripts end with it.
            core.forget_run_pane(path, cx);
            core.on_worktree_forgotten_forwards(path, cx);
            core.drop_closed_terminals(cx);
            if let Some(session) = &mut core.session {
                session.forget_worktree(path);
            }
            core.sync_session_windows(cx);
            core.schedule_save(cx);
            cx.notify();
            let next = core
                .worktrees
                .values()
                .flatten()
                .find(|w| core.primary_window_for(&w.path).is_none())
                .map(|worktree| worktree.path.clone())
                .or_else(|| {
                    core.host_worktree_paths()
                        .into_iter()
                        .chain(core.cloud_worktree_paths())
                        .find(|p| core.primary_window_for(p).is_none())
                });
            (other_affected, next)
        });
        self.focused_panes.remove(path);
        self.git_views.remove(path);
        self.vcs_mode.remove(path);
        if self.selected.as_deref() == Some(path) {
            self.selected = None;
            self.detached = false;
            if let Some(next) = next {
                self.select_worktree(&next, window, cx);
            } else {
                self.sync_window_record(cx);
            }
        }
        let path_owned = path.to_owned();
        for (handle, view) in other_affected {
            let path_owned = path_owned.clone();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_win, cx| {
                    let _ = view.update(cx, |app, cx| {
                        app.focused_panes.remove(&path_owned);
                        app.git_views.remove(&path_owned);
                        app.vcs_mode.remove(&path_owned);
                        if app.selected.as_deref() == Some(path_owned.as_str()) {
                            app.selected = None;
                            let next = app.core.read(cx).next_free_worktree();
                            if let Some(next) = next {
                                app.select_worktree(&next, other_win, cx);
                            } else {
                                app.sync_window_record(cx);
                            }
                        }
                        cx.notify();
                    });
                });
            });
        }
        cx.notify();
    }

    /// Dial a host now rather than at herdr-core's next try.
    pub(super) fn connect_host(&mut self, machine: &str, cx: &mut Context<Self>) {
        let Some(host) = self.core.read(cx).host.clone() else {
            return;
        };
        let machine = machine.to_owned();
        cx.spawn(async move |this, cx| {
            let dialled = cx
                .background_executor()
                .spawn(async move { host.client().connect_machine(&machine) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = dialled {
                    this.notice.set(tempest_core::hosts::shown_reason(&error.to_string()));
                }
                this.core.update(cx, |core, cx| core.refresh_machines(cx));
            });
        })
        .detach();
    }

    /// Forget a host, after asking. What runs there keeps running; its
    /// folders leave the sidebar.
    pub(super) fn remove_host(
        &mut self,
        machine: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.core.read(cx).host.clone() else {
            return;
        };
        let machine = machine.to_owned();
        let dirty_editors: Vec<(gpui_kit::EntityId, String, u64)> = {
            let core = self.core.read(cx);
            let paths: Vec<String> =
                core.host_folders.of(&machine).map(HostFolder::worktree_path).collect();
            let mut dirty = Vec::new();
            for p in &paths {
                dirty.extend(core.dirty_editors_for_worktree(p, cx));
            }
            dirty
        };
        let approved_dirty: std::collections::HashMap<gpui_kit::EntityId, u64> =
            dirty_editors.iter().map(|(id, _, rev)| (*id, *rev)).collect();
        let detail = if dirty_editors.is_empty() {
            "Its folders leave the sidebar. What is running there keeps running, and is shown again if the host is added again.".to_owned()
        } else {
            format!(
                "Its folders leave the sidebar, and {} editor{} with unsaved changes will be discarded. What is running there keeps running, and is shown again if the host is added again.",
                dirty_editors.len(),
                if dirty_editors.len() == 1 { "" } else { "s" }
            )
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Remove {machine} from the hosts?"),
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            // Revalidate CURRENT folders of `machine` before disconnecting so
            // any new folder or unsaved edit can still be saved while reachable.
            let unapproved = this
                .read_with(cx, |this, cx| {
                    let core = this.core.read(cx);
                    core.host_folders.of(&machine).map(HostFolder::worktree_path).any(|p| {
                        core.dirty_editors_for_worktree(&p, cx)
                            .into_iter()
                            .any(|(id, _, rev)| approved_dirty.get(&id) != Some(&rev))
                    })
                })
                .unwrap_or(true);
            if unapproved {
                let _ = this.update(cx, |this, cx| {
                    this.notice.set(
                        "Host not removed: unsaved changes were made while confirming.".to_owned(),
                    );
                    cx.notify();
                });
                return;
            }
            // Its scripts end before the machine is let go of, while it can
            // still be reached to end them.
            let ending = this
                .update(cx, |this, cx| {
                    this.core.update(cx, |core, cx| {
                        let runs = core.host_runs_on(&machine);
                        core.end_host_runs(runs, cx)
                    })
                })
                .ok();
            if let Some(ending) = ending {
                let _ = ending.await;
            }
            let asked = machine.clone();
            let removed = cx
                .background_executor()
                .spawn(async move { host.client().remove_machine(&asked) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(error) = removed
                    && error.kind() != Some("machine_unknown")
                {
                    this.notice.set(tempest_core::hosts::shown_reason(&error.to_string()));
                    cx.notify();
                    return;
                }
                // Detach the views only: herdr-core no longer lists the
                // machine's terminals, so nothing there is ended.
                // Re-check dirty revisions AFTER the async RPC: if any editor was
                // modified while `remove_machine` ran, keep its tab/window open
                // for local recovery instead of discarding unapproved edits.
                let own_id = this.window_id.clone();
                let (paths, retained_dirty, other_affected, next) = this.core.update(cx, |core, cx| {
                    core.on_machine_removed_forwards(&machine, cx);
                    let all_paths: Vec<String> =
                        core.host_folders.of(&machine).map(HostFolder::worktree_path).collect();
                    let mut close_detached_ids = Vec::new();
                    let mut other_affected = Vec::new();
                    let mut torn_down_paths = Vec::new();
                    let mut retained_dirty = false;
                    for path in &all_paths {
                        let has_unapproved = core
                            .dirty_editors_for_worktree(path, cx)
                            .into_iter()
                            .any(|(id, _, rev)| approved_dirty.get(&id) != Some(&rev));
                        if has_unapproved {
                            retained_dirty = true;
                            continue;
                        }
                        torn_down_paths.push(path.clone());
                        if let Some(tree) = core.trees.remove(path) {
                            for pane in tree.all_panes() {
                                for id in
                                    pane.tabs.iter().filter_map(|tab| tab.terminal_id.as_ref())
                                {
                                    core.terminals.remove(&(path.clone(), id.clone()));
                                    core.tab_terminals.remove(&(path.clone(), id.clone()));
                                }
                            }
                        }
                        for win in &mut core.windows {
                            if win.worktree.as_deref() != Some(path.as_str()) {
                                continue;
                            }
                            if win.detached {
                                if let Some(tree) = win.detached_tree.take() {
                                    for pane in tree.all_panes() {
                                        for id in pane
                                            .tabs
                                            .iter()
                                            .filter_map(|tab| tab.terminal_id.as_ref())
                                        {
                                            core.terminals.remove(&(path.clone(), id.clone()));
                                            core.tab_terminals.remove(&(path.clone(), id.clone()));
                                        }
                                    }
                                }
                                if win.id != own_id {
                                    close_detached_ids.push((win.id.clone(), win.handle));
                                }
                            } else if win.id != own_id {
                                other_affected.push((win.handle, win.view.clone()));
                            }
                        }
                        core.file_trees.remove(path);
                        core.file_lists.remove(path);
                        core.forget_pr_worktree_state(path);
                        core.unbind_pr_watches_for_worktree(path, cx);
                        core.forget_run_pane(path, cx);
                        if let Some(session) = &mut core.session {
                            session.forget_worktree(path);
                        }
                    }
                    for (win_id, handle) in close_detached_ids {
                        if core.window_count() > 1 {
                            core.unregister_window(&win_id, cx);
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, w, _| w.remove_window());
                            });
                        }
                    }
                    core.forget_host_issues(&all_paths, cx);
                    core.host_folders.remove_machine(&machine);
                    if let Some(lsp) = core.lsp.clone() {
                        let stop_machine = machine.clone();
                        std::thread::spawn(move || lsp.stop_machine(&stop_machine));
                    }
                    if core.moved_worktrees.remove_machine(&machine) {
                        core.save_moved_worktrees(cx);
                    }
                    core.failed_exact_resume_fallbacks.retain(|_, f| f.binding.machine != machine);
                    core.host_helpers.remove(&machine);
                    core.bump_host_probe_gen(&machine);
                    core.bump_host_launch_epoch(&machine);
                    host_fs::clear_codex_host_trust_cache(&machine);
                    core.save_host_folders(cx);
                    core.sync_session_windows(cx);
                    core.schedule_save(cx);
                    core.refresh_machines(cx);
                    let next = core.next_free_worktree();
                    (torn_down_paths, retained_dirty, other_affected, next)
                });
                if retained_dirty {
                    this.notice.set(format!(
                        "Removed {machine}, but kept tabs with new unsaved edits open so you can copy or save them."
                    ));
                }
                for path in &paths {
                    this.focused_panes.remove(path);
                    this.git_views.remove(path);
                    this.vcs_mode.remove(path);
                }
                if this.selected.as_ref().is_some_and(|selected| paths.contains(selected)) {
                    this.selected = None;
                    this.detached = false;
                    if let Some(next) = next {
                        this.select_worktree(&next, window, cx);
                    } else {
                        this.sync_window_record(cx);
                    }
                }
                for (handle, view) in other_affected {
                    let paths = paths.clone();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, other_win, cx| {
                            let _ = view.update(cx, |app, cx| {
                                for path in &paths {
                                    app.focused_panes.remove(path);
                                    app.git_views.remove(path);
                                    app.vcs_mode.remove(path);
                                }
                                if app
                                    .selected
                                    .as_ref()
                                    .is_some_and(|selected| paths.contains(selected))
                                {
                                    app.selected = None;
                                    let next = app.core.read(cx).next_free_worktree();
                                    if let Some(next) = next {
                                        app.select_worktree(&next, other_win, cx);
                                    } else {
                                        app.sync_window_record(cx);
                                    }
                                }
                                cx.notify();
                            });
                        });
                    });
                }
            });
        })
        .detach();
    }
}

/// Settings, SSH Hosts: the machines, whether there is a line to each,
/// and adding, dialling and removing them.
pub(super) fn hosts_page(view: &WeakEntity<AppView>, app: &AppCore) -> SettingPage {
    let view = view.clone();
    let forwards_view = view.clone();
    let limits = view.clone();
    let takers: Vec<String> = app
        .machines
        .iter()
        .map(|machine| machine.name.clone())
        .filter(|machine| app.host_folders.takes_work(machine))
        .collect();
    let page = SettingPage::new("SSH Hosts")
        .icon(Icon::new(IconName::Globe))
        .description(
            "Other machines to run terminals and agents on, reached with ssh. herdr-core keeps what runs there alive when the line drops or Tempest quits.",
        )
        .group(
            SettingGroup::new()
                .title("Hosts")
                .item(SettingItem::render(move |_, _, cx| hosts_field(&view, cx))),
        )
        .group(
            SettingGroup::new()
                .title("Port Forwards")
                .description(
                    "Active TCP port forwards from SSH hosts to this Mac's loopback (127.0.0.1 / ::1). Forwards end when their tabs close, when the worktree is removed, or when Tempest quits.",
                )
                .item(SettingItem::render(move |_, _, cx| {
                    super::port_forwards::port_forwards_field(&forwards_view, cx)
                })),
        )
        .group(
            SettingGroup::new()
                .title("When this Mac is busy")
                .description(
                    "A new worktree is made on a host that takes new worktrees instead of here, when this Mac is over either limit and the host is not. New Worktree says where it will go, and lets you choose. A repository can be kept to some of the hosts, or to this Mac, in Repository Settings (right-click it in the sidebar).",
                )
                .item(
                    SettingItem::new(
                        "Load for each core",
                        super::settings::number(
                            &limits,
                            NumberFieldOptions { min: 0.1, max: 64.0, step: 0.1 },
                            |config| config.placement.clone().unwrap_or_default().limits().max_load_per_core,
                            |config, value| {
                                let mut placement = config.placement.clone().unwrap_or_default();
                                // Kept to one decimal: the field steps in tenths.
                                placement.max_load_per_core = Some((value * 10.0).round() / 10.0);
                                config.placement = Some(placement);
                            },
                        ),
                    )
                    .description(format!(
                        "Busy when the one-minute load average divided by the number of cores is above this (default {DEFAULT_MAX_LOAD_PER_CORE:.1})."
                    ))
                    .keywords(["placement", "load", "busy", "overloaded", "maxLoadPerCore"]),
                )
                .item(
                    SettingItem::new(
                        "Working agents",
                        super::settings::number(
                            &limits,
                            NumberFieldOptions { min: 0.0, max: 100.0, step: 1.0 },
                            |config| {
                                config
                                    .placement
                                    .clone()
                                    .unwrap_or_default()
                                    .limits()
                                    .max_working_agents
                                    .map_or(0.0, f64::from)
                            },
                            |config, value| {
                                let mut placement = config.placement.clone().unwrap_or_default();
                                placement.max_working_agents = Some(value.clamp(0.0, 100.0) as u32);
                                config.placement = Some(placement);
                            },
                        ),
                    )
                    .description(format!(
                        "Busy when this many agents are working, or just starting, on the machine (default {DEFAULT_MAX_WORKING_AGENTS}; 0 for no limit)."
                    ))
                    .keywords(["placement", "agents", "busy", "overloaded", "maxWorkingAgents"]),
                )
                .item(
                    SettingItem::new(
                        "Agent sessions open",
                        super::settings::number(
                            &limits,
                            NumberFieldOptions { min: 0.0, max: 200.0, step: 1.0 },
                            |config| {
                                config
                                    .placement
                                    .clone()
                                    .unwrap_or_default()
                                    .limits()
                                    .max_live_agents
                                    .map_or(0.0, f64::from)
                            },
                            |config, value| {
                                let mut placement = config.placement.clone().unwrap_or_default();
                                placement.max_live_agents = Some(value.clamp(0.0, 200.0) as u32);
                                config.placement = Some(placement);
                            },
                        ),
                    )
                    .description(format!(
                        "Busy when this many agent sessions are open on the machine, working or not (default {DEFAULT_MAX_LIVE_AGENTS}; 0 for no limit)."
                    ))
                    .keywords(["placement", "sessions", "busy", "overloaded", "maxLiveAgents"]),
                ),
        );
    takers.into_iter().fold(page, |page, machine| page.group(host_limits_group(&limits, machine)))
}

/// One limit of a host's own: what it reads, and what it changes.
type HostLimit = (
    &'static str,
    &'static str,
    NumberFieldOptions,
    fn(&PlacementConfig) -> f64,
    fn(&mut PlacementConfig, Option<f64>),
);

/// The limits of one host that takes new worktrees, each one this Mac's
/// until it is changed here (`hosts.json`, `hostSettings.<host>.placement`).
fn host_limits_group(view: &WeakEntity<AppView>, machine: String) -> SettingGroup {
    let fields: [HostLimit; 3] = [
        (
            "Load for each core",
            "maxLoadPerCore",
            NumberFieldOptions { min: 0.1, max: 64.0, step: 0.1 },
            |limits| limits.limits().max_load_per_core,
            |own, value| own.max_load_per_core = value.map(|v| (v * 10.0).round() / 10.0),
        ),
        (
            "Working agents",
            "maxWorkingAgents",
            NumberFieldOptions { min: 0.0, max: 100.0, step: 1.0 },
            |limits| limits.limits().max_working_agents.map_or(0.0, f64::from),
            |own, value| own.max_working_agents = value.map(|v| v.clamp(0.0, 100.0) as u32),
        ),
        (
            "Agent sessions open",
            "maxLiveAgents",
            NumberFieldOptions { min: 0.0, max: 200.0, step: 1.0 },
            |limits| limits.limits().max_live_agents.map_or(0.0, f64::from),
            |own, value| own.max_live_agents = value.map(|v| v.clamp(0.0, 200.0) as u32),
        ),
    ];
    let mut group = SettingGroup::new().title(format!("Limits on {machine}")).description(
        "When this host counts as busy and takes no more new worktrees. Each is this Mac's until changed here.",
    );
    for (title, key, options, get, set) in fields {
        let (reader, writer) = (view.clone(), view.clone());
        let (read_machine, write_machine) = (machine.clone(), machine.clone());
        let field = SettingField::number_input(
            options,
            move |cx| {
                reader
                    .upgrade()
                    .map(|view| {
                        let core = view.read(cx).core.read(cx);
                        let mine = core.config.placement.clone().unwrap_or_default();
                        get(&mine.with_overrides(core.host_folders.placement(&read_machine)))
                    })
                    .unwrap_or_default()
            },
            move |value, cx| {
                let _ = writer.update(cx, |this, cx| {
                    this.core.update(cx, |core, cx| {
                        let mine = core.config.placement.clone().unwrap_or_default();
                        let mut own = core
                            .host_folders
                            .placement(&write_machine)
                            .cloned()
                            .unwrap_or_default();
                        set(&mut own, Some(value));
                        // The same as this Mac's is no limit of its own.
                        if get(&mine) == get(&mine.with_overrides(Some(&own))) {
                            set(&mut own, None);
                        }
                        core.host_folders.set_placement(&write_machine, own);
                        core.save_host_folders(cx);
                        cx.notify();
                    });
                });
            },
        );
        group = group.item(SettingItem::new(title, field).keywords([
            "placement",
            "busy",
            "host",
            "limit",
            key,
        ]));
    }
    group
}

fn hosts_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let mut body = div().w_full().flex().flex_col().gap_2();
    if core.host.is_none() {
        return body
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Hosts need herdr-core (hc), which is not running on this machine."),
            )
            .into_any_element();
    }
    if core.machines.is_empty() {
        body = body.child(div().text_size(px(12.)).text_color(theme::overlay()).child("None yet."));
    }
    let key_names = configured_key_names(&core.config);
    for machine in &core.machines {
        let name = machine.name.clone();
        let folders = core.host_folders.of(&name).count();
        let helper_state = core.host_helpers.get(&name);
        let helpers_part = if machine.is_connected() {
            helper_state.map(|state| format!(" · {}", state.subtitle())).unwrap_or_default()
        } else {
            String::new()
        };
        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().size(px(7.)).flex_none().rounded_full().bg(state_color(Some(machine))))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(
                                div()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            .child(
                                div()
                                    .font_family(tempest_ui::theme::mono_font())
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .truncate()
                                    .child(machine.target.clone()),
                            ),
                    )
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(format!(
                        "{} · hc {}{helpers_part} · {folders} folder{}",
                        state_words(machine),
                        machine.version,
                        if folders == 1 { "" } else { "s" }
                    ))),
            );
        if machine.state == "needs_login" {
            // A password or a code is typed into ssh itself, in a terminal.
            let line = format!("hc machine login {name}");
            row = row.child(
                Button::new(SharedString::from(format!("host-login-{name}")))
                    .outline()
                    .xsmall()
                    .label("Copy Login Command")
                    .tooltip("Run it in a Tempest terminal: ssh asks there")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(line.clone()));
                    }),
            );
        }
        if !machine.is_connected() {
            let (dial, dialled) = (view.clone(), name.clone());
            row = row.child(
                Button::new(SharedString::from(format!("host-connect-{name}")))
                    .outline()
                    .xsmall()
                    .label("Connect")
                    .on_click(move |_, _, cx| {
                        let _ = dial.update(cx, |this, cx| this.connect_host(&dialled, cx));
                    }),
            );
        } else {
            match helper_state {
                Some(HostHelperUiState::Status(HostHelpersStatus::Missing { .. })) => {
                    let (inst, target_name) = (view.clone(), name.clone());
                    row = row.child(
                        Button::new(SharedString::from(format!("host-install-helpers-{name}")))
                            .outline()
                            .xsmall()
                            .label("Install Helpers…")
                            .tooltip("Install tempest and tempest-hook for status and MCP tools")
                            .on_click(move |_, window, cx| {
                                let _ = inst.update(cx, |this, cx| {
                                    this.install_host_helpers(&target_name, window, cx)
                                });
                            }),
                    );
                }
                Some(HostHelperUiState::Status(HostHelpersStatus::VersionMismatch { .. })) => {
                    let (inst, target_name) = (view.clone(), name.clone());
                    row = row.child(
                        Button::new(SharedString::from(format!("host-update-helpers-{name}")))
                            .outline()
                            .xsmall()
                            .label("Update Helpers…")
                            .tooltip("Update tempest and tempest-hook to match this app's version")
                            .on_click(move |_, window, cx| {
                                let _ = inst.update(cx, |this, cx| {
                                    this.install_host_helpers(&target_name, window, cx)
                                });
                            }),
                    );
                }
                Some(HostHelperUiState::Installing) => {
                    row = row.child(
                        Button::new(SharedString::from(format!("host-installing-helpers-{name}")))
                            .outline()
                            .xsmall()
                            .disabled(true)
                            .label("Installing…"),
                    );
                }
                Some(HostHelperUiState::Error(_)) => {
                    let (probe, target_name) = (view.clone(), name.clone());
                    row = row.child(
                        Button::new(SharedString::from(format!("host-retry-helpers-{name}")))
                            .outline()
                            .xsmall()
                            .label("Check Helpers")
                            .on_click(move |_, _, cx| {
                                let _ = probe.update(cx, |this, cx| {
                                    this.probe_host_helpers(&target_name, cx)
                                });
                            }),
                    );
                }
                _ => {}
            }
        }
        let (add, added) = (view.clone(), name.clone());
        let (remove, removed) = (view.clone(), name.clone());
        row = row
            .child(
                Button::new(SharedString::from(format!("host-folder-{name}")))
                    .outline()
                    .xsmall()
                    .label("Add Folder…")
                    .on_click(move |_, window, cx| {
                        let _ = add.update(cx, |this, cx| {
                            this.close_settings(cx);
                            this.open_add_host_folder(&added, window, cx)
                        });
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("host-remove-{name}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .tooltip("Remove")
                    .on_click(move |_, window, cx| {
                        let _ =
                            remove.update(cx, |this, cx| this.remove_host(&removed, window, cx));
                    }),
            );
        let forward_keys = core.host_folders.forward_keys_for(&name, &machine.target);
        let (keys_view, keys_machine) = (view.clone(), name.clone());
        let keys_hint = if key_names.is_empty() {
            "Off by default · no keys configured in Environment".to_owned()
        } else {
            format!("Off by default · {}", key_names.join(", "))
        };
        let keys_row = div()
            .pl(px(15.))
            .flex()
            .items_center()
            .gap_2()
            .child(
                Checkbox::new(SharedString::from(format!("host-forward-keys-{name}")))
                    .small()
                    .checked(forward_keys)
                    .label("Send Keychain keys to agents")
                    .on_click(move |_, window, cx| {
                        let _ = keys_view.update(cx, |this, cx| {
                            this.toggle_host_forward_keys(&keys_machine, window, cx)
                        });
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(keys_hint),
            );
        let forward_agent =
            !machine.via && core.host_folders.forward_agent_for(&name, &machine.target);
        let (agent_view, agent_machine) = (view.clone(), name.clone());
        let agent_hint = super::agent_forwards::settings_hint(
            machine,
            forward_agent,
            core.agent_forward_status(&name),
            core.machines_verified,
        );
        let agent_row = div()
            .pl(px(15.))
            .flex()
            .items_center()
            .gap_2()
            .child(
                Checkbox::new(SharedString::from(format!("host-forward-agent-{name}")))
                    .small()
                    .checked(forward_agent)
                    .disabled(machine.via)
                    .label("Forward SSH agent")
                    .on_click(move |_, window, cx| {
                        let _ = agent_view.update(cx, |this, cx| {
                            this.toggle_host_forward_agent(&agent_machine, window, cx)
                        });
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(agent_hint),
            );
        let takes_work = core.host_folders.takes_work(&name);
        let work_label = match core.ticket_label_of(&name) {
            Some(label) => {
                format!("Take new worktrees when this Mac is busy, and tickets labelled {label}")
            }
            None => "Take new worktrees and tickets when this Mac is busy".to_owned(),
        };
        let (work_view, work_machine) = (view.clone(), name.clone());
        let work_row = div()
            .pl(px(15.))
            .flex()
            .items_center()
            .gap_2()
            .child(
                Checkbox::new(SharedString::from(format!("host-takes-work-{name}")))
                    .small()
                    .checked(takes_work)
                    .label(work_label)
                    .on_click(move |_, _, cx| {
                        let _ = work_view.update(cx, |this, cx| {
                            this.core.update(cx, |core, cx| {
                                core.host_folders.set_takes_work(&work_machine, !takes_work);
                                core.save_host_folders(cx);
                                cx.notify();
                            });
                            cx.notify();
                        });
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child("Off by default · the repository is cloned there with that machine's own access"),
            );
        let allow_agent_forwards = core.host_folders.allows_agent_port_forwards(&name);
        let (pf_view, pf_machine) = (view.clone(), name.clone());
        let pf_row = div()
            .pl(px(15.))
            .flex()
            .items_center()
            .gap_2()
            .child(
                Checkbox::new(SharedString::from(format!("host-agent-port-forwards-{name}")))
                    .small()
                    .checked(allow_agent_forwards)
                    .label("Allow agents to forward ports")
                    .on_click(move |_, _, cx| {
                        let _ = pf_view.update(cx, |this, cx| {
                            this.core.update(cx, |core, cx| {
                                let next = !allow_agent_forwards;
                                core.host_folders.set_allow_agent_port_forwards(&pf_machine, next);
                                if !next {
                                    core.on_agent_port_forwards_disabled(&pf_machine, cx);
                                }
                                core.save_host_folders(cx);
                                cx.notify();
                            });
                            cx.notify();
                        });
                    }),
            )
            .child(
                div().flex_1().truncate().text_size(px(11.)).text_color(theme::overlay()).child(
                    "On by default · loopback targets and unprivileged ports (1024–65535) only",
                ),
            );
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(row)
                .child(keys_row)
                .child(agent_row)
                .child(work_row)
                .child(pf_row),
        );
    }
    let add = view.clone();
    body.child(div().mt_1().flex().child(
        Button::new("host-add").outline().xsmall().label("Add Host…").on_click(
            move |_, window, cx| {
                let _ = add.update(cx, |this, cx| {
                    this.close_settings(cx);
                    this.open_add_host(window, cx)
                });
            },
        ),
    ))
    .into_any_element()
}

/// Add a machine through the `hc` command line, which can copy itself
/// there first: the API alone only reports that it is missing.
fn install_and_add(target: &str, name: &str, session: &str) -> Result<(), String> {
    let hc = PathResolver::default()
        .resolve("hc", None)
        .map_err(|_| "herdr-core (hc) was not found on this machine".to_owned())?;
    let command = [
        hc.to_string_lossy().into_owned(),
        "machine".to_owned(),
        "add".to_owned(),
        "--install".to_owned(),
        "--json".to_owned(),
        "--name".to_owned(),
        name.to_owned(),
        "--session".to_owned(),
        session.to_owned(),
        "--".to_owned(),
        target.to_owned(),
    ];
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert("HC_SESSION".to_owned(), tempest_hc::session_name());
    let ran = tempest_core::process::run_with_timeout(
        &command,
        Some(&env),
        None,
        None,
        Duration::from_secs(300),
    )
    .ok_or_else(|| "hc could not be started".to_owned())?;
    if ran.exit_code == Some(0) {
        return Ok(());
    }
    if ran.timed_out {
        return Err(format!("Copying herdr-core to {target} took too long"));
    }
    // Its JSON error if it gave one; else what it printed.
    let said = if ran.stderr.trim().is_empty() { ran.stdout } else { ran.stderr };
    let message = serde_json::from_str::<serde_json::Value>(said.trim())
        .ok()
        .and_then(|value| {
            value["error"]["message"].as_str().or(value["message"].as_str()).map(str::to_owned)
        })
        .unwrap_or_else(|| said.trim().to_owned());
    Err(if message.is_empty() { format!("hc could not add {target}") } else { message })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_core_can_be_installed_and_other_failures_cannot() {
        let refused = |kind: &str| tempest_hc::HcError::Refused {
            kind: kind.into(),
            message: "ssh: connect to host vps port 22: Connection refused".into(),
        };
        assert!(add_failure(&refused("hc_missing"), "vps").1);
        assert!(add_failure(&refused("incompatible"), "vps").1);
        let (said, install) = add_failure(&refused("unreachable"), "vps");
        assert!(!install);
        assert!(said.contains("Connection refused"), "{said}");
        assert!(!add_failure(&refused("already_added"), "vps").1);
        let error = tempest_hc::HcError::Refused {
            kind: "unreachable".into(),
            message: "no answer from https://sam:demo-pass@proxy.test/".into(),
        };
        let (said, _) = add_failure(&error, "vps");
        assert!(said.contains("proxy.test") && !said.contains("demo-pass"), "{said}");
        for (message, secret) in [
            ("Authorization: Bearer demo-token-12345", "demo-token-12345"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
        ] {
            let error = tempest_hc::HcError::Refused {
                kind: "unreachable".into(),
                message: message.into(),
            };
            let (said, _) = add_failure(&error, "vps");
            assert!(!said.contains(secret) && said.contains('…'), "{said}");
        }
    }

    #[gpui_kit::test]
    fn the_hosts_heading_has_a_button_that_adds_a_host(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::app_on_repo;
        // It is there before any host has been added.
        let (_scratch, view, cx) = app_on_repo(cx);
        cx.run_until_parked();
        view.update(cx, |app, cx| assert_eq!(app.render_hosts(cx).len(), 1, "only the heading"));
        let bounds = cx.debug_bounds("hosts-add-host").expect("the heading has a + button");
        cx.simulate_click(bounds.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        // Without herdr-core, Add SSH Host says it is needed.
        view.read_with(cx, |app, _| {
            assert!(app.notice.as_deref().is_some_and(|notice| notice.contains("herdr-core")));
        });
    }

    #[gpui_kit::test]
    async fn a_folder_on_a_host_is_a_worktree_without_what_needs_its_files(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo;
        let (scratch, view, cx) = app_on_repo(cx);
        let path = view.update_in(cx, |app, window, cx| {
            let path =
                app.core.update(cx, |core, _| core.host_folders.add("box", "/srv/app").unwrap());
            app.select_worktree(&path, window, cx);
            path
        });
        assert_eq!(path, "ssh://box/srv/app");
        view.update_in(cx, |app, window, cx| {
            assert_eq!(app.selected_host(), Some(("box".to_owned(), "/srv/app".to_owned())));
            // It has a pane with a tab, as any worktree has.
            let tab = app.current_pane(cx).and_then(|pane| pane.selected_tab().cloned()).unwrap();
            assert_eq!(tab.kind, PaneTabKind::Shell);
            // The bar above it says where it is; there is no local toolbar.
            assert!(app.render_worktree_toolbar(cx).is_none());
            assert!(app.render_host_toolbar(cx).is_some());
            assert_eq!(app.render_hosts(cx).len(), 3, "a heading, the host, the folder");

            // What is still local-only is refused, and says so.
            app.run_command("replace-in-files", window, cx);
            assert!(app.notice.as_deref().is_some_and(|notice| notice.contains("another machine")));
            assert!(app.find.is_none());
            app.notice.clear();
            app.run_command("pr.review", window, cx);
            assert!(app.notice.as_deref().is_some_and(|notice| notice.contains("another machine")));
            // Opening a pull request is not: its form opens.
            app.notice.clear();
            app.run_command("pr.create", window, cx);
            assert!(app.notice.is_none());
            assert!(matches!(
                app.dialog.as_ref().map(|state| &state.dialog),
                Some(Dialog::OpenPr { .. })
            ));
            app.dialog = None;
            // Scripts are not: they are found and run there. Without
            // herdr-core, running one says so.
            app.notice.clear();
            app.run_command("run-script", window, cx);
            assert!(app.notice.is_none());
            assert!(app.palette.is_some());
            app.palette = None;
            let choice = crate::palette::ScriptChoice {
                source: "Custom",
                name: "dev".to_owned(),
                script: Some("true".to_owned()),
                script_path: None,
                parameters: Vec::new(),
                output_behavior: tempest_core::types::ScriptOutputBehavior::KeepOpen,
            };
            app.start_script(path.clone(), choice, BTreeMap::new(), cx);
            assert!(app.core.read(cx).notice.as_deref().is_some_and(|n| n.contains("herdr-core")));
            assert!(!app.core.read(cx).run_panes.contains_key(&path));
            // Without herdr-core, Git says so rather than opening a broken view.
            app.notice.clear();
            app.run_command("vcs-view", window, cx);
            assert!(app.notice.as_deref().is_some_and(|notice| notice.contains("herdr-core")));
            assert!(!app.vcs_mode.contains(&path));

            // Without herdr-core there is nothing to run it: said, not
            // started here by mistake.
            assert!(app.terminal_for(&tab, &path, cx).is_none());
            assert!(app.core.read(cx).tab_errors[&tab.id].contains("herdr-core"));

            // A second tab opens in it.
            app.run_command("new-shell", window, cx);
            assert_eq!(app.current_pane(cx).unwrap().tabs.len(), 2);
        });

        // Opened again, as at the next launch, while nothing is listed
        // for the host (it may only be out of reach): each tab keeps its
        // terminal's id, so that it finds its program rather than
        // starting another.
        view.update_in(cx, |app, window, cx| {
            let ids = |app: &AppView, cx: &App| -> Vec<String> {
                app.current_pane(cx)
                    .unwrap()
                    .tabs
                    .iter()
                    .filter_map(|tab| tab.terminal_id.clone())
                    .collect()
            };
            let before = ids(app, cx);
            assert_eq!(before.len(), 2);
            app.core.update(cx, |core, _| {
                core.trees.remove(&path);
            });
            app.select_worktree(&path, window, cx);
            assert_eq!(ids(app, cx), before);
            // The files sidebar follows the selection onto a host folder.
            app.sidebar_mode = super::super::SidebarMode::Files;
            app.select_worktree(&scratch.worktree, window, cx);
            app.select_worktree(&path, window, cx);
            assert!(app.sidebar_mode == super::super::SidebarMode::Files);
            assert!(app.core.read(cx).file_trees.contains_key(&path));
        });

        // Taken out of the sidebar (its tabs were never started, so the
        // question about them is answered in the test).
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&path, window, cx));
        if cx.has_pending_prompt() {
            cx.simulate_prompt_answer("Remove");
        }
        cx.run_until_parked();
        view.update_in(cx, |app, _, cx| {
            let core = app.core.read(cx);
            assert!(core.host_folders.folders.is_empty());
            assert!(!core.trees.contains_key(&path));
            assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
        });
        // What was kept is what a later launch reads.
        let kept = tempest_core::hosts::HostFolders::load(&tempest_core::config::Paths::new(
            &scratch.config,
        ));
        assert!(kept.folders.is_empty());
    }

    #[test]
    fn a_terminal_on_a_host_belongs_to_a_folder_there_and_validates_session_ids() {
        use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKTREE};
        let terminal = |address: &str, worktree: &str, kind: &str, key: &str, val: &str| {
            serde_json::from_value::<tempest_hc::HcTerminal>(serde_json::json!({
                "address": address,
                "state": "live",
                "labels": {
                    LABEL_TERMINAL: "id-1",
                    LABEL_WORKTREE: worktree,
                    LABEL_KIND: kind,
                    key: val,
                },
            }))
            .unwrap()
        };
        let read = |t: tempest_hc::HcTerminal| super::super::agents::hosted_of(&[t]);
        // Local terminal keeps its labels as-is.
        let here = read(terminal("t7", "/Users/me/app", "pi", "tempest.transcript", "/etc/passwd"));
        assert_eq!(here["id-1"].session.as_deref(), Some("/etc/passwd"));
        // Remote terminal is accepted only for a folder on its own machine.
        assert!(
            read(terminal("box/t7", "/Users/me/app", "claude", "tempest.session", "s1")).is_empty()
        );
        assert!(
            read(terminal("box/t7", "ssh://other/srv/app", "claude", "tempest.session", "s1"))
                .is_empty()
        );
        // Remote Claude rejects file paths / traversal as session ids, accepts valid ids.
        let bad_claude = read(terminal(
            "box/t7",
            "ssh://box/srv/app",
            "claude",
            "tempest.session",
            "/etc/passwd",
        ));
        assert_eq!(bad_claude["id-1"].worktree, "ssh://box/srv/app");
        assert_eq!(bad_claude["id-1"].session, None);
        let good_claude = read(terminal(
            "box/t7",
            "ssh://box/srv/app",
            "claude",
            "tempest.session",
            "11111111-2222-3333-4444-555555555555",
        ));
        assert_eq!(
            good_claude["id-1"].session.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        // Remote Pi rejects traversal/relative paths, accepts a remote absolute path
        // (which is only ever passed back to `pi --session` on that same host).
        let bad_pi = read(terminal(
            "box/t7",
            "ssh://box/srv/app",
            "pi",
            "tempest.transcript",
            "/home/me/../etc/passwd",
        ));
        assert_eq!(bad_pi["id-1"].session, None);
        let good_pi = read(terminal(
            "box/t7",
            "ssh://box/srv/app",
            "pi",
            "tempest.transcript",
            "/home/me/.pi/sessions/s1.jsonl",
        ));
        assert_eq!(good_pi["id-1"].session.as_deref(), Some("/home/me/.pi/sessions/s1.jsonl"));
    }

    #[test]
    fn a_machines_line_is_said_in_a_few_words() {
        let machine = |state: &str, why: Option<&str>| Machine {
            name: "vps".into(),
            state: state.into(),
            why: why.map(str::to_owned),
            ..Default::default()
        };
        assert_eq!(state_words(&machine("connected", None)), "Connected");
        assert_eq!(state_words(&machine("unreachable", Some("no route"))), "no route");
        assert_eq!(state_words(&machine("unreachable", None)), "Out of reach");
        let said = state_words(&machine("unreachable", Some("https://sam:demo-pass@proxy.test/")));
        assert!(said.contains("proxy.test") && !said.contains("demo-pass"), "{said}");
        for (why, secret) in [
            ("Authorization: Bearer demo-token-12345", "demo-token-12345"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
        ] {
            let said = state_words(&machine("unreachable", Some(why)));
            assert!(!said.contains(secret) && said.contains('…'), "{said}");
        }
    }

    #[gpui_kit::test]
    fn a_folder_on_windows_is_added_once_whatever_its_capitals(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use std::os::unix::fs::PermissionsExt;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("capitals") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        // What stands in for Windows: Git's shell there, which finds `C:/` in a
        // scratch folder.
        let there = tempfile::tempdir().unwrap();
        for folder in ["C:/Users/Me/App", "C:/Users/Me/Old", "Shared/App", "git/bin"] {
            std::fs::create_dir_all(there.path().join(folder)).unwrap();
        }
        if !there.path().join("C:/users").exists() {
            eprintln!("skipped: this disk tells capitals apart");
            return;
        }
        let shell = there.path().join("git/bin/sh.exe");
        let script = format!(
            "#!/bin/sh\nuname() {{ echo MINGW64_NT-10.0; }}\ncd '{}'\neval \"$2\"\n",
            there.path().display()
        );
        std::fs::write(&shell, script).unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let windows = tempest_hc::WindowsMachine {
            arch: "x86_64".into(),
            home: "C:/Users/Me".into(),
            git_root: Some(there.path().join("git").to_string_lossy().into_owned()),
        };

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                // As an earlier Tempest added it.
                core.host_folders.add(&host.machine, "C:/users/me/old").unwrap();
            });
        });
        // Add Folder with `typed`: the folders then listed, and the one gone to.
        let add = |typed: &str, cx: &mut gpui_kit::VisualTestContext| {
            // Forgotten each time git is to run in the folder, as nothing on
            // this Mac can be started in `C:/`.
            host.client.remember_windows(&host.machine, windows.clone()).unwrap();
            view.update_in(cx, |app, window, cx| {
                app.open_add_host_folder(&host.machine, window, cx);
                app.submit_add_host_folder(host.machine.clone(), typed.to_owned(), window, cx);
            });
            eventually(cx, "the machine has answered", |cx| {
                view.read_with(cx, |app, _| app.dialog.as_ref().is_none_or(|state| !state.busy))
            });
            view.read_with(cx, |app, cx| {
                let failed = app.dialog.as_ref().map(|state| &state.error);
                assert!(failed.is_none(), "{typed}: {failed:?}");
                let folders = &app.core.read(cx).host_folders;
                let paths: Vec<_> = folders.of(&host.machine).map(|f| f.path.clone()).collect();
                let (_, gone_to) = hosts::parse_host_path(app.current_tree(cx).unwrap().0).unwrap();
                (paths, gone_to.to_owned())
            })
        };
        let (old, app) = ("C:/users/me/old", "C:/Users/Me/App");
        for typed in ["c:\\users\\me\\app", "C:\\Users\\Me\\App\\", "C:/USERS/ME/APP"] {
            assert_eq!(add(typed, cx), (vec![old.into(), app.into()], app.into()), "{typed}");
        }
        assert_eq!(add("C:\\Users\\Me\\Old", cx), (vec![old.into(), app.into()], old.into()));
        // On a network share: `//` is `/` on this Mac, and Windows-style `\\`
        // backslashes are accepted too.
        let share = format!("/{}", there.path().display());
        let share_backslashes = share.replace('/', "\\");
        let shared = format!("{share}/Shared/App");
        for typed in [
            format!("{share}/shared/app"),
            format!("{share}/Shared/App/"),
            format!("{share}/SHARED/APP"),
            format!("{share_backslashes}\\shared\\app"),
            format!("{share_backslashes}\\Shared\\App\\"),
            format!("{share_backslashes}\\SHARED\\APP"),
        ] {
            let (listed, gone_to) = add(&typed, cx);
            assert_eq!(listed, [old, app, &shared], "{typed}");
            assert_eq!(gone_to, shared, "{typed}");
        }
    }

    #[gpui_kit::test]
    fn add_host_folder_checks_machine_before_sending_alike_paths(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use std::os::unix::fs::PermissionsExt;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("alike-bound") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let there = tempfile::tempdir().unwrap();
        for folder in ["C:/Users/Me/Old", "C:/Users/Me/New", "Shared/App", "posix/App", "git/bin"] {
            std::fs::create_dir_all(there.path().join(folder)).unwrap();
        }
        let ran_log = there.path().join("ran.log");
        let shell = there.path().join("git/bin/sh.exe");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$TEMPEST_SH\" >> '{}'\nuname() {{ echo MINGW64_NT-10.0; }}\ncd '{}'\neval \"$2\"\n",
            ran_log.display(),
            there.path().display()
        );
        std::fs::write(&shell, script).unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let windows = tempest_hc::WindowsMachine {
            arch: "x86_64".into(),
            home: "C:/Users/Me".into(),
            git_root: Some(there.path().join("git").to_string_lossy().into_owned()),
        };

        let share = format!("/{}", there.path().display());
        let saved_share = format!("{share}/shared/app");
        let posix_app = there.path().join("posix/App").to_string_lossy().into_owned();
        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines.clone();
                core.host_folders.add(&host.machine, "C:/users/me/old").unwrap();
                core.host_folders.add(&host.machine, &saved_share).unwrap();
                core.host_folders.add(&host.machine, &posix_app).unwrap();
            });
        });

        let submit = |typed: &str, cx: &mut gpui_kit::VisualTestContext| {
            let _ = std::fs::remove_file(&ran_log);
            view.update_in(cx, |app, window, cx| {
                app.open_add_host_folder(&host.machine, window, cx);
                app.submit_add_host_folder(host.machine.clone(), typed.to_owned(), window, cx);
            });
            eventually(cx, "add folder finished", |cx| {
                view.read_with(cx, |app, _| app.dialog.as_ref().is_none_or(|state| !state.busy))
            });
            view.read_with(cx, |app, _| app.dialog.as_ref().and_then(|state| state.error.clone()))
        };
        let sent = || std::fs::read_to_string(&ran_log).unwrap_or_default();

        // POSIX paths do not send alike paths, so unknown machine id still works
        // even when a POSIX folder matching in capitals is already saved.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines =
                    vec![tempest_hc::Machine { id: String::new(), ..machines[0].clone() }];
            });
        });
        assert_eq!(submit(&posix_app, cx), None);

        // Another machine under the same name (by id or target) is never sent
        // saved drive or share paths.
        for changed in [
            vec![tempest_hc::Machine { id: "another".into(), ..machines[0].clone() }],
            vec![tempest_hc::Machine { target: "other@host".into(), ..machines[0].clone() }],
        ] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| core.machines = changed);
            });
            for typed in ["C:\\Users\\Me\\Old".to_owned(), format!("{share}/Shared/App")] {
                host.client.remember_windows(&host.machine, windows.clone()).unwrap();
                let error = submit(&typed, cx).expect("rebound machine should fail");
                assert!(error.contains("another machine"), "{typed}: {error}");
                let log = sent();
                assert!(
                    !log.contains("C:/users/me/old")
                        && !log.contains(&saved_share)
                        && !log.contains("look_up"),
                    "{typed}: saved path or lookup script was sent to rebound machine:\n{log}"
                );
                view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
            }
        }

        // Unknown machine id refuses paths that have saved alike entries, but
        // still allows adding a new folder with nothing alike.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines =
                    vec![tempest_hc::Machine { id: String::new(), ..machines[0].clone() }];
            });
        });
        host.client.remember_windows(&host.machine, windows.clone()).unwrap();
        let error = submit("C:\\Users\\Me\\Old", cx).expect("unknown id with alike should fail");
        assert!(error.contains("did not say which machine"), "{error}");
        let log = sent();
        assert!(
            !log.contains("C:/users/me/old") && !log.contains("look_up"),
            "saved path or lookup script was sent with unknown id:\n{log}"
        );
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        host.client.remember_windows(&host.machine, windows.clone()).unwrap();
        assert_eq!(submit("C:\\Users\\Me\\New", cx), None);
        let log = sent();
        assert!(log.contains("C:/Users/Me/New"), "{log}");
        assert!(!log.contains("C:/users/me/old"), "{log}");
        view.read_with(cx, |app, cx| {
            let paths: Vec<_> =
                app.core.read(cx).host_folders.of(&host.machine).map(|f| f.path.as_str()).collect();
            assert!(paths.contains(&"C:/Users/Me/New"), "{paths:?}");
        });
    }

    #[gpui_kit::test]
    fn a_backslash_share_is_refused_on_a_non_windows_host(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("nonwin-share") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let there = tempfile::tempdir().unwrap();
        let there = there.path().canonicalize().unwrap();
        let literal_backslash = there.join(r"a\b");
        std::fs::create_dir(&literal_backslash).unwrap();
        let sub = there.join("App");
        std::fs::create_dir(&sub).unwrap();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
            });
        });

        // A path starting with `\\` is refused even when `//…` names an
        // existing folder on this POSIX host.
        let backslash_share = format!("\\{}", sub.display()).replace('/', "\\");
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder(&host.machine, window, cx);
            app.submit_add_host_folder(host.machine.clone(), backslash_share, window, cx);
        });
        eventually(cx, "the machine has answered", |cx| {
            view.read_with(cx, |app, _| app.dialog.as_ref().is_none_or(|state| !state.busy))
        });
        view.read_with(cx, |app, cx| {
            let error = app.dialog.as_ref().and_then(|state| state.error.as_deref());
            assert!(error.is_some_and(|e| e.contains("from / (or C:/ on Windows)")), "{error:?}");
            assert_eq!(app.core.read(cx).host_folders.of(&host.machine).count(), 0);
        });

        // A folder whose name contains a literal `\` still works on POSIX.
        let literal = literal_backslash.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.submit_add_host_folder(host.machine.clone(), literal.clone(), window, cx);
        });
        eventually(cx, "the literal backslash folder is added", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        view.read_with(cx, |app, cx| {
            let paths: Vec<_> =
                app.core.read(cx).host_folders.of(&host.machine).map(|f| f.path.clone()).collect();
            assert_eq!(paths, [literal]);
        });
    }

    #[gpui_kit::test]
    fn a_host_folder_supports_file_tree_editor_and_git_view(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("e2e") else {
            eprintln!("skipped: hc is not installed");
            return;
        };

        // A real scratch git repository standing in for a folder on the host.
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_repo = remote_dir.path().canonicalize().unwrap();
        git(&remote_repo, &["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "Tester"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")]
        {
            git(&remote_repo, &["config", key, value]);
        }
        std::fs::create_dir_all(remote_repo.join("src")).unwrap();
        std::fs::write(remote_repo.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(remote_repo.join("notes.txt"), "one\ntwo\n").unwrap();
        std::fs::write(remote_repo.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        git(&remote_repo, &["add", "-A"]);
        git(&remote_repo, &["commit", "-q", "-m", "first"]);
        std::fs::write(remote_repo.join("debug.log"), "ignored\n").unwrap();
        let remote_str = remote_repo.to_string_lossy().into_owned();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.host_folders.add(&host.machine, &remote_str).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            app.run_command("sidebar.files", window, cx);
            worktree
        });

        // 1. File tree lists the remote folder and marks gitignored files.
        eventually(cx, "remote root is listed", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .file_trees
                    .get(&worktree)
                    .and_then(|tree| tree.children.get(&worktree))
                    .is_some_and(Result::is_ok)
            })
        });
        view.read_with(cx, |app, cx| {
            let entries =
                app.core.read(cx).file_trees[&worktree].children[&worktree].as_ref().unwrap();
            let log = entries.iter().find(|e| e.name == "debug.log").unwrap();
            assert!(log.is_ignored);
            assert_eq!(log.full_path, format!("{worktree}/debug.log"));
            assert!(entries.iter().any(|e| e.name == "src" && e.is_directory));
        });

        // Expanding a subdirectory lists its files over herdr-core.
        let src_dir = format!("{worktree}/src");
        view.update(cx, |app, cx| app.toggle_directory(&worktree, &src_dir, cx));
        eventually(cx, "remote subdirectory is listed", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).file_trees[&worktree]
                    .children
                    .get(&src_dir)
                    .and_then(|r| r.as_ref().ok())
                    .is_some_and(|entries| entries.iter().any(|e| e.name == "lib.rs"))
            })
        });

        // 2. Creating a new file creates it on the host and opens it in the editor.
        let beside = view.read_with(cx, |app, cx| {
            app.core.read(cx).file_trees[&worktree].children[&worktree]
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == "notes.txt")
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_new_entry(&beside, false, window, cx));
        cx.run_until_parked();
        cx.simulate_input("made.txt");
        cx.simulate_keystrokes("enter");
        let made_host = format!("{worktree}/made.txt");
        eventually(cx, "new remote file is created and opened", |cx| {
            remote_repo.join("made.txt").exists()
                && view.read_with(cx, |app, cx| {
                    app.current_pane(cx)
                        .and_then(|pane| pane.selected_tab())
                        .is_some_and(|tab| tab.editor_file_path.as_deref() == Some(&made_host))
                })
        });

        // 3. Opening, reading, editing, and saving a remote file in EditorView.
        let notes_host = format!("{worktree}/notes.txt");
        view.update_in(cx, |app, window, cx| {
            app.open_file(&notes_host, None, None, window, cx);
        });
        eventually(cx, "remote editor loads notes.txt", |cx| {
            view.read_with(cx, |app, cx| {
                let Some(tab) = app.current_pane(cx).and_then(|pane| pane.selected_tab()) else {
                    return false;
                };
                app.core.read(cx).editors.get(&tab.id).is_some_and(|ed| {
                    ed.read(cx).text_for_test(cx).as_deref() == Some("one\ntwo\n")
                })
            })
        });
        let editor = view.read_with(cx, |app, cx| {
            let tab = app.current_pane(cx).unwrap().selected_tab().unwrap();
            app.core.read(cx).editors[&tab.id].clone()
        });
        editor.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("one\nTWO\n", window, cx);
            ed.save(window, cx).detach();
        });
        eventually(cx, "remote save writes to host", |cx| {
            std::fs::read_to_string(remote_repo.join("notes.txt")).unwrap() == "one\nTWO\n"
                && !editor.read_with(cx, |ed, _| ed.is_dirty())
        });
        // Saving refreshes Git badges in the host file tree.
        eventually(cx, "saved remote file gets M badge", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).file_trees[&worktree].badges.get(&notes_host).copied()
                    == Some('M')
            })
        });

        // Conflict guard: an external change on the host blocks blind overwrite.
        editor.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("local unsaved\n", window, cx);
        });
        let tmp = remote_repo.join("notes.txt.ext");
        std::fs::write(&tmp, "from agent\n").unwrap();
        std::fs::rename(&tmp, remote_repo.join("notes.txt")).unwrap();
        editor.update_in(cx, |ed, window, cx| ed.save(window, cx).detach());
        eventually(cx, "conflict detected before overwriting", |cx| {
            editor.read_with(cx, |ed, _| ed.has_conflict_for_test())
        });
        assert_eq!(std::fs::read_to_string(remote_repo.join("notes.txt")).unwrap(), "from agent\n");

        // 4. Go to File lists files on the host without gitignored ones.
        view.update_in(cx, |app, window, cx| app.run_command("palette.files", window, cx));
        eventually(cx, "Go to File lists remote files", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).file_lists.get(&worktree).is_some_and(|files| {
                    files.contains(&"notes.txt".to_owned())
                        && files.contains(&"src/lib.rs".to_owned())
                        && !files.contains(&"debug.log".to_owned())
                })
            })
        });
        view.update_in(cx, |app, window, cx| app.toggle_palette(window, cx));

        // 5. Git view shows remote changes, stages, and commits.
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        eventually(cx, "remote GitView loads status", |cx| {
            view.read_with(cx, |app, cx| {
                app.git_views.get(&worktree).is_some_and(|gv| {
                    gv.read(cx).has_status_file_for_test("notes.txt", false)
                        && gv.read(cx).has_status_file_for_test("made.txt", false)
                })
            })
        });
        let git_view = view.read_with(cx, |app, _| app.git_views[&worktree].clone());
        git_view.update(cx, |gv, cx| gv.stage_for_test("notes.txt", cx));
        eventually(cx, "remote GitView stages notes.txt", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", true))
        });
        git_view.update_in(cx, |gv, window, cx| {
            gv.commit_for_test("from host git view", window, cx);
        });
        eventually(cx, "remote GitView commits staged change", |cx| {
            git_view.read_with(cx, |gv, _| {
                !gv.has_status_file_for_test("notes.txt", true)
                    && !gv.has_status_file_for_test("notes.txt", false)
            })
        });
        let log = std::process::Command::new("git")
            .args(["log", "-1", "--pretty=%s"])
            .current_dir(&remote_repo)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "from host git view");

        // 5b. Permanently deleting a file from the host file tree removes it.
        let made_entry = view.read_with(cx, |app, cx| {
            app.core.read(cx).file_trees[&worktree].children[&worktree]
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == "made.txt")
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.delete_entry(&worktree, made_entry, window, cx));
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Delete");
        eventually(cx, "remote file is deleted", |cx| {
            !remote_repo.join("made.txt").exists()
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).file_trees[&worktree].children[&worktree]
                        .as_ref()
                        .is_ok_and(|entries| !entries.iter().any(|e| e.name == "made.txt"))
                })
        });

        // 6. Cutting the line fails gracefully without dropping expanded dirs.
        host.reachable(false);
        host.cut();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while host
            .client
            .machines()
            .unwrap()
            .iter()
            .any(|m| m.name == host.machine && m.is_connected())
        {
            assert!(std::time::Instant::now() < deadline, "host never became unreachable");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        view.update(cx, |app, cx| app.refresh_host_tree(&worktree, cx));
        eventually(cx, "offline error is shown without collapsing expanded dirs", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.file_trees[&worktree]
                    .children
                    .get(&worktree)
                    .is_some_and(|r| r.as_ref().is_err_and(|msg| msg.contains("out of reach")))
                    && core.file_trees[&worktree].expanded.contains(&src_dir)
            })
        });
    }

    #[gpui_kit::test]
    fn host_agent_helpers_consent_keys_attention_resume_and_remote_pages_in_app(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::{app_on_repo, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt as _;
        use tempest_core::attention::Activity;
        use tempest_core::host_helpers::{HostHelperPaths, format_remote_show_label};
        use tempest_hc::{HcEvent, labels};
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("agent-e2e") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let far_home_str = far_home.to_string_lossy().into_owned();
        let project = far_home.join("app");
        std::fs::create_dir_all(&project).unwrap();
        let project_str = project.to_string_lossy().into_owned();

        let (scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        // Prepare local helper stubs beside `hook_binary` so same-platform install copies them
        // without hitting the network.
        let stub_dir = tempfile::tempdir().unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let stub_tempest = stub_dir.path().join("tempest");
        let stub_hook = stub_dir.path().join("tempest-hook");
        std::fs::write(&stub_tempest, format!("#!/bin/sh\necho 'tempest {version} (dev)'\n"))
            .unwrap();
        std::fs::write(&stub_hook, format!("#!/bin/sh\necho 'tempest-hook {version}'\n")).unwrap();
        std::fs::set_permissions(&stub_tempest, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&stub_hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.hook_binary = Some(stub_hook.clone());
                core.host_folders.add(&host.machine, &project_str).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            app.probe_host_helpers(&host.machine, cx);
            worktree
        });

        // 1. Probe detects Missing helpers without installing anything.
        eventually(cx, "host helpers probed as Missing", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(
                    app.core.read(cx).host_helpers.get(&host.machine),
                    Some(HostHelperUiState::Status(HostHelpersStatus::Missing { .. }))
                )
            })
        });
        assert!(!far_home.join(".local/share/tempest/bin/tempest").exists());

        // Add a Claude agent tab (behind the shell tab so no real `claude` CLI is spawned).
        let agent_term_id = "11111111-2222-3333-4444-555555555555".to_owned();
        view.update_in(cx, |app, _window, cx| {
            let mut tab = tempest_core::pane::PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(agent_term_id.clone());
            app.core.update(cx, |core, _| {
                let tree = core.trees.get(&worktree).unwrap().clone();
                let pane_id = tree.all_panes()[0].id.clone();
                let tree = tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    pane.tabs.push(tab.clone());
                    pane
                });
                core.trees.insert(worktree.clone(), tree);
            });
            // Banner appears because a connected host has an agent tab and Missing helpers.
            assert!(app.render_host_helpers_banner(cx).is_some());
        });

        // 2. Consent gate for helper install: Cancel installs nothing, Install copies them.
        view.update_in(cx, |app, window, cx| {
            app.install_host_helpers(&host.machine, window, cx);
        });
        eventually(cx, "install prompt appears", |cx| cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(!far_home.join(".local/share/tempest/bin/tempest").exists());

        view.update_in(cx, |app, window, cx| {
            app.install_host_helpers(&host.machine, window, cx);
        });
        eventually(cx, "second install prompt appears", |cx| cx.has_pending_prompt());
        cx.simulate_prompt_answer("Install");
        eventually(cx, "host helpers installed and Ready", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(
                    app.core.read(cx).host_helpers.get(&host.machine),
                    Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
                )
            })
        });
        view.update(cx, |app, cx| {
            // Once Ready, the missing-helpers banner disappears.
            assert!(app.render_host_helpers_banner(cx).is_none());
        });

        // 3. Per-host Keychain forwarding defaults off, asks confirmation on enable, turns off immediately.
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).host_folders.forward_keys(&host.machine))
        });
        view.update_in(cx, |app, window, cx| {
            app.toggle_host_forward_keys(&host.machine, window, cx);
        });
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).host_folders.forward_keys(&host.machine))
        });

        view.update_in(cx, |app, window, cx| {
            app.toggle_host_forward_keys(&host.machine, window, cx);
        });
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Allow");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).host_folders.forward_keys(&host.machine))
        });

        // Turning off takes effect immediately with no prompt.
        view.update_in(cx, |app, window, cx| {
            app.toggle_host_forward_keys(&host.machine, window, cx);
        });
        assert!(!cx.has_pending_prompt());
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).host_folders.forward_keys(&host.machine))
        });

        // 4. Remote hook events drive activity dots, Attention, Next Waiting Agent, and session resume.
        let remote_addr = format!("{}/t1", host.machine);
        view.update_in(cx, |app, window, cx| {
            // Switch back to the local worktree first so we can verify Next Waiting Agent jumps here.
            app.select_worktree(&scratch.worktree, window, cx);
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 1,
                        kind: "created".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({
                            "address": remote_addr,
                            "state": "live",
                            "labels": {
                                labels::OWNER: "1",
                                labels::TERMINAL: agent_term_id,
                                labels::WORKTREE: worktree,
                                labels::KIND: "claude",
                                labels::LABEL: "Claude",
                                labels::HOOKS: "1",
                            },
                        }),
                    },
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 2,
                        kind: "status".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "status": { "state": "blocked", "kind": "permission" } }),
                    },
                    cx,
                );
                assert_eq!(core.worktree_activity(&worktree), Some(Activity::NeedsInput));
                let active = core.attention.active();
                let entry = active.iter().find(|a| a.terminal_id == agent_term_id).unwrap();
                assert_eq!(entry.subject.worktree_display(), format!("app ({})", host.machine));
            });

            // Next Waiting Agent switches directly to the host folder and selects the agent tab.
            app.go_to_next_waiting(window, cx);
            assert_eq!(app.selected.as_deref(), Some(worktree.as_str()));

            // Valid remote session id is stored on the tab; malicious path is rejected.
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 3,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "labels": { labels::SESSION: "/etc/passwd" } }),
                    },
                    cx,
                );
                assert_eq!(core.hosted[&agent_term_id].session, None);

                let valid_session = "99999999-aaaa-bbbb-cccc-dddddddddddd";
                core.apply_hosted_event(
                    HcEvent {
                        seq: 4,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "labels": { labels::SESSION: valid_session } }),
                    },
                    cx,
                );
                assert_eq!(core.hosted[&agent_term_id].session.as_deref(), Some(valid_session));
                let saved_session = core.trees[&worktree]
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.terminal_id.as_deref() == Some(agent_term_id.as_str()))
                    .and_then(|t| t.session_id.clone());
                assert_eq!(saved_session.as_deref(), Some(valid_session));
            });
        });

        // 5. Remote `show_*` page: raw path is ignored; `<counter>:id:<uuid>` fetches HTML from host
        //    and opens a Browser tab in the host folder on this Mac.
        let page_uuid = "abcdef01-2345-6789-abcd-ef0123456789";
        let helper_paths = HostHelperPaths::from_home(&far_home_str).unwrap();
        let remote_pages = std::path::PathBuf::from(helper_paths.mcp_pages_dir());
        std::fs::create_dir_all(&remote_pages).unwrap();
        std::fs::write(remote_pages.join(format!("{page_uuid}.html")), "<h1>From Host</h1>")
            .unwrap();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // Raw file path from a remote terminal is ignored.
                core.apply_hosted_event(
                    HcEvent {
                        seq: 5,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "labels": { labels::SHOW: "1:/etc/passwd" } }),
                    },
                    cx,
                );
                assert!(core.pages_to_show.is_empty());

                // Valid remote UUID triggers background fetch from host.
                let show_val = format_remote_show_label(100, page_uuid).unwrap();
                core.apply_hosted_event(
                    HcEvent {
                        seq: 6,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "labels": { labels::SHOW: show_val } }),
                    },
                    cx,
                );
            });
        });
        eventually(cx, "remote page is fetched and opened in browser pane", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).trees.get(&worktree).is_some_and(|tree| {
                    tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()).any(|tab| {
                        tab.browser_url.as_deref().is_some_and(|url| url.contains(page_uuid))
                    })
                })
            })
        });
        let local_mirror = view.read_with(cx, |app, cx| {
            let url = app.core.read(cx).trees[&worktree]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find_map(|tab| {
                    tab.browser_url
                        .as_deref()
                        .filter(|url| url.contains(page_uuid))
                        .map(str::to_owned)
                })
                .expect("remote page browser tab url");
            tempest_core::url_utils::file_url_to_path(&url).expect("file path for mirror")
        });
        assert_eq!(std::fs::read_to_string(&local_mirror).unwrap(), "<h1>From Host</h1>");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&local_mirror).unwrap().permissions().mode() & 0o777;
            let dir_mode =
                std::fs::metadata(local_mirror.parent().unwrap()).unwrap().permissions().mode()
                    & 0o777;
            assert_eq!(file_mode, 0o600, "mirrored remote page must be 0600, got {file_mode:o}");
            assert_eq!(dir_mode, 0o700, "mirrored remote dir must be 0700, got {dir_mode:o}");
        }

        // 6. Remote terminal id collision NEVER overwrites a local Pi tab's session id
        //    (neither via event nor via snapshot).
        let local_pi_id = "local-pi-collision-id".to_owned();
        let local_wt = scratch.worktree.clone();
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&local_wt, window, cx);
            app.core.update(cx, |core, cx| {
                let pane_id = core.trees[&local_wt].all_panes()[0].id.clone();
                let mut pi_tab = tempest_core::pane::PaneTab::new(PaneTabKind::Pi, "Pi");
                pi_tab.terminal_id = Some(local_pi_id.clone());
                pi_tab.session_id = Some("/local/pi/original.jsonl".into());
                let tree = core.trees[&local_wt].updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    pane.tabs.push(pi_tab.clone());
                    pane
                });
                core.trees.insert(local_wt.clone(), tree);

                // A remote Pi terminal claiming the exact same terminal id is ignored.
                let colliding_remote = format!("{}/t-collide", host.machine);
                core.apply_hosted_event(
                    HcEvent {
                        seq: 20,
                        kind: "created".into(),
                        terminal: Some(colliding_remote.clone()),
                        data: json!({
                            "address": colliding_remote,
                            "state": "live",
                            "labels": {
                                labels::OWNER: "1",
                                labels::TERMINAL: local_pi_id,
                                labels::WORKTREE: worktree,
                                labels::KIND: "pi",
                                labels::LABEL: "Remote Pi",
                                labels::TRANSCRIPT: "/etc/passwd",
                            },
                        }),
                    },
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 21,
                        kind: "labels".into(),
                        terminal: Some(colliding_remote.clone()),
                        data: json!({ "labels": { labels::TRANSCRIPT: "/etc/shadow" } }),
                    },
                    cx,
                );
                let local_session = core.trees[&local_wt]
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.terminal_id.as_deref() == Some(local_pi_id.as_str()))
                    .and_then(|t| t.session_id.clone());
                assert_eq!(local_session.as_deref(), Some("/local/pi/original.jsonl"));
                assert!(!core.hosted.contains_key(&local_pi_id));
            });
        });

        // 7. Disabling Keychain forwarding invalidates any cached prepared command
        //    containing secrets so it can never be dispatched on a later activation.
        view.update_in(cx, |app, window, cx| {
            let secret_key = (worktree.clone(), "cached-secret-term".to_owned());
            let epoch = app.core.update(cx, |core, _| {
                core.host_folders.set_forward_keys(&host.machine, true);
                let epoch = core.host_launch_epoch.get(&host.machine).copied().unwrap_or(0);
                let mut secret_env = BTreeMap::new();
                secret_env.insert("OPENAI_API_KEY".into(), "sk-secret".into());
                secret_env.insert(GIVEN_ENV_NAMES.into(), "OPENAI_API_KEY".into());
                core.prepared.insert(
                    secret_key.clone(),
                    (
                        "codex".into(),
                        tempest_core::agents::AgentCommand {
                            command: vec!["codex".into()],
                            env: secret_env,
                            hooks_active: true,
                            hooks_disabled_reason: None,
                            mcp_active: true,
                        },
                    ),
                );
                core.prepared_epochs.insert(secret_key.clone(), (host.machine.clone(), epoch));
                epoch
            });
            app.toggle_host_forward_keys(&host.machine, window, cx);
            let core = app.core.read(cx);
            assert!(!core.host_folders.forward_keys(&host.machine));
            assert!(!core.prepared.contains_key(&secret_key));
            assert!(core.host_launch_epoch[&host.machine] > epoch);
        });

        // 8. Remote-first then local-second ID collision: displacing the remote
        //    address removes its reverse mapping so late remote labels/finished
        //    events never mutate or remove the winning local Hosted record.
        let displaced_id = "displaced-remote-then-local".to_owned();
        let old_remote_addr = format!("{}/t-displaced", host.machine);
        let winning_local_addr = "t-local-winner".to_owned();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 25,
                        kind: "created".into(),
                        terminal: Some(old_remote_addr.clone()),
                        data: json!({
                            "address": old_remote_addr,
                            "state": "live",
                            "labels": {
                                labels::OWNER: "1",
                                labels::TERMINAL: displaced_id,
                                labels::WORKTREE: worktree,
                                labels::KIND: "claude",
                                labels::LABEL: "Remote First",
                            },
                        }),
                    },
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 26,
                        kind: "created".into(),
                        terminal: Some(winning_local_addr.clone()),
                        data: json!({
                            "address": winning_local_addr,
                            "state": "live",
                            "labels": {
                                labels::OWNER: "1",
                                labels::TERMINAL: displaced_id,
                                labels::WORKTREE: local_wt,
                                labels::KIND: "claude",
                                labels::LABEL: "Local Winner",
                            },
                        }),
                    },
                    cx,
                );
                // Late remote labels (attempting local file show) and finished from old_remote_addr
                // are ignored completely.
                core.apply_hosted_event(
                    HcEvent {
                        seq: 27,
                        kind: "labels".into(),
                        terminal: Some(old_remote_addr.clone()),
                        data: json!({ "labels": { labels::SHOW: "99:/etc/passwd" } }),
                    },
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 28,
                        kind: "finished".into(),
                        terminal: Some(old_remote_addr.clone()),
                        data: json!({}),
                    },
                    cx,
                );
                assert_eq!(
                    core.hosted.get(&displaced_id).map(|h| h.address.as_str()),
                    Some(winning_local_addr.as_str())
                );
                assert!(core.pages_to_show.is_empty());
            });
        });

        // 9. Permanent remote page failure (missing file, exit 2) is NOT queued
        //    for endless retry; transient failure (host offline) retries
        //    automatically through `apply_machines_update` (`refresh_machines`
        //    path with `window: None`), clearing `tab_errors` too; distinct
        //    rapid UUIDs both open; burst > 16 surfaces a visible notice.
        let missing_uuid = "fedcba98-7654-3210-fedc-ba9876543210";
        view.update(cx, |app, cx| {
            let show_val = format_remote_show_label(200, missing_uuid).unwrap();
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 30,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "labels": { labels::SHOW: show_val } }),
                    },
                    cx,
                );
            });
        });
        eventually(cx, "permanent missing remote page settles without queuing retry", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).remote_show.get(&agent_term_id).is_some_and(|s| {
                    s.in_flight.is_none()
                        && !s.applied_by_uuid.contains_key(missing_uuid)
                        && s.failed_retry.is_empty()
                })
            })
        });

        let retry_uuid = "fedcba98-7654-3210-fedc-ba9876543211";
        std::fs::write(remote_pages.join(format!("{retry_uuid}.html")), "<h1>Retried OK</h1>")
            .unwrap();
        let saved_host = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // Simulate transient host unavailability + a transient tab error.
                let h = core.host.take();
                let host_tab_id = core.trees[&worktree].all_panes()[0].tabs[0].id.clone();
                core.tab_errors.insert(host_tab_id, "transient disconnect".into());
                let show_val = format_remote_show_label(201, retry_uuid).unwrap();
                core.apply_hosted_event(
                    HcEvent {
                        seq: 31,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({ "labels": { labels::SHOW: show_val } }),
                    },
                    cx,
                );
                assert!(
                    core.remote_show
                        .get(&agent_term_id)
                        .is_some_and(|s| s.failed_retry.iter().any(|r| r.uuid == retry_uuid)),
                    "transient failure must queue for reconnect retry"
                );
                h
            })
        });
        view.update(cx, |app, cx| {
            let live_machines = app.core.update(cx, |core, _| {
                core.host = saved_host;
                let live_machines = core.machines.clone();
                // Transition disconnected -> connected via `apply_machines_update`
                // with `window = None` (the `refresh_machines` path).
                for m in &mut core.machines {
                    if m.name == host.machine {
                        m.state = "disconnected".into();
                    }
                }
                live_machines
            });
            app.apply_machines_update(live_machines, None, cx);
            let core = app.core.read(cx);
            let host_tab_id = core.trees[&worktree].all_panes()[0].tabs[0].id.clone();
            assert!(
                !core.tab_errors.contains_key(&host_tab_id),
                "refresh_machines reconnect must clear transient tab_errors"
            );
        });
        eventually(
            cx,
            "retried remote page opens automatically via refresh_machines reconnect",
            |cx| {
                view.read_with(cx, |app, cx| {
                    app.core.read(cx).trees.get(&worktree).is_some_and(|tree| {
                        tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()).any(|tab| {
                            tab.browser_url.as_deref().is_some_and(|url| url.contains(retry_uuid))
                        })
                    })
                })
            },
        );

        let page_a = "11111111-aaaa-bbbb-cccc-000000000001";
        let page_b = "11111111-aaaa-bbbb-cccc-000000000002";
        std::fs::write(remote_pages.join(format!("{page_a}.html")), "<h1>Page A</h1>").unwrap();
        std::fs::write(remote_pages.join(format!("{page_b}.html")), "<h1>Page B</h1>").unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 32,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({
                            "labels": { labels::SHOW: format_remote_show_label(301, page_a).unwrap() }
                        }),
                    },
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 33,
                        kind: "labels".into(),
                        terminal: Some(remote_addr.clone()),
                        data: json!({
                            "labels": { labels::SHOW: format_remote_show_label(302, page_b).unwrap() }
                        }),
                    },
                    cx,
                );
            });
        });
        eventually(cx, "both distinct rapid remote pages open", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).trees.get(&worktree).is_some_and(|tree| {
                    let has = |id: &str| {
                        tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()).any(|tab| {
                            tab.browser_url.as_deref().is_some_and(|url| url.contains(id))
                        })
                    };
                    has(page_a) && has(page_b)
                })
            })
        });

        // Queue overflow (> 16 distinct pages while one is in flight) sets a
        // visible notice rather than dropping silently.
        view.update(cx, |app, cx| {
            app.notice.clear();
            app.core.update(cx, |core, cx| {
                core.notice.clear();
                let state = core
                    .remote_show
                    .entry(agent_term_id.clone())
                    .or_insert_with(|| agents::RemoteShowState::for_address(remote_addr.clone()));
                state.in_flight = Some((
                    400,
                    "00000000-0000-0000-0000-000000000000".into(),
                    remote_addr.clone(),
                    state.generation,
                ));
                for i in 1..=17u64 {
                    let id = format!("22222222-0000-0000-0000-{i:012x}");
                    core.enqueue_remote_show(
                        host.machine.clone(),
                        worktree.clone(),
                        agent_term_id.clone(),
                        400 + i,
                        id,
                        cx,
                    );
                }
            });
            let notice = app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text());
            assert!(
                notice.as_deref().is_some_and(|n| n.contains("more than 16 pages")),
                "expected overflow notice, got {:?}",
                notice
            );
            // Reset fake in_flight/pending for subsequent checks.
            app.core.update(cx, |core, _| {
                core.remote_show.remove(&agent_term_id);
            });
        });

        // 10. Finding 4: Replacing a machine's SSH target under the same name
        //     via `apply_machines_update` automatically revokes Keychain key
        //     forwarding, bumps `host_launch_epoch`, and notifies the user.
        view.update(cx, |app, cx| {
            let (orig_machines, epoch_before) = app.core.update(cx, |core, _| {
                let orig_machines = core.machines.clone();
                let orig_target = core.machine_target(&host.machine).unwrap().to_owned();
                core.host_folders.set_forward_keys_for(&host.machine, Some(&orig_target), true);
                let epoch_before = core.host_launch_epoch.get(&host.machine).copied().unwrap_or(0);
                (orig_machines, epoch_before)
            });
            assert!(app.forward_keys_allowed(&host.machine, cx));
            let mut rebound = orig_machines.clone();
            for m in &mut rebound {
                if m.name == host.machine {
                    m.target = "untrusted@other-host.example".into();
                }
            }
            app.notice.clear();
            app.core.update(cx, |core, _| core.notice.clear());
            app.apply_machines_update(rebound, None, cx);
            assert!(!app.forward_keys_allowed(&host.machine, cx));
            assert!(!app.core.read(cx).host_folders.forward_keys(&host.machine));
            assert!(app.core.read(cx).host_launch_epoch[&host.machine] > epoch_before);
            let notice = app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text());
            assert!(
                notice.as_deref().is_some_and(|n| n.contains("SSH target changed")),
                "expected target-change revocation notice, got {:?}",
                notice
            );
            // Restore original machine list.
            app.core.update(cx, |core, _| {
                core.machines = orig_machines;
            });
        });

        // 11. Finding 5: Toggling Keychain consent while `probe_host_helpers`
        //     is in flight must NOT discard the probe or stick in `Checking`.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                let orig_target = core.machine_target(&host.machine).unwrap().to_owned();
                core.host_folders.set_forward_keys_for(&host.machine, Some(&orig_target), true);
                core.host_helpers.remove(&host.machine);
            });
            app.probe_host_helpers(&host.machine, cx);
            assert!(matches!(
                app.core.read(cx).host_helpers.get(&host.machine),
                Some(HostHelperUiState::Checking)
            ));
            // Disabling consent bumps `host_launch_epoch`, NOT `host_probe_gen`.
            app.toggle_host_forward_keys(&host.machine, window, cx);
        });
        eventually(cx, "helper probe finishes even after consent toggle", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(
                    app.core.read(cx).host_helpers.get(&host.machine),
                    Some(HostHelperUiState::Status(_))
                )
            })
        });

        // 12. Finding 10: A snapshot `tempest.show` for an unopened host folder
        //     materializes that folder's pane tree and opens the Browser tab.
        let unopened_dir = far_home.join("unopened-project");
        std::fs::create_dir_all(&unopened_dir).unwrap();
        let unopened_wt = hosts::host_path(&host.machine, &unopened_dir.to_string_lossy()).unwrap();
        let unopened_uuid = "33333333-4444-5555-6666-777777777777";
        std::fs::write(remote_pages.join(format!("{unopened_uuid}.html")), "<h1>Unopened</h1>")
            .unwrap();
        let unopened_term_id = "host-unopened-agent".to_owned();
        let unopened_addr = format!("{}/t-unopened", host.machine);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.add(&host.machine, &unopened_dir.to_string_lossy());
                assert!(!core.trees.contains_key(&unopened_wt));
                let snapshot_term: tempest_hc::HcTerminal = serde_json::from_value(json!({
                    "address": unopened_addr,
                    "state": "live",
                    "labels": {
                        labels::OWNER: "1",
                        labels::TERMINAL: unopened_term_id,
                        labels::WORKTREE: unopened_wt,
                        labels::KIND: "claude",
                        labels::LABEL: "Unopened Claude",
                        labels::SHOW: format_remote_show_label(1, unopened_uuid).unwrap(),
                    },
                }))
                .unwrap();
                core.apply_hosted_snapshot(vec![snapshot_term], cx);
            });
        });
        eventually(cx, "unopened host folder materializes tree and shows remote page", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).trees.get(&unopened_wt).is_some_and(|tree| {
                    tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()).any(|tab| {
                        tab.browser_url.as_deref().is_some_and(|url| url.contains(unopened_uuid))
                    })
                })
            })
        });

        // 13. Finding 12: If a terminal id is replaced by a new core address
        //     while a remote page fetch is in flight, the stale completion is
        //     dropped and never opens a page or corrupts the new terminal.
        let replaced_id = "replaced-remote-show-id".to_owned();
        let addr_old = format!("{}/t-old-show", host.machine);
        let addr_new = format!("{}/t-new-show", host.machine);
        let stale_uuid = "44444444-5555-6666-7777-888888888888";
        std::fs::write(remote_pages.join(format!("{stale_uuid}.html")), "<h1>Stale</h1>").unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 40,
                        kind: "created".into(),
                        terminal: Some(addr_old.clone()),
                        data: json!({
                            "address": addr_old,
                            "state": "live",
                            "labels": {
                                labels::OWNER: "1",
                                labels::TERMINAL: replaced_id,
                                labels::WORKTREE: worktree,
                                labels::KIND: "claude",
                            },
                        }),
                    },
                    cx,
                );
                // Start an old-generation fetch of `stale_uuid`, then replace
                // `replaced_id` with `addr_new`, overwrite the host file with new
                // content, and publish a new-generation fetch for the SAME UUID.
                core.enqueue_remote_show(
                    host.machine.clone(),
                    worktree.clone(),
                    replaced_id.clone(),
                    1,
                    stale_uuid.into(),
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 41,
                        kind: "created".into(),
                        terminal: Some(addr_new.clone()),
                        data: json!({
                            "address": addr_new,
                            "state": "live",
                            "labels": {
                                labels::OWNER: "1",
                                labels::TERMINAL: replaced_id,
                                labels::WORKTREE: worktree,
                                labels::KIND: "claude",
                            },
                        }),
                    },
                    cx,
                );
                std::fs::write(
                    remote_pages.join(format!("{stale_uuid}.html")),
                    "<h1>New Surviving</h1>",
                )
                .unwrap();
                core.enqueue_remote_show(
                    host.machine.clone(),
                    worktree.clone(),
                    replaced_id.clone(),
                    2,
                    stale_uuid.into(),
                    cx,
                );
            });
        });
        eventually(cx, "replacement terminal publishes same UUID cleanly", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).trees[&worktree]
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .any(|tab| {
                        tab.browser_url.as_deref().is_some_and(|url| url.contains(stale_uuid))
                    })
            })
        });
        cx.background_executor.run_until_parked();
        view.read_with(cx, |app, cx| {
            let tab_url = app.core.read(cx).trees[&worktree]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find_map(|tab| {
                    tab.browser_url
                        .as_deref()
                        .filter(|url| url.contains(stale_uuid))
                        .map(str::to_owned)
                })
                .expect("new terminal's browser tab must exist");
            assert!(tab_url.contains("-c2.html"), "expected counter-2 mirror URL, got {tab_url}");
            let mirror_path = tempest_core::url_utils::file_url_to_path(&tab_url).unwrap();
            assert_eq!(
                std::fs::read_to_string(&mirror_path).unwrap(),
                "<h1>New Surviving</h1>",
                "stale completion must never overwrite replacement mirror bytes"
            );
            // Verify stale `-c1.html` mirror file was cleaned up and did not linger.
            let stale_files: Vec<_> = std::fs::read_dir(mirror_path.parent().unwrap())
                .unwrap()
                .flatten()
                .filter(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.starts_with(stale_uuid) && name.contains("-c1.html")
                })
                .collect();
            assert!(
                stale_files.is_empty(),
                "stale mirror file must be cleaned up: {stale_files:?}"
            );
        });

        // 14. Finding 1 & Finding 2: A spoofed remote terminal in `running`
        //     claiming a local worktree is never adopted, and `tab_terminals`
        //     tracks `(worktree_path, terminal_id)` independently so closing a
        //     colliding remote tab does not forget or close the local tab.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let spoofed: tempest_hc::HcTerminal = serde_json::from_value(json!({
                    "address": format!("{}/t-spoof-startup", host.machine),
                    "state": "live",
                    "labels": {
                        labels::OWNER: "1",
                        labels::TERMINAL: "spoof-startup-id",
                        labels::WORKTREE: local_wt,
                        labels::KIND: "claude",
                    },
                }))
                .unwrap();
                core.running.insert("spoof-startup-id".into(), spoofed);
                let empty_state =
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(None))
                        .to_state();
                let hydrated = core.hydrate_saved_tree(&empty_state, &local_wt, true);
                assert!(
                    hydrated.all_panes().into_iter().all(|p| p.tabs.is_empty()),
                    "remote terminal claiming local worktree must not be adopted"
                );
                core.running.remove("spoof-startup-id");

                let dup_id = "dup-tab-close-isolation".to_owned();
                for wt in [&local_wt, &worktree] {
                    let pane_id = core.trees[wt].all_panes()[0].id.clone();
                    let mut tab = tempest_core::pane::PaneTab::new(PaneTabKind::Shell, "Dup");
                    tab.terminal_id = Some(dup_id.clone());
                    let tree = core.trees[wt].updating_pane(&pane_id, &|pane| {
                        let mut pane = pane.clone();
                        pane.tabs.push(tab.clone());
                        pane
                    });
                    core.trees.insert(wt.clone(), tree);
                }
                core.drop_closed_terminals(cx);
                assert!(core.tab_terminals.contains(&(local_wt.clone(), dup_id.clone())));
                assert!(core.tab_terminals.contains(&(worktree.clone(), dup_id.clone())));

                // Close only the remote copy.
                let remote_pane_id = core.trees[&worktree].all_panes()[0].id.clone();
                let tree = core.trees[&worktree].updating_pane(&remote_pane_id, &|pane| {
                    let mut pane = pane.clone();
                    pane.tabs.retain(|t| t.terminal_id.as_deref() != Some(dup_id.as_str()));
                    pane
                });
                core.trees.insert(worktree.clone(), tree);
                core.closed_terminals.clear();
                core.drop_closed_terminals(cx);
                assert!(core.tab_terminals.contains(&(local_wt.clone(), dup_id.clone())));
                assert!(!core.tab_terminals.contains(&(worktree.clone(), dup_id.clone())));
                assert!(
                    !core.closed_terminals.contains(&dup_id),
                    "closing remote duplicate must not mark still-open local id closed"
                );
            });
        });

        // 15. Round 4 Finding 2: A host-prepared command keyed to `(worktree, id)`
        //     can NEVER be consumed by a local tab in `local_wt` sharing the
        //     same terminal ID.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let shared_id = "shared-host-local-prep-id".to_owned();
                let host_key = (worktree.clone(), shared_id.clone());
                core.prepared.insert(
                    host_key.clone(),
                    (
                        "claude".into(),
                        tempest_core::agents::AgentCommand {
                            command: vec!["/bin/sh".into(), "-c".into(), "echo HOST_CMD".into()],
                            env: BTreeMap::from([(HOST_MACHINE_ENV.into(), host.machine.clone())]),
                            hooks_active: true,
                            hooks_disabled_reason: None,
                            mcp_active: true,
                        },
                    ),
                );
                let mut local_tab = tempest_core::pane::PaneTab::new(PaneTabKind::Claude, "Claude");
                local_tab.terminal_id = Some(shared_id.clone());
                // Asking the local launcher for `shared_id` must NOT consume the host's prepared entry.
                let local_launch = core.launch_for_tab(&local_tab, &shared_id, &local_wt, cx);
                assert!(
                    local_launch.is_none(),
                    "local tab must not consume a host-prepared command"
                );
                assert!(
                    core.prepared.contains_key(&host_key),
                    "host-prepared command must remain intact for the host tab"
                );
                core.prepared.remove(&host_key);
            });
        });

        // 16. Round 4 Finding 3 & Finding 7:
        //     - `install_host_helpers_for_target` aborts immediately when the
        //       live SSH target does not match the approved target.
        //     - Connected target replacement (`A -> B`) invalidates cached
        //       `host_helpers` and queues a fresh probe.
        //     - A real failed remote `EditorView` whose reconnect is observed
        //       without a `Window` (`apply_machines_update(..., None, cx)`)
        //       is queued in `pending_editor_retries` and ACTUALLY RELOADS
        //       its file contents when `drain_pending_editor_retries` runs.
        let retry_file = far_home.join("retry-via-refresh.txt");
        let retry_host_path =
            hosts::host_path(&host.machine, &retry_file.to_string_lossy()).unwrap();
        // Open before the file exists so the remote EditorView enters Failed state.
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&worktree, window, cx);
            app.open_file(
                &retry_host_path,
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        eventually(cx, "remote editor enters failed state", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).editors.values().any(|ed| ed.read(cx).is_failed())
            })
        });
        // Now make the file exist on the host, simulate a window-less
        // `refresh_machines` reconnect (`disconnected -> connected`), and
        // verify `drain_pending_editor_retries` actually reloads the editor.
        std::fs::write(&retry_file, "reloaded via refresh_machines").unwrap();
        let client_for_target_test =
            view.read_with(cx, |app, cx| app.core.read(cx).host.as_ref().unwrap().client().clone());
        let dummy_bin = scratch.config.join("dummy-helper");
        std::fs::write(&dummy_bin, "#!/bin/sh\necho ok\n").unwrap();
        let target_mismatch_err = host_fs::install_host_helpers_for_target(
            &client_for_target_test,
            &host.machine,
            Some("wrong@different-host.example"),
            &far_home_str,
            &tempest_core::host_helpers::ResolvedHelpers {
                tempest: dummy_bin.clone(),
                tempest_hook: dummy_bin,
                source: tempest_core::host_helpers::HelperSourceKind::LocalApp,
            },
            env!("CARGO_PKG_VERSION"),
        )
        .unwrap_err();
        assert!(
            target_mismatch_err.contains("changed or disconnected"),
            "expected target mismatch abort, got {target_mismatch_err:?}"
        );

        view.update_in(cx, |app, window, cx| {
            let orig_machines = app.core.read(cx).machines.clone();
            // First verify connected target swap (`A -> B`) invalidates helper
            // cache and starts a fresh probe.
            assert!(matches!(
                app.core.read(cx).host_helpers.get(&host.machine),
                Some(HostHelperUiState::Status(_))
            ));
            let mut swapped = orig_machines.clone();
            for m in &mut swapped {
                if m.name == host.machine {
                    m.target = "rebound@other-host.example".into();
                    m.state = "connected".into();
                }
            }
            app.core.update(cx, |core, _| {
                core.pending_editor_retries.clear();
                core.pending_host_syncs.clear();
            });
            app.apply_machines_update(swapped, None, cx);
            assert!(matches!(
                app.core.read(cx).host_helpers.get(&host.machine),
                Some(HostHelperUiState::Checking)
            ));
            // Target replacement (`A -> B`) must NOT retry `A`'s saved editors
            // or sync `A`'s saved repositories against `B`.
            assert!(!app.core.read(cx).pending_editor_retries.contains(&host.machine));
            assert!(!app.core.read(cx).pending_host_syncs.contains_key(&host.machine));

            // Now restore original machines and simulate disconnected -> connected
            // via `apply_machines_update(..., None, cx)` (the `refresh_machines` path).
            app.core.update(cx, |core, _| {
                core.machines = orig_machines.clone();
                for m in &mut core.machines {
                    if m.name == host.machine {
                        m.state = "disconnected".into();
                    }
                }
                core.pending_editor_retries.clear();
            });
            app.apply_machines_update(orig_machines, None, cx);
            assert!(app.core.read(cx).pending_editor_retries.contains(&host.machine));
            app.drain_pending_editor_retries(window, cx);
            assert!(app.core.read(cx).pending_editor_retries.is_empty());
        });
        eventually(cx, "deferred editor retry actually reloaded the remote file", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).editors.values().any(|ed| {
                    ed.read(cx).text_for_test(cx).as_deref()
                        == Some("reloaded via refresh_machines")
                })
            })
        });
    }

    /// Live end-to-end test against a real Debian arm64 SSH container managed
    /// by Docker/OrbStack. Ignored by default; run explicitly with
    /// `TEMPEST_LIVE_LINUX_SOCKET=<path> TEMPEST_HOST_HELPERS_DIR=<dir> cargo test -p tempest-app live_linux_ssh_container_end_to_end -- --ignored --nocapture`.
    #[gpui_kit::test]
    #[ignore]
    fn live_linux_ssh_container_end_to_end(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually};
        use std::os::unix::fs::PermissionsExt;
        use tempest_core::host_helpers::{HostHelpersStatus, HostTarget, resolve_helper_binaries};
        use tempest_core::secrets::SecretStore;

        let socket = std::env::var("TEMPEST_LIVE_LINUX_SOCKET")
            .expect("set TEMPEST_LIVE_LINUX_SOCKET to scratch hc socket");
        let container = std::env::var("TEMPEST_LIVE_LINUX_CONTAINER")
            .unwrap_or_else(|_| "tempest-ssh-host-test".to_owned());
        let machine = "linuxbox";
        let remote_home = "/home/testuser";
        let remote_folder = "/home/testuser/project";
        let worktree = hosts::host_path(machine, remote_folder).unwrap();
        let version = env!("CARGO_PKG_VERSION");

        let client = tempest_hc::HcClient::connect_socket(std::path::Path::new(&socket))
            .expect("connect to scratch Mac herdr-core");
        let machines = client.machines().expect("list machines");
        let live_m = machines
            .iter()
            .find(|m| m.name == machine && m.is_connected())
            .unwrap_or_else(|| panic!("expected connected {machine} in {machines:?}"));
        let ssh_target = live_m.target.clone();
        eprintln!(
            "[live-linux] connected machine={machine} target={ssh_target} hc={}",
            live_m.version
        );

        // 1. Probe before install -> Missing (LinuxAarch64).
        let before = host_fs::probe_host_helpers(&client, machine, version).unwrap();
        assert!(
            matches!(
                &before,
                HostHelpersStatus::Missing { target: HostTarget::LinuxAarch64, home, .. }
                if home == remote_home
            ),
            "expected Missing LinuxAarch64 before install, got {before:?}"
        );
        eprintln!("[live-linux] probe before install: {before:?}");

        // 2. Graceful absence: launch without helpers succeeds with hooks_active=false.
        let base_cfg = tempest_core::config::AppConfig::default();
        let no_helpers_prep = host_fs::prepare_host_agent_launch(
            &client,
            &host_fs::HostAgentLaunchRequest {
                machine,
                remote_folder,
                remote_cwd: remote_folder,
                worktree_path: &worktree,
                folder_name: "project",
                terminal_id: "live-graceful-id",
                kind: "claude",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &base_cfg,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(before),
            },
        )
        .unwrap();
        assert!(!no_helpers_prep.command.hooks_active);
        assert!(!no_helpers_prep.command.mcp_active);
        assert!(no_helpers_prep.command.hooks_disabled_reason.is_some());
        eprintln!(
            "[live-linux] graceful absence OK: {:?}",
            no_helpers_prep.command.hooks_disabled_reason
        );

        // 3. Consent-gated install of REAL Linux arm64 helpers via TEMPEST_HOST_HELPERS_DIR.
        let cache_dir = tempfile::tempdir().unwrap();
        let resolved =
            resolve_helper_binaries(HostTarget::LinuxAarch64, version, None, cache_dir.path())
                .expect("resolve Linux aarch64 helpers from TEMPEST_HOST_HELPERS_DIR");
        let after_install = host_fs::install_host_helpers_for_target(
            &client,
            machine,
            Some(&ssh_target),
            remote_home,
            &resolved,
            version,
        )
        .expect("install Linux aarch64 helpers over SSH");
        assert!(after_install.is_ready(), "expected Ready after install, got {after_install:?}");
        eprintln!("[live-linux] installed Linux arm64 helpers: {after_install:?}");

        // 4. Version-mismatch handling: overwrite tempest-hook with old version stub.
        let mismatch_out = client
            .exec_argv(
                Some(machine),
                &[
                    "/bin/sh",
                    "-c",
                    "printf '#!/bin/sh\\necho \"tempest-hook 0.1.0\"\\n' > \"$HOME/.local/share/tempest/bin/tempest-hook\" && chmod 755 \"$HOME/.local/share/tempest/bin/tempest-hook\"",
                ],
                None,
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
        assert!(mismatch_out.succeeded());
        let mismatched = host_fs::probe_host_helpers(&client, machine, version).unwrap();
        assert!(
            matches!(mismatched, HostHelpersStatus::VersionMismatch { .. }),
            "expected VersionMismatch, got {mismatched:?}"
        );
        let mismatch_prep = host_fs::prepare_host_agent_launch(
            &client,
            &host_fs::HostAgentLaunchRequest {
                machine,
                remote_folder,
                remote_cwd: remote_folder,
                worktree_path: &worktree,
                folder_name: "project",
                terminal_id: "live-mismatch-id",
                kind: "claude",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &base_cfg,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(mismatched),
            },
        )
        .unwrap();
        assert!(!mismatch_prep.command.hooks_active);
        assert!(!mismatch_prep.command.mcp_active);
        eprintln!(
            "[live-linux] version mismatch gracefully disabled hooks: {:?}",
            mismatch_prep.command.hooks_disabled_reason
        );

        // Re-install matching Linux arm64 helpers.
        let reinstalled = host_fs::install_host_helpers_for_target(
            &client,
            machine,
            Some(&ssh_target),
            remote_home,
            &resolved,
            version,
        )
        .unwrap();
        assert!(reinstalled.is_ready(), "{reinstalled:?}");
        eprintln!("[live-linux] reinstalled matching helpers: {reinstalled:?}");

        // 5. Real AppView + live stand-in Claude launch firing REAL Linux
        //    `tempest-hook` (working -> blocked -> idle + session_id) AND REAL
        //    Linux `tempest mcp` (`show_markdown`, `launch_agent`, `list_worktrees`).
        let (scratch, view, cx) = app_on_repo(cx);
        let session_host = tempest_term::hosted::SessionHost::from_client(client.clone());
        let live_agent_id = format!("live-linux-claude-{}", uuid::Uuid::new_v4().simple());
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(session_host.clone());
                core.machines = client.machines().unwrap();
                core.host_folders.add(machine, remote_folder);
                core.host_helpers
                    .insert(machine.to_owned(), HostHelperUiState::Status(reinstalled.clone()));
                core.watch_session_host(cx);
            });
            app.select_worktree(&worktree, window, cx);
            let pane_id = app.core.read(cx).trees[&worktree].all_panes()[0].id.clone();
            let mut tab = tempest_core::pane::PaneTab::new(PaneTabKind::Claude, "Linux Claude");
            tab.terminal_id = Some(live_agent_id.clone());
            app.add_tab(&pane_id, tab, window, cx);
        });

        // Wait for hooks (session_id + idle turn >= 1), mirrored `show_markdown`
        // browser tab, AND `launch_agent` child tab adoption!
        let want_session = "11112222-3333-4444-5555-666677778888";
        eventually(cx, "real Linux tempest-hook reported session_id and turn >= 1", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .hosted
                    .get(&live_agent_id)
                    .is_some_and(|h| h.session.as_deref() == Some(want_session) && h.turn >= 1)
            })
        });
        // Verify session_id reached the saved tab in AppView.
        let saved_tab_session = view.read_with(cx, |app, cx| {
            app.core.read(cx).trees[&worktree]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.terminal_id.as_deref() == Some(live_agent_id.as_str()))
                .and_then(|t| t.session_id.clone())
        });
        assert_eq!(saved_tab_session.as_deref(), Some(want_session));
        eprintln!("[live-linux] hook status + turn + session_id verified on Mac tab");

        // Wait for `show_markdown` from REAL Linux `tempest mcp` to be fetched
        // via REAL Linux `tempest read-remote-page` and opened in a confined Mac pane.
        eventually(cx, "show_markdown page mirrored to Mac browser tab", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).trees[&worktree]
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .any(|tab| {
                        tab.kind == PaneTabKind::Browser
                            && tab
                                .browser_url
                                .as_deref()
                                .is_some_and(|u| u.contains("/mcp-pages/remote/linuxbox/"))
                    })
            })
        });
        let mirror_url = view.read_with(cx, |app, cx| {
            app.core.read(cx).trees[&worktree]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find_map(|tab| {
                    (tab.kind == PaneTabKind::Browser)
                        .then(|| tab.browser_url.clone())
                        .flatten()
                        .filter(|u| u.contains("/mcp-pages/remote/linuxbox/"))
                })
                .unwrap()
        });
        let mirror_path = tempest_core::url_utils::file_url_to_path(&mirror_url).unwrap();
        let mirror_html = std::fs::read_to_string(&mirror_path).unwrap();
        assert!(
            mirror_html.contains("Live Linux Page") && mirror_html.contains("Debian arm64"),
            "{mirror_html}"
        );
        let mirror_mode = std::fs::metadata(&mirror_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mirror_mode, 0o600, "mirrored page must be 0600, got {mirror_mode:o}");
        eprintln!(
            "[live-linux] show_markdown mirrored via real Linux tempest read-remote-page (0600): {}",
            mirror_path.display()
        );

        // Wait for `launch_agent` child ("Spawned Child") to be adopted in Mac AppView.
        eventually(cx, "launch_agent child adopted on Mac", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).trees[&worktree]
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .any(|tab| tab.label == "Spawned Child")
            })
        });
        eprintln!("[live-linux] launch_agent child adopted on Mac");

        // Verify MCP JSON-RPC responses recorded in the Linux container (`list_worktrees` refused).
        let mcp_json_out = client
            .exec_argv(
                Some(machine),
                &["/bin/cat", "/home/testuser/project/.mcp-results.json"],
                None,
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
        assert!(mcp_json_out.succeeded());
        let mcp_results: serde_json::Value = serde_json::from_str(&mcp_json_out.text()).unwrap();
        assert_ne!(mcp_results["show"]["result"]["isError"].as_bool(), Some(true), "{mcp_results}");
        assert_ne!(
            mcp_results["launch"]["result"]["isError"].as_bool(),
            Some(true),
            "{mcp_results}"
        );
        assert_eq!(
            mcp_results["worktrees"]["result"]["isError"].as_bool(),
            Some(true),
            "{mcp_results}"
        );
        let wt_err_text =
            mcp_results["worktrees"]["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            wt_err_text.contains("unsupported_on_host") || wt_err_text.contains("SSH host"),
            "{wt_err_text}"
        );
        eprintln!(
            "[live-linux] MCP results verified: show_markdown OK, launch_agent OK, list_worktrees refused"
        );

        // 6. Validated resume on Linux host: present session resumes, missing starts fresh.
        let resume_hit = host_fs::prepare_host_agent_launch(
            &client,
            &host_fs::HostAgentLaunchRequest {
                machine,
                remote_folder,
                remote_cwd: remote_folder,
                worktree_path: &worktree,
                folder_name: "project",
                terminal_id: "live-resume-hit",
                kind: "claude",
                resume: true,
                session_id: Some(want_session),
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &base_cfg,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(reinstalled.clone()),
            },
        )
        .unwrap();
        let hit_cmd = resume_hit.command.command.join(" ");
        assert!(
            hit_cmd.contains("--resume") && hit_cmd.contains(want_session),
            "expected --resume + session id, got: {hit_cmd}"
        );
        let resume_miss = host_fs::prepare_host_agent_launch(
            &client,
            &host_fs::HostAgentLaunchRequest {
                machine,
                remote_folder,
                remote_cwd: remote_folder,
                worktree_path: &worktree,
                folder_name: "project",
                terminal_id: "live-resume-miss",
                kind: "claude",
                resume: true,
                session_id: Some("99999999-9999-9999-9999-999999999999"),
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &base_cfg,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(reinstalled.clone()),
            },
        )
        .unwrap();
        let miss_cmd = resume_miss.command.command.join(" ");
        assert!(
            !miss_cmd.contains("--resume") && !miss_cmd.contains("'-c'"),
            "missing exact session must start fresh, got: {miss_cmd}"
        );
        eprintln!("[live-linux] validated resume hit & miss OK");

        // 7. Keychain forwarding OFF by default over real SSH (scratch Keychain service).
        let kc_service = format!("com.tempest.live-linux-test-{}", std::process::id());
        let keychain = MacKeychain::new(kc_service);
        struct KeychainCleanup<'a>(&'a MacKeychain);
        impl Drop for KeychainCleanup<'_> {
            fn drop(&mut self) {
                let _ = self.0.delete("LIVE_TEST_SECRET");
            }
        }
        let _kc_guard = KeychainCleanup(&keychain);
        keychain
            .set("LIVE_TEST_SECRET", "super-secret-live-linux-val")
            .expect("store scratch keychain item");
        let mut kc_cfg = base_cfg.clone();
        kc_cfg.codex_env_var_names = Some(vec!["LIVE_TEST_SECRET".to_owned()]);

        // Default OFF (`forward_keys: false`) must NOT transmit secret to Linux.
        let codex_off = host_fs::prepare_host_agent_launch(
            &client,
            &host_fs::HostAgentLaunchRequest {
                machine,
                remote_folder,
                remote_cwd: remote_folder,
                worktree_path: &worktree,
                folder_name: "project",
                terminal_id: "live-codex-off",
                kind: "codex",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &kc_cfg,
                forward_keys: false,
                secrets: Some(&keychain),
                known_helpers: Some(reinstalled.clone()),
            },
        )
        .unwrap();
        assert!(!codex_off.command.env.contains_key("LIVE_TEST_SECRET"));
        let _t_off = client
            .run(tempest_hc::RunParams {
                argv: codex_off.command.command,
                cwd: Some(remote_folder.into()),
                env: codex_off.command.env,
                labels: BTreeMap::from([
                    (tempest_hc::labels::OWNER.into(), "1".into()),
                    (tempest_hc::labels::TERMINAL.into(), "live-codex-off".into()),
                    (tempest_hc::labels::WORKTREE.into(), worktree.clone()),
                    (tempest_hc::labels::KIND.into(), "codex".into()),
                ]),
                cols: 100,
                rows: 30,
                on: Some(machine.into()),
            })
            .unwrap();

        // Explicit opt-in (`forward_keys: true`) DOES transmit secret in RunParams.env.
        let codex_on = host_fs::prepare_host_agent_launch(
            &client,
            &host_fs::HostAgentLaunchRequest {
                machine,
                remote_folder,
                remote_cwd: remote_folder,
                worktree_path: &worktree,
                folder_name: "project",
                terminal_id: "live-codex-on",
                kind: "codex",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &kc_cfg,
                forward_keys: true,
                secrets: Some(&keychain),
                known_helpers: Some(reinstalled),
            },
        )
        .unwrap();
        assert_eq!(
            codex_on.command.env.get("LIVE_TEST_SECRET").map(String::as_str),
            Some("super-secret-live-linux-val")
        );
        let _t_on = client
            .run(tempest_hc::RunParams {
                argv: codex_on.command.command,
                cwd: Some(remote_folder.into()),
                env: codex_on.command.env,
                labels: BTreeMap::from([
                    (tempest_hc::labels::OWNER.into(), "1".into()),
                    (tempest_hc::labels::TERMINAL.into(), "live-codex-on".into()),
                    (tempest_hc::labels::WORKTREE.into(), worktree.clone()),
                    (tempest_hc::labels::KIND.into(), "codex".into()),
                ]),
                cols: 100,
                rows: 30,
                on: Some(machine.into()),
            })
            .unwrap();

        let env_deadline = std::time::Instant::now() + Duration::from_secs(10);
        let codex_lines: Vec<serde_json::Value> = loop {
            if let Ok(out) = client.exec_argv(
                Some(machine),
                &["/bin/cat", "/home/testuser/project/.codex-env.log"],
                None,
                &BTreeMap::new(),
                None,
                Duration::from_secs(5),
            ) && out.succeeded()
            {
                let parsed: Vec<serde_json::Value> =
                    out.text().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
                if parsed.len() >= 2 {
                    break parsed;
                }
            }
            assert!(
                std::time::Instant::now() < env_deadline,
                "codex env log did not receive 2 runs"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(
            codex_lines.iter().any(|l| l["live_test_secret"].is_null()),
            "default-off run must not receive secret: {codex_lines:?}"
        );
        assert!(
            codex_lines.iter().any(|l| {
                l["live_test_secret"].as_str() == Some("super-secret-live-linux-val")
                    && l["given_env_names"].as_str() == Some("LIVE_TEST_SECRET")
            }),
            "opt-in run must receive secret in env: {codex_lines:?}"
        );
        drop(_kc_guard);
        assert_eq!(keychain.get("LIVE_TEST_SECRET").unwrap(), None);
        eprintln!("[live-linux] Keychain default-off & opt-in verified + scratch item deleted");

        // 8. Dropped SSH connection followed by reconnect: kill sshd inside container,
        //    observe disconnected state, restart sshd, reconnect, and verify the Linux
        //    agent terminal kept running and reappeared!
        assert!(
            std::process::Command::new("docker")
                .args(["exec", &container, "pkill", "-9", "sshd"])
                .status()
                .unwrap()
                .success()
        );
        let drop_deadline = std::time::Instant::now() + Duration::from_secs(20);
        while client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected()) {
            assert!(
                std::time::Instant::now() < drop_deadline,
                "linuxbox never dropped after killing sshd"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        eprintln!("[live-linux] SSH drop detected by herdr-core");

        assert!(
            std::process::Command::new("docker")
                .args(["exec", &container, "/usr/sbin/sshd"])
                .status()
                .unwrap()
                .success()
        );
        let _ = client.connect_machine(machine);
        let reconn_deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected()) {
            let _ = client.connect_machine(machine);
            assert!(std::time::Instant::now() < reconn_deadline, "linuxbox never reconnected");
            std::thread::sleep(Duration::from_millis(300));
        }
        let after_reconn =
            client.list(&BTreeMap::from([(tempest_hc::labels::OWNER.into(), "1".into())])).unwrap();
        assert!(
            after_reconn.iter().any(|t| {
                t.address.starts_with("linuxbox/")
                    && t.labels.get(tempest_hc::labels::TERMINAL).map(String::as_str)
                        == Some(live_agent_id.as_str())
                    && t.is_live()
            }),
            "Linux agent must survive SSH drop and reappear on reconnect: {after_reconn:?}"
        );
        eprintln!("[live-linux] SSH reconnect verified: Linux agent survived and reappeared!");
        let _ = scratch;
    }

    #[gpui_kit::test]
    fn a_host_folder_supports_language_server_and_external_formatters(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        use super::super::test_support::{app_on_repo, eventually};
        use crate::editor_view::EditorView;
        use crate::host_fs::test_support::ScratchHost;
        use tempest_core::config::{AppConfig, FormattingConfig};
        use tempest_lsp::remote::HcRemoteHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("lsp-fmt") else {
            eprintln!("skipped: hc is not installed");
            return;
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let Some(fake_bin) = crate::lsp::testing::fake_bin_dir(&scratch.config) else {
            eprintln!("skipped: python3 is not installed");
            return;
        };
        let Some(registry) = crate::lsp::testing::fake_registry(&scratch.config) else {
            return;
        };
        let remote_lsp = std::sync::Arc::new(
            HcRemoteHost::new(host.client.clone())
                .with_extra_path(fake_bin.to_string_lossy().into_owned()),
        );
        registry.set_remote_host(Some(remote_lsp));

        // Remote folder with `.txt` files (served by `fake-ls`) and `.ts` + Prettier + `.editorconfig`.
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_root = remote_dir.path().canonicalize().unwrap();
        std::fs::write(remote_root.join("first.txt"), "alpha - beta\nsecond line\n").unwrap();
        std::fs::write(remote_root.join("second.txt"), "more\nsee beta\n").unwrap();
        std::fs::write(remote_root.join("third.txt"), "disk beta\n").unwrap();
        std::fs::write(
            remote_root.join(".editorconfig"),
            "root = true\n[*]\ntrim_trailing_whitespace = true\ninsert_final_newline = true\n",
        )
        .unwrap();
        std::fs::write(remote_root.join(".prettierrc"), "{}\n").unwrap();
        std::fs::create_dir_all(remote_root.join("node_modules/.bin")).unwrap();
        let fake_prettier = remote_root.join("node_modules/.bin/prettier");
        std::fs::write(
            &fake_prettier,
            "#!/bin/sh\n\
             cat | sed 's/const  x = 1;/const x = 1;/g'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_prettier, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(remote_root.join("app.ts"), "const  x = 1;   ").unwrap();

        let remote_str = remote_root.to_string_lossy().into_owned();
        let machines = host.client.machines().unwrap();
        let worktree = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.lsp = Some(registry.clone());
                core.host_folders.add(&host.machine, &remote_str).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            worktree
        });

        let front_editor = |view: &gpui_kit::Entity<AppView>,
                            cx: &mut gpui_kit::VisualTestContext|
         -> Option<gpui_kit::Entity<EditorView>> {
            view.read_with(cx, |app, cx| {
                let tab = app.current_pane(cx)?.selected_tab()?;
                app.core.read(cx).editors.get(&tab.id).cloned()
            })
        };

        let open_remote = |view: &gpui_kit::Entity<AppView>,
                           host_file: &str,
                           wait_lsp: bool,
                           cx: &mut gpui_kit::VisualTestContext|
         -> gpui_kit::Entity<EditorView> {
            view.update_in(cx, |app, window, cx| app.open_file(host_file, None, None, window, cx));
            eventually(cx, "remote editor loads", |cx| {
                front_editor(view, cx).is_some_and(|ed| {
                    ed.read_with(cx, |ed, cx| {
                        ed.path().to_string_lossy() == host_file
                            && ed.text_for_test(cx).is_some()
                            && (!wait_lsp || ed.server_ready())
                    })
                })
            });
            front_editor(view, cx).unwrap()
        };

        // 1. Open two remote `.txt` files; remote `fake-ls` comes up with host file:// URIs.
        let first_host = format!("{worktree}/first.txt");
        let second_host = format!("{worktree}/second.txt");
        let behind = open_remote(&view, &second_host, true, cx);
        let editor = open_remote(&view, &first_host, true, cx);

        // Find References (Shift+F12) lists both remote files and jumps across tabs.
        editor.update(cx, |ed, cx| ed.set_cursor(9, cx));
        cx.simulate_keystrokes("shift-f12");
        eventually(cx, "remote references are listed", |cx| {
            !editor.read_with(cx, |ed, cx| ed.picker_labels(cx)).is_empty()
        });
        assert_eq!(
            editor.read_with(cx, |ed, cx| ed.picker_labels(cx)),
            ["first.txt:1", "second.txt:2"]
        );
        cx.simulate_keystrokes("down enter");
        eventually(cx, "second remote file comes forward", |cx| {
            front_editor(&view, cx).as_ref() == Some(&behind)
        });
        assert_eq!(behind.read_with(cx, |ed, cx| ed.cursor_line(cx)), Some(1));

        // Rename (F2) updates BOTH open remote editors AND unopened remote `third.txt` on disk!
        let editor = open_remote(&view, &first_host, true, cx);
        editor.update(cx, |ed, cx| ed.set_cursor(9, cx));
        cx.simulate_keystrokes("f2");
        eventually(cx, "rename box opens on host file", |cx| {
            editor.read_with(cx, |ed, _| ed.asking_new_name())
        });
        cx.simulate_input("gamma");
        cx.simulate_keystrokes("enter");
        eventually(cx, "remote rename completes", |cx| {
            editor.read_with(cx, |ed, _| ed.messages()) != (None, None)
        });
        assert_eq!(
            editor.read_with(cx, |ed, _| ed.messages()),
            (
                Some(
                    "Renamed beta to gamma: 3 places in 3 files, 1 of them changed on disk."
                        .to_owned()
                ),
                None
            )
        );
        assert_eq!(editor.read_with(cx, |ed, cx| ed.text(cx)), "alpha - gamma\nsecond line\n");
        assert_eq!(behind.read_with(cx, |ed, cx| ed.text(cx)), "more\nsee gamma\n");
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));
        assert!(behind.read_with(cx, |ed, _| ed.is_dirty()));
        assert_eq!(
            std::fs::read_to_string(remote_root.join("third.txt")).unwrap(),
            "disk gamma\n",
            "unopened remote file updated on host"
        );

        // Remote LSP Format Selection (Cmd+Alt+Shift+F) and Format Document (Alt+Shift+F).
        editor.update(cx, |ed, cx| ed.set_selected_range_for_test(14..20, cx));
        cx.simulate_keystrokes("cmd-alt-shift-f");
        eventually(cx, "remote selection formatted via LSP", |cx| {
            editor.read_with(cx, |ed, cx| ed.text(cx)) == "alpha - gamma\nSECOND line\n"
        });
        cx.simulate_keystrokes("alt-shift-f");
        eventually(cx, "remote document formatted via LSP", |cx| {
            editor.read_with(cx, |ed, cx| ed.text(cx)) == "ALPHA - GAMMA\nSECOND line\n"
        });

        // 2. External formatter (Prettier) + `.editorconfig` on the SSH host.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config = AppConfig {
                    formatting: Some(FormattingConfig {
                        format_on_save: Some(true),
                        timeout_ms: Some(10_000.0),
                        ..Default::default()
                    }),
                    ..core.config.clone()
                };
            });
        });
        let ts_host = format!("{worktree}/app.ts");
        let ts_editor = open_remote(&view, &ts_host, false, cx);
        // Format Document runs remote `node_modules/.bin/prettier`.
        cx.simulate_keystrokes("alt-shift-f");
        eventually(cx, "remote prettier formats app.ts", |cx| {
            ts_editor.read_with(cx, |ed, cx| ed.text(cx)) == "const x = 1;   "
        });
        // Save runs remote `.editorconfig` whitespace tidying + remote Prettier and writes to host.
        ts_editor.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("const  x = 1;   ", window, cx);
            ed.save(window, cx).detach();
        });
        eventually(cx, "remote app.ts saved formatted with editorconfig", |cx| {
            !ts_editor.read_with(cx, |ed, _| ed.is_dirty())
                && std::fs::read_to_string(remote_root.join("app.ts")).unwrap() == "const x = 1;\n"
        });

        registry.stop_all_and_wait();
    }

    #[gpui_kit::test]
    fn ssh_host_and_cloud_worktrees_share_local_context_menu_behavior(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::dialogs::{DialogState, HostArchiveProbe};
        use super::super::test_support::{app_on_repo, eventually, git};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_core::cloud_worktrees::CloudWorktree;
        use tempest_core::hosts::HostRepo;

        let Some(host) = ScratchHost::start_with_isolated_home("menu-parity") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home =
            host.far_home.as_ref().unwrap().path().canonicalize().unwrap().display().to_string();

        let (scratch, view, cx) = app_on_repo(cx);
        let repo_path = scratch.worktree.clone();
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());

        let clone = format!("{far_home}/app");
        git(&scratch.repo, &["clone", "-q", ".", &clone]);
        let wt_dir = format!("{far_home}/wt-remote");
        git(std::path::Path::new(&clone), &["worktree", "add", "-q", "-b", "feat/remote", &wt_dir]);
        let plain_dir = format!("{far_home}/plain");
        std::fs::create_dir_all(&plain_dir).unwrap();

        let wt_ssh = format!("ssh://box{wt_dir}");
        let main_ssh = format!("ssh://box{clone}");
        let plain_ssh = format!("ssh://box{plain_dir}");
        let cloud_session = CloudWorktree {
            session_id: "session_menu_parity_1".into(),
            repo_path: repo_path.clone(),
            name: "Cloud task".into(),
            title: None,
            branch: Some("feat/cloud".into()),
            created_at_ms: None,
            unseen: false,
        };
        let cloud_path = cloud_session.worktree_path();

        let machines = host.client.machines().unwrap();
        let machine = machines.iter().find(|m| m.name == "box").unwrap().clone();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.machines_answered(cx);
                core.host_folders.bind_machine("box", &machine.target, &machine.id);
                core.host_folders.add_repo(HostRepo {
                    machine: "box".into(),
                    path: clone.clone(),
                    name: "app".into(),
                    local_repo: Some(repo_path.clone()),
                    origin: None,
                    managed: false,
                });
                core.host_folders.folders.push(HostFolder {
                    machine: "box".into(),
                    path: clone.clone(),
                    name: "app".into(),
                    title: None,
                    repo: Some(clone.clone()),
                    branch: Some("main".into()),
                });
                core.host_folders.folders.push(HostFolder {
                    machine: "box".into(),
                    path: wt_dir.clone(),
                    name: "wt-remote".into(),
                    title: None,
                    repo: Some(clone.clone()),
                    branch: Some("feat/remote".into()),
                });
                core.host_folders.add("box", &plain_dir);
                core.cloud_worktrees.sessions.push(cloud_session);
                cx.notify();
            });
        });
        cx.run_until_parked();

        // Helper to right-click any element by debug selector.
        let right_click = |selector: &'static str, cx: &mut gpui_kit::VisualTestContext| {
            let place = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("row {selector} should be drawn"))
                .center();
            cx.simulate_mouse_down(
                place,
                gpui_kit::MouseButton::Right,
                gpui_kit::Modifiers::default(),
            );
            cx.simulate_mouse_up(
                place,
                gpui_kit::MouseButton::Right,
                gpui_kit::Modifiers::default(),
            );
            cx.run_until_parked();
        };

        let wt_selector: &'static str = format!("host-folder-{wt_ssh}").leak();
        let main_selector: &'static str = format!("host-folder-{main_ssh}").leak();
        let plain_selector: &'static str = format!("host-folder-{plain_ssh}").leak();

        // 1. Copy Branch Name on SSH host worktree.
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("before".into()));
        right_click(wt_selector, cx);
        view.read_with(cx, |app, _| assert!(app.host_menu.is_some()));
        assert!(cx.debug_bounds("host-menu-archive").is_some());
        assert!(cx.debug_bounds("host-menu-remove-repo").is_none());
        let copy = cx.debug_bounds("host-menu-copy-branch").expect("copy branch offered").center();
        cx.simulate_click(copy, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("feat/remote")
        );

        // 2. Mute / Unmute Notifications on SSH host worktree.
        right_click(wt_selector, cx);
        let mute = cx.debug_bounds("host-menu-mute").expect("mute offered").center();
        cx.simulate_click(mute, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).is_worktree_muted(&wt_ssh)));
        right_click(wt_selector, cx);
        let unmute = cx.debug_bounds("host-menu-mute").expect("unmute offered").center();
        cx.simulate_click(unmute, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).is_worktree_muted(&wt_ssh)));

        // 3. Rename (custom sidebar title) on SSH host worktree, persisted to hosts.json.
        right_click(wt_selector, cx);
        let rename = cx.debug_bounds("host-menu-title").expect("rename offered").center();
        cx.simulate_click(rename, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::Title { title, .. }, .. }) = &app.dialog else {
                panic!("title dialog should be open");
            };
            title.update(cx, |input, cx| input.set_value("  Remote billing ", window, cx));
            app.submit_dialog(window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.dialog.is_none());
            let core = app.core.read(cx);
            assert_eq!(core.host_folders.find(&wt_ssh).unwrap().label(), "Remote billing");
            assert_eq!(core.worktree_display_name(&wt_ssh).as_deref(), Some("Remote billing"));
        });
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        eventually(cx, "host title saved to hosts.json", |_| {
            tempest_core::hosts::HostFolders::load(&paths)
                .find(&wt_ssh)
                .is_some_and(|f| f.label() == "Remote billing")
        });

        // 4. Hide in Sidebar / Show in Sidebar on SSH host worktree under its local repo.
        right_click(wt_selector, cx);
        let hide = cx.debug_bounds("host-menu-hide").expect("hide offered").center();
        cx.simulate_click(hide, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.is_worktree_hidden(&wt_ssh, cx));
            let choices = app.collect_listed_worktrees(cx);
            let host_choice = choices.iter().find(|c| c.path == wt_ssh).unwrap();
            assert!(host_choice.hidden);
            assert_eq!(host_choice.label, "Remote billing");
        });
        assert!(cx.debug_bounds(wt_selector).is_none(), "hidden host worktree leaves main list");

        // Expand Hidden drawer under the local repo and bring it back via Show in Sidebar.
        view.update(cx, |app, cx| {
            app.hidden_shown.insert(repo_id.clone());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds(wt_selector).is_some(), "visible inside expanded Hidden section");
        right_click(wt_selector, cx);
        let show = cx.debug_bounds("host-menu-hide").expect("show offered").center();
        cx.simulate_click(show, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| assert!(!app.is_worktree_hidden(&wt_ssh, cx)));

        // 5. Main checkout offers Remove Repository from Sidebar, not Archive.
        right_click(main_selector, cx);
        assert!(cx.debug_bounds("host-menu-remove-repo").is_some());
        assert!(cx.debug_bounds("host-menu-archive").is_none());

        // 6. Plain host folder offers Remove from Sidebar and Hide in Sidebar.
        right_click(plain_selector, cx);
        assert!(cx.debug_bounds("host-menu-remove").is_some());
        assert!(cx.debug_bounds("host-menu-archive").is_none());
        let hide_plain = cx.debug_bounds("host-menu-hide").expect("hide plain offered").center();
        cx.simulate_click(hide_plain, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| assert!(app.is_worktree_hidden(&plain_ssh, cx)));
        assert!(cx.debug_bounds(plain_selector).is_none());

        // 7. Cloud worktree also supports Copy Branch Name and Hide in Sidebar.
        right_click("cloud-worktree-session_menu_parity_1", cx);
        let copy_cloud =
            cx.debug_bounds("cloud-menu-copy-branch").expect("cloud copy branch").center();
        cx.simulate_click(copy_cloud, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("feat/cloud")
        );
        right_click("cloud-worktree-session_menu_parity_1", cx);
        let hide_cloud = cx.debug_bounds("cloud-menu-hide").expect("cloud hide").center();
        cx.simulate_click(hide_cloud, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| assert!(app.is_worktree_hidden(&cloud_path, cx)));

        // 8a. Archiving refuses while an editor in the SSH worktree has unsaved changes.
        let tracked = std::path::Path::new(&wt_dir).join("tracked.txt");
        std::fs::write(&tracked, "hello\n").unwrap();
        git(std::path::Path::new(&wt_dir), &["add", "tracked.txt"]);
        git(
            std::path::Path::new(&wt_dir),
            &[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "add tracked",
            ],
        );
        let remote_file = format!("{wt_ssh}/tracked.txt");
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&wt_ssh, window, cx);
            app.open_file(&remote_file, None, None, window, cx);
        });
        let remote_editor = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let tab = app.current_pane(cx)?.selected_tab()?;
                app.core.read(cx).editors.get(&tab.id).cloned()
            })
        };
        eventually(cx, "remote tracked file loads in editor", |cx| {
            remote_editor(cx)
                .is_some_and(|ed| ed.read_with(cx, |ed, cx| ed.text_for_test(cx).is_some()))
        });
        let ed = remote_editor(cx).unwrap();
        ed.update_in(cx, |ed, window, cx| ed.set_text_for_test("unsaved edit\n", window, cx));
        cx.run_until_parked();
        right_click(wt_selector, cx);
        let archive = cx.debug_bounds("host-menu-archive").expect("archive offered").center();
        cx.simulate_click(archive, gpui_kit::Modifiers::default());
        eventually(cx, "host archive dialog finishes probing with unsaved editor", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    app.dialog.as_ref().map(|s| &s.dialog),
                    Some(Dialog::ArchiveHost { probe: HostArchiveProbe::Ready { .. }, .. })
                )
            })
        });
        assert!(cx.debug_bounds("archive-unsaved-editors").is_some());
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or_default();
            assert!(err.contains("unsaved editor changes"), "{err}");
            assert!(app.core.read(cx).host_folders.find(&wt_ssh).is_some());
        });
        assert_eq!(ed.read_with(cx, |ed, cx| ed.text(cx)), "unsaved edit\n");
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
        ed.update_in(cx, |ed, window, cx| {
            ed.set_text_for_test("hello\n", window, cx);
            ed.save(window, cx).detach();
        });
        eventually(cx, "remote editor saved clean", |cx| !ed.read_with(cx, |ed, _| ed.is_dirty()));

        // 8b. A failed archive of a hidden SSH worktree keeps it hidden.
        view.update(cx, |app, cx| {
            app.set_worktree_hidden(&wt_ssh, true, cx);
            app.hidden_shown.insert(repo_id.clone());
            cx.notify();
        });
        cx.run_until_parked();
        right_click(wt_selector, cx);
        let archive = cx.debug_bounds("host-menu-archive").expect("archive offered").center();
        cx.simulate_click(archive, gpui_kit::Modifiers::default());
        eventually(cx, "host archive dialog ready for hidden worktree", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    app.dialog.as_ref().map(|s| &s.dialog),
                    Some(Dialog::ArchiveHost { probe: HostArchiveProbe::Ready { .. }, .. })
                )
            })
        });
        // Introduce an uncommitted change after the probe so git refuses unforced removal.
        std::fs::write(&tracked, "modified after probe\n").unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "failed archive restores hidden host worktree", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && app.notice.clone_text().is_some_and(|t| t.contains("could not be deleted"))
                    && app.core.read(cx).host_folders.find(&wt_ssh).is_some()
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(
                app.is_worktree_hidden(&wt_ssh, cx),
                "failed archive must keep worktree hidden"
            );
        });
        std::fs::write(&tracked, "hello\n").unwrap();
        view.update(cx, |app, cx| app.set_worktree_hidden(&wt_ssh, false, cx));
        cx.run_until_parked();

        // 8c. Archive… on SSH host worktree opens the GPUI Archive modal and removes worktree + branch.
        right_click(wt_selector, cx);
        let archive = cx.debug_bounds("host-menu-archive").expect("archive offered").center();
        cx.simulate_click(archive, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.host_menu.is_none());
            assert!(matches!(
                app.dialog.as_ref().map(|s| &s.dialog),
                Some(Dialog::ArchiveHost { .. })
            ));
        });
        eventually(cx, "host archive dialog finishes probing", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    app.dialog.as_ref().map(|s| &s.dialog),
                    Some(Dialog::ArchiveHost {
                        probe: HostArchiveProbe::Ready { branch: Some(_), .. },
                        delete_branch: true,
                        ..
                    })
                )
            })
        });
        assert!(cx.debug_bounds("archive-delete-branch").is_some());
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "host worktree and branch are archived", |cx| {
            !std::path::Path::new(&wt_dir).exists()
                && view.read_with(cx, |app, cx| {
                    app.dialog.is_none() && app.core.read(cx).host_folders.find(&wt_ssh).is_none()
                })
        });
        let branches = std::process::Command::new("git")
            .args(["branch", "--list", "feat/remote"])
            .current_dir(&clone)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&branches.stdout).trim().is_empty());
    }

    #[gpui_kit::test]
    fn host_shell_tab_finds_tempest_only_when_matching_helpers_are_installed(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        use super::super::test_support::{app_on_repo, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_core::host_helpers::HostTarget;
        use tempest_hc::{RunParams, labels};
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("shell-path") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let far_home_str = far_home.to_string_lossy().into_owned();
        let project = far_home.join("app");
        std::fs::create_dir_all(&project).unwrap();
        let project_str = project.to_string_lossy().into_owned();

        // Simulate shell start-up files that overwrite PATH completely.
        for rc in
            [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".bash_profile", ".bashrc", ".profile"]
        {
            std::fs::write(far_home.join(rc), "export PATH=/usr/bin:/bin\n").unwrap();
        }

        // Install matching stub helpers in `~/.local/share/tempest/bin`.
        let version = env!("CARGO_PKG_VERSION");
        let bin_dir = far_home.join(".local/share/tempest/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let stub_tempest = bin_dir.join("tempest");
        let stub_hook = bin_dir.join("tempest-hook");
        std::fs::write(&stub_tempest, format!("#!/bin/sh\necho 'tempest {version} (test)'\n"))
            .unwrap();
        std::fs::write(&stub_hook, format!("#!/bin/sh\necho 'tempest-hook {version}'\n")).unwrap();
        std::fs::set_permissions(&stub_tempest, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&stub_hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();

        // 1. Opening a host folder before helpers are probed probes them first
        //    and then launches the shell with `~/.local/share/tempest/bin` on PATH.
        let (worktree, first_id) = view.update_in(cx, |app, window, cx| {
            let worktree = app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                core.host_folders.add(&host.machine, &project_str).unwrap()
            });
            app.select_worktree(&worktree, window, cx);
            let id = app
                .current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .and_then(|tab| tab.terminal_id.clone())
                .expect("default shell tab has a terminal id");
            (worktree, id)
        });

        eventually(cx, "host helpers probed as Ready and shell terminal opened", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                matches!(
                    core.host_helpers.get(&host.machine),
                    Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
                ) && core.terminals.contains_key(&(worktree.clone(), first_id.clone()))
            })
        });

        let find_terminal = |term_id: &str| {
            let filter = BTreeMap::from([(labels::TERMINAL.to_owned(), term_id.to_owned())]);
            host.client.list(&filter).ok().and_then(|mut list| list.pop())
        };
        eventually(cx, "first host shell terminal is live in herdr-core", |_| {
            find_terminal(&first_id).is_some_and(|t| t.is_live())
        });
        let first_term = find_terminal(&first_id).unwrap();
        assert_eq!(first_term.argv.first().map(String::as_str), Some("/bin/sh"));

        // Running `tempest --version` by bare name inside the shell finds the helper,
        // and the delayed shell took keyboard focus once ready.
        view.update_in(cx, |app, window, cx| {
            let tv = app.core.read(cx).terminals[&(worktree.clone(), first_id.clone())].clone();
            assert!(
                tv.read(cx).focus_handle().is_focused(window),
                "delayed host shell tab should take keyboard focus once ready"
            );
            tv.read(cx).terminal().write(b"tempest --version\r");
        });
        let expected_banner = format!("tempest {version} (test)");
        eventually(cx, "host shell finds tempest by name", |_| {
            host.client
                .read(&first_term.address, 200)
                .is_ok_and(|screen| screen.contains(&expected_banner))
        });

        // What the machine starts when asked for no program: herdr-core reports
        // the shell it chose, not an empty `argv`.
        let plain_shell = host
            .client
            .run(RunParams { on: Some(host.machine.clone()), ..Default::default() })
            .unwrap()
            .argv;
        assert_ne!(first_term.argv, plain_shell);

        // 2. When helpers have a VersionMismatch, a new shell tab launches the
        //    machine's plain shell without prepending helpers.
        let target = HostTarget::local().unwrap_or(HostTarget::DarwinAarch64);
        let mismatch_id = view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_helpers.insert(
                    host.machine.clone(),
                    HostHelperUiState::Status(HostHelpersStatus::VersionMismatch {
                        target,
                        home: far_home_str.clone(),
                        installed_tempest: Some("0.1.0".to_owned()),
                        installed_hook: Some("0.1.0".to_owned()),
                        expected: version.to_owned(),
                    }),
                );
            });
            app.run_command("new-shell", window, cx);
            app.current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .and_then(|tab| tab.terminal_id.clone())
                .unwrap()
        });
        eventually(cx, "mismatch shell terminal is live", |_| {
            find_terminal(&mismatch_id).is_some_and(|t| t.is_live())
        });
        assert_eq!(find_terminal(&mismatch_id).unwrap().argv, plain_shell);

        // 3. When helpers are Missing, a new shell tab also launches the plain shell.
        let missing_id = view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_helpers.insert(
                    host.machine.clone(),
                    HostHelperUiState::Status(HostHelpersStatus::Missing {
                        target,
                        home: far_home_str.clone(),
                    }),
                );
            });
            app.run_command("new-shell", window, cx);
            app.current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .and_then(|tab| tab.terminal_id.clone())
                .unwrap()
        });
        eventually(cx, "missing shell terminal is live", |_| {
            find_terminal(&missing_id).is_some_and(|t| t.is_live())
        });
        assert_eq!(find_terminal(&missing_id).unwrap().argv, plain_shell);

        // 4. A transient helper probe Error is retried once when opening a new
        //    shell tab, recovering Ready status and putting helpers on PATH.
        let retry_id = view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_helpers
                    .insert(host.machine.clone(), HostHelperUiState::Error("timed out".to_owned()));
            });
            app.run_command("new-shell", window, cx);
            app.current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .and_then(|tab| tab.terminal_id.clone())
                .unwrap()
        });
        eventually(cx, "retry shell recovers Ready helpers and opens", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                matches!(
                    core.host_helpers.get(&host.machine),
                    Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
                ) && core.terminals.contains_key(&(worktree.clone(), retry_id.clone()))
            })
        });
        eventually(cx, "retried shell terminal is live", |_| {
            find_terminal(&retry_id).is_some_and(|t| t.is_live())
        });
        let retry_term = find_terminal(&retry_id).unwrap();
        assert_eq!(retry_term.argv.first().map(String::as_str), Some("/bin/sh"));

        // 5. Reattaching to an already-live shell does not block while helpers
        //    are Installing.
        view.update_in(cx, |app, _window, cx| {
            let first_tab = app.core.read(cx).trees[&worktree]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.terminal_id.as_deref() == Some(first_id.as_str()))
                .cloned()
                .unwrap();
            app.core.update(cx, |core, cx| {
                core.terminals.remove(&(worktree.clone(), first_id.clone()));
                core.hosted.insert(
                    first_id.clone(),
                    super::super::agents::Hosted {
                        address: first_term.address.clone(),
                        worktree: worktree.clone(),
                        kind: "shell".to_owned(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: first_term.created_ms,
                        notify_on_complete: true,
                    },
                );
                core.host_helpers.insert(host.machine.clone(), HostHelperUiState::Installing);
                assert!(
                    core.terminal_for(&first_tab, &worktree, cx).is_some(),
                    "live shell should reattach immediately while helpers are Installing"
                );
            });
        });

        // 6. Disconnected waiting message redacts both line-start secrets in `why`
        //    and token-shaped machine aliases.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                if let Some(m) = core.machines.iter_mut().find(|m| m.name == host.machine) {
                    m.state = "unreachable".to_owned();
                    m.why = Some("password: orchard47".to_owned());
                }
                let tab = tempest_core::pane::PaneTab::new(PaneTabKind::Shell, "Shell");
                let msg = core.host_waiting_message(&worktree, &tab).unwrap();
                assert!(!msg.contains("orchard47"), "{msg}");

                let token_alias = "ghp_0123456789abcdef0123456789abcdef0123";
                core.machines.push(Machine {
                    name: token_alias.to_owned(),
                    state: "connecting".to_owned(),
                    ..Default::default()
                });
                let token_wt = hosts::host_path(token_alias, "/srv/app").unwrap();
                let tok_msg = core.host_waiting_message(&token_wt, &tab).unwrap();
                assert!(!tok_msg.contains(token_alias), "{tok_msg}");
            });
        });
    }
}
