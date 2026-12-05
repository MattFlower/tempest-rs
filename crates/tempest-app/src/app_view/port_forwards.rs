//! Process-wide SSH host port-forward supervisor (`AppCore`), remote-host
//! `herdr-core` browser RPC bridge, and Settings → SSH Hosts / Host Toolbar UI.
//!
//! All network probes and `ssh -N -L` child process management run strictly off
//! the main thread (`cx.background_executor()`). Tempest itself never opens a
//! listening TCP socket.

use std::collections::{BTreeSet, HashSet, VecDeque};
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
    BrowserError, BrowserRequest, MAX_RPC_LINE_BYTES, PortForwardSummary,
    REMOTE_RPC_MAX_ENCODED_DOC_BYTES, RpcRequest, RpcResponse, SignedRemoteRpcEnvelope,
    chunk_remote_rpc_json, format_remote_browser_token, generate_remote_browser_token,
    remote_rpc_chunk_doc, remote_rpc_request_doc, remote_rpc_response_doc, verify_remote_rpc_mac,
};
use tempest_core::hosts;
use tempest_core::port_forward::ssh::{SshForwardConfig, SshTunnel, TunnelProcessTracker};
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
const MAX_SEEN_RPC_IDS_PER_GRANT: usize = 1024;
const REMOTE_RPC_RESPONSE_TTL: Duration = Duration::from_secs(60);

