//! Process-wide SSH host port-forward supervisor (`AppCore`), remote-host
//! `herdr-core` browser RPC bridge, and Settings → SSH Hosts / Host Toolbar UI.
//!
//! All network probes and `ssh -N -L` child process management run strictly off
//! the main thread (`cx.background_executor()`). Tempest itself never opens a
//! listening TCP socket.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::channel::oneshot;
use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, SharedString, WeakEntity, Window, div, px};
use serde_json::{Value, json};
use tempest_core::browser::protocol::{
    BrowserError, BrowserRequest, MAX_RPC_LINE_BYTES, PortForwardSummary, REMOTE_RPC_CHUNK_BYTES,
    RpcRequest, RpcResponse, remote_rpc_chunk_doc, remote_rpc_request_doc, remote_rpc_response_doc,
};
use tempest_core::hosts;
use tempest_core::port_forward::ssh::{SshForwardConfig, SshTunnel};
use tempest_core::port_forward::{
    ForwardError, ForwardInitiator, ForwardState, MAX_FORWARDS_PER_WORKTREE,
    MAX_RECONNECT_ATTEMPTS, MAX_TOTAL_FORWARDS, PortForward, choose_local_port,
    is_local_port_unoccupied,
};
use tempest_core::types::PaneTabKind;

use super::core::AppCore;
use super::dialogs::Dialog;
use super::{AppView, browser};
use crate::browser_server::{IncomingBrowserRpc, RemoteBrowserCaller};
use crate::browser_view::ForwardBadge;
use crate::theme;

const SSH_STARTUP_TIMEOUT: Duration = Duration::from_secs(12);
const SUPERVISOR_TICK: Duration = Duration::from_secs(1);
const MAX_PORT_BIND_ATTEMPTS: usize = 5;
const MAX_SEEN_RPC_IDS_PER_TERMINAL: usize = 128;

/// Live handle to one active TCP port forward.
pub(crate) trait PortForwardHandle: Send + 'static {
    fn local_port(&self) -> u16;
    fn ipv6_bound(&self) -> bool;
    fn try_poll_exit(&mut self, host: &str, remote_port: u16) -> Option<ForwardError>;
    fn poll_runtime_error(&mut self, host: &str, remote_port: u16) -> Option<ForwardError>;
    fn stop(&mut self);
}

/// Backend that checks local port availability and spawns forward handles.
/// Production uses [`SshPortForwardBackend`]; tests inject a fast fake backend.
pub(crate) trait PortForwardBackend: Send + Sync + 'static {
    /// Whether this backend can forward ports for a `via` (non-SSH) machine.
    fn supports_via(&self) -> bool {
        false
    }

    fn is_local_port_free(&self, port: u16) -> bool;

    fn start_forward(
        &self,
        host: &str,
        target: &str,
        local_port: u16,
        remote_port: u16,
    ) -> Result<Box<dyn PortForwardHandle>, ForwardError>;
}

struct SshHandle(SshTunnel);

impl PortForwardHandle for SshHandle {
    fn local_port(&self) -> u16 {
        self.0.local_port
    }

    fn ipv6_bound(&self) -> bool {
        self.0.ipv6_bound
    }

    fn try_poll_exit(&mut self, host: &str, remote_port: u16) -> Option<ForwardError> {
        self.0.try_poll_exit(host, remote_port)
    }

    fn poll_runtime_error(&mut self, host: &str, remote_port: u16) -> Option<ForwardError> {
        self.0.poll_runtime_error(host, remote_port)
    }

    fn stop(&mut self) {
        self.0.stop();
    }
}

/// Production backend using the user's own `ssh -N -L`.
pub(crate) struct SshPortForwardBackend;

impl PortForwardBackend for SshPortForwardBackend {
    fn is_local_port_free(&self, port: u16) -> bool {
        is_local_port_unoccupied(port)
    }

    fn start_forward(
        &self,
        host: &str,
        target: &str,
        local_port: u16,
        remote_port: u16,
    ) -> Result<Box<dyn PortForwardHandle>, ForwardError> {
        let cfg = SshForwardConfig::new(target, local_port, remote_port);
        let tunnel = SshTunnel::start_with_fallback(host, &cfg, SSH_STARTUP_TIMEOUT)?;
        Ok(Box::new(SshHandle(tunnel)))
    }
}

pub(super) fn port_forward_summary(fwd: &PortForward) -> PortForwardSummary {
    PortForwardSummary {
        host: fwd.machine.clone(),
        worktree_path: fwd.worktree.clone(),
        remote_port: fwd.remote_port,
        local_port: fwd.local_port,
        local_url: fwd.local_url(),
        remapped: fwd.is_remapped(),
        state: fwd.state.as_str().to_owned(),
        error: fwd.state.error_message().or_else(|| fwd.runtime_warning.clone()),
        tab_count: fwd.tabs.len(),
    }
}

pub(super) fn forward_badge_of(fwd: &PortForward) -> ForwardBadge {
    ForwardBadge {
        forward_id: fwd.id.clone(),
        host: fwd.machine.clone(),
        remote_port: fwd.remote_port,
        local_port: fwd.local_port,
        state: fwd.state.clone(),
        warning: fwd.runtime_warning.clone(),
    }
}

fn spawn_stop_handles(handles: Vec<Box<dyn PortForwardHandle>>, cx: &mut Context<AppCore>) {
    if handles.is_empty() {
        return;
    }
    cx.background_executor()
        .spawn(async move {
            for mut handle in handles {
                handle.stop();
            }
        })
        .detach();
}