/// Mac-authoritative capability grant issued when Tempest launches a terminal
/// or agent on an SSH host. Stored strictly in memory on `AppCore` and keyed by
/// its public `grant_id`; its `secret_hex` never touches `herdr-core` labels or
/// docs.
#[derive(Clone)]
pub(super) struct RemoteBrowserGrant {
    pub(super) secret_hex: String,
    pub(super) machine: String,
    pub(super) machine_target: String,
    pub(super) worktree: String,
    pub(super) terminal_id: String,
    pub(super) agent_id: Option<String>,
    pub(super) agent_label: String,
    pub(super) seen_req_ids: VecDeque<String>,
}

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
        cancel: Arc<AtomicBool>,
        tracker: Arc<TunnelProcessTracker>,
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
        cancel: Arc<AtomicBool>,
        tracker: Arc<TunnelProcessTracker>,
    ) -> Result<Box<dyn PortForwardHandle>, ForwardError> {
        let cfg = SshForwardConfig::new(target, local_port, remote_port);
        let tunnel = SshTunnel::start_with_fallback_cancellable(
            host,
            &cfg,
            SSH_STARTUP_TIMEOUT,
            cancel,
            Some(tracker),
        )?;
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

/// Start one forward on a background thread, retrying with new free local ports
/// if `ssh` encounters `LocalPortTaken` at bind time, and aborting immediately
/// if `cancel` flips to `true`.
#[allow(clippy::too_many_arguments)]
fn start_with_port_retry(
    backend: &dyn PortForwardBackend,
    host: &str,
    target: &str,
    remote_port: u16,
    initial_claimed: &BTreeSet<u16>,
    preferred_local: Option<u16>,
    cancel: Arc<AtomicBool>,
    tracker: Arc<TunnelProcessTracker>,
) -> Result<Box<dyn PortForwardHandle>, ForwardError> {
    let mut tried = initial_claimed.clone();
    let mut last_err = ForwardError::LocalPortTaken {
        local_port: preferred_local.unwrap_or(remote_port),
        detail: "no free local port available".to_owned(),
    };
    for attempt in 0..MAX_PORT_BIND_ATTEMPTS {
        if cancel.load(Ordering::Acquire) {
            return Err(ForwardError::Cancelled);
        }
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
        match backend.start_forward(
            host,
            target,
            local_port,
            remote_port,
            Arc::clone(&cancel),
            Arc::clone(&tracker),
        ) {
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

/// Verify on `herdr-core` that `machine` is still connected with the exact
/// `expected_target` before publishing any remote browser RPC document or chunk.
fn verify_machine_target_live(
    client: &tempest_hc::HcClient,
    machine: &str,
    expected_target: &str,
) -> bool {
    client
        .machines()
        .map(|list| {
            list.iter()
                .any(|m| m.name == machine && m.is_connected() && m.target == expected_target)
        })
        .unwrap_or(false)
}

impl AppCore {
    /// Mint a fresh Mac-owned remote browser capability (`<grant_id>.<secret>`)
    /// bound strictly to `(machine, machine_target, worktree, terminal_id)`.
    pub(super) fn mint_remote_browser_grant(
        &mut self,
        machine: &str,
        machine_target: &str,
        worktree: &str,
        terminal_id: &str,
        kind: &str,
        tab_label: String,
    ) -> String {
        self.remote_browser_grants.retain(|_, g| g.terminal_id != terminal_id);
        let (grant_id, secret_hex) = generate_remote_browser_token();
        let is_agent = matches!(kind, "claude" | "codex" | "pi" | "antigravity");
        let agent_label = if !tab_label.trim().is_empty() {
            tab_label
        } else {
            browser::default_agent_label_for(kind)
        };
        let formatted = format_remote_browser_token(&grant_id, &secret_hex);
        self.remote_browser_grants.insert(
            grant_id,
            RemoteBrowserGrant {
                secret_hex,
                machine: machine.to_owned(),
                machine_target: machine_target.to_owned(),
                worktree: worktree.to_owned(),
                terminal_id: terminal_id.to_owned(),
                agent_id: is_agent.then(|| terminal_id.to_owned()),
                agent_label,
                seen_req_ids: VecDeque::new(),
            },
        );
        formatted
    }

    /// Spawn tracked background reaping for stopped forward handles so quit
    /// waits for in-flight stops to finish rather than orphaning children.
    fn spawn_stop_handles_tracked(&self, handles: Vec<Box<dyn PortForwardHandle>>) {
        if handles.is_empty() {
            return;
        }
        let mut guard = self.port_forward_stopping.lock();
        guard.retain(|jh| !jh.is_finished());
        let slot = Arc::new(parking_lot::Mutex::new(Some(handles)));
        let slot_bg = Arc::clone(&slot);
        if let Ok(jh) =
            std::thread::Builder::new().name("tempest-pf-stop".into()).spawn(move || {
                if let Some(handles) = slot_bg.lock().take() {
                    for mut handle in handles {
                        handle.stop();
                    }
                }
            })
        {
            guard.push(jh);
        } else {
            drop(guard);
            if let Some(handles) = slot.lock().take() {
                for mut handle in handles {
                    handle.stop();
                }
            }
        }
    }

    fn cancel_in_flight_start(&mut self, forward_id: &str) {
        if let Some((_, flag)) = self.port_forward_start_cancels.remove(forward_id) {
            flag.store(true, Ordering::Release);
        }
    }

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
                    self.port_forward_waiters.entry(id).or_default().push((
                        updated.attempt_id,
                        tx,
                        true,
                    ));
                    self.sync_worktree_browser_forwards(worktree, cx);
                    cx.notify();
                    return rx;
                }
                ForwardState::HostDisconnected => {
                    // Host is now connected; bump attempt via reconnect and restart.
                    let restarted =
                        self.port_forwards.on_host_reconnected(&machine, &machine_info.target);
                    let attempt_id =
                        self.port_forwards.get(&id).map_or(updated.attempt_id, |f| f.attempt_id);
                    self.port_forward_waiters
                        .entry(id.clone())
                        .or_default()
                        .push((attempt_id, tx, true));
                    for (rid, ratt) in restarted {
                        self.spawn_start_forward_task(rid, ratt, true, cx);
                    }
                    return rx;
                }
                ForwardState::Broken { .. } => {}
            }
        }

        // Reserve a new entry without doing any network I/O on the main thread.
        let wt_count = self.port_forwards.for_worktree(worktree).count();
        if wt_count >= MAX_FORWARDS_PER_WORKTREE {
            let _ = tx.send(Err(ForwardError::Other {
                detail: format!(
                    "Reached maximum of {MAX_FORWARDS_PER_WORKTREE} active forwards in this worktree."
                ),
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
        let attempt_id = self.port_forwards.get(&id).map_or(1, |f| f.attempt_id);
        self.port_forward_waiters.entry(id.clone()).or_default().push((attempt_id, tx, false));
        self.spawn_start_forward_task(id, attempt_id, false, cx);
        cx.notify();
        rx
    }

    fn spawn_start_forward_task(
        &mut self,
        forward_id: String,
        attempt_id: u64,
        navigate_tabs_on_active: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(fwd) = self.port_forwards.get(&forward_id).cloned() else {
            return;
        };
        if fwd.attempt_id != attempt_id {
            return;
        }
        // Cancel any previous in-flight start for this forward ID.
        self.cancel_in_flight_start(&forward_id);
        let cancel = Arc::new(AtomicBool::new(false));
        self.port_forward_start_cancels
            .insert(forward_id.clone(), (attempt_id, Arc::clone(&cancel)));

        // Exclude this forward's own tentative port from the claimed set passed
        // to the background picker so it can try its own preferred port first.
        let mut claimed = self.port_forwards.claimed_local_ports();
        claimed.remove(&fwd.local_port);
        let backend = Arc::clone(&self.port_forward_backend);
        let tracker = Arc::clone(&self.port_forward_tracker);
        let host = fwd.machine.clone();
        let target = fwd.target.clone();
        let remote_port = fwd.remote_port;
        let preferred_local = Some(fwd.local_port);
        let worktree = fwd.worktree.clone();
        let cancel_bg = Arc::clone(&cancel);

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
                        cancel_bg,
                        tracker,
                    )
                })
                .await;

            let _ = this.update(cx, |core, cx| {
                // Only clear our own attempt's cancel slot.
                if core
                    .port_forward_start_cancels
                    .get(&forward_id)
                    .is_some_and(|(a, _)| *a == attempt_id)
                {
                    core.port_forward_start_cancels.remove(&forward_id);
                }
                // Verify this exact attempt is still the current one and wanted.
                let current_entry = core.port_forwards.get(&forward_id).cloned();
                let still_wanted = current_entry.as_ref().is_some_and(|f| {
                    f.attempt_id == attempt_id
                        && f.target == fwd.target
                        && matches!(
                            f.state,
                            ForwardState::Starting | ForwardState::Reconnecting { .. }
                        )
                        && core.machines.iter().any(|m| m.name == f.machine && m.is_connected())
                });
                match started {
                    Ok(handle) => {
                        if !still_wanted {
                            core.spawn_stop_handles_tracked(vec![handle]);
                            core.resolve_forward_waiters_for_attempt(
                                &forward_id,
                                attempt_id,
                                Err(ForwardError::Cancelled),
                            );
                            return;
                        }
                        // Revalidate per-host agent opt-out before publishing an
                        // agent-initiated forward as Active.
                        if let Some(entry) = &current_entry
                            && matches!(entry.started_by, ForwardInitiator::Agent { .. })
                            && !core.host_folders.allows_agent_port_forwards(&entry.machine)
                        {
                            core.spawn_stop_handles_tracked(vec![handle]);
                            core.port_forwards.remove(&forward_id);
                            core.resolve_forward_waiters_for_attempt(
                                &forward_id,
                                attempt_id,
                                Err(ForwardError::DisabledForHost { host: entry.machine.clone() }),
                            );
                            core.sync_worktree_browser_forwards(&worktree, cx);
                            cx.notify();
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
                            core.spawn_stop_handles_tracked(vec![handle]);
                            let err = ForwardError::LocalPortTaken {
                                local_port,
                                detail: "another forward claimed this local port concurrently"
                                    .to_owned(),
                            };
                            core.port_forwards.mark_broken(&forward_id, attempt_id, err.clone());
                            core.resolve_forward_waiters_for_attempt(
                                &forward_id,
                                attempt_id,
                                Err(err),
                            );
                            core.sync_worktree_browser_forwards(&worktree, cx);
                            cx.notify();
                            return;
                        }
                        if let Some(old) =
                            core.port_forward_handles.lock().insert(forward_id.clone(), handle)
                        {
                            core.spawn_stop_handles_tracked(vec![old]);
                        }
                        if !core.port_forwards.mark_active(
                            &forward_id,
                            attempt_id,
                            local_port,
                            ipv6_bound,
                            Instant::now(),
                        ) {
                            if let Some(h) = core.port_forward_handles.lock().remove(&forward_id) {
                                core.spawn_stop_handles_tracked(vec![h]);
                            }
                            return;
                        }
                        core.port_forward_reconnect_attempts.remove(&forward_id);
                        if let Some(active) = core.port_forwards.get(&forward_id).cloned() {
                            // Update allowlist synchronously BEFORE navigating tabs or resolving waiters.
                            core.sync_worktree_loopback_scopes_now(&worktree, cx);
                            core.resolve_forward_waiters_for_attempt(
                                &forward_id,
                                attempt_id,
                                Ok(active.clone()),
                            );
                            core.sync_worktree_browser_forwards(&worktree, cx);
                            if navigate_tabs_on_active {
                                core.navigate_forward_tabs(&active, cx);
                            }
                        }
                        cx.notify();
                    }
                    Err(err) => {
                        if still_wanted {
                            core.port_forwards.mark_broken(&forward_id, attempt_id, err.clone());
                            core.sync_worktree_loopback_scopes_now(&worktree, cx);
                            core.sync_worktree_browser_forwards(&worktree, cx);
                        }
                        core.resolve_forward_waiters_for_attempt(&forward_id, attempt_id, Err(err));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Resolve ONLY waiters that registered for `attempt_id`, leaving any waiters
    /// belonging to a newer disconnect/reconnect attempt untouched.
    fn resolve_forward_waiters_for_attempt(
        &mut self,
        forward_id: &str,
        attempt_id: u64,
        result: Result<PortForward, ForwardError>,
    ) {
        let Some(mut waiters) = self.port_forward_waiters.remove(forward_id) else {
            return;
        };
        let mut keep = Vec::new();
        for (w_attempt, tx, reused) in waiters.drain(..) {
            if w_attempt == attempt_id {
                let _ = tx.send(result.clone().map(|f| (f, reused)));
            } else {
                keep.push((w_attempt, tx, reused));
            }
        }
        if !keep.is_empty() {
            self.port_forward_waiters.insert(forward_id.to_owned(), keep);
        }
    }

    fn resolve_all_forward_waiters(
        &mut self,
        forward_id: &str,
        result: Result<PortForward, ForwardError>,
    ) {
        if let Some(waiters) = self.port_forward_waiters.remove(forward_id) {
            for (_, tx, reused) in waiters {
                let _ = tx.send(result.clone().map(|f| (f, reused)));
            }
        }
    }

    /// Stop and remove a single forward by id.
    ///
    /// Revokes the worktree's loopback allowlist BEFORE sending stop to the SSH
    /// child so an agent tab can never race against a newly unbound Mac port.
    pub(super) fn stop_port_forward(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<PortForward> {
        self.cancel_in_flight_start(id);
        let removed = self.port_forwards.remove(id)?;
        self.port_forward_reconnect_attempts.remove(id);
        // Revoke loopback scope and suspend open tabs BEFORE tearing down SSH.
        self.sync_worktree_loopback_scopes_now(&removed.worktree, cx);
        self.suspend_forward_tabs(&removed.tabs, cx);
        self.sync_worktree_browser_forwards(&removed.worktree, cx);
        self.resolve_all_forward_waiters(
            id,
            Err(ForwardError::Other { detail: "Port forward was stopped.".to_owned() }),
        );
        if let Some(handle) = self.port_forward_handles.lock().remove(id) {
            self.spawn_stop_handles_tracked(vec![handle]);
        }
        cx.notify();
        Some(removed)
    }

    /// Called when the user disables "Allow agents to forward ports" for `machine`:
    /// immediately cancels any in-flight `Starting` agent-initiated forwards while
    /// preserving manual/user-initiated forwards.
    pub(super) fn on_agent_port_forwards_disabled(
        &mut self,
        machine: &str,
        cx: &mut Context<Self>,
    ) {
        let cancelled_ids = self.port_forwards.cancel_pending_agent_starts(machine);
        let mut to_stop = Vec::new();
        for id in &cancelled_ids {
            self.cancel_in_flight_start(id);
            self.resolve_all_forward_waiters(
                id,
                Err(ForwardError::DisabledForHost { host: machine.to_owned() }),
            );
            if let Some(handle) = self.port_forward_handles.lock().remove(id) {
                to_stop.push(handle);
            }
        }
        self.spawn_stop_handles_tracked(to_stop);
        if !cancelled_ids.is_empty() {
            cx.notify();
        }
    }

    /// Capture all active, starting, and stopping port forwards for asynchronous
    /// parallel reaping inside `cx.on_app_quit` — never blocking the GPUI main
    /// thread and never orphaning in-flight SSH children.
    pub(super) fn take_port_forwards_for_quit(&mut self) -> Box<dyn FnOnce() + Send + 'static> {
        let ids = self.port_forwards.clear();
        for id in ids {
            self.resolve_all_forward_waiters(
                &id,
                Err(ForwardError::Other { detail: "Tempest is quitting.".to_owned() }),
            );
        }
        for (_, (_, flag)) in self.port_forward_start_cancels.drain() {
            flag.store(true, Ordering::Release);
        }
        for map in self.remote_browser_rpc_cancel.values() {
            for flag in map.values() {
                flag.store(true, Ordering::Release);
            }
        }
        self.remote_browser_rpc_cancel.clear();
        self.remote_browser_grants.clear();
        let handles: Vec<Box<dyn PortForwardHandle>> =
            self.port_forward_handles.lock().drain().map(|(_, h)| h).collect();
        let stopping: Vec<std::thread::JoinHandle<()>> =
            self.port_forward_stopping.lock().drain(..).collect();
        let tracker = Arc::clone(&self.port_forward_tracker);

        Box::new(move || {
            // Reap all active handles in parallel so N tunnels don't multiply wait times.
            let mut stop_threads = Vec::with_capacity(handles.len());
            for handle in handles {
                let slot = Arc::new(parking_lot::Mutex::new(Some(handle)));
                let slot_bg = Arc::clone(&slot);
                match std::thread::Builder::new().name("tempest-pf-quit".into()).spawn(move || {
                    if let Some(mut h) = slot_bg.lock().take() {
                        h.stop();
                    }
                }) {
                    Ok(jh) => stop_threads.push(jh),
                    Err(_) => {
                        if let Some(mut h) = slot.lock().take() {
                            h.stop();
                        }
                    }
                }
            }
            for jh in stop_threads {
                let _ = jh.join();
            }
            for jh in stopping {
                let _ = jh.join();
            }
            // Wait briefly for any cancelled in-flight startups to finish reaping.
            let deadline = Instant::now() + Duration::from_millis(600);
            while tracker.active_count() > 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            // Final safety net: SIGKILL any straggling tracked process groups.
            tracker.kill_all_now();
        })
    }

    /// Non-blocking emergency teardown for `Drop` (never sleeps or joins threads).
    pub(super) fn kill_port_forwards_on_drop(&mut self) {
        self.port_forwards.clear();
        for (_, (_, flag)) in self.port_forward_start_cancels.drain() {
            flag.store(true, Ordering::Release);
        }
        for map in self.remote_browser_rpc_cancel.values() {
            for flag in map.values() {
                flag.store(true, Ordering::Release);
            }
        }
        self.remote_browser_rpc_cancel.clear();
        self.port_forward_tracker.kill_all_now();
        // Drop remaining fake/test handles immediately; real SshTunnels were
        // already killed via process-group SIGKILL above so try_wait returns fast.
        let handles: Vec<Box<dyn PortForwardHandle>> =
            self.port_forward_handles.lock().drain().map(|(_, h)| h).collect();
        drop(handles);
    }

    /// Called when `machine` disconnects in herdr-core.
    pub(super) fn on_host_disconnected_forwards(&mut self, machine: &str, cx: &mut Context<Self>) {
        if let Some(flags) = self.remote_browser_rpc_cancel.remove(machine) {
            for flag in flags.into_values() {
                flag.store(true, Ordering::Release);
            }
        }
        let affected_worktrees: HashSet<String> =
            self.port_forwards.for_machine(machine).map(|f| f.worktree.clone()).collect();
        let affected_tabs: BTreeSet<String> =
            self.port_forwards.for_machine(machine).flat_map(|f| f.tabs.iter().cloned()).collect();
        let (kept, removed) = self.port_forwards.on_host_disconnected(machine);
        for id in kept.iter().chain(removed.iter()) {
            self.cancel_in_flight_start(id);
            self.port_forward_reconnect_attempts.remove(id);
        }
        // Revoke allowlist and suspend open tabs BEFORE stopping SSH handles.
        for wt in &affected_worktrees {
            self.sync_worktree_loopback_scopes_now(wt, cx);
        }
        self.suspend_forward_tabs(&affected_tabs, cx);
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
            self.resolve_all_forward_waiters(
                id,
                Err(ForwardError::HostUnreachable {
                    host: machine.to_owned(),
                    detail: "SSH host disconnected.".to_owned(),
                }),
            );
        }
        self.spawn_stop_handles_tracked(to_stop);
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
            .filter_map(|(id, _)| self.port_forwards.get(id).map(|f| f.worktree.clone()))
            .collect();
        for (id, attempt_id) in to_restart {
            self.spawn_start_forward_task(id, attempt_id, true, cx);
        }
        for wt in affected_worktrees {
            self.sync_worktree_browser_forwards(&wt, cx);
        }
        cx.notify();
    }

    /// Stop and remove all forwards and remote browser grants belonging to a
    /// worktree being archived/forgotten.
    pub(super) fn on_worktree_forgotten_forwards(
        &mut self,
        worktree: &str,
        cx: &mut Context<Self>,
    ) {
        self.remote_browser_grants.retain(|_, g| g.worktree != worktree);
        let ids = self.port_forwards.remove_worktree(worktree);
        for id in &ids {
            self.cancel_in_flight_start(id);
            self.port_forward_reconnect_attempts.remove(id);
        }
        self.sync_worktree_loopback_scopes_now(worktree, cx);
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
            self.resolve_all_forward_waiters(
                id,
                Err(ForwardError::Other { detail: "Worktree was closed.".to_owned() }),
            );
        }
        self.spawn_stop_handles_tracked(to_stop);
        if !ids.is_empty() {
            cx.notify();
        }
    }

    /// Stop and remove all forwards and remote browser grants belonging to a
    /// machine being removed or whose SSH target changed.
    pub(super) fn on_machine_removed_forwards(&mut self, machine: &str, cx: &mut Context<Self>) {
        if let Some(flags) = self.remote_browser_rpc_cancel.remove(machine) {
            for flag in flags.into_values() {
                flag.store(true, Ordering::Release);
            }
        }
        self.remote_browser_grants.retain(|_, g| g.machine != machine);
        self.remote_browser_rpc_responses.remove(machine);
        let affected_worktrees: HashSet<String> =
            self.port_forwards.for_machine(machine).map(|f| f.worktree.clone()).collect();
        let affected_tabs: BTreeSet<String> =
            self.port_forwards.for_machine(machine).flat_map(|f| f.tabs.iter().cloned()).collect();
        let ids = self.port_forwards.remove_machine(machine);
        for id in &ids {
            self.cancel_in_flight_start(id);
            self.port_forward_reconnect_attempts.remove(id);
        }
        for wt in &affected_worktrees {
            self.sync_worktree_loopback_scopes_now(wt, cx);
        }
        self.suspend_forward_tabs(&affected_tabs, cx);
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
            self.resolve_all_forward_waiters(
                id,
                Err(ForwardError::HostUnreachable {
                    host: machine.to_owned(),
                    detail: "SSH host was removed or its target changed.".to_owned(),
                }),
            );
        }
        self.spawn_stop_handles_tracked(to_stop);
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

    /// Run one supervisor sweep: reap idle forwards past the grace period,
    /// sweep expired remote RPC response docs, and check active handles off
    /// the main thread for unexpected exits or remote channel failures.
    pub(super) fn tick_port_forwards(&mut self, now: Instant, cx: &mut Context<Self>) {
        // Prune completed background stop threads.
        self.port_forward_stopping.lock().retain(|jh| !jh.is_finished());
        // Sweep any unconsumed remote browser RPC response docs past TTL.
        self.sweep_stale_remote_rpc_responses(now, cx);

        if self.port_forwards.is_empty() {
            return;
        }
        let open_tabs: HashSet<String> = self
            .trees
            .values()
            .chain(self.windows.iter().filter_map(|w| w.detached_tree.as_ref()))
            .chain(self.pending_detached_trees.values().map(|p| &p.tree))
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

        // Snapshot active forwards (tagged with `attempt_id`) to poll off the main thread.
        let active_meta: Vec<(String, u64, String, String, u16)> = self
            .port_forwards
            .all()
            .filter(|f| matches!(f.state, ForwardState::Active))
            .map(|f| {
                (f.id.clone(), f.attempt_id, f.worktree.clone(), f.machine.clone(), f.remote_port)
            })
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
                    for (id, attempt_id, worktree, machine, remote_port) in active_meta {
                        let Some(handle) = handles.get_mut(&id) else {
                            continue;
                        };
                        if let Some(err) = handle.try_poll_exit(&machine, remote_port) {
                            handles.remove(&id);
                            exited.push((id, attempt_id, worktree, machine, err));
                        } else if let Some(warn) = handle.poll_runtime_error(&machine, remote_port)
                        {
                            warnings.push((id, attempt_id, worktree, warn.to_string()));
                        }
                    }
                    (exited, warnings)
                })
                .await;

            let _ = this.update(cx, |core, cx| {
                let (exited, warnings) = poll_results;
                let mut touched_worktrees = HashSet::new();
                for (id, attempt_id, worktree, warning) in warnings {
                    if core.port_forwards.get(&id).is_some_and(|f| f.attempt_id == attempt_id) {
                        core.port_forwards.set_runtime_warning(&id, Some(warning));
                        touched_worktrees.insert(worktree);
                    }
                }
                for (id, attempt_id, worktree, machine, err) in exited {
                    let Some(entry) = core.port_forwards.get(&id).cloned() else {
                        continue;
                    };
                    if entry.attempt_id != attempt_id {
                        continue;
                    }
                    let connected =
                        core.machines.iter().any(|m| m.name == machine && m.is_connected());
                    let retryable = connected
                        && !matches!(
                            err,
                            ForwardError::AuthRequired { .. }
                                | ForwardError::HostForwardingDisabled { .. }
                                | ForwardError::InvalidDestination { .. }
                                | ForwardError::UnsupportedTransport { .. }
                                | ForwardError::DisabledForHost { .. }
                        );
                    let current_attempt =
                        core.port_forward_reconnect_attempts.get(&id).copied().unwrap_or(0);
                    let has_tabs_or_manual = !entry.tabs.is_empty() || entry.manual;
                    // Suspend open tabs immediately while the tunnel is down so
                    // refresh cannot hit a reassigned occupant of the old port.
                    core.suspend_forward_tabs(&entry.tabs, cx);
                    if retryable && has_tabs_or_manual && current_attempt < MAX_RECONNECT_ATTEMPTS {
                        let next_attempt = current_attempt + 1;
                        core.port_forward_reconnect_attempts.insert(id.clone(), next_attempt);
                        if let Some(new_attempt_id) =
                            core.port_forwards.mark_reconnecting(&id, attempt_id, next_attempt)
                        {
                            core.sync_worktree_loopback_scopes_now(&worktree, cx);
                            // Navigate attached tabs to the confirmed replacement
                            // endpoint when recovery succeeds (handles port remap).
                            core.spawn_start_forward_task(id, new_attempt_id, true, cx);
                        }
                    } else if !connected {
                        core.on_host_disconnected_forwards(&machine, cx);
                    } else {
                        core.port_forward_reconnect_attempts.remove(&id);
                        core.port_forwards.mark_broken(&id, attempt_id, err);
                        core.sync_worktree_loopback_scopes_now(&worktree, cx);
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

    fn sweep_stale_remote_rpc_responses(&mut self, now: Instant, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let mut stale: Vec<(String, String, String, usize)> = Vec::new();
        for (machine, list) in &mut self.remote_browser_rpc_responses {
            let target = self
                .machines
                .iter()
                .find(|m| m.name == *machine && m.is_connected())
                .map(|m| m.target.clone());
            list.retain(|(req_id, chunks, created_at)| {
                if now.saturating_duration_since(*created_at) >= REMOTE_RPC_RESPONSE_TTL {
                    if let Some(t) = &target {
                        stale.push((machine.clone(), t.clone(), req_id.clone(), *chunks));
                    }
                    false
                } else {
                    true
                }
            });
        }
        self.remote_browser_rpc_responses.retain(|_, list| !list.is_empty());
        if stale.is_empty() {
            return;
        }
        cx.background_executor()
            .spawn(async move {
                let client = host.client();
                for (machine, expected_target, req_id, chunks) in stale {
                    if !verify_machine_target_live(client, &machine, &expected_target) {
                        continue;
                    }
                    let resp_doc = remote_rpc_response_doc(&req_id);
                    if let Ok((val, ver)) = client.doc_get(Some(&machine), &resp_doc)
                        && !val.is_null()
                    {
                        let _ = client.doc_set(Some(&machine), &resp_doc, Value::Null, ver);
                    }
                    for idx in 0..chunks {
                        let cname = remote_rpc_chunk_doc(&req_id, idx);
                        if let Ok((cval, cver)) = client.doc_get(Some(&machine), &cname)
                            && !cval.is_null()
                        {
                            let _ = client.doc_set(Some(&machine), &cname, Value::Null, cver);
                        }
                    }
                }
            })
            .detach();
    }

    fn browser_tab_ids_for_worktree(&self, worktree: &str) -> Vec<String> {
        self.trees
            .get(worktree)
            .into_iter()
            .chain(self.windows.iter().filter_map(|w| {
                (w.worktree.as_deref() == Some(worktree)).then_some(w.detached_tree.as_ref())?
            }))
            .chain(
                self.pending_detached_trees
                    .values()
                    .filter_map(|p| (p.worktree == worktree).then_some(&p.tree)),
            )
            .flat_map(|tree| tree.all_panes())
            .flat_map(|pane| pane.tabs.iter())
            .filter(|tab| tab.kind == PaneTabKind::Browser)
            .map(|tab| tab.id.clone())
            .collect()
    }

    /// Synchronously update `NavigationGate::allowed_loopback_endpoints` (and
    /// schedule `WKContentRuleList` recompilation) on every `BrowserView` of
    /// `worktree` WITHOUT notifying or re-entering `AppView`. Called BEFORE
    /// tearing down an SSH handle so grants are strictly revoked before unbind.
    pub(super) fn sync_worktree_loopback_scopes_now(&self, worktree: &str, cx: &mut Context<Self>) {
        if !hosts::is_host_path(worktree) {
            return;
        }
        let endpoints = self.port_forwards.allowed_loopback_endpoints_for_worktree(worktree);
        let tab_ids = self.browser_tab_ids_for_worktree(worktree);
        for tab_id in tab_ids {
            let Some(view) = self.browsers.get(&tab_id).cloned() else {
                continue;
            };
            let has_badge = self.port_forwards.find_for_tab(&tab_id).is_some();
            view.update(cx, |view, _| {
                if view.control_state().is_isolated_agent_tab()
                    || has_badge
                    || view.forward_badge().is_some()
                {
                    view.set_allowed_loopback_endpoints(Some(endpoints.clone()));
                }
            });
        }
    }

    /// Update `ForwardBadge` and `NavigationGate::allowed_loopback_endpoints` on
    /// every `BrowserView` belonging to `worktree` via `cx.defer`.
    pub(super) fn sync_worktree_browser_forwards(&self, worktree: &str, cx: &mut Context<Self>) {
        let is_host = hosts::is_host_path(worktree);
        let allowed_endpoints =
            is_host.then(|| self.port_forwards.allowed_loopback_endpoints_for_worktree(worktree));
        let tab_ids = self.browser_tab_ids_for_worktree(worktree);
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
                    let confined = view.control_state().is_isolated_agent_tab() || badge.is_some();
                    if is_host && confined {
                        view.set_allowed_loopback_endpoints(allowed_endpoints.clone());
                    } else if !is_host {
                        view.set_allowed_loopback_endpoints(None);
                    }
                    view.set_forward_badge(badge, cx);
                });
            }
        });
    }

    fn suspend_forward_tabs(&self, tabs: &BTreeSet<String>, cx: &mut Context<Self>) {
        let targets: Vec<_> = tabs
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
        cx.defer(move |cx| {
            for (handle, view) in targets {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.suspend_for_forward_drop(window, cx));
                });
            }
        });
    }

    fn navigate_forward_tabs(&self, fwd: &PortForward, cx: &mut Context<Self>) {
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
        let remote_port = fwd.remote_port;
        let local_port = fwd.local_port;
        let ipv6_bound = fwd.ipv6_bound;
        cx.defer(move |cx| {
            for (handle, view) in targets {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.navigate_to_forward_endpoint(
                            remote_port,
                            local_port,
                            ipv6_bound,
                            window,
                            cx,
                        );
                    });
                });
            }
        });
    }

    /// Handle an incoming `tempest.browser-rpc` label event from a remote SSH
    /// host (`machine`), authenticating the caller strictly via a Mac-minted
    /// HMAC-SHA256 capability (`TEMPEST_BROWSER_TOKEN`, never trusting mutable
    /// remote `herdr-core` terminal labels for worktree or agent identity).
    pub(super) fn handle_remote_browser_rpc(
        &mut self,
        machine: String,
        req_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let Some(expected_target) = self
            .machines
            .iter()
            .find(|m| m.name == machine && m.is_connected())
            .map(|m| m.target.clone())
        else {
            return;
        };
        let seen = self.remote_browser_rpc_seen.entry(machine.clone()).or_default();
        if seen.contains(&req_id) {
            return;
        }
        if seen.len() >= MAX_SEEN_RPC_IDS_PER_GRANT {
            seen.pop_front();
        }
        seen.push_back(req_id.clone());

        let cancelled = Arc::new(AtomicBool::new(false));
        self.remote_browser_rpc_cancel
            .entry(machine.clone())
            .or_default()
            .insert(req_id.clone(), Arc::clone(&cancelled));

        cx.spawn(async move |this, cx| {
            let req_doc = remote_rpc_request_doc(&req_id);
            let resp_doc = remote_rpc_response_doc(&req_id);
            let host_read = host.clone();
            let machine_read = machine.clone();
            let target_read = expected_target.clone();
            let req_doc_read = req_doc.clone();
            let resp_doc_ack = resp_doc.clone();
            let cancel_read = Arc::clone(&cancelled);

            // Step 1: Fetch and delete the signed request envelope from the host core,
            // verifying the machine target has not changed or disconnected.
            let fetched: Result<(SignedRemoteRpcEnvelope, u64), Option<BrowserError>> = cx
                .background_executor()
                .spawn(async move {
                    if cancel_read.load(Ordering::Acquire) {
                        return Err(None);
                    }
                    let client = host_read.client();
                    if !verify_machine_target_live(client, &machine_read, &target_read) {
                        return Err(None);
                    }
                    let (val, ver) =
                        client.doc_get(Some(&machine_read), &req_doc_read).map_err(|_| None)?;
                    if val.is_null() {
                        return Err(None);
                    }
                    let _ = client.doc_set(Some(&machine_read), &req_doc_read, Value::Null, ver);
                    let raw = serde_json::to_string(&val).unwrap_or_default();
                    if raw.len() > MAX_RPC_LINE_BYTES + 2048 {
                        return Err(Some(BrowserError::bad_request(
                            "Browser RPC request exceeded size limit.",
                        )));
                    }
                    let signed: SignedRemoteRpcEnvelope =
                        serde_json::from_value(val).map_err(|err| {
                            Some(BrowserError::new(
                                401,
                                "unauthorized",
                                format!("Unsigned or malformed remote browser RPC request: {err}"),
                            ))
                        })?;
                    if cancel_read.load(Ordering::Acquire)
                        || !verify_machine_target_live(client, &machine_read, &target_read)
                    {
                        return Err(None);
                    }
                    let ack_ver = client
                        .doc_set(Some(&machine_read), &resp_doc_ack, json!({ "status": "ack" }), 0)
                        .unwrap_or(1);
                    Ok((signed, ack_ver))
                })
                .await;

            let (signed, ack_ver) = match fetched {
                Ok(pair) => pair,
                Err(Some(err)) => {
                    let resp = RpcResponse::err(Value::Null, err);
                    let chunks = write_remote_rpc_response(
                        host,
                        machine.clone(),
                        expected_target,
                        req_id.clone(),
                        resp_doc,
                        0,
                        resp,
                        Arc::clone(&cancelled),
                        cx,
                    )
                    .await;
                    let _ = this.update(cx, |core, _| {
                        core.finish_remote_rpc_bookkeeping(&machine, &req_id, chunks);
                    });
                    return;
                }
                Err(None) => {
                    let _ = this.update(cx, |core, _| {
                        core.finish_remote_rpc_bookkeeping(&machine, &req_id, None);
                    });
                    return;
                }
            };

            // Step 2: Cryptographically verify `grant_id` + single-use HMAC-SHA256
            // against `AppCore::remote_browser_grants` (never trusting remote labels).
            let auth_result: Result<(RemoteBrowserCaller, RpcRequest), BrowserError> = this
                .update(cx, |core, _| {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(BrowserError::new(
                            503,
                            "host_disconnected",
                            "SSH host disconnected before request could be processed.",
                        ));
                    }
                    if core.machine_target(&machine) != Some(expected_target.as_str()) {
                        return Err(BrowserError::new(
                            401,
                            "unauthorized",
                            "SSH host registration changed; start a new terminal session.",
                        ));
                    }
                    if signed.payload.len() > MAX_RPC_LINE_BYTES {
                        return Err(BrowserError::bad_request(
                            "Browser RPC request exceeded size limit.",
                        ));
                    }
                    let Some(grant) = core.remote_browser_grants.get_mut(&signed.grant_id) else {
                        return Err(BrowserError::new(
                            401,
                            "unauthorized",
                            "Browser session capability is unknown or expired. Start a new agent or shell tab in this host worktree.",
                        ));
                    };
                    if grant.machine != machine || grant.machine_target != expected_target {
                        return Err(BrowserError::new(
                            401,
                            "unauthorized",
                            "Browser session capability does not belong to this SSH host.",
                        ));
                    }
                    if grant.seen_req_ids.contains(&req_id) {
                        return Err(BrowserError::new(
                            401,
                            "unauthorized",
                            "Replayed browser RPC request id rejected.",
                        ));
                    }
                    if !verify_remote_rpc_mac(&grant.secret_hex, &req_id, &signed.payload, &signed.mac)
                    {
                        return Err(BrowserError::new(
                            401,
                            "unauthorized",
                            "Invalid browser session capability signature.",
                        ));
                    }
                    let worktree = grant.worktree.clone();
                    let identity = RemoteBrowserCaller {
                        machine: grant.machine.clone(),
                        worktree: worktree.clone(),
                        terminal_id: grant.terminal_id.clone(),
                        agent_id: grant.agent_id.clone(),
                        agent_label: grant.agent_label.clone(),
                    };
                    if grant.seen_req_ids.len() >= MAX_SEEN_RPC_IDS_PER_GRANT {
                        grant.seen_req_ids.pop_front();
                    }
                    grant.seen_req_ids.push_back(req_id.clone());
                    if core.host_folders.find(&worktree).is_none() {
                        return Err(BrowserError::forbidden(
                            "worktree_not_found",
                            "This SSH host worktree is no longer open in Tempest.",
                        ));
                    }
                    let envelope: RpcRequest = serde_json::from_str(&signed.payload).map_err(|err| {
                        BrowserError::bad_request(format!(
                            "Malformed remote browser RPC request: {err}"
                        ))
                    })?;
                    Ok((identity, envelope))
                })
                .unwrap_or_else(|_| {
                    Err(BrowserError::new(
                        503,
                        "app_shutting_down",
                        "Tempest closed before processing the browser request.",
                    ))
                });

            let (remote_identity, envelope) = match auth_result {
                Ok(pair) => pair,
                Err(err) => {
                    let resp = RpcResponse::err(Value::Null, err);
                    let chunks = write_remote_rpc_response(
                        host,
                        machine.clone(),
                        expected_target,
                        req_id.clone(),
                        resp_doc,
                        ack_ver,
                        resp,
                        Arc::clone(&cancelled),
                        cx,
                    )
                    .await;
                    let _ = this.update(cx, |core, _| {
                        core.finish_remote_rpc_bookkeeping(&machine, &req_id, chunks);
                    });
                    return;
                }
            };

            let request =
                match BrowserRequest::from_method_and_params(&envelope.method, envelope.params) {
                    Ok(req) => req,
                    Err(err) => {
                        let resp = RpcResponse::err(envelope.id, err);
                        let chunks = write_remote_rpc_response(
                            host,
                            machine.clone(),
                            expected_target,
                            req_id.clone(),
                            resp_doc,
                            ack_ver,
                            resp,
                            Arc::clone(&cancelled),
                            cx,
                        )
                        .await;
                        let _ = this.update(cx, |core, _| {
                            core.finish_remote_rpc_bookkeeping(&machine, &req_id, chunks);
                        });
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
                cancelled: Arc::clone(&cancelled),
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
            let chunks = write_remote_rpc_response(
                host,
                machine.clone(),
                expected_target,
                req_id.clone(),
                resp_doc,
                ack_ver,
                rpc_resp,
                Arc::clone(&cancelled),
                cx,
            )
            .await;
            let _ = this.update(cx, |core, _| {
                core.finish_remote_rpc_bookkeeping(&machine, &req_id, chunks);
            });
        })
        .detach();
    }

    fn finish_remote_rpc_bookkeeping(
        &mut self,
        machine: &str,
        req_id: &str,
        published_chunks: Option<usize>,
    ) {
        if let Some(map) = self.remote_browser_rpc_cancel.get_mut(machine) {
            map.remove(req_id);
            if map.is_empty() {
                self.remote_browser_rpc_cancel.remove(machine);
            }
        }
        if let Some(chunks) = published_chunks {
            self.remote_browser_rpc_responses.entry(machine.to_owned()).or_default().push((
                req_id.to_owned(),
                chunks,
                Instant::now(),
            ));
        }
    }
}

/// Publish a remote browser RPC response back to `machine`, checking BOTH the
/// per-RPC `cancelled` flag AND the live `herdr-core` `machine -> expected_target`
/// binding before EVERY write so a slow response can never leak onto a rebound
/// replacement machine. Returns `Some(chunk_count)` when a response doc was
/// published (0 for single-doc responses), or `None` if cancelled/aborted.
#[allow(clippy::too_many_arguments)]
async fn write_remote_rpc_response(
    host: tempest_term::hosted::SessionHost,
    machine: String,
    expected_target: String,
    req_id: String,
    resp_doc: String,
    ack_ver: u64,
    rpc_resp: RpcResponse,
    cancelled: Arc<AtomicBool>,
    cx: &mut gpui_kit::AsyncApp,
) -> Option<usize> {
    cx.background_executor()
        .spawn(async move {
            if cancelled.load(Ordering::Acquire) {
                return None;
            }
            let client = host.client();
            if !verify_machine_target_live(client, &machine, &expected_target) {
                return None;
            }
            let serialized = match serde_json::to_string(&rpc_resp) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("tempest: failed serializing remote browser RPC response: {err}");
                    return None;
                }
            };
            if serialized.len() <= REMOTE_RPC_MAX_ENCODED_DOC_BYTES {
                if let Ok(val) = serde_json::from_str::<Value>(&serialized) {
                    if cancelled.load(Ordering::Acquire)
                        || !verify_machine_target_live(client, &machine, &expected_target)
                    {
                        return None;
                    }
                    if let Err(err) = client.doc_set(Some(&machine), &resp_doc, val, ack_ver) {
                        eprintln!("tempest: failed writing remote browser RPC reply: {err}");
                        return None;
                    }
                    return Some(0);
                }
                return None;
            }

            // Escape-safe chunking: every chunk's JSON-encoded string size is
            // strictly <= REMOTE_RPC_MAX_ENCODED_DOC_BYTES (< 1 MiB hc cap).
            let Some(chunks) = chunk_remote_rpc_json(&serialized, REMOTE_RPC_MAX_ENCODED_DOC_BYTES)
            else {
                let fallback = RpcResponse::err(
                    rpc_resp.id,
                    BrowserError::new(
                        502,
                        "response_too_large",
                        "Browser response exceeded remote chunk size limit.",
                    ),
                );
                if !cancelled.load(Ordering::Acquire)
                    && verify_machine_target_live(client, &machine, &expected_target)
                    && let Ok(val) = serde_json::to_value(fallback)
                {
                    let _ = client.doc_set(Some(&machine), &resp_doc, val, ack_ver);
                    return Some(0);
                }
                return None;
            };

            let mut written_chunks: Vec<(String, u64)> = Vec::with_capacity(chunks.len());
            let mut write_failed: Option<String> = None;
            for (idx, chunk) in chunks.iter().enumerate() {
                if cancelled.load(Ordering::Acquire)
                    || !verify_machine_target_live(client, &machine, &expected_target)
                {
                    // Do NOT touch docs if the machine was rebound or disconnected.
                    return None;
                }
                let cname = remote_rpc_chunk_doc(&req_id, idx);
                match client.doc_set(Some(&machine), &cname, Value::String(chunk.clone()), 0) {
                    Ok(ver) => written_chunks.push((cname, ver)),
                    Err(err) => {
                        write_failed = Some(format!("chunk {idx} failed: {err}"));
                        break;
                    }
                }
            }

            if let Some(reason) = write_failed {
                eprintln!("tempest: remote browser RPC chunk publication failed ({reason})");
                if !cancelled.load(Ordering::Acquire)
                    && verify_machine_target_live(client, &machine, &expected_target)
                {
                    for (cname, ver) in written_chunks {
                        let _ = client.doc_set(Some(&machine), &cname, Value::Null, ver);
                    }
                    let err_resp = RpcResponse::err(
                        rpc_resp.id,
                        BrowserError::new(
                            502,
                            "remote_publish_failed",
                            format!("Failed publishing browser response to host: {reason}"),
                        ),
                    );
                    if let Ok(val) = serde_json::to_value(err_resp) {
                        let _ = client.doc_set(Some(&machine), &resp_doc, val, ack_ver);
                        return Some(0);
                    }
                }
                return None;
            }

            if cancelled.load(Ordering::Acquire)
                || !verify_machine_target_live(client, &machine, &expected_target)
            {
                return None;
            }
            if let Err(err) = client.doc_set(
                Some(&machine),
                &resp_doc,
                json!({ "chunks": chunks.len(), "totalBytes": serialized.len() }),
                ack_ver,
            ) {
                eprintln!("tempest: failed writing chunked remote browser RPC manifest: {err}");
                if !cancelled.load(Ordering::Acquire)
                    && verify_machine_target_live(client, &machine, &expected_target)
                {
                    for (cname, ver) in written_chunks {
                        let _ = client.doc_set(Some(&machine), &cname, Value::Null, ver);
                    }
                }
                return None;
            }
            Some(chunks.len())
        })
        .await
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
    /// Settings → SSH Hosts or the Host Toolbar menu), dispatching the entire
    /// open operation to whichever primary window owns the target worktree.
    pub(super) fn open_forwarded_in_browser(
        &mut self,
        forward_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (target_worktree, other_owner) = {
            let core = self.core.read(cx);
            let Some(fwd) = core.port_forwards.get(forward_id) else {
                return;
            };
            if !matches!(fwd.state, ForwardState::Active) {
                return;
            }
            let wt = fwd.worktree.clone();
            let owner = core
                .primary_window_for_worktree(&wt)
                .filter(|w| w.id != self.window_id)
                .map(|w| (w.handle, w.view.clone()));
            (wt, owner)
        };

        if let Some((owner_handle, owner_view)) = other_owner {
            let fid = forward_id.to_owned();
            cx.defer(move |cx| {
                let _ = owner_handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = owner_view.update(cx, |app, cx| {
                        app.open_forwarded_in_browser_here(&fid, window, cx);
                    });
                });
            });
            return;
        }

        if self.selected.as_deref() != Some(target_worktree.as_str()) {
            self.select_worktree(&target_worktree, window, cx);
        }
        if self.selected.as_deref() == Some(target_worktree.as_str()) {
            self.open_forwarded_in_browser_here(forward_id, window, cx);
        }
    }

    fn open_forwarded_in_browser_here(
        &mut self,
        forward_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fwd) = self
            .core
            .read(cx)
            .port_forwards
            .get(forward_id)
            .filter(|f| matches!(f.state, ForwardState::Active))
            .cloned()
        else {
            return;
        };
        if self.selected.as_deref() != Some(fwd.worktree.as_str()) {
            return;
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            return;
        };
        let target_worktree = fwd.worktree.clone();
        let mut tab = tempest_core::pane::PaneTab::new(PaneTabKind::Browser, fwd.badge_text());
        // Persist the logical remote URL (not the remapped Mac local port);
        // `sync_browsers` sees the attached active forward and loads `fwd.local_url()`.
        tab.browser_url = Some(format!("http://localhost:{}", fwd.remote_port));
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
        /// When set to `true`, `start_forward` waits until unpaused or `cancel` flips.
        paused: Arc<AtomicBool>,
        /// Next handle's exit error (triggered once on `try_poll_exit`).
        next_exit_error: Arc<Mutex<Option<ForwardError>>>,
        ipv6_bound: bool,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                busy_ports: Arc::new(Mutex::new(BTreeSet::new())),
                fail_with: Arc::new(Mutex::new(None)),
                started_count: Arc::new(AtomicUsize::new(0)),
                stopped_count: Arc::new(AtomicUsize::new(0)),
                paused: Arc::new(AtomicBool::new(false)),
                next_exit_error: Arc::new(Mutex::new(None)),
                ipv6_bound: true,
            }
        }
    }

    struct FakeHandle {
        local_port: u16,
        ipv6_bound: bool,
        stopped_count: Arc<AtomicUsize>,
        exit_error: Arc<Mutex<Option<ForwardError>>>,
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
            self.exit_error.lock().take()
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
            cancel: Arc<AtomicBool>,
            _tracker: Arc<TunnelProcessTracker>,
        ) -> Result<Box<dyn PortForwardHandle>, ForwardError> {
            while self.paused.load(Ordering::Acquire) {
                if cancel.load(Ordering::Acquire) {
                    return Err(ForwardError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if cancel.load(Ordering::Acquire) {
                return Err(ForwardError::Cancelled);
            }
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
                exit_error: Arc::clone(&self.next_exit_error),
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

    #[gpui_kit::test]
    async fn restored_ordinary_and_isolated_tabs_offer_logical_remote_port_never_old_local(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();
        backend.busy_ports.lock().insert(3000); // Forces remap 3000 -> 3001.

        let wt = view.update_in(cx, |app, window, cx| {
            let wt = app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines.push(connected_machine("box", "dev@box"));
                core.host_folders.add("box", "/srv/web").unwrap()
            });
            app.select_worktree(&wt, window, cx);
            app.open_in_browser_tab("", window, cx);
            app.sync_browsers(window, cx);
            wt
        });

        // Ordinary tab: forward remote 3000 (remaps to 3001) and check persisted URL is logical :3000.
        let ord_tab_id = view.update_in(cx, |app, window, cx| {
            let tid = app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone();
            let bv = app.core.read(cx).browsers.get(&tid).unwrap().clone();
            bv.update(cx, |bv, cx| bv.navigate("http://localhost:3000/dash?x=1", window, cx));
            bv.update(cx, |bv, cx| {
                bv.set_forward_offer_starting(cx);
                cx.emit(BrowserViewEvent::AcceptForwardOffer {
                    url: "http://localhost:3000/dash?x=1".into(),
                    remote_port: 3000,
                });
            });
            tid
        });
        eventually(cx, "remapped ordinary tab loads :3001 and persists logical :3000", |cx| {
            view.read_with(cx, |app, cx| {
                let bv = app.core.read(cx).browsers.get(&ord_tab_id).unwrap().read(cx);
                bv.url() == "http://localhost:3001/dash?x=1"
                    && bv.persisted_url() == "http://localhost:3000/dash?x=1"
            })
        });

        // Simulate app relaunch: stop forwards and drop live BrowserViews while keeping
        // saved `PaneTab` entries (both ordinary AND persistent isolated agent tab) with
        // logical remote URLs, while port 3001 is occupied by another service.
        let iso_tab_id = view.update_in(cx, |app, window, cx| {
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let mut iso_tab = tempest_core::pane::PaneTab::new(PaneTabKind::Browser, "Agent");
            iso_tab.browser_url = Some("http://localhost:3000/admin".into());
            iso_tab.browser_isolated = Some(true);
            let iso_id = iso_tab.id.clone();
            app.core.update(cx, |core, cx| {
                let ids: Vec<String> = core.port_forwards.all().map(|f| f.id.clone()).collect();
                for id in ids {
                    core.stop_port_forward(&id, cx);
                }
                core.browsers.clear();
                let tree = core.trees.get(&wt).unwrap().updating_pane(&pane_id, &|pane| {
                    let mut p = pane.clone();
                    if let Some(t) = p.tabs.iter_mut().find(|t| t.id == ord_tab_id) {
                        t.browser_url = Some("http://localhost:3000/dash?x=1".into());
                    }
                    p.tabs.push(iso_tab.clone());
                    p
                });
                core.trees.insert(wt.clone(), tree);
            });
            app.sync_browsers(window, cx);
            iso_id
        });

        // Ordinary restored tab stays blank and offers Forward & Open for remote port 3000.
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let ord_bv = core.browsers.get(&ord_tab_id).unwrap().read(cx);
            assert_eq!(ord_bv.url(), "", "restored ordinary host tab must stay blank");
            let ord_offer =
                ord_bv.forward_offer().expect("restored ordinary tab must offer forward");
            assert_eq!(ord_offer.remote_port, 3000);
            assert_eq!(ord_offer.requested_url, "http://localhost:3000/dash?x=1");
        });

        // Now switch selection to the restored persistent isolated agent tab and sync:
        // it must ALSO stay blank and offer Forward & Open for remote port 3000 (never
        // hitting the old local port 3001).
        view.update_in(cx, |app, window, cx| {
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            app.core.update(cx, |core, _| {
                let tree = core.trees.get(&wt).unwrap().updating_pane(&pane_id, &|pane| {
                    let mut p = pane.clone();
                    p.selected_tab_id = Some(iso_tab_id.clone());
                    p
                });
                core.trees.insert(wt.clone(), tree);
            });
            app.sync_browsers(window, cx);
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let iso_bv = core.browsers.get(&iso_tab_id).unwrap().read(cx);
            assert_eq!(iso_bv.url(), "", "restored isolated agent host tab must stay blank");
            let iso_offer =
                iso_bv.forward_offer().expect("restored isolated tab must offer forward");
            assert_eq!(iso_offer.remote_port, 3000);
            assert_eq!(iso_offer.requested_url, "http://localhost:3000/admin");
        });
    }

    #[gpui_kit::test]
    async fn unexpected_exit_recovery_remaps_and_navigates_tab_with_path(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();

        let (wt, tab_id) = view.update_in(cx, |app, window, cx| {
            let wt = app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines.push(connected_machine("box", "dev@box"));
                core.host_folders.add("box", "/srv/app").unwrap()
            });
            app.select_worktree(&wt, window, cx);
            app.open_in_browser_tab("", window, cx);
            app.sync_browsers(window, cx);
            let tid = app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone();
            let bv = app.core.read(cx).browsers.get(&tid).unwrap().clone();
            bv.update(cx, |bv, cx| {
                bv.set_forward_offer_starting(cx);
                cx.emit(BrowserViewEvent::AcceptForwardOffer {
                    url: "http://localhost:3000/dash?tab=2#sec".into(),
                    remote_port: 3000,
                });
            });
            (wt, tid)
        });

        eventually(cx, "initial forward starts on 3000", |cx| {
            view.read_with(cx, |app, cx| {
                let bv = app.core.read(cx).browsers.get(&tab_id).unwrap().read(cx);
                bv.url() == "http://localhost:3000/dash?tab=2#sec"
            })
        });

        // Occupy local port 3000 on Mac and trigger an unexpected child exit.
        backend.busy_ports.lock().insert(3000);
        *backend.next_exit_error.lock() = Some(ForwardError::HostUnreachable {
            host: "box".into(),
            detail: "connection reset".into(),
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.tick_port_forwards(Instant::now(), cx));
        });

        // Auto-recovery remaps to 3001 and navigates the open tab to 3001 preserving path/query/fragment!
        eventually(cx, "recovery remaps to 3001 and navigates tab with path", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let bv = core.browsers.get(&tab_id).unwrap().read(cx);
                core.port_forwards.find(&wt, 3000).is_some_and(|f| {
                    matches!(f.state, ForwardState::Active) && f.local_port == 3001
                }) && bv.url() == "http://localhost:3001/dash?tab=2#sec"
            })
        });
    }

    #[gpui_kit::test]
    async fn paused_start_cancelled_by_host_opt_out_and_quit_reaps_cleanly(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();
        backend.paused.store(true, Ordering::Release);

        let wt = view.update_in(cx, |app, window, cx| {
            let wt = app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines.push(connected_machine("box", "dev@box"));
                core.host_folders.add("box", "/srv/app").unwrap()
            });
            app.select_worktree(&wt, window, cx);
            wt
        });

        // Start BOTH a user manual forward (3000) and an agent forward (4000) while backend is paused.
        let (mut user_rx, mut agent_rx) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let u = core.ensure_port_forward(&wt, 3000, ForwardInitiator::User, true, None, cx);
                let a = core.ensure_port_forward(
                    &wt,
                    4000,
                    ForwardInitiator::Agent { label: "Claude".into() },
                    false,
                    None,
                    cx,
                );
                // Neither Starting entry may appear in the loopback allowlist yet!
                assert!(core.port_forwards.allowed_loopback_endpoints_for_worktree(&wt).is_empty());
                (u, a)
            })
        });

        // Toggle "Allow agents to forward ports" OFF while both starts are still paused.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.set_allow_agent_port_forwards("box", false);
                core.on_agent_port_forwards_disabled("box", cx);
            });
        });

        // Agent start immediately fails with DisabledForHost; user manual start survives.
        let agent_res = agent_rx.try_recv().unwrap().expect("agent waiter resolved");
        assert!(matches!(agent_res, Err(ForwardError::DisabledForHost { .. })));
        assert!(
            view.read_with(cx, |app, cx| app.core.read(cx).port_forwards.find(&wt, 4000).is_none())
        );
        assert!(
            view.read_with(cx, |app, cx| app.core.read(cx).port_forwards.find(&wt, 3000).is_some())
        );

        // Unpause -> user manual forward becomes Active.
        backend.paused.store(false, Ordering::Release);
        eventually(cx, "user forward becomes active", |_| {
            matches!(user_rx.try_recv(), Ok(Some(Ok(_))))
        });

        // Start another paused forward (5000) and trigger quit reap immediately after Stop.
        backend.paused.store(true, Ordering::Release);
        let _paused_rx = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.ensure_port_forward(&wt, 5000, ForwardInitiator::User, true, None, cx)
            })
        });
        let stopped_before = backend.stopped_count.load(Ordering::Acquire);
        let quit_reap = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.take_port_forwards_for_quit())
        });
        quit_reap();
        assert!(
            backend.stopped_count.load(Ordering::Acquire) > stopped_before,
            "quit reap must stop active handles"
        );
        assert!(view.read_with(cx, |app, cx| app.core.read(cx).port_forwards.is_empty()));
    }

    #[gpui_kit::test]
    async fn remote_browser_rpc_capability_auth_and_rebind_isolation_over_real_hc(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = crate::host_fs::test_support::ScratchHost::start("pf-rpc-auth") else {
            return;
        };
        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();
        let machine = host.machine.clone();
        let far_socket = host.far_socket();
        let live_machines = host.client.machines().unwrap();
        let machine_target = live_machines
            .iter()
            .find(|m| m.name == machine)
            .expect("scratch machine listed")
            .target
            .clone();

        let wt_a_path = format!("ssh://{machine}/srv/wt-a");
        let wt_b_path = format!("ssh://{machine}/srv/wt-b");
        // Start TWO real remote terminals on the SAME far core (one for wt-a, one for wt-b)
        // so both are live on the same host core and routed through `apply_hosted_event`.
        let remote_term = host
            .client
            .run(tempest_hc::RunParams {
                argv: vec!["sh".into(), "-c".into(), "sleep 60".into()],
                cwd: None,
                env: Default::default(),
                labels: std::collections::BTreeMap::from([
                    (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                    (tempest_hc::labels::TERMINAL.to_owned(), "term-a".to_owned()),
                    (tempest_hc::labels::WORKTREE.to_owned(), wt_a_path),
                    (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                ]),
                cols: 80,
                rows: 24,
                on: Some(machine.clone()),
            })
            .expect("start remote terminal a");
        let remote_term_b = host
            .client
            .run(tempest_hc::RunParams {
                argv: vec!["sh".into(), "-c".into(), "sleep 60".into()],
                cwd: None,
                env: Default::default(),
                labels: std::collections::BTreeMap::from([
                    (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                    (tempest_hc::labels::TERMINAL.to_owned(), "term-b".to_owned()),
                    (tempest_hc::labels::WORKTREE.to_owned(), wt_b_path),
                    (tempest_hc::labels::KIND.to_owned(), "codex".to_owned()),
                ]),
                cols: 80,
                rows: 24,
                on: Some(machine.clone()),
            })
            .expect("start remote terminal b");
        let far_term_short = remote_term.address.rsplit('/').next().unwrap().to_owned();

        // Subscribe to real `hc` events from the local core and feed them directly
        // into `AppCore::apply_event` (exact production path).
        let (ev_tx, mut ev_rx) = futures::channel::mpsc::unbounded::<tempest_hc::HcEvent>();
        let initial_terminals = host
            .client
            .subscribe(
                &std::collections::BTreeMap::from([(
                    tempest_hc::labels::OWNER.to_owned(),
                    "1".to_owned(),
                )]),
                move |notice| {
                    if let tempest_hc::HcNotice::Event(ev) = notice {
                        let _ = ev_tx.unbounded_send(ev);
                    }
                },
            )
            .unwrap();

        let (wt_a, wt_b, token_a, token_b) = view.update_in(cx, |app, window, cx| {
            let (wt_a, wt_b, token_a, token_b) = app.core.update(cx, |core, cx| {
                core.host =
                    Some(tempest_term::hosted::SessionHost::from_client(host.client.clone()));
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines = live_machines.clone();
                let wt_a = core.host_folders.add(&machine, "/srv/wt-a").unwrap();
                let wt_b = core.host_folders.add(&machine, "/srv/wt-b").unwrap();
                core.apply_hosted_snapshot(initial_terminals, cx);
                let tok_a = core.mint_remote_browser_grant(
                    &machine,
                    &machine_target,
                    &wt_a,
                    "term-a",
                    "claude",
                    "Claude A".into(),
                );
                let tok_b = core.mint_remote_browser_grant(
                    &machine,
                    &machine_target,
                    &wt_b,
                    "term-b",
                    "codex",
                    "Codex B".into(),
                );
                // Seed a forward in wt_a so we can tell which worktree an RPC saw.
                drop(core.ensure_port_forward(&wt_a, 3000, ForwardInitiator::User, true, None, cx));
                (wt_a, wt_b, tok_a, tok_b)
            });
            app.select_worktree(&wt_b, window, cx);
            app.select_worktree(&wt_a, window, cx);
            (wt_a, wt_b, token_a, token_b)
        });
        eventually(cx, "wt_a forward active", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .port_forwards
                    .find(&wt_a, 3000)
                    .is_some_and(|f| matches!(f.state, ForwardState::Active))
            })
        });

        let view_for_ev = view.clone();
        cx.spawn(async move |mut cx| {
            use futures::StreamExt as _;
            while let Some(ev) = ev_rx.next().await {
                view_for_ev.update(&mut cx, |app, cx| {
                    app.core.update(cx, |core, cx| core.apply_hosted_event(ev, cx));
                });
            }
        })
        .detach();

        // Helper calling the real `tempest_control::browser::BrowserClient::forwards()` on a background thread.
        let call_forwards = |token: String, claimed_wt: String| {
            let sock = far_socket.clone();
            let term = far_term_short.clone();
            std::thread::spawn(move || {
                let client = tempest_control::browser::BrowserClient {
                    socket_path: std::path::PathBuf::from("/nonexistent"),
                    caller: BrowserCaller {
                        worktree_path: Some(claimed_wt),
                        auth_token: Some(token),
                        via_mcp: true,
                        ..Default::default()
                    },
                    on_host: true,
                    hc_socket_override: Some(sock),
                    hc_terminal_override: Some(term),
                };
                client.forwards()
            })
        };

        // 1. Valid token_a succeeds and sees wt_a's forward (port 3000).
        let jh_a = call_forwards(token_a.clone(), wt_a.clone());
        eventually(cx, "real BrowserClient call with token_a completes", |_| jh_a.is_finished());
        let resp_a = jh_a.join().unwrap().expect("token_a should succeed");
        assert_eq!(resp_a.worktree_path, wt_a);
        assert_eq!(resp_a.forwards.len(), 1);
        assert_eq!(resp_a.forwards[0].remote_port, 3000);

        // 2a. Sibling worktree B caller using token_b while claiming wt_a and labeling
        //     term-a's terminal is rejected with `cross_worktree_forbidden`.
        let jh_b_spoof = call_forwards(token_b.clone(), wt_a.clone());
        eventually(cx, "sibling spoof call completes", |_| jh_b_spoof.is_finished());
        let err_b_spoof = jh_b_spoof.join().unwrap().unwrap_err();
        assert_eq!(err_b_spoof.code, "cross_worktree_forbidden");

        // 2b. Sibling worktree B caller using token_b honestly for wt_b — even while
        //     labeling term-a's terminal — is strictly scoped to wt_b (0 forwards, NEVER wt_a!).
        let jh_b = call_forwards(token_b.clone(), wt_b.clone());
        eventually(cx, "sibling call with token_b completes", |_| jh_b.is_finished());
        let resp_b = jh_b.join().unwrap().expect("token_b succeeds scoped to wt_b");
        assert_eq!(resp_b.worktree_path, wt_b, "sibling token must never access wt_a");
        assert!(resp_b.forwards.is_empty());

        // 3. Forged/unknown token with valid format is rejected with `unauthorized`.
        let forged = format!("{}.{}", "abcdef0123456789", "0".repeat(64));
        let jh_forged = call_forwards(forged, wt_a.clone());
        eventually(cx, "forged token call completes", |_| jh_forged.is_finished());
        let err_forged = jh_forged.join().unwrap().unwrap_err();
        assert_eq!(err_forged.code, "unauthorized");

        // 4. Machine target rebind before response publication aborts without writing chunks.
        let wrong_target = format!("{machine_target}-rebound");
        let cancelled = Arc::new(AtomicBool::new(false));
        let rebind_req_id = "deadbeefcafebabe".to_owned();
        let rebind_resp_doc = remote_rpc_response_doc(&rebind_req_id);
        let big_payload = "x".repeat(REMOTE_RPC_MAX_ENCODED_DOC_BYTES + 2048);
        let big_resp = RpcResponse::ok(Value::from(1), json!({ "blob": big_payload }));
        let host_handle = tempest_term::hosted::SessionHost::from_client(host.client.clone());
        let pub_res = cx
            .spawn({
                let machine = machine.clone();
                let rebind_req_id = rebind_req_id.clone();
                let rebind_resp_doc = rebind_resp_doc.clone();
                async move |mut cx| {
                    write_remote_rpc_response(
                        host_handle,
                        machine,
                        wrong_target,
                        rebind_req_id,
                        rebind_resp_doc,
                        0,
                        big_resp,
                        cancelled,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;
        assert!(pub_res.is_none(), "publication must abort when machine target changed");
        let (chunk0, _) =
            host.client.doc_get(Some(&machine), &remote_rpc_chunk_doc(&rebind_req_id, 0)).unwrap();
        assert!(chunk0.is_null(), "rebound machine must receive zero leaked chunks");
        let _ = host.client.kill(&remote_term.address);
        let _ = host.client.remove(&remote_term.address);
        let _ = host.client.kill(&remote_term_b.address);
        let _ = host.client.remove(&remote_term_b.address);
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    async fn webkit_loopback_confinement_blocks_unforwarded_subresource_and_iframe(
        cx: &mut TestAppContext,
    ) {
        use std::io::{Read as _, Write as _};
        use std::net::{Ipv4Addr, TcpListener};

        // Start two real loopback HTTP listeners: one allowed, one unrelated Mac service.
        let blocked_listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            Ok(l) => l,
            Err(_) => return, // Skip cleanly inside strict network-disabled sandboxes.
        };
        let blocked_port = blocked_listener.local_addr().unwrap().port();
        blocked_listener.set_nonblocking(true).unwrap();
        let blocked_hits = Arc::new(AtomicUsize::new(0));
        let stop_servers = Arc::new(AtomicBool::new(false));
        let blocked_hits_bg = Arc::clone(&blocked_hits);
        let stop_blocked = Arc::clone(&stop_servers);
        let blocked_thread = std::thread::spawn(move || {
            while !stop_blocked.load(Ordering::Acquire) {
                match blocked_listener.accept() {
                    Ok((mut s, _)) => {
                        blocked_hits_bg.fetch_add(1, Ordering::AcqRel);
                        let _ = s.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let allowed_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let allowed_port = allowed_listener.local_addr().unwrap().port();
        allowed_listener.set_nonblocking(true).unwrap();
        let allowed_hits = Arc::new(AtomicUsize::new(0));
        let allowed_hits_bg = Arc::clone(&allowed_hits);
        let stop_allowed = Arc::clone(&stop_servers);
        let html = format!(
            "<!doctype html><html><body><h1>Host App</h1>\
             <img src=\"http://127.0.0.1:{blocked_port}/img.png\">\
             <iframe src=\"http://127.0.0.1:{blocked_port}/frame\"></iframe>\
             <script>fetch('http://127.0.0.1:{blocked_port}/api').catch(() => {{}});</script>\
             </body></html>"
        );
        let allowed_thread = std::thread::spawn(move || {
            while !stop_allowed.load(Ordering::Acquire) {
                match allowed_listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
                        let mut buf = [0u8; 512];
                        let _ = s.read(&mut buf);
                        allowed_hits_bg.fetch_add(1, Ordering::AcqRel);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = s.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let (_scratch, view, cx) = app_on_repo(cx);
        let backend = FakeBackend::new();
        let (wt, _tab_id) = view.update_in(cx, |app, window, cx| {
            let wt = app.core.update(cx, |core, _| {
                core.port_forward_backend = Arc::new(backend.clone());
                core.machines.push(connected_machine("box", "dev@box"));
                core.host_folders.add("box", "/srv/web").unwrap()
            });
            app.select_worktree(&wt, window, cx);
            let control = tempest_core::browser::control::ControlState::agent_driving(
                Some("agent-1".into()),
                "Claude",
                wt.clone(),
                true,
            );
            let bv = cx.new(|cx| {
                crate::browser_view::BrowserView::new_agent(
                    "",
                    control,
                    None,
                    wt.clone(),
                    window,
                    cx,
                )
            });
            bv.update(cx, |v, cx| {
                v.set_allowed_loopback_endpoints(Some(vec![
                    tempest_core::browser::policy::AllowedLoopbackEndpoint::new(
                        allowed_port,
                        true,
                        false,
                    ),
                ]));
                v.navigate_direct(&format!("http://127.0.0.1:{allowed_port}/"), window, cx);
            });
            let tid = "webkit-confinement-tab".to_owned();
            app.core.update(cx, |core, _| {
                core.browsers.insert(tid.clone(), bv);
            });
            (wt, tid)
        });
        let _ = wt;

        // Wait until the allowed page loads (or completes under headless test window),
        // then give subresources/fetch/iframe a brief window to execute.
        let deadline = Instant::now() + Duration::from_secs(3);
        while allowed_hits.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(25));
        }
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();

        assert_eq!(
            blocked_hits.load(Ordering::Acquire),
            0,
            "unrelated Mac loopback listener on port {blocked_port} must receive ZERO requests from confined host tab"
        );

        stop_servers.store(true, Ordering::Release);
        let _ = blocked_thread.join();
        let _ = allowed_thread.join();
    }
}