/// Start one forward on a background thread, retrying with new free local ports
/// if `ssh` encounters `LocalPortTaken` at bind time.
fn start_with_port_retry(
    backend: &dyn PortForwardBackend,
    host: &str,
    target: &str,
    remote_port: u16,
    initial_claimed: &BTreeSet<u16>,
    preferred_local: Option<u16>,
) -> Result<Box<dyn PortForwardHandle>, ForwardError> {
    let mut tried = initial_claimed.clone();
    let mut last_err = ForwardError::LocalPortTaken {
        local_port: preferred_local.unwrap_or(remote_port),
        detail: "no free local port available".to_owned(),
    };
    for attempt in 0..MAX_PORT_BIND_ATTEMPTS {
        let local_port = if attempt == 0
            && let Some(pref) = preferred_local
            && pref >= tempest_core::port_forward::MIN_UNPRIVILEGED_PORT
            && !tried.contains(&pref)
            && backend.is_local_port_free(pref)
        {
            pref
        } else {
            let Some(picked) =
                choose_local_port(remote_port, &tried, |p| backend.is_local_port_free(p))
            else {
                return Err(last_err);
            };
            picked
        };
        match backend.start_forward(host, target, local_port, remote_port) {
            Ok(handle) => return Ok(handle),
            Err(err @ ForwardError::LocalPortTaken { .. }) => {
                tried.insert(local_port);
                last_err = err;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err)
}

impl AppCore {
    /// Start or reuse a port forward for `(worktree, remote_port)`.
    /// Returns a oneshot resolving to `Ok((PortForward, reused))` or `Err(ForwardError)`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ensure_port_forward(
        &mut self,
        worktree: &str,
        remote_port: u16,
        initiator: ForwardInitiator,
        manual: bool,
        tab_id: Option<&str>,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Result<(PortForward, bool), ForwardError>> {
        let (tx, rx) = oneshot::channel();
        let Some((machine, _)) = hosts::parse_host_path(worktree) else {
            let _ = tx.send(Err(ForwardError::Other {
                detail: "Port forwarding is only available for SSH host worktrees.".to_owned(),
            }));
            return rx;
        };
        let machine = machine.to_owned();
        let Some(machine_info) = self.machines.iter().find(|m| m.name == machine).cloned() else {
            let _ = tx.send(Err(ForwardError::HostUnreachable {
                host: machine,
                detail: "Host is not registered in herdr-core.".to_owned(),
            }));
            return rx;
        };
        if !machine_info.is_connected() {
            let detail = machine_info
                .why
                .clone()
                .unwrap_or_else(|| format!("host state is {}", machine_info.state));
            let err = if machine_info.state == "needs_login" {
                ForwardError::AuthRequired { host: machine, detail }
            } else {
                ForwardError::HostUnreachable { host: machine, detail }
            };
            let _ = tx.send(Err(err));
            return rx;
        }
        if machine_info.via && !self.port_forward_backend.supports_via() {
            let _ = tx.send(Err(ForwardError::UnsupportedTransport {
                host: machine,
                detail: "This host is reached via a custom command (--via) rather than ssh, so ssh -L port forwarding is unavailable.".to_owned(),
            }));
            return rx;
        }

        // Reuse an existing non-broken forward for (worktree, remote_port).
        if let Some(existing) = self
            .port_forwards
            .find(worktree, remote_port)
            .filter(|f| !matches!(f.state, ForwardState::Broken { .. }))
            .cloned()
        {
            let id = existing.id.clone();
            if let Some(tid) = tab_id {
                self.port_forwards.attach_tab(&id, tid, Instant::now());
            }
            if manual {
                let _ = self.port_forwards.reserve(
                    worktree,
                    &machine,
                    &machine_info.target,
                    remote_port,
                    initiator.clone(),
                    true,
                    tab_id,
                    |_| true,
                );
            }
            let updated = self.port_forwards.get(&id).cloned().unwrap_or(existing);
            match updated.state {
                ForwardState::Active => {
                    self.sync_worktree_browser_forwards(worktree, cx);
                    cx.notify();
                    let _ = tx.send(Ok((updated, true)));
                    return rx;
                }
                ForwardState::Starting | ForwardState::Reconnecting { .. } => {
                    self.port_forward_waiters.entry(id).or_default().push((tx, true));
                    self.sync_worktree_browser_forwards(worktree, cx);
                    cx.notify();
                    return rx;
                }
                ForwardState::HostDisconnected => {
                    // Host is now connected; fall through to restart this entry.
                    self.port_forward_waiters.entry(id.clone()).or_default().push((tx, true));
                    self.spawn_start_forward_task(id, false, cx);
                    return rx;
                }
                ForwardState::Broken { .. } => {}
            }
        }

        // Reserve a new entry without doing any network I/O on the main thread.
        let claimed = self.port_forwards.claimed_local_ports();
        let wt_count = self.port_forwards.for_worktree(worktree).count();
        if wt_count >= MAX_FORWARDS_PER_WORKTREE {
            let _ = tx.send(Err(ForwardError::Other {
                detail: format!("Reached maximum of {MAX_FORWARDS_PER_WORKTREE} active forwards in this worktree."),
            }));
            return rx;
        }
        if self.port_forwards.len() >= MAX_TOTAL_FORWARDS {
            let _ = tx.send(Err(ForwardError::Other {
                detail: format!(
                    "Reached maximum of {MAX_TOTAL_FORWARDS} active forwards across all hosts."
                ),
            }));
            return rx;
        }
        let Ok((id, _)) = self.port_forwards.reserve(
            worktree,
            &machine,
            &machine_info.target,
            remote_port,
            initiator,
            manual,
            tab_id,
            |_| true,
        ) else {
            let _ = tx.send(Err(ForwardError::Other {
                detail: "Could not reserve a local port for forwarding.".to_owned(),
            }));
            return rx;
        };
        let _ = claimed;
        self.port_forward_waiters.entry(id.clone()).or_default().push((tx, false));
        self.spawn_start_forward_task(id, false, cx);
        cx.notify();
        rx
    }

    fn spawn_start_forward_task(
        &mut self,
        forward_id: String,
        reload_tabs_on_active: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(fwd) = self.port_forwards.get(&forward_id).cloned() else {
            return;
        };
        // Exclude this forward's own tentative port from the claimed set passed
        // to the background picker so it can try its own preferred port first.
        let mut claimed = self.port_forwards.claimed_local_ports();
        claimed.remove(&fwd.local_port);
        let backend = Arc::clone(&self.port_forward_backend);
        let host = fwd.machine.clone();
        let target = fwd.target.clone();
        let remote_port = fwd.remote_port;
        let preferred_local = Some(fwd.local_port);
        let worktree = fwd.worktree.clone();

        cx.spawn(async move |this, cx| {
            let started = cx
                .background_executor()
                .spawn(async move {
                    start_with_port_retry(
                        backend.as_ref(),
                        &host,
                        &target,
                        remote_port,
                        &claimed,
                        preferred_local,
                    )
                })
                .await;

            let _ = this.update(cx, |core, cx| {
                // Verify the entry is still present and expects a running handle
                // (not stopped, archived, or disconnected while ssh was connecting).
                let still_wanted = core.port_forwards.get(&forward_id).is_some_and(|f| {
                    f.target == fwd.target
                        && matches!(
                            f.state,
                            ForwardState::Starting | ForwardState::Reconnecting { .. }
                        )
                        && core.machines.iter().any(|m| m.name == f.machine && m.is_connected())
                });
                match started {
                    Ok(mut handle) => {
                        if !still_wanted {
                            cx.background_executor().spawn(async move { handle.stop() }).detach();
                            core.resolve_forward_waiters(
                                &forward_id,
                                Err(ForwardError::HostUnreachable {
                                    host: fwd.machine.clone(),
                                    detail: "Forward was cancelled before it finished starting."
                                        .to_owned(),
                                }),
                            );
                            return;
                        }
                        let local_port = handle.local_port();
                        let ipv6_bound = handle.ipv6_bound();
                        // Guard against a concurrent start claiming the exact same port.
                        let collision = core.port_forwards.all().any(|other| {
                            other.id != forward_id
                                && !matches!(other.state, ForwardState::Broken { .. })
                                && other.local_port == local_port
                        });
                        if collision {
                            cx.background_executor().spawn(async move { handle.stop() }).detach();
                            core.port_forwards.mark_broken(
                                &forward_id,
                                ForwardError::LocalPortTaken {
                                    local_port,
                                    detail: "another forward claimed this local port concurrently"
                                        .to_owned(),
                                },
                            );
                            let err = ForwardError::LocalPortTaken {
                                local_port,
                                detail: "another forward claimed this local port concurrently"
                                    .to_owned(),
                            };
                            core.resolve_forward_waiters(&forward_id, Err(err));
                            core.sync_worktree_browser_forwards(&worktree, cx);
                            cx.notify();
                            return;
                        }
                        if let Some(old) =
                            core.port_forward_handles.lock().insert(forward_id.clone(), handle)
                        {
                            spawn_stop_handles(vec![old], cx);
                        }
                        core.port_forwards.mark_active(&forward_id, local_port, ipv6_bound);
                        if let Some(active) = core.port_forwards.get(&forward_id).cloned() {
                            core.resolve_forward_waiters(&forward_id, Ok(active.clone()));
                            core.sync_worktree_browser_forwards(&worktree, cx);
                            if reload_tabs_on_active {
                                core.reload_forward_tabs(&active, cx);
                            }
                        }
                        cx.notify();
                    }
                    Err(err) => {
                        if still_wanted {
                            core.port_forwards.mark_broken(&forward_id, err.clone());
                            core.sync_worktree_browser_forwards(&worktree, cx);
                        }
                        core.resolve_forward_waiters(&forward_id, Err(err));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn resolve_forward_waiters(
        &mut self,
        forward_id: &str,
        result: Result<PortForward, ForwardError>,
    ) {
        if let Some(waiters) = self.port_forward_waiters.remove(forward_id) {
            for (tx, reused) in waiters {
                let _ = tx.send(result.clone().map(|f| (f, reused)));
            }
        }
    }

    /// Stop and remove a single forward by id.
    pub(super) fn stop_port_forward(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<PortForward> {
        let removed = self.port_forwards.remove(id)?;
        self.resolve_forward_waiters(
            id,
            Err(ForwardError::Other { detail: "Port forward was stopped.".to_owned() }),
        );
        if let Some(handle) = self.port_forward_handles.lock().remove(id) {
            spawn_stop_handles(vec![handle], cx);
        }
        self.sync_worktree_browser_forwards(&removed.worktree, cx);
        cx.notify();
        Some(removed)
    }

    /// Stop every running SSH tunnel synchronously (called on app quit and `Drop`).
    pub(super) fn stop_all_port_forwards(&mut self) {
        let ids = self.port_forwards.clear();
        for id in ids {
            self.resolve_forward_waiters(
                &id,
                Err(ForwardError::Other { detail: "Tempest is quitting.".to_owned() }),
            );
        }
        let handles: Vec<Box<dyn PortForwardHandle>> =
            self.port_forward_handles.lock().drain().map(|(_, h)| h).collect();
        for mut handle in handles {
            handle.stop();
        }
        for flags in self.remote_browser_rpc_cancel.values() {
            for flag in flags {
                flag.store(true, Ordering::Release);
            }
        }
        self.remote_browser_rpc_cancel.clear();
    }

    /// Called when `machine` disconnects in herdr-core.
    pub(super) fn on_host_disconnected_forwards(&mut self, machine: &str, cx: &mut Context<Self>) {
        if let Some(flags) = self.remote_browser_rpc_cancel.remove(machine) {
            for flag in flags {
                flag.store(true, Ordering::Release);
            }
        }
        let affected_worktrees: HashSet<String> =
            self.port_forwards.for_machine(machine).map(|f| f.worktree.clone()).collect();
        let (kept, removed) = self.port_forwards.on_host_disconnected(machine);
        let mut to_stop = Vec::new();
        {
            let mut handles = self.port_forward_handles.lock();
            for id in kept.iter().chain(removed.iter()) {
                if let Some(handle) = handles.remove(id) {
                    to_stop.push(handle);
                }
            }
        }
        for id in kept.iter().chain(removed.iter()) {
            self.resolve_forward_waiters(
                id,
                Err(ForwardError::HostUnreachable {
                    host: machine.to_owned(),
                    detail: "SSH host disconnected.".to_owned(),
                }),
            );
        }
        spawn_stop_handles(to_stop, cx);
        for wt in affected_worktrees {
            self.sync_worktree_browser_forwards(&wt, cx);
        }
        cx.notify();
    }

    /// Called when `machine` reconnects in herdr-core: restarts any
    /// `HostDisconnected` forwards that still have open browser tabs.
    pub(super) fn on_host_reconnected_forwards(
        &mut self,
        machine: &str,
        target: &str,
        cx: &mut Context<Self>,
    ) {
        let to_restart = self.port_forwards.on_host_reconnected(machine, target);
        let affected_worktrees: HashSet<String> = to_restart
            .iter()
            .filter_map(|id| self.port_forwards.get(id).map(|f| f.worktree.clone()))
            .collect();
        for id in to_restart {
            self.spawn_start_forward_task(id, true, cx);
        }
        for wt in affected_worktrees {
            self.sync_worktree_browser_forwards(&wt, cx);
        }
        cx.notify();
    }

    /// Stop and remove all forwards belonging to a worktree being archived/forgotten.
    pub(super) fn on_worktree_forgotten_forwards(
        &mut self,
        worktree: &str,
        cx: &mut Context<Self>,
    ) {
        let ids = self.port_forwards.remove_worktree(worktree);
        let mut to_stop = Vec::new();
        {
            let mut handles = self.port_forward_handles.lock();
            for id in &ids {
                if let Some(handle) = handles.remove(id) {
                    to_stop.push(handle);
                }
            }
        }
        for id in &ids {
            self.resolve_forward_waiters(
                id,
                Err(ForwardError::Other { detail: "Worktree was closed.".to_owned() }),
            );
        }
        spawn_stop_handles(to_stop, cx);
        if !ids.is_empty() {
            cx.notify();
        }
    }

    /// Stop and remove all forwards belonging to a machine being removed or whose
    /// SSH target changed.
    pub(super) fn on_machine_removed_forwards(&mut self, machine: &str, cx: &mut Context<Self>) {
        if let Some(flags) = self.remote_browser_rpc_cancel.remove(machine) {
            for flag in flags {
                flag.store(true, Ordering::Release);
            }
        }
        let affected_worktrees: HashSet<String> =
            self.port_forwards.for_machine(machine).map(|f| f.worktree.clone()).collect();
        let ids = self.port_forwards.remove_machine(machine);
        let mut to_stop = Vec::new();
        {
            let mut handles = self.port_forward_handles.lock();
            for id in &ids {
                if let Some(handle) = handles.remove(id) {
                    to_stop.push(handle);
                }
            }
        }
        for id in &ids {
            self.resolve_forward_waiters(
                id,
                Err(ForwardError::HostUnreachable {
                    host: machine.to_owned(),
                    detail: "SSH host was removed or its target changed.".to_owned(),
                }),
            );
        }
        spawn_stop_handles(to_stop, cx);
        for wt in affected_worktrees {
            self.sync_worktree_browser_forwards(&wt, cx);
        }
        if !ids.is_empty() {
            cx.notify();
        }
    }

    /// Record currently open browser tabs so forwards whose last tab closed
    /// begin their idle grace period.
    pub(super) fn on_browser_tabs_synced(
        &mut self,
        open_browser_tabs: &HashSet<String>,
        now: Instant,
    ) {
        self.port_forwards.sync_open_tabs(open_browser_tabs, now);
    }

    /// Start the process-wide 1 s supervisor loop for port forwards (once per
    /// `AppCore` when `live == true`).
    pub(super) fn watch_port_forwards(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SUPERVISOR_TICK).await;
                let alive = this.update(cx, |core, cx| {
                    core.tick_port_forwards(Instant::now(), cx);
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// Run one supervisor sweep: reap idle forwards past the grace period, and
    /// check active handles off the main thread for unexpected exits or remote
    /// channel failures.
    pub(super) fn tick_port_forwards(&mut self, now: Instant, cx: &mut Context<Self>) {
        if self.port_forwards.is_empty() {
            return;
        }
        let open_tabs: HashSet<String> = self
            .trees
            .values()
            .chain(self.windows.iter().filter_map(|w| w.detached_tree.as_ref()))
            .flat_map(|tree| tree.all_panes())
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| tab.kind == PaneTabKind::Browser)
            .map(|tab| tab.id.clone())
            .collect();
        self.port_forwards.sync_open_tabs(&open_tabs, now);

        let expired = self.port_forwards.expired_idle_ids(now, self.port_forward_grace);
        for id in expired {
            self.stop_port_forward(&id, cx);
        }

        // Snapshot active forwards to poll off the main thread.
        let active_meta: Vec<(String, String, String, u16, u32)> = self
            .port_forwards
            .all()
            .filter(|f| matches!(f.state, ForwardState::Active))
            .map(|f| (f.id.clone(), f.worktree.clone(), f.machine.clone(), f.remote_port, 0))
            .collect();
        if active_meta.is_empty() {
            return;
        }
        let handles_arc = Arc::clone(&self.port_forward_handles);
        cx.spawn(async move |this, cx| {
            let poll_results = cx
                .background_executor()
                .spawn(async move {
                    let mut exited = Vec::new();
                    let mut warnings = Vec::new();
                    let mut handles = handles_arc.lock();
                    for (id, worktree, machine, remote_port, _) in active_meta {
                        let Some(handle) = handles.get_mut(&id) else {
                            continue;
                        };
                        if let Some(err) = handle.try_poll_exit(&machine, remote_port) {
                            handles.remove(&id);
                            exited.push((id, worktree, machine, err));
                        } else if let Some(warn) = handle.poll_runtime_error(&machine, remote_port)
                        {
                            warnings.push((id, worktree, warn.to_string()));
                        }
                    }
                    (exited, warnings)
                })
                .await;

            let _ = this.update(cx, |core, cx| {
                let (exited, warnings) = poll_results;
                let mut touched_worktrees = HashSet::new();
                for (id, worktree, warning) in warnings {
                    core.port_forwards.set_runtime_warning(&id, Some(warning));
                    touched_worktrees.insert(worktree);
                }
                for (id, worktree, machine, err) in exited {
                    let connected =
                        core.machines.iter().any(|m| m.name == machine && m.is_connected());
                    let retryable = connected
                        && !matches!(
                            err,
                            ForwardError::AuthRequired { .. }
                                | ForwardError::HostForwardingDisabled { .. }
                                | ForwardError::InvalidDestination { .. }
                                | ForwardError::UnsupportedTransport { .. }
                        );
                    let current_attempt =
                        core.port_forward_reconnect_attempts.get(&id).copied().unwrap_or(0);
                    let has_tabs_or_manual =
                        core.port_forwards.get(&id).is_some_and(|f| !f.tabs.is_empty() || f.manual);
                    if retryable && has_tabs_or_manual && current_attempt < MAX_RECONNECT_ATTEMPTS {
                        let next_attempt = current_attempt + 1;
                        core.port_forward_reconnect_attempts.insert(id.clone(), next_attempt);
                        core.port_forwards.mark_reconnecting(&id, next_attempt);
                        core.spawn_start_forward_task(id, false, cx);
                    } else if !connected {
                        core.on_host_disconnected_forwards(&machine, cx);
                    } else {
                        core.port_forward_reconnect_attempts.remove(&id);
                        core.port_forwards.mark_broken(&id, err);
                    }
                    touched_worktrees.insert(worktree);
                }
                for wt in touched_worktrees {
                    core.sync_worktree_browser_forwards(&wt, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Update `ForwardBadge` and `NavigationGate::allowed_loopback_ports` on
    /// every `BrowserView` belonging to `worktree` via `cx.defer`.
    pub(super) fn sync_worktree_browser_forwards(&self, worktree: &str, cx: &mut Context<Self>) {
        let is_host = hosts::is_host_path(worktree);
        let allowed_ports =
            is_host.then(|| self.port_forwards.allowed_loopback_ports_for_worktree(worktree));
        let tab_ids: Vec<String> = self
            .trees
            .get(worktree)
            .into_iter()
            .chain(self.windows.iter().filter_map(|w| {
                (w.worktree.as_deref() == Some(worktree)).then_some(w.detached_tree.as_ref())?
            }))
            .flat_map(|tree| tree.all_panes())
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| tab.kind == PaneTabKind::Browser)
            .map(|tab| tab.id.clone())
            .collect();
        let updates: Vec<_> = tab_ids
            .into_iter()
            .filter_map(|tab_id| {
                let view = self.browsers.get(&tab_id)?.clone();
                let badge = self.port_forwards.find_for_tab(&tab_id).map(forward_badge_of);
                Some((view, badge))
            })
            .collect();
        if updates.is_empty() {
            return;
        }
        cx.defer(move |cx| {
            for (view, badge) in updates {
                view.update(cx, |view, cx| {
                    if view.control_state().is_isolated_agent_tab() {
                        view.set_allowed_loopback_ports(allowed_ports.clone());
                    }
                    view.set_forward_badge(badge, cx);
                });
            }
        });
    }

    fn reload_forward_tabs(&self, fwd: &PortForward, cx: &mut Context<Self>) {
        let targets: Vec<_> = fwd
            .tabs
            .iter()
            .filter_map(|tab_id| {
                let view = self.browsers.get(tab_id)?.clone();
                let handle = self
                    .window_owning_tab(tab_id)
                    .or_else(|| self.active_or_first_window())?
                    .handle;
                Some((handle, view))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let local_url = fwd.local_url();
        cx.defer(move |cx| {
            for (handle, view) in targets {
                let url = local_url.clone();
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        // Preserve path/query/fragment if the tab was already on a loopback URL.
                        let target_url = tempest_core::port_forward::parse_loopback_url(view.url())
                            .map(|parsed| {
                                parsed.rewrite_for_forward(
                                    view.forward_badge().map_or(0, |b| b.local_port),
                                    url.starts_with("http://localhost"),
                                )
                            })
                            .filter(|u| !u.contains(":0"))
                            .unwrap_or(url);
                        view.navigate_direct(&target_url, window, cx);
                    });
                });
            }
        });
    }

    /// Handle an incoming `tempest.browser-rpc` label from a remote SSH host
    /// terminal (`machine/tN`), relaying the request through `handle_browser_rpc`
    /// and writing the response back to the remote host's `herdr-core` doc store.
    pub(super) fn handle_remote_browser_rpc(
        &mut self,
        machine: String,
        worktree: String,
        terminal_id: String,
        req_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let Some(hosted) = self.hosted.get(&terminal_id).cloned() else {
            return;
        };
        if !tempest_term::hosted::is_remote(&hosted.address)
            || hosted.address.split('/').next() != Some(machine.as_str())
            || hosted.worktree != worktree
        {
            return;
        }
        if self.host_folders.find(&worktree).is_none() {
            return;
        }
        let seen = self.remote_browser_rpc_seen.entry(terminal_id.clone()).or_default();
        if seen.contains(&req_id) {
            return;
        }
        if seen.len() >= MAX_SEEN_RPC_IDS_PER_TERMINAL {
            seen.pop_front();
        }
        seen.push_back(req_id.clone());

        let tab_label = self
            .trees
            .values()
            .chain(self.windows.iter().filter_map(|w| w.detached_tree.as_ref()))
            .find_map(|tree| {
                tree.all_panes().into_iter().find_map(|pane| {
                    pane.tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id.as_str()))
                        .map(|tab| tab.label.clone())
                })
            });
        let agent_label = tab_label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| browser::default_agent_label_for(&hosted.kind));
        let is_agent = matches!(hosted.kind.as_str(), "claude" | "codex" | "pi" | "antigravity");
        let remote_identity = RemoteBrowserCaller {
            machine: machine.clone(),
            worktree: worktree.clone(),
            terminal_id: terminal_id.clone(),
            agent_id: is_agent.then(|| terminal_id.clone()),
            agent_label,
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        self.remote_browser_rpc_cancel
            .entry(machine.clone())
            .or_default()
            .push(Arc::clone(&cancelled));

        cx.spawn(async move |this, cx| {
            let req_doc = remote_rpc_request_doc(&req_id);
            let resp_doc = remote_rpc_response_doc(&req_id);
            let host_read = host.clone();
            let machine_read = machine.clone();
            let req_doc_read = req_doc.clone();
            let resp_doc_ack = resp_doc.clone();

            let fetched: Result<(RpcRequest, u64), Option<BrowserError>> = cx
                .background_executor()
                .spawn(async move {
                    let client = host_read.client();
                    let (val, ver) =
                        client.doc_get(Some(&machine_read), &req_doc_read).map_err(|_| None)?;
                    if val.is_null() {
                        return Err(None);
                    }
                    // Delete request doc right after reading.
                    let _ = client.doc_set(Some(&machine_read), &req_doc_read, Value::Null, ver);
                    let raw = serde_json::to_string(&val).unwrap_or_default();
                    if raw.len() > MAX_RPC_LINE_BYTES {
                        return Err(Some(BrowserError::bad_request(
                            "Browser RPC request exceeded size limit.",
                        )));
                    }
                    let envelope: RpcRequest = serde_json::from_value(val).map_err(|err| {
                        Some(BrowserError::bad_request(format!(
                            "Malformed remote browser RPC request: {err}"
                        )))
                    })?;
                    // Immediately acknowledge receipt so the host client knows Tempest is alive.
                    let ack_ver = client
                        .doc_set(Some(&machine_read), &resp_doc_ack, json!({ "status": "ack" }), 0)
                        .unwrap_or(1);
                    Ok((envelope, ack_ver))
                })
                .await;

            let (envelope, ack_ver) = match fetched {
                Ok(pair) => pair,
                Err(Some(err)) => {
                    let resp = RpcResponse::err(Value::Null, err);
                    write_remote_rpc_response(host, machine, req_id, resp_doc, 0, resp, cx).await;
                    return;
                }
                Err(None) => return,
            };

            let request =
                match BrowserRequest::from_method_and_params(&envelope.method, envelope.params) {
                    Ok(req) => req,
                    Err(err) => {
                        let resp = RpcResponse::err(envelope.id, err);
                        write_remote_rpc_response(
                            host, machine, req_id, resp_doc, ack_ver, resp, cx,
                        )
                        .await;
                        return;
                    }
                };

            let (reply_tx, reply_rx) = oneshot::channel();
            let incoming = IncomingBrowserRpc {
                caller: envelope.caller,
                caller_canon_path: None,
                peer_ancestry: Vec::new(),
                remote_identity: Some(remote_identity),
                request,
                reply: reply_tx,
                cancelled,
            };

            let dispatched = this
                .read_with(cx, |core, _| {
                    core.window_for_browser_rpc(&incoming)
                        .or_else(|| core.active_or_first_window())
                        .map(|w| (w.handle, w.view.clone()))
                })
                .ok()
                .flatten();

            if let Some((handle, view)) = dispatched {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = view.update(cx, |app, cx| {
                        app.handle_browser_rpc(incoming, window, cx);
                    });
                });
            } else {
                let _ = incoming.reply.send(Err(BrowserError::new(
                    500,
                    "internal_error",
                    "No open Tempest window",
                )));
            }

            let answer = match reply_rx.await {
                Ok(res) => res,
                Err(_) => Err(BrowserError::new(
                    503,
                    "app_shutting_down",
                    "Browser request was dropped before completing.",
                )),
            };
            let rpc_resp = match answer {
                Ok(val) => RpcResponse::ok(envelope.id, val),
                Err(err) => RpcResponse::err(envelope.id, err),
            };
            write_remote_rpc_response(host, machine, req_id, resp_doc, ack_ver, rpc_resp, cx).await;
        })
        .detach();
    }
}

async fn write_remote_rpc_response(
    host: tempest_term::hosted::SessionHost,
    machine: String,
    req_id: String,
    resp_doc: String,
    ack_ver: u64,
    rpc_resp: RpcResponse,
    cx: &mut gpui_kit::AsyncApp,
) {
    cx.background_executor()
        .spawn(async move {
            let client = host.client();
            let serialized = match serde_json::to_string(&rpc_resp) {
                Ok(s) => s,
                Err(_) => return,
            };
            if serialized.len() <= REMOTE_RPC_CHUNK_BYTES {
                if let Ok(val) = serde_json::from_str::<Value>(&serialized) {
                    let _ = client.doc_set(Some(&machine), &resp_doc, val, ack_ver);
                }
                return;
            }
            // Split large responses (e.g. high-res screenshots) into <= 700 KiB UTF-8 chunks.
            let mut chunks: Vec<&str> = Vec::new();
            let mut start = 0;
            while start < serialized.len() {
                let mut end = (start + REMOTE_RPC_CHUNK_BYTES).min(serialized.len());
                while end > start && !serialized.is_char_boundary(end) {
                    end -= 1;
                }
                chunks.push(&serialized[start..end]);
                start = end;
            }
            for (idx, chunk) in chunks.iter().enumerate() {
                let cname = remote_rpc_chunk_doc(&req_id, idx);
                if client
                    .doc_set(Some(&machine), &cname, Value::String((*chunk).to_owned()), 0)
                    .is_err()
                {
                    return;
                }
            }
            let _ = client.doc_set(
                Some(&machine),
                &resp_doc,
                json!({ "chunks": chunks.len(), "totalBytes": serialized.len() }),
                ack_ver,
            );
        })
        .await;
}

impl AppView {
    /// Open the "Forward Port from Host…" dialog for the currently selected host
    /// worktree (from the command palette or host toolbar).
    pub(super) fn open_forward_host_port_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self.selected.clone() else {
            self.notice =
                Some("Select a host worktree to forward a port from its SSH host.".to_owned());
            cx.notify();
            return;
        };
        let Some((machine, _)) = hosts::parse_host_path(&worktree) else {
            self.notice = Some(
                "Port forwarding is only for SSH host worktrees. Local worktrees already reach this Mac's localhost directly."
                    .to_owned(),
            );
            cx.notify();
            return;
        };
        let machine = machine.to_owned();
        let port_input = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx)
                .placeholder("3000 or localhost:3000")
        });
        self.open_dialog(
            Dialog::ForwardHostPort { machine, worktree, port_input, open_in_browser: true },
            window,
            cx,
        );
    }

    /// Open a browser tab pointing to an active forward's local address (from
    /// Settings → SSH Hosts or the Host Toolbar menu).
    pub(super) fn open_forwarded_in_browser(
        &mut self,
        forward_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fwd) = self.core.read(cx).port_forwards.get(forward_id).cloned() else {
            return;
        };
        let url = fwd.local_url();
        let target_worktree = fwd.worktree.clone();
        if self.selected.as_deref() != Some(target_worktree.as_str()) {
            self.select_worktree(&target_worktree, window, cx);
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            return;
        };
        let mut tab = tempest_core::pane::PaneTab::new(PaneTabKind::Browser, fwd.badge_text());
        tab.browser_url = Some(url.clone());
        let tab_id = tab.id.clone();
        self.core.update(cx, |core, _| {
            core.port_forwards.attach_tab(&fwd.id, &tab_id, Instant::now());
        });
        self.add_tab(&pane_id, tab, window, cx);
        self.core.update(cx, |core, cx| {
            core.sync_worktree_browser_forwards(&target_worktree, cx);
        });
    }
}

/// Render the "Port Forwards" group inside Settings → SSH Hosts showing every
/// forward across all hosts and worktrees with Open and Stop controls.
pub(super) fn port_forwards_field(view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let core = app.read(cx).core.read(cx);
    let forwards: Vec<PortForward> = core.port_forwards.all().cloned().collect();
    let mut body = div().w_full().flex().flex_col().gap_2();
    if forwards.is_empty() {
        return body
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("No active port forwards. Open localhost:<port> in a host worktree's browser tab or run Forward Port from Host…"),
            )
            .into_any_element();
    }
    for fwd in forwards {
        let dot_color = match fwd.state {
            ForwardState::Active if fwd.runtime_warning.is_none() => theme::green(),
            ForwardState::Starting
            | ForwardState::Reconnecting { .. }
            | ForwardState::HostDisconnected
            | ForwardState::Active => theme::yellow(),
            ForwardState::Broken { .. } => theme::red(),
        };
        let wt_label = core
            .host_folders
            .find(&fwd.worktree)
            .map(|f| format!("{} ({})", f.name, f.path))
            .unwrap_or_else(|| fwd.worktree.clone());
        let local_desc = if fwd.is_remapped() {
            format!("{} (remapped from :{})", fwd.local_url(), fwd.remote_port)
        } else {
            fwd.local_url()
        };
        let tab_word = if fwd.tabs.len() == 1 {
            "1 tab".to_owned()
        } else {
            format!("{} tabs", fwd.tabs.len())
        };
        let detail_line = format!(
            "{} · {} · {} · {wt_label}",
            fwd.state.display_label(),
            fwd.started_by.display(),
            tab_word
        );
        let error_line = fwd.state.error_message().or_else(|| fwd.runtime_warning.clone());

        let (open_view, open_id) = (view.clone(), fwd.id.clone());
        let (stop_view, stop_id) = (view.clone(), fwd.id.clone());
        let can_open = matches!(fwd.state, ForwardState::Active);

        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().size(px(7.)).flex_none().rounded_full().bg(dot_color))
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
                                    .child(format!("{}:{}", fwd.machine, fwd.remote_port)),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.))
                                    .text_color(theme::subtext())
                                    .truncate()
                                    .child(format!("→ {local_desc}")),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .truncate()
                            .child(detail_line),
                    )
                    .when_some(error_line, |col, err| {
                        col.child(
                            div().text_size(px(11.)).text_color(theme::red()).truncate().child(err),
                        )
                    }),
            );
        if can_open {
            row = row.child(
                Button::new(SharedString::from(format!("pf-open-{}", fwd.id)))
                    .outline()
                    .xsmall()
                    .label("Open")
                    .on_click(move |_, window, cx| {
                        let _ = open_view.update(cx, |this, cx| {
                            this.close_settings(cx);
                            this.open_forwarded_in_browser(&open_id, window, cx);
                        });
                    }),
            );
        }
        row = row.child(
            Button::new(SharedString::from(format!("pf-stop-{}", fwd.id)))
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .label("Stop")
                .on_click(move |_, _, cx| {
                    let _ = stop_view.update(cx, |this, cx| {
                        this.core.update(cx, |core, cx| {
                            core.stop_port_forward(&stop_id, cx);
                        });
                        cx.notify();
                    });
                }),
        );
        body = body.child(row);
    }
    body.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use gpui_kit::TestAppContext;
    use parking_lot::Mutex;
    use tempest_core::browser::protocol::{
        BrowserCaller, BrowserRequest, ForwardResponse, ForwardsResponse, NavigateResponse,
        NavigateTarget, OpenResponse, UnforwardResponse,
    };
    use tempest_hc::Machine;

    use super::super::agents::Hosted;
    use super::super::test_support::{app_on_repo, eventually};
    use crate::browser_view::{BrowserViewEvent, ForwardOfferStatus};

    #[derive(Clone)]
    struct FakeBackend {
        busy_ports: Arc<Mutex<BTreeSet<u16>>>,
        fail_with: Arc<Mutex<Option<ForwardError>>>,
        started_count: Arc<AtomicUsize>,
        stopped_count: Arc<AtomicUsize>,
        ipv6_bound: bool,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                busy_ports: Arc::new(Mutex::new(BTreeSet::new())),
                fail_with: Arc::new(Mutex::new(None)),
                started_count: Arc::new(AtomicUsize::new(0)),
                stopped_count: Arc::new(AtomicUsize::new(0)),
                ipv6_bound: true,
            }
        }
    }

    struct FakeHandle {
        local_port: u16,
        ipv6_bound: bool,
        stopped_count: Arc<AtomicUsize>,
        stopped: bool,
    }

    impl PortForwardHandle for FakeHandle {
        fn local_port(&self) -> u16 {
            self.local_port
        }

        fn ipv6_bound(&self) -> bool {
            self.ipv6_bound
        }

        fn try_poll_exit(&mut self, _host: &str, _remote_port: u16) -> Option<ForwardError> {
            None
        }

        fn poll_runtime_error(&mut self, _host: &str, _remote_port: u16) -> Option<ForwardError> {
            None
        }

        fn stop(&mut self) {
            if !self.stopped {
                self.stopped = true;
                self.stopped_count.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    impl PortForwardBackend for FakeBackend {
        fn supports_via(&self) -> bool {
            true
        }

        fn is_local_port_free(&self, port: u16) -> bool {
            !self.busy_ports.lock().contains(&port)
        }

        fn start_forward(
            &self,
            _host: &str,
            _target: &str,
            local_port: u16,
            _remote_port: u16,
        ) -> Result<Box<dyn PortForwardHandle>, ForwardError> {
            if let Some(err) = self.fail_with.lock().clone() {
                return Err(err);
            }
            if self.busy_ports.lock().contains(&local_port) {
                return Err(ForwardError::LocalPortTaken {
                    local_port,
                    detail: "simulated busy port".into(),
                });
            }
            self.started_count.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(FakeHandle {
                local_port,
                ipv6_bound: self.ipv6_bound,
                stopped_count: Arc::clone(&self.stopped_count),
                stopped: false,
            }))
        }
    }

    fn connected_machine(name: &str, target: &str) -> Machine {
        Machine {
            name: name.to_owned(),
            target: target.to_owned(),
            id: format!("id-{name}"),
            host: name.to_owned(),
            version: "0.1.22".to_owned(),
            state: "connected".to_owned(),
            why: None,
            via: false,
            temporary: false,
        }
    }

    fn send_remote_rpc(
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
        identity: RemoteBrowserCaller,
        request: BrowserRequest,
    ) -> Result<Value, BrowserError> {
        let (tx, mut rx) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        view.update_in(cx, |app, window, cx| {
            app.handle_browser_rpc(
                IncomingBrowserRpc {
                    caller: BrowserCaller {
                        agent_id: identity.agent_id.clone(),
                        terminal_id: Some(identity.terminal_id.clone()),
                        worktree_path: Some(identity.worktree.clone()),
                        via_mcp: true,
                        ..Default::default()
                    },
                    caller_canon_path: None,
                    peer_ancestry: Vec::new(),
                    remote_identity: Some(identity),
                    request,
                    reply: tx,
                    cancelled,
                },
                window,
                cx,
            );
        });
        let mut answer = None;
        eventually(cx, "remote browser RPC replies", |_| {
            if let Ok(Some(res)) = rx.try_recv() {
                answer = Some(res);
                true
            } else {
                false
            }
        });
        answer.unwrap()
    }

    #[gpui_kit::test]
    async fn browser_tab_offer_remap_badge_and_local_worktree_untouched(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();
        backend.busy_ports.lock().insert(3000); // Simulate Mac already listening on 3000.

        // Local worktree: navigating to localhost:3000 does NOT offer forwarding.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines.push(connected_machine("box", "dev@box"));
            });
            app.open_in_browser_tab("http://localhost:3000/local", window, cx);
            app.sync_browsers(window, cx);
        });
        view.read_with(cx, |app, cx| {
            let tab_id = app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone();
            let bv = app.core.read(cx).browsers.get(&tab_id).unwrap().read(cx);
            assert!(bv.forward_offer().is_none(), "local worktree must never offer host forward");
            assert!(bv.forward_badge().is_none());
            assert_eq!(bv.url(), "http://localhost:3000/local");
        });

        // Switch to host worktree on `box`.
        let host_wt = view.update_in(cx, |app, window, cx| {
            let wt =
                app.core.update(cx, |core, _| core.host_folders.add("box", "/srv/web").unwrap());
            app.select_worktree(&wt, window, cx);
            app.open_in_browser_tab("", window, cx);
            app.sync_browsers(window, cx);
            wt
        });

        // Navigate the host browser tab to http://localhost:3000/app -> shows offer banner.
        let tab_id = view.update_in(cx, |app, window, cx| {
            let tab_id = app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone();
            let bv = app.core.read(cx).browsers.get(&tab_id).unwrap().clone();
            bv.update(cx, |bv, cx| bv.navigate("http://localhost:3000/app", window, cx));
            tab_id
        });
        eventually(cx, "forward offer appears on host browser tab", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .browsers
                    .get(&tab_id)
                    .and_then(|bv| bv.read(cx).forward_offer())
                    .is_some_and(|o| {
                        o.host == "box"
                            && o.remote_port == 3000
                            && o.status == ForwardOfferStatus::Prompt
                    })
            })
        });
        // Mac localhost was NOT loaded while waiting for user acceptance.
        view.read_with(cx, |app, cx| {
            let bv = app.core.read(cx).browsers.get(&tab_id).unwrap().read(cx);
            assert_eq!(bv.url(), "");
        });

        // Accept the offer -> port 3000 is busy on Mac, so remaps to 3001 and loads forwarded URL.
        view.update_in(cx, |app, _window, cx| {
            let bv = app.core.read(cx).browsers.get(&tab_id).unwrap().clone();
            bv.update(cx, |bv, cx| {
                bv.set_forward_offer_starting(cx);
                cx.emit(BrowserViewEvent::AcceptForwardOffer {
                    url: "http://localhost:3000/app".into(),
                    remote_port: 3000,
                });
            });
        });
        eventually(cx, "forward starts, remaps to 3001, and loads tab", |cx| {
            view.read_with(cx, |app, cx| {
                let bv = app.core.read(cx).browsers.get(&tab_id).unwrap().read(cx);
                bv.forward_offer().is_none()
                    && bv.url() == "http://localhost:3001/app"
                    && bv.forward_badge().is_some_and(|b| {
                        b.host == "box"
                            && b.remote_port == 3000
                            && b.local_port == 3001
                            && b.label() == "box:3000 → :3001"
                    })
            })
        });
        // Settings -> SSH Hosts forwards field reflects the active forward, and notice explained remapping.
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.port_forwards.for_worktree(&host_wt).count(), 1);
            assert!(
                core.notice.as_deref().is_some_and(|n| n.contains("3000") && n.contains("3001")),
                "expected remap notice, got: {:?}",
                core.notice
            );
        });
    }

    #[gpui_kit::test]
    async fn agent_tools_forward_scope_policy_and_lifecycle_on_host_worktree(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();

        let (wt_a, wt_b) = view.update_in(cx, |app, window, cx| {
            let (wt_a, wt_b) = app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.port_forward_grace = Duration::from_millis(50);
                core.machines.push(connected_machine("box-a", "me@box-a"));
                core.machines.push(connected_machine("box-b", "me@box-b"));
                let wt_a = core.host_folders.add("box-a", "/srv/app-a").unwrap();
                let wt_b = core.host_folders.add("box-b", "/srv/app-b").unwrap();
                core.hosted.insert(
                    "term-a".into(),
                    Hosted {
                        address: "box-a/t1".into(),
                        worktree: wt_a.clone(),
                        session: None,
                        kind: "claude".into(),
                        pid: None,
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        instance: None,
                        created_ms: 1,
                    },
                );
                core.hosted.insert(
                    "term-b".into(),
                    Hosted {
                        address: "box-b/t2".into(),
                        worktree: wt_b.clone(),
                        session: None,
                        kind: "codex".into(),
                        pid: None,
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        instance: None,
                        created_ms: 2,
                    },
                );
                (wt_a, wt_b)
            });
            app.select_worktree(&wt_b, window, cx);
            app.select_worktree(&wt_a, window, cx);
            (wt_a, wt_b)
        });

        let id_a = RemoteBrowserCaller {
            machine: "box-a".into(),
            worktree: wt_a.clone(),
            terminal_id: "term-a".into(),
            agent_id: Some("term-a".into()),
            agent_label: "Claude".into(),
        };
        let id_b = RemoteBrowserCaller {
            machine: "box-b".into(),
            worktree: wt_b.clone(),
            terminal_id: "term-b".into(),
            agent_id: Some("term-b".into()),
            agent_label: "Codex".into(),
        };

        // 1. Agent A calls browser_open("http://localhost:3000/home") -> forwards box-a:3000 -> 3000.
        let open_val = send_remote_rpc(
            &view,
            cx,
            id_a.clone(),
            BrowserRequest::Open {
                url: "http://localhost:3000/home".into(),
                focus: false,
                ephemeral: false,
            },
        )
        .expect("browser_open on host worktree should succeed");
        let open_a: OpenResponse = serde_json::from_value(open_val).unwrap();
        assert_eq!(open_a.url, "http://localhost:3000/home");
        let fwd_info_a = open_a.forwarded.expect("OpenResponse must report forward metadata");
        assert_eq!(fwd_info_a.host, "box-a");
        assert_eq!(fwd_info_a.remote_port, 3000);
        assert_eq!(fwd_info_a.local_port, 3000);
        assert!(!fwd_info_a.remapped);

        // 2. Agent B on box-b ALSO asks for port 3000 -> gets remapped local port 3001 (never collides!).
        let open_b_val = send_remote_rpc(
            &view,
            cx,
            id_b.clone(),
            BrowserRequest::Open {
                url: "http://localhost:3000/".into(),
                focus: false,
                ephemeral: false,
            },
        )
        .expect("second host port 3000 should remap cleanly");
        let open_b: OpenResponse = serde_json::from_value(open_b_val).unwrap();
        let fwd_info_b = open_b.forwarded.unwrap();
        assert_eq!(fwd_info_b.host, "box-b");
        assert_eq!(fwd_info_b.remote_port, 3000);
        assert_eq!(fwd_info_b.local_port, 3001);
        assert!(fwd_info_b.remapped);
        assert!(fwd_info_b.note.contains("3001"));

        // 3. Agent A navigates to another loopback port (5173) -> forwards 5173 cleanly.
        let nav_val = send_remote_rpc(
            &view,
            cx,
            id_a.clone(),
            BrowserRequest::Navigate {
                tab_id: open_a.tab_id.clone(),
                target: NavigateTarget::Url { url: "http://127.0.0.1:5173/preview".into() },
            },
        )
        .expect("browser_navigate to new loopback port should auto-forward");
        let nav_a: NavigateResponse = serde_json::from_value(nav_val).unwrap();
        assert_eq!(nav_a.url, "http://127.0.0.1:5173/preview");
        assert_eq!(nav_a.forwarded.unwrap().remote_port, 5173);

        // 4. Privileged port (< 1024) is refused for agents.
        let priv_err =
            send_remote_rpc(&view, cx, id_a.clone(), BrowserRequest::Forward { port: 80 })
                .unwrap_err();
        assert_eq!(priv_err.code, "privileged_port_forbidden");

        // 5. Explicit browser_forward / browser_forwards / browser_unforward scoped strictly to own worktree.
        let fwd_val =
            send_remote_rpc(&view, cx, id_a.clone(), BrowserRequest::Forward { port: 4000 })
                .expect("explicit browser_forward should succeed");
        let fwd_resp: ForwardResponse = serde_json::from_value(fwd_val).unwrap();
        assert_eq!(fwd_resp.forward.remote_port, 4000);
        assert_eq!(fwd_resp.forward.local_port, 4000);

        // Agent B cannot see or stop Agent A's port 4000.
        let list_b: ForwardsResponse = serde_json::from_value(
            send_remote_rpc(&view, cx, id_b.clone(), BrowserRequest::Forwards {}).unwrap(),
        )
        .unwrap();
        assert_eq!(list_b.forwards.len(), 1);
        assert_eq!(list_b.forwards[0].host, "box-b");
        let cross_unfwd =
            send_remote_rpc(&view, cx, id_b.clone(), BrowserRequest::Unforward { port: 4000 })
                .unwrap_err();
        assert_eq!(cross_unfwd.code, "forward_not_found");

        let unfwd_a: UnforwardResponse = serde_json::from_value(
            send_remote_rpc(&view, cx, id_a.clone(), BrowserRequest::Unforward { port: 4000 })
                .unwrap(),
        )
        .unwrap();
        assert!(unfwd_a.stopped);

        // 6. Per-host toggle disabling agent port forwards blocks new agent forwards on box-a.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_allow_agent_port_forwards("box-a", false);
            });
        });
        let disabled_err = send_remote_rpc(
            &view,
            cx,
            id_a.clone(),
            BrowserRequest::Open {
                url: "http://localhost:8080/".into(),
                focus: false,
                ephemeral: false,
            },
        )
        .unwrap_err();
        assert_eq!(disabled_err.code, "agent_port_forwards_disabled");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_allow_agent_port_forwards("box-a", true);
            });
        });

        // 7. Disconnect box-a -> stops handles, tab-backed forward becomes HostDisconnected;
        //    reconnecting box-a automatically restarts the tab-backed forward.
        let stopped_before = backend.stopped_count.load(Ordering::Acquire);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut m_a = connected_machine("box-a", "me@box-a");
                m_a.state = "unreachable".into();
                core.apply_machines_update(vec![m_a, connected_machine("box-b", "me@box-b")], cx);
            });
        });
        eventually(
            cx,
            "disconnect stops handle and marks tab-backed forward HostDisconnected",
            |cx| {
                backend.stopped_count.load(Ordering::Acquire) > stopped_before
                    && view.read_with(cx, |app, cx| {
                        app.core
                            .read(cx)
                            .port_forwards
                            .find(&wt_a, 5173)
                            .is_some_and(|f| matches!(f.state, ForwardState::HostDisconnected))
                    })
            },
        );
        // Reconnect box-a -> forward automatically returns to Active.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_machines_update(
                    vec![
                        connected_machine("box-a", "me@box-a"),
                        connected_machine("box-b", "me@box-b"),
                    ],
                    cx,
                );
            });
        });
        eventually(cx, "reconnect automatically restores tab-backed forward", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .port_forwards
                    .find(&wt_a, 5173)
                    .is_some_and(|f| matches!(f.state, ForwardState::Active))
            })
        });

        // 8. Archiving/forgetting host worktree wt_b immediately stops and removes its forwards.
        let stopped_before_archive = backend.stopped_count.load(Ordering::Acquire);
        view.update_in(cx, |app, window, cx| {
            app.forget_host_folder(&wt_b, window, cx);
        });
        eventually(cx, "forgetting host worktree stops its forwards", |cx| {
            backend.stopped_count.load(Ordering::Acquire) > stopped_before_archive
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).port_forwards.for_worktree(&wt_b).count() == 0
                })
        });

        // 9. Closing the last tab using wt_a:5173 reaps the forward after the grace period.
        let stopped_before_close = backend.stopped_count.load(Ordering::Acquire);
        send_remote_rpc(&view, cx, id_a.clone(), BrowserRequest::Close { tab_id: open_a.tab_id })
            .unwrap();
        let t_now = Instant::now();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                // First tick starts the grace timer.
                core.tick_port_forwards(t_now, cx);
                assert!(core.port_forwards.find(&wt_a, 5173).is_some());
                // Second tick past grace period reaps it.
                core.tick_port_forwards(t_now + Duration::from_secs(1), cx);
            });
        });
        eventually(cx, "grace period expiry stops and removes unused forward", |cx| {
            backend.stopped_count.load(Ordering::Acquire) > stopped_before_close
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).port_forwards.find(&wt_a, 5173).is_none()
                })
        });
    }

    #[gpui_kit::test]
    async fn command_palette_forward_dialog_starts_forward_and_opens_tab(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();

        // On a local worktree, `host.forward-port` shows a clear notice instead of opening the dialog.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines.push(connected_machine("box", "me@box"));
            });
            app.run_command("host.forward-port", window, cx);
            assert!(app.dialog.is_none());
            assert!(app.notice.as_deref().is_some_and(|n| n.contains("SSH host")));
        });

        // On a host worktree, `host.forward-port` opens the dialog and submits cleanly.
        let wt = view.update_in(cx, |app, window, cx| {
            let wt =
                app.core.update(cx, |core, _| core.host_folders.add("box", "/srv/api").unwrap());
            app.select_worktree(&wt, window, cx);
            app.run_command("host.forward-port", window, cx);
            if let Some(state) = &app.dialog
                && let Dialog::ForwardHostPort { port_input, .. } = &state.dialog
            {
                port_input.update(cx, |input, cx| input.set_value("8080", window, cx));
            } else {
                panic!("expected ForwardHostPort dialog");
            }
            app.submit_dialog(window, cx);
            wt
        });

        eventually(cx, "dialog forward becomes active and opens browser tab", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                app.dialog.is_none()
                    && core.port_forwards.find(&wt, 8080).is_some_and(|f| {
                        matches!(f.state, ForwardState::Active) && !f.tabs.is_empty()
                    })
            })
        });
    }
}
