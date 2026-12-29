//! Coding agents in the main window: what to run for an agent tab, and the
//! activity dots, which follow the status each agent's hooks report to
//! herdr-core.

use std::collections::{BTreeMap, HashMap};

use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{Context, Hsla, SharedString, Window, div, px};
use std::path::Path;

use tempest_core::agents::{AgentCommand, AgentLauncher, LaunchParams, probe_codex_hook_trust};
use tempest_core::attention::{Activity, DeliveredBanner, Effect, Subject, describe_busy, elapsed};
use tempest_core::config::{AppConfig, NotificationsConfig, PathResolver, Paths, SessionsOnQuit};
use tempest_core::files::editor_command;
use tempest_core::pane::PaneTab;
use tempest_core::pane::default_worktree_tab;
use tempest_core::secrets::MacKeychain;
use tempest_core::types::PaneTabKind;
use tempest_hc::{HcEvent, HcTerminal, is_shell_name, labels};
use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKTREE};

use super::AppView;
use super::core::AppCore;
use crate::{native, theme};

/// The turn the user last looked at, kept with the terminal in herdr-core
/// so it survives the app.
const LABEL_SEEN: &str = "tempest.seen";
const LABEL_SESSION: &str = "tempest.session";
const LABEL_TRANSCRIPT: &str = "tempest.transcript";

/// What to record on an agent's terminal when this window starts it, so
/// the `tempest` command line can tell what it is and what it reports.
pub(super) fn launch_labels(
    tab: &PaneTab,
    kind: &str,
    launch: &AgentCommand,
) -> BTreeMap<String, String> {
    if kind == "shell" || launch.command.is_empty() {
        return BTreeMap::new();
    }
    let mut recorded = BTreeMap::from([
        (labels::LABEL.to_owned(), tab.label.clone()),
        (labels::HOOKS.to_owned(), if launch.hooks_active { "1" } else { "0" }.to_owned()),
    ]);
    if let Some(reason) = &launch.hooks_disabled_reason {
        recorded.insert(labels::HOOKS_REASON.to_owned(), reason.clone());
    }
    if tab.use_omlx {
        recorded.insert(labels::OMLX.to_owned(), "1".to_owned());
    }
    recorded
}

/// The tab for a terminal found running without one: its kind and label
/// are on the terminal.
pub(super) fn tab_for_stray(terminal_id: &str, terminal: &HcTerminal) -> PaneTab {
    let kind = match terminal.labels.get(LABEL_KIND).map(String::as_str) {
        Some("claude") => PaneTabKind::Claude,
        Some("codex") => PaneTabKind::Codex,
        Some("pi") => PaneTabKind::Pi,
        Some("antigravity") => PaneTabKind::Antigravity,
        Some("vibe") => PaneTabKind::Vibe,
        _ => PaneTabKind::Shell,
    };
    let use_omlx =
        kind.supports_omlx() && terminal.labels.get(labels::OMLX).map(String::as_str) == Some("1");
    let mut tab = if use_omlx {
        tempest_core::pane::default_omlx_tab(kind)
    } else {
        default_worktree_tab(Some(kind))
    };
    if let Some(label) = terminal.labels.get(labels::LABEL).filter(|label| !label.is_empty()) {
        tab.label = label.clone();
    }
    tab.terminal_id = Some(terminal_id.to_owned());
    tab.reattach = true;
    tab.gui_launched_terminal = false;
    tab
}

/// The label that names what to resume an agent with. Pi resumes from its
/// session file; the others from an id.
fn session_label(kind: &str) -> &'static str {
    if kind == "pi" { LABEL_TRANSCRIPT } else { LABEL_SESSION }
}

pub(super) fn activity_color(activity: Activity) -> Hsla {
    match activity {
        Activity::NeedsInput => theme::red(),
        Activity::DoneUnseen => theme::blue(),
        Activity::Working => theme::green(),
        Activity::Idle => theme::overlay(),
    }
}

/// What herdr-core says about one of Tempest's terminals.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Hosted {
    pub address: String,
    pub worktree: String,
    pub kind: String,
    /// Root OS PID of the terminal process reported by `herdr-core` (used with
    /// macOS `LOCAL_PEERPID` to bind `browser.sock` callers to their terminal).
    pub pid: Option<u32>,
    /// The reported status word, if the program reports one.
    pub state: Option<String>,
    /// When the hook helper last left a status in the labels, having no
    /// terminal to report it through.
    pub labelled_at: u64,
    /// Counts the turns the agent has finished.
    pub turn: u64,
    /// The turn count when the user last looked.
    pub seen_turn: u64,
    /// The agent's own session id, for resuming.
    pub session: Option<String>,
    /// Per-terminal random instance nonce stamped at creation (`tempest.instance`).
    pub instance: Option<String>,
    /// Terminal creation timestamp from herdr-core (`HcTerminal.created_ms`).
    pub created_ms: u64,
    /// Whether Tempest notifies when this terminal's agent finishes a turn
    /// (`tempest.notify-on-complete` != `"0"`).
    pub notify_on_complete: bool,
}

/// A queued remote `tempest.show` fetch request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RemoteShowRequest {
    pub(super) counter: u64,
    pub(super) uuid: String,
    pub(super) machine: String,
    pub(super) worktree: String,
}

/// Monotonic generation counter for `RemoteShowState` instances so an in-flight
/// remote page fetch for a closed or replaced terminal can never apply to a
/// newer terminal that reuses the same terminal id or core address.
fn next_remote_show_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Serialized per-terminal state for fetching remote `tempest.show` pages.
/// Bound to one exact `(address, generation)` so completions for a closed or
/// replaced terminal are always dropped cleanly. Distinct page UUIDs are queued
/// in FIFO order so rapid multi-page requests are never dropped, repeated
/// updates to the same UUID coalesce to the latest counter, and transient
/// failures are retained (bounded) for automatic retry.
#[derive(Clone, Debug)]
pub(super) struct RemoteShowState {
    /// Exact core terminal address (`machine/tN`) this state belongs to.
    pub(super) address: String,
    /// Unique monotonic generation for this terminal instance.
    pub(super) generation: u64,
    /// Highest counter successfully mirrored and queued to show per page UUID.
    pub(super) applied_by_uuid: HashMap<String, u64>,
    /// Currently fetching `(counter, uuid, address, generation)`, if any.
    pub(super) in_flight: Option<(u64, String, String, u64)>,
    /// Queued distinct pages waiting to run after `in_flight` completes.
    pub(super) pending: std::collections::VecDeque<RemoteShowRequest>,
    /// Requests that failed transiently and will be retried on reconnect or
    /// snapshot reconciliation.
    pub(super) failed_retry: Vec<RemoteShowRequest>,
}

impl RemoteShowState {
    pub(super) fn for_address(address: String) -> Self {
        Self {
            address,
            generation: next_remote_show_generation(),
            applied_by_uuid: HashMap::new(),
            in_flight: None,
            pending: std::collections::VecDeque::new(),
            failed_retry: Vec::new(),
        }
    }
}

const MAX_PENDING_REMOTE_SHOWS: usize = 16;

fn tab_matches_agent_kind(tab_kind: PaneTabKind, kind: &str) -> bool {
    matches!(
        (tab_kind, kind),
        (PaneTabKind::Claude, "claude")
            | (PaneTabKind::Codex, "codex")
            | (PaneTabKind::Pi, "pi")
            | (PaneTabKind::Antigravity, "antigravity")
            | (PaneTabKind::Vibe, "vibe")
    )
}

/// The terminals of a listing that are Tempest's, by their tab's terminal id.
/// Local terminals always take precedence over remote ones on an id collision.
pub(super) fn hosted_of(terminals: &[HcTerminal]) -> HashMap<String, Hosted> {
    let mut map: HashMap<String, Hosted> = HashMap::new();
    for (id, hosted) in terminals.iter().filter_map(Hosted::from_terminal) {
        let incoming_remote = tempest_term::hosted::is_remote(&hosted.address);
        if let Some(existing) = map.get(&id)
            && !tempest_term::hosted::is_remote(&existing.address)
            && incoming_remote
        {
            continue;
        }
        map.insert(id, hosted);
    }
    map
}

impl Hosted {
    fn from_terminal(terminal: &HcTerminal) -> Option<(String, Hosted)> {
        let label = |key: &str| terminal.labels.get(key).cloned();
        let kind = label(LABEL_KIND).unwrap_or_default();
        let worktree = label(LABEL_WORKTREE).unwrap_or_default();
        // A terminal on another machine carries labels that machine can
        // set. It belongs to a folder on that same machine or to nothing,
        // and what it says of sessions and transcripts names files there,
        // not here.
        let remote = tempest_term::hosted::is_remote(&terminal.address);
        if remote {
            let machine = terminal.address.split('/').next().unwrap_or_default();
            let of = tempest_core::hosts::parse_host_path(&worktree).map(|(machine, _)| machine);
            if of != Some(machine) {
                return None;
            }
        }
        let session = if remote {
            label(session_label(&kind))
                .and_then(|raw| tempest_core::host_helpers::validate_remote_session_id(&kind, &raw))
        } else {
            label(session_label(&kind))
        };
        let hosted = Hosted {
            address: terminal.address.clone(),
            worktree,
            session,
            kind,
            pid: if remote { None } else { terminal.pid },
            state: terminal.reported_state().map(str::to_owned),
            labelled_at: terminal.labelled_state().map_or(0, |(at, _)| at),
            turn: terminal.turn,
            seen_turn: label(LABEL_SEEN).and_then(|seen| seen.parse().ok()).unwrap_or(0),
            instance: label(tempest_term::hosted::LABEL_INSTANCE),
            created_ms: terminal.created_ms,
            notify_on_complete: label(labels::NOTIFY_ON_COMPLETE).as_deref() != Some("0"),
        };
        Some((label(LABEL_TERMINAL)?, hosted))
    }

    /// The dot to show. Plain shells and programs that report nothing have none.
    pub(super) fn activity(&self) -> Option<Activity> {
        Activity::from_report(self.state.as_deref(), self.turn, self.seen_turn)
    }
}

impl AppCore {
    /// Replace what is known with a fresh list from the core.
    pub(super) fn apply_hosted_snapshot(
        &mut self,
        terminals: Vec<HcTerminal>,
        cx: &mut Context<Self>,
    ) {
        let mut hosted = hosted_of(&terminals);
        // Never let a remote terminal shadow a local tab that holds the same
        // terminal id.
        hosted.retain(|id, entry| {
            !tempest_term::hosted::is_remote(&entry.address)
                || !self.has_local_tab_with_terminal(id)
        });
        // Detect terminal replacement (same terminal_id under a different core
        // address) and revoke its old capability grants before swapping `self.hosted`.
        let replaced_ids: Vec<String> = self
            .hosted
            .iter()
            .filter_map(|(id, prev)| {
                let next = hosted.get(id)?;
                (prev.address != next.address).then(|| id.clone())
            })
            .collect();
        for id in &replaced_ids {
            self.revoke_terminal_browser_grant(id);
        }

        self.hosted = hosted;
        self.hosted_addresses =
            self.hosted.iter().map(|(id, hosted)| (hosted.address.clone(), id.clone())).collect();
        self.hosted_omlx = terminals
            .iter()
            .filter_map(|t| {
                let id = t.labels.get(LABEL_TERMINAL)?;
                let hosted = self.hosted.get(id)?;
                (hosted.address == t.address
                    && t.labels.get(labels::OMLX).map(String::as_str) == Some("1"))
                .then(|| id.clone())
            })
            .collect();
        // Never seed `trusted_terminal_worktrees` from mutable `herdr-core` labels!
        // Only prune grants/pins for terminals no longer alive.
        let live_local_ids: std::collections::HashSet<&str> = self
            .hosted
            .iter()
            .filter(|(_, h)| !tempest_term::hosted::is_remote(&h.address))
            .map(|(id, _)| id.as_str())
            .chain(self.terminals.keys().map(|(_, id)| id.as_str()))
            .collect();
        self.trusted_terminal_worktrees.retain(|id, _| live_local_ids.contains(id.as_str()));
        self.browser_tokens.retain(|_, grant| live_local_ids.contains(grant.terminal_id.as_str()));
        // Drop any remote-show state whose terminal vanished or was replaced by
        // a different core address under the same terminal id.
        self.remote_show.retain(|id, state| {
            self.hosted.get(id).is_some_and(|hosted| hosted.address == state.address)
        });
        // A session that started while the app was away, bound strictly to the
        // terminal's own worktree and agent kind.
        let sessions: Vec<(String, String, String, String)> = self
            .hosted
            .iter()
            .filter_map(|(id, hosted)| {
                Some((
                    id.clone(),
                    hosted.worktree.clone(),
                    hosted.kind.clone(),
                    hosted.session.clone()?,
                ))
            })
            .collect();
        for (id, worktree, kind, session) in sessions {
            self.remember_session(&id, &worktree, &kind, &session, cx);
        }
        let started_ids: Vec<(String, String)> = self
            .hosted
            .iter()
            .filter(|(id, hosted)| {
                self.pending_launch_comments
                    .get(*id)
                    .is_some_and(|p| !p.started && p.worktree == hosted.worktree)
                    || self
                        .pending_check_fix_launches
                        .get(*id)
                        .is_some_and(|p| !p.started && p.worktree == hosted.worktree)
            })
            .map(|(id, hosted)| (hosted.worktree.clone(), id.clone()))
            .collect();
        for (worktree, id) in started_ids {
            self.on_launch_terminal_started(&worktree, &id, cx);
        }
        let ready_ids: Vec<(String, String)> = self
            .hosted
            .iter()
            .filter(|(_, h)| h.state.is_some() || h.turn > 0 || h.session.is_some())
            .map(|(id, h)| (h.worktree.clone(), id.clone()))
            .collect();
        for (worktree, id) in ready_ids {
            self.confirm_hosted_agent_ready(&worktree, &id, cx);
        }
        // Asked for while the app was starting or cut off, when no event told it.
        for terminal in &terminals {
            let label = |name| terminal.labels.get(name).map(String::as_str);
            if let (Some(id), Some(archive)) = (label(LABEL_TERMINAL), label(labels::ARCHIVE))
                && !tempest_term::hosted::is_remote(&terminal.address)
                && self.hosted.get(id).is_some_and(|hosted| hosted.address == terminal.address)
            {
                self.archive_asked(id, archive, cx);
            }
        }
        // Reconcile any remote `tempest.show` pages present in the snapshot or
        // awaiting retry after a transient disconnect.
        let mut to_enqueue: Vec<(String, RemoteShowRequest)> = Vec::new();
        for terminal in &terminals {
            if !tempest_term::hosted::is_remote(&terminal.address) {
                continue;
            }
            let Some(id) = terminal.labels.get(LABEL_TERMINAL) else {
                continue;
            };
            let Some(hosted) = self.hosted.get(id) else {
                continue;
            };
            if hosted.address != terminal.address {
                continue;
            }
            if let Some(raw) = terminal.labels.get(labels::SHOW)
                && let Some((counter, uuid)) =
                    tempest_core::host_helpers::parse_remote_show_label(raw)
                && let Some(machine) = hosted.address.split('/').next()
            {
                to_enqueue.push((
                    id.clone(),
                    RemoteShowRequest {
                        counter,
                        uuid,
                        machine: machine.to_owned(),
                        worktree: hosted.worktree.clone(),
                    },
                ));
            }
        }
        for (id, req) in to_enqueue {
            self.enqueue_remote_show(req.machine, req.worktree, id, req.counter, req.uuid, cx);
        }
        self.retry_failed_remote_shows(None, cx);
        self.hosted_snapshot_ready = true;
        self.sync_attention(cx);
        if let Some(pending) = self.pending_delivered_reconcile.take() {
            self.reconcile_delivered_notifications(pending, cx);
        }
        cx.notify();
    }

    fn has_local_tab_with_terminal(&self, terminal_id: &str) -> bool {
        let in_primary = self.trees.iter().any(|(path, tree)| {
            !tempest_core::hosts::is_host_path(path)
                && tree.all_panes().into_iter().any(|pane| {
                    pane.tabs.iter().any(|tab| tab.terminal_id.as_deref() == Some(terminal_id))
                })
        });
        if in_primary {
            return true;
        }
        self.windows.iter().any(|w| {
            w.worktree.as_deref().is_some_and(|path| !tempest_core::hosts::is_host_path(path))
                && w.detached_tree.as_ref().is_some_and(|tree| {
                    tree.all_panes().into_iter().any(|pane| {
                        pane.tabs.iter().any(|tab| tab.terminal_id.as_deref() == Some(terminal_id))
                    })
                })
        })
    }

    /// Apply one change the core announced.
    pub(super) fn apply_hosted_event(&mut self, event: HcEvent, cx: &mut Context<Self>) {
        let Some(address) = event.terminal else {
            return;
        };
        if event.kind == "created" {
            let record = serde_json::from_value::<HcTerminal>(event.data).ok();
            if let Some((id, hosted)) = record.as_ref().and_then(Hosted::from_terminal) {
                let incoming_remote = tempest_term::hosted::is_remote(&hosted.address);
                if incoming_remote
                    && (self.hosted.get(&id).is_some_and(|existing| {
                        !tempest_term::hosted::is_remote(&existing.address)
                    }) || self.has_local_tab_with_terminal(&id))
                {
                    return;
                }
                // Remove any displaced reverse mapping and stale remote-show
                // state so late events or in-flight fetches from an older
                // terminal address can never route to a newly created Hosted
                // entry with the same terminal ID.
                if let Some(previous) = self.hosted.insert(id.clone(), hosted)
                    && previous.address != address
                {
                    self.hosted_addresses.remove(&previous.address);
                    self.remote_show.remove(&id);
                    // Different core instance reusing the same terminal ID: revoke
                    // any old capability token / worktree pin from the prior process.
                    self.revoke_terminal_browser_grant(&id);
                }
                self.hosted_addresses.insert(address, id.clone());
                if record.as_ref().and_then(|t| t.labels.get(labels::OMLX)).map(String::as_str)
                    == Some("1")
                {
                    self.hosted_omlx.insert(id.clone());
                } else {
                    self.hosted_omlx.remove(&id);
                }
                let created_worktree =
                    self.hosted.get(&id).map(|h| h.worktree.clone()).unwrap_or_default();
                if self
                    .pending_launch_comments
                    .get(&id)
                    .is_some_and(|p| !p.started && p.worktree == created_worktree)
                    || self
                        .pending_check_fix_launches
                        .get(&id)
                        .is_some_and(|p| !p.started && p.worktree == created_worktree)
                {
                    self.on_launch_terminal_started(&created_worktree, &id, cx);
                }
                if let Some(terminal) = record {
                    self.adopt_created(&id, terminal, cx);
                }
                self.sync_attention(cx);
                cx.notify();
            }
            return;
        }
        let Some(id) = self.hosted_addresses.get(&address).cloned() else {
            return;
        };
        // Every non-created event must match the current Hosted entry's exact
        // core address so a displaced remote address can never mutate or close
        // a local entry (or vice versa).
        if !self.hosted.get(&id).is_some_and(|hosted| hosted.address == address) {
            self.hosted_addresses.remove(&address);
            return;
        }
        match event.kind.as_str() {
            "finished" | "removed" => {
                let removed = self.hosted.remove(&id);
                self.hosted_addresses.remove(&address);
                self.hosted_omlx.remove(&id);
                self.remote_show.remove(&id);
                self.revoke_terminal_browser_grant(&id);
                let exit_code =
                    event.data.get("exit_code").and_then(|v| v.as_u64()).map(|c| c as u32);
                if let Some(h) = removed.as_ref() {
                    if self
                        .pending_launch_comments
                        .get(&id)
                        .is_some_and(|p| p.worktree == h.worktree)
                    {
                        self.on_launch_terminal_exited(&id, exit_code, cx);
                    }
                    if self
                        .pending_check_fix_launches
                        .get(&id)
                        .is_some_and(|p| p.worktree == h.worktree)
                    {
                        self.on_check_fix_terminal_exited(&id, exit_code, cx);
                    }
                    self.on_pending_move_handover_exited(&h.worktree, &id, exit_code, cx);
                }
                self.titles_read.remove(&id);
                self.archives_asked.remove(&id);
                self.archives_told.remove(&id);
            }
            "status" => {
                let mut finished_turn = false;
                let worktree = if let Some(hosted) = self.hosted.get_mut(&id) {
                    let was_working = hosted.state.as_deref() == Some("working");
                    let next = event.data["status"]["state"].as_str().map(str::to_owned);
                    finished_turn = was_working
                        && next.as_deref().is_some_and(|s| !matches!(s, "working" | "blocked"));
                    hosted.state = next;
                    Some(hosted.worktree.clone())
                } else {
                    None
                };
                if let Some(worktree) = worktree {
                    self.confirm_hosted_agent_ready(&worktree, &id, cx);
                    if finished_turn {
                        self.nudge_pr_discovery_for_worktree(&worktree);
                    }
                }
            }
            "turn" => {
                let worktree = if let Some(hosted) = self.hosted.get_mut(&id) {
                    hosted.turn = event.data["turn"].as_u64().unwrap_or(hosted.turn);
                    Some(hosted.worktree.clone())
                } else {
                    None
                };
                if let Some(worktree) = worktree {
                    self.confirm_hosted_agent_ready(&worktree, &id, cx);
                    self.nudge_pr_discovery_for_worktree(&worktree);
                }
            }
            "labels" => {
                let Some(hosted) = self.hosted.get_mut(&id) else {
                    return;
                };
                // A status the hook helper could only leave in the labels.
                let mut label_finished_turn = false;
                let labelled = tempest_hc::labelled_state(|key| event.data["labels"][key].as_str());
                if let Some((at, state)) = labelled.filter(|(at, _)| *at > hosted.labelled_at) {
                    hosted.labelled_at = at;
                    // The core counts a turn when its own status leaves
                    // "working"; a status that came this way it never saw,
                    // so the turn is counted here, to be shown as finished.
                    let was_working = hosted.state.as_deref() == Some("working");
                    if was_working && !matches!(state, "working" | "blocked") {
                        hosted.turn += 1;
                        label_finished_turn = true;
                    }
                    hosted.state = Some(state.to_owned());
                }
                // A turn looked at somewhere else: on a phone, which tells us
                // through the companion daemon.
                if let Some(seen) =
                    event.data["labels"][LABEL_SEEN].as_str().and_then(|seen| seen.parse().ok())
                {
                    hosted.seen_turn = hosted.seen_turn.max(seen);
                }
                // From another machine, session ids are validated before being
                // remembered (never read as local files), and `tempest.show`
                // only accepts `<counter>:id:<uuid>` so the Mac fetches the
                // rendered page strictly from that host's `mcp-pages` folder.
                let remote = tempest_term::hosted::is_remote(&hosted.address);
                let session =
                    event.data["labels"][session_label(&hosted.kind)].as_str().and_then(|raw| {
                        if remote {
                            tempest_core::host_helpers::validate_remote_session_id(
                                &hosted.kind,
                                raw,
                            )
                        } else {
                            Some(raw.to_owned())
                        }
                    });
                hosted.session = session.clone().or(hosted.session.take());
                if let Some(value) = event.data["labels"][labels::NOTIFY_ON_COMPLETE].as_str() {
                    hosted.notify_on_complete = value != "0";
                }
                let omlx_label = event.data["labels"][labels::OMLX].as_str().map(str::to_owned);
                let worktree = hosted.worktree.clone();
                let kind = hosted.kind.clone();
                let address = hosted.address.clone();
                let local_page = (!remote)
                    .then(|| event.data["labels"][labels::SHOW].as_str())
                    .flatten()
                    .and_then(|value| value.split_once(':'))
                    .map(|(_, file)| {
                        (worktree.clone(), id.clone(), tempest_core::url_utils::file_url(file))
                    });
                let remote_page = remote
                    .then(|| event.data["labels"][labels::SHOW].as_str())
                    .flatten()
                    .and_then(tempest_core::host_helpers::parse_remote_show_label);
                let remote_browser_rpc = remote
                    .then(|| event.data["labels"][labels::BROWSER_RPC].as_str())
                    .flatten()
                    .and_then(tempest_core::browser::protocol::parse_remote_rpc_label);
                // An agent here has given a worktree a title: read them now
                // rather than at the next look round.
                let titled = (!remote)
                    .then(|| event.data["labels"][labels::TITLED].as_str())
                    .flatten()
                    .map(str::to_owned);
                let archive = (!remote)
                    .then(|| event.data["labels"][labels::ARCHIVE].as_str())
                    .flatten()
                    .map(str::to_owned);
                if let Some(value) = omlx_label {
                    if value == "1" {
                        self.hosted_omlx.insert(id.clone());
                    } else {
                        self.hosted_omlx.remove(&id);
                    }
                }
                if let Some(session) = session {
                    self.remember_session(&id, &worktree, &kind, &session, cx);
                }
                if self
                    .hosted
                    .get(&id)
                    .is_some_and(|h| h.state.is_some() || h.turn > 0 || h.session.is_some())
                {
                    self.confirm_hosted_agent_ready(&worktree, &id, cx);
                }
                if label_finished_turn {
                    self.nudge_pr_discovery_for_worktree(&worktree);
                }
                if let Some(titled) = titled
                    && self.titles_read.insert(id.clone(), titled.clone()) != Some(titled)
                {
                    self.refresh_worktrees(cx);
                }
                if let Some(archive) = archive {
                    self.archive_asked(&id, &archive, cx);
                }
                if let Some(page) = local_page {
                    self.pages_to_show.push(page);
                }
                if let Some((counter, uuid)) = remote_page
                    && let Some(machine) = address.split('/').next()
                {
                    self.enqueue_remote_show(
                        machine.to_owned(),
                        worktree.clone(),
                        id.clone(),
                        counter,
                        uuid,
                        cx,
                    );
                }
                if let Some((_counter, req_id)) = remote_browser_rpc
                    && let Some(machine) = address.split('/').next()
                {
                    self.handle_remote_browser_rpc(machine.to_owned(), req_id, cx);
                }
            }
            _ => return,
        }
        self.sync_attention(cx);
        cx.notify();
    }

    /// Queue a remote `tempest.show` fetch, serialized per terminal so rapid
    /// updates never race or overwrite newer renderings, distinct page UUIDs
    /// are preserved in FIFO order, transient failures retry on reconnect, and
    /// completions for closed or replaced terminals are dropped.
    pub(super) fn enqueue_remote_show(
        &mut self,
        machine: String,
        worktree: String,
        terminal_id: String,
        counter: u64,
        uuid: String,
        cx: &mut Context<Self>,
    ) {
        let Some(expected_address) = self
            .hosted
            .get(&terminal_id)
            .filter(|h| tempest_term::hosted::is_remote(&h.address))
            .map(|h| h.address.clone())
        else {
            return;
        };
        let mut evicted = false;
        let generation = {
            let state = match self.remote_show.get_mut(&terminal_id) {
                Some(state) if state.address == expected_address => state,
                _ => {
                    self.remote_show.insert(
                        terminal_id.clone(),
                        RemoteShowState::for_address(expected_address.clone()),
                    );
                    self.remote_show.get_mut(&terminal_id).unwrap()
                }
            };
            if state.applied_by_uuid.get(&uuid).copied().is_some_and(|applied| counter <= applied) {
                return;
            }
            if state.in_flight.as_ref().is_some_and(|(c, u, _, _)| *u == uuid && counter <= *c) {
                return;
            }
            state.failed_retry.retain(|req| req.uuid != uuid || req.counter > counter);
            if state.in_flight.is_some() {
                if let Some(existing) = state.pending.iter_mut().find(|req| req.uuid == uuid) {
                    if counter > existing.counter {
                        existing.counter = counter;
                        existing.machine = machine;
                        existing.worktree = worktree;
                    }
                } else {
                    if state.pending.len() >= MAX_PENDING_REMOTE_SHOWS {
                        state.pending.pop_front();
                        evicted = true;
                    }
                    state.pending.push_back(RemoteShowRequest { counter, uuid, machine, worktree });
                }
                if evicted {
                    self.notice.set(
                        "Remote agent opened more than 16 pages at once; dropped the oldest queued page."
                            .to_owned(),
                    );
                    cx.notify();
                }
                return;
            }
            let generation = state.generation;
            state.in_flight = Some((counter, uuid.clone(), expected_address.clone(), generation));
            generation
        };
        self.fetch_and_show_remote_page(
            machine,
            worktree,
            terminal_id,
            expected_address,
            generation,
            counter,
            uuid,
            cx,
        );
    }

    /// Retry transiently failed remote `show_*` page fetches (for a specific
    /// `machine` on reconnect, or across all connected machines on snapshot).
    pub(super) fn retry_failed_remote_shows(
        &mut self,
        only_machine: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let mut retries: Vec<(String, RemoteShowRequest)> = Vec::new();
        for (terminal_id, state) in &mut self.remote_show {
            if !self.hosted.get(terminal_id).is_some_and(|hosted| hosted.address == state.address) {
                continue;
            }
            let mut remaining = Vec::new();
            for req in std::mem::take(&mut state.failed_retry) {
                if only_machine.is_none_or(|m| m == req.machine) {
                    retries.push((terminal_id.clone(), req));
                } else {
                    remaining.push(req);
                }
            }
            state.failed_retry = remaining;
        }
        for (terminal_id, req) in retries {
            self.enqueue_remote_show(
                req.machine,
                req.worktree,
                terminal_id,
                req.counter,
                req.uuid,
                cx,
            );
        }
    }

    /// Fetch an HTML page written by `tempest mcp` on `machine` and open (or
    /// reload) it in a browser pane on this Mac beside the host agent tab.
    #[allow(clippy::too_many_arguments)]
    fn fetch_and_show_remote_page(
        &mut self,
        machine: String,
        worktree: String,
        terminal_id: String,
        expected_address: String,
        expected_generation: u64,
        counter: u64,
        uuid: String,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            if let Some(state) = self.remote_show.get_mut(&terminal_id)
                && state.address == expected_address
                && state.generation == expected_generation
            {
                state.in_flight = None;
                if state.failed_retry.len() >= MAX_PENDING_REMOTE_SHOWS {
                    state.failed_retry.remove(0);
                }
                state.failed_retry.push(RemoteShowRequest { counter, uuid, machine, worktree });
            }
            return;
        };
        let known_home =
            self.host_helpers.get(&machine).and_then(|h| h.remote_home()).map(str::to_owned);
        let config_root = self.paths.root().to_path_buf();
        let file_name = format!("{uuid}-g{expected_generation}-c{counter}.html");
        // Write to an immutable generation+counter-specific filename via
        // descriptor-relative `openat(O_DIRECTORY | O_NOFOLLOW)` + `mkdirat` +
        // `fchmod` (`0700`/`0600`) so a delayed stale fetch can NEVER overwrite
        // a newer terminal's HTML and a preexisting symlink under a shared
        // config root can NEVER redirect `chmod` or publication.
        let cleanup_file =
            config_root.join("mcp-pages").join("remote").join(&machine).join(&file_name);
        let fetch_machine = machine.clone();
        let fetch_uuid = uuid.clone();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    let html = crate::host_fs::fetch_remote_mcp_page_classified(
                        host.client(),
                        &fetch_machine,
                        known_home.as_deref(),
                        &fetch_uuid,
                    )?;
                    let local_file = tempest_core::config::write_atomic_private_under(
                        &config_root,
                        &["mcp-pages", "remote", &fetch_machine],
                        &file_name,
                        html.as_bytes(),
                    )
                    .map_err(|error| crate::host_fs::RemotePageFetchError {
                        retryable: false,
                        message: format!("Could not save remote page: {error}"),
                    })?;
                    Ok::<_, crate::host_fs::RemotePageFetchError>(
                        tempest_core::url_utils::file_url(&local_file.to_string_lossy()),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Verify the terminal is still alive with the exact same core
                // address and RemoteShowState generation before mutating any
                // state or queueing `pages_to_show`.
                let still_same_terminal = this
                    .hosted
                    .get(&terminal_id)
                    .is_some_and(|hosted| hosted.address == expected_address);
                if !still_same_terminal {
                    if this.remote_show.get(&terminal_id).is_some_and(|s| {
                        s.address == expected_address && s.generation == expected_generation
                    }) {
                        this.remote_show.remove(&terminal_id);
                    }
                    cx.background_executor()
                        .spawn(async move {
                            let _ = std::fs::remove_file(&cleanup_file);
                        })
                        .detach();
                    return;
                }
                let next = {
                    let Some(state) = this.remote_show.get_mut(&terminal_id) else {
                        cx.background_executor()
                            .spawn(async move {
                                let _ = std::fs::remove_file(&cleanup_file);
                            })
                            .detach();
                        return;
                    };
                    let matches_in_flight = state.address == expected_address
                        && state.generation == expected_generation
                        && state.in_flight.as_ref().is_some_and(|(c, u, a, g)| {
                            *c == counter
                                && *u == uuid
                                && *a == expected_address
                                && *g == expected_generation
                        });
                    if !matches_in_flight {
                        cx.background_executor()
                            .spawn(async move {
                                let _ = std::fs::remove_file(&cleanup_file);
                            })
                            .detach();
                        return;
                    }
                    state.in_flight = None;
                    match fetched {
                        Ok(url) => {
                            let prev = state.applied_by_uuid.get(&uuid).copied().unwrap_or(0);
                            if counter > prev {
                                state.applied_by_uuid.insert(uuid.clone(), counter);
                                // Only skip displaying if a newer update for the *same* UUID
                                // is already queued; distinct UUIDs always open their own tabs.
                                let superseded_same_uuid = state
                                    .pending
                                    .iter()
                                    .any(|req| req.uuid == uuid && req.counter > counter);
                                if !superseded_same_uuid {
                                    this.pages_to_show.push((worktree, terminal_id.clone(), url));
                                }
                            }
                        }
                        Err(error) => {
                            // Retain ONLY transient/retryable failures (bounded) for
                            // automatic retry on reconnect / snapshot reconciliation.
                            if error.retryable
                                && !state
                                    .failed_retry
                                    .iter()
                                    .any(|r| r.uuid == uuid && r.counter >= counter)
                            {
                                if state.failed_retry.len() >= MAX_PENDING_REMOTE_SHOWS {
                                    state.failed_retry.remove(0);
                                }
                                state.failed_retry.push(RemoteShowRequest {
                                    counter,
                                    uuid,
                                    machine,
                                    worktree,
                                });
                            }
                            eprintln!("tempest: could not show remote page: {}", error.message);
                            this.notice.set(format!(
                                "Could not load page from remote host: {}",
                                error.message
                            ));
                        }
                    }
                    state.pending.pop_front()
                };
                if let Some(req) = next {
                    this.enqueue_remote_show(
                        req.machine,
                        req.worktree,
                        terminal_id,
                        req.counter,
                        req.uuid,
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub(super) fn notifications_config(&self) -> tempest_core::config::ResolvedNotificationsConfig {
        NotificationsConfig::resolve(self.config.notifications.as_ref())
    }

    /// Who is in a terminal, for the text of a notification.
    fn subject_of(&self, terminal_id: &str, hosted: &Hosted) -> Subject {
        let tab = self
            .trees
            .values()
            .chain(self.windows.iter().filter_map(|w| w.detached_tree.as_ref()))
            .flat_map(|tree| tree.all_panes())
            .find_map(|pane| {
                pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))
            });
        let worktree_name = self
            .worktrees
            .values()
            .flatten()
            .find(|ws| ws.path == hosted.worktree)
            .map(|worktree| worktree.label().to_owned())
            .or_else(|| {
                let (machine, path) = tempest_core::hosts::parse_host_path(&hosted.worktree)?;
                let folder = self
                    .host_folders
                    .find(&hosted.worktree)
                    .map(|folder| folder.name.as_str())
                    .or_else(|| path.rsplit('/').find(|part| !part.is_empty()))
                    .unwrap_or("/");
                Some(format!("{folder} ({machine})"))
            });
        Subject {
            worktree_path: hosted.worktree.clone(),
            worktree_name,
            kind: hosted.kind.clone(),
            label: tab.map(|tab| tab.label.clone()),
            notify_on_complete: hosted.notify_on_complete,
        }
    }

    /// Tell the attention system what every agent is doing now, and carry
    /// out what it decides.
    pub(super) fn sync_attention(&mut self, cx: &mut Context<Self>) {
        let config = self.notifications_config();
        let now = self.now_ms();
        let mut alive: std::collections::HashSet<String> = self.hosted.keys().cloned().collect();
        alive.extend(self.run_terminal_ids().map(str::to_owned));
        let cloud = self.cloud_attention();
        alive.extend(cloud.iter().map(|(path, _, _)| path.clone()));
        let mut effects = self.attention.retain(&alive, &config);
        let observed: Vec<(String, Subject, Option<Activity>)> = self
            .hosted
            .iter()
            .map(|(id, hosted)| (id.clone(), self.subject_of(id, hosted), hosted.activity()))
            .chain(cloud)
            .collect();
        for (id, subject, activity) in observed {
            effects.extend(self.attention.observe(&id, subject, activity, now, &config));
        }
        self.perform(effects, cx);
        self.schedule_attention_tick(cx);
    }

    /// Which terminals the user can see changed, or the window gained or
    /// lost focus.
    pub(super) fn attention_visibility(
        &mut self,
        window_active: bool,
        visible: &[String],
        cx: &mut Context<Self>,
    ) {
        if self
            .seen_visibility
            .as_ref()
            .is_some_and(|(active, seen)| *active == window_active && seen == visible)
        {
            return;
        }
        self.seen_visibility = Some((window_active, visible.to_vec()));
        let config = self.notifications_config();
        let now = self.now_ms();
        let effects =
            self.attention.set_visibility(window_active, visible.iter().cloned(), now, &config);
        self.perform(effects, cx);
        self.schedule_attention_tick(cx);
    }

    fn perform(&mut self, effects: Vec<Effect>, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.performed_effects.extend(effects.iter().cloned());
        if !self.live {
            return;
        }
        for effect in effects {
            match effect {
                Effect::Notify(notification) => native::post_notification(
                    &notification.identifier,
                    &notification.title,
                    &notification.body,
                    cx,
                ),
                Effect::Withdraw(identifier) => native::withdraw_notification(&identifier, cx),
                Effect::Sound(name) => native::play_sound(&name),
                Effect::Badge(label) => native::set_dock_badge(&label),
            }
        }
    }

    /// Wake up when the next notification's debounce runs out.
    fn schedule_attention_tick(&mut self, cx: &mut Context<Self>) {
        let Some(due) = self.attention.next_due() else {
            return;
        };
        if self.attention_tick_at == Some(due) {
            return;
        }
        self.attention_tick_at = Some(due);
        let delay = Duration::from_millis(due.saturating_sub(self.now_ms()));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                if this.attention_tick_at == Some(due) {
                    this.attention_tick_at = None;
                }
                let effects = this.attention.tick(this.now_ms(), &this.notifications_config());
                this.perform(effects, cx);
                this.schedule_attention_tick(cx);
            });
        })
        .detach();
    }

    /// Who is in an unhosted terminal, for OSC 9/99 notification policy.
    fn unhosted_subject_of(&self, terminal_id: &str) -> Subject {
        if let Some(subject) = self.run_terminal_subject(terminal_id) {
            return subject;
        }
        let located = self
            .trees
            .iter()
            .find_map(|(path, tree)| {
                tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane
                        .tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                    Some((path.as_str(), tab))
                })
            })
            .or_else(|| {
                self.windows.iter().find_map(|w| {
                    let path = w.worktree.as_deref()?;
                    let tree = w.detached_tree.as_ref()?;
                    tree.all_panes().into_iter().find_map(|pane| {
                        let tab = pane
                            .tabs
                            .iter()
                            .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                        Some((path, tab))
                    })
                })
            });
        let Some((worktree_path, tab)) = located else {
            return Subject::default();
        };
        let worktree = self.worktrees.values().flatten().find(|ws| ws.path == worktree_path);
        Subject {
            worktree_path: worktree_path.to_owned(),
            worktree_name: worktree.map(|worktree| worktree.label().to_owned()),
            // Without herdr-core hooks cannot drive notifications, so never
            // suppress OSC 9/99 as hook-covered.
            kind: "shell".to_owned(),
            label: Some(tab.label.clone()),
            notify_on_complete: true,
        }
    }

    /// Mark a single terminal as seen, withdrawing its agent and OSC 9/99 banners.
    pub(super) fn mark_terminal_seen(&mut self, terminal_id: &str, cx: &mut Context<Self>) {
        let config = self.notifications_config();
        let effects = self.attention.mark_seen(terminal_id, self.now_ms(), &config);
        self.perform(effects, cx);
    }

    /// Forget terminals whose tabs closed, withdrawing their banners at once.
    pub(super) fn forget_terminals(&mut self, ids: &[String], cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let config = self.notifications_config();
        let mut effects = Vec::new();
        for id in ids {
            effects.extend(self.attention.forget(id, &config));
        }
        self.perform(effects, cx);
        self.schedule_attention_tick(cx);
    }

    /// Reconcile banners already in the system notification centre (left over
    /// from before a restart) against the terminals alive now.
    pub(super) fn reconcile_delivered_notifications(
        &mut self,
        banners: Vec<DeliveredBanner>,
        cx: &mut Context<Self>,
    ) {
        if !self.hosted_snapshot_ready {
            // Run pane terminals are process-local UUIDs that cannot survive an
            // app restart, so stale Run banners can be withdrawn immediately
            // even while waiting for herdr-core's snapshot.
            let (run_banners, deferred): (Vec<_>, Vec<_>) = banners.into_iter().partition(|b| {
                tempest_core::attention::notification_terminal(&b.identifier)
                    .is_some_and(|id| id.starts_with("run-"))
            });
            if !run_banners.is_empty() {
                let live_runs: std::collections::HashSet<String> =
                    self.run_terminal_ids().map(str::to_owned).collect();
                let effects = self.attention.reconcile_ephemeral_osc(run_banners, &live_runs);
                self.perform(effects, cx);
            }
            self.pending_delivered_reconcile = Some(deferred);
            return;
        }
        let mut alive: std::collections::HashSet<String> =
            if self.host.is_some() || !self.hosted.is_empty() {
                self.hosted.keys().cloned().collect()
            } else {
                self.terminals.keys().map(|(_, id)| id.clone()).collect()
            };
        alive.extend(self.run_terminal_ids().map(str::to_owned));
        // Terminals on SSH machines that herdr-core has not connected to yet
        // are omitted from `host.hosted()` / `events.subscribe` by design, so
        // keep their saved terminal IDs in `alive` rather than withdrawing
        // banners prematurely.
        let connected_machines: std::collections::HashSet<&str> = self
            .machines
            .iter()
            .filter(|machine| machine.is_connected())
            .map(|machine| machine.name.as_str())
            .collect();
        let mut keep_if_disconnected_host = |worktree: &str, terminal_id: &str| {
            if let Some((machine, _)) = tempest_core::hosts::parse_host_path(worktree)
                && !connected_machines.contains(machine)
            {
                alive.insert(terminal_id.to_owned());
            }
        };
        for (worktree, tree) in &self.trees {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if let Some(id) = tab.terminal_id.as_deref() {
                        keep_if_disconnected_host(worktree, id);
                    }
                }
            }
        }
        for record in &self.windows {
            if let (Some(worktree), Some(tree)) =
                (record.worktree.as_deref(), record.detached_tree.as_ref())
            {
                for pane in tree.all_panes() {
                    for tab in &pane.tabs {
                        if let Some(id) = tab.terminal_id.as_deref() {
                            keep_if_disconnected_host(worktree, id);
                        }
                    }
                }
            }
        }
        if let Some(session) = &self.session {
            for (worktree, state) in session.all_pane_states() {
                for tab in state.tabs() {
                    if let Some(id) = tab.terminal_id.as_deref() {
                        keep_if_disconnected_host(worktree, id);
                    }
                }
            }
        }
        let effects = self.attention.reconcile_delivered(banners, &alive);
        self.perform(effects, cx);
        self.schedule_attention_tick(cx);
    }

    /// A program in a terminal asked for a notification.
    pub(super) fn terminal_notification(
        &mut self,
        terminal_id: &str,
        title: &str,
        body: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let (subject, hooks_active) = match self.hosted.get(terminal_id) {
            Some(hosted) => (self.subject_of(terminal_id, hosted), hosted.state.is_some()),
            None => (self.unhosted_subject_of(terminal_id), false),
        };
        let config = self.notifications_config();
        let effects = self.attention.terminal_notification(
            terminal_id,
            &subject,
            hooks_active,
            (title, body),
            self.now_ms(),
            &config,
        );
        self.perform(effects, cx);
    }

    /// A background (`NotifyOnly`) Run pane script finished.
    pub(super) fn script_notification(
        &mut self,
        terminal_id: &str,
        body: &str,
        keep_tab: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(subject) = self.run_terminal_subject(terminal_id) else {
            return;
        };
        let config = self.notifications_config();
        let effects = self.attention.script_notification(
            terminal_id,
            &subject,
            body,
            keep_tab,
            self.now_ms(),
            &config,
        );
        self.perform(effects, cx);
    }

    /// The user answered a permission prompt. Claude says nothing until
    /// the approved tool has finished, so do not wait to be told.
    pub(super) fn prompt_answered(&mut self, terminal_id: &str, cx: &mut Context<Self>) {
        if let Some(hosted) = self.hosted.get_mut(terminal_id)
            && hosted.state.as_deref() == Some("blocked")
        {
            hosted.state = Some("working".to_owned());
            self.sync_attention(cx);
            cx.notify();
        }
    }

    /// Route a notification click or `tempest.focus` request to the window
    /// that owns `terminal_id` (or its worktree), falling back to the active
    /// or first window.
    pub(crate) fn route_focus_terminal(&mut self, terminal_id: String, cx: &mut Context<Self>) {
        let target_record = self
            .window_owning_terminal(&terminal_id)
            .or_else(|| {
                let path = self
                    .locate_run_terminal(&terminal_id)
                    .map(|(p, _)| p)
                    .or_else(|| self.locate_terminal(&terminal_id).map(|(p, _, _)| p))
                    .or_else(|| self.hosted.get(&terminal_id).map(|h| h.worktree.clone()));
                path.as_deref().and_then(|p| self.primary_window_for_worktree(p))
            })
            .or_else(|| self.active_or_first_window());
        let Some((handle, view)) = target_record.map(|w| (w.handle, w.view.clone())) else {
            return;
        };
        let is_active = self.windows.iter().any(|w| w.handle == handle && w.is_active);
        cx.defer(move |cx| {
            let _ = view.update(cx, |v, cx| {
                v.focus_request = Some(terminal_id);
                cx.notify();
            });
            if !is_active {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
        });
    }

    /// Apply changed notification settings to the attention manager (pending
    /// notifications and Dock badge).
    pub(super) fn apply_notifications_config(&mut self, cx: &mut Context<Self>) {
        let effects = self.attention.config_changed(&self.notifications_config());
        self.perform(effects, cx);
    }

    /// Apply changed notification settings and save them.
    fn notifications_changed(&mut self, cx: &mut Context<Self>) {
        self.apply_notifications_config(cx);
        self.save_config(cx);
        cx.notify();
    }

    /// Turn every notification off, or back on.
    pub(super) fn toggle_silence(&mut self, cx: &mut Context<Self>) {
        let mut notifications = self.config.notifications.clone().unwrap_or_default();
        notifications.silenced = Some(notifications.silenced != Some(true));
        self.config.notifications = Some(notifications);
        self.notifications_changed(cx);
    }

    pub(super) fn is_worktree_muted(&self, worktree_path: &str) -> bool {
        self.notifications_config().muted_worktree_paths.iter().any(|path| path == worktree_path)
    }

    /// Stop, or resume, notifications and badge counts for one worktree.
    pub(super) fn toggle_worktree_muted(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        let mut notifications = self.config.notifications.clone().unwrap_or_default();
        let mut muted = notifications.muted_worktree_paths.take().unwrap_or_default();
        match muted.iter().position(|path| path == worktree_path) {
            Some(index) => {
                muted.remove(index);
            }
            None => muted.push(worktree_path.to_owned()),
        }
        notifications.muted_worktree_paths = Some(muted);
        self.config.notifications = Some(notifications);
        self.notifications_changed(cx);
    }

    /// A terminal appeared that this window did not start: the `tempest`
    /// command line launched an agent. Give it a tab, so nothing runs out
    /// of sight.
    pub(super) fn adopt_created(
        &mut self,
        terminal_id: &str,
        terminal: HcTerminal,
        cx: &mut Context<Self>,
    ) {
        // A script's terminal belongs to its Run pane tab; one no tab has
        // is ended.
        if super::is_run_terminal(&terminal) {
            if let Some(left) = self.left_run(&terminal) {
                self.end_host_runs(vec![left], cx).detach();
            }
            return;
        }
        if self.locate_terminal_anywhere(terminal_id).is_some() {
            return;
        }
        let worktree = terminal.labels.get(LABEL_WORKTREE).cloned().unwrap_or_default();
        if worktree.is_empty() {
            return;
        }
        let wants_focus = terminal.labels.get(labels::FOCUS).is_some_and(|focus| focus == "1");
        if tempest_core::cloud_worktrees::is_local_path(&worktree)
            && !self.worktrees.values().flatten().any(|ws| ws.path == worktree)
        {
            self.refresh_worktrees(cx);
            self.reload_fan_out_runs(cx);
        }
        if !self.trees.contains_key(&worktree) {
            self.running.insert(terminal_id.to_owned(), terminal);
            if self.session.is_some() {
                self.ensure_worktree_tree(&worktree, cx);
                if wants_focus {
                    self.route_focus_terminal(terminal_id.to_owned(), cx);
                }
            }
            return;
        }
        let Some(tree) = self.trees.get(&worktree) else {
            return;
        };
        let focused_pane =
            self.primary_window_for_worktree(&worktree).and_then(|w| w.focused_pane.clone());
        let pane_id = focused_pane
            .filter(|id| tree.find_pane(id).is_some())
            .or_else(|| tree.all_panes().first().map(|pane| pane.id.clone()));
        let Some(pane_id) = pane_id else {
            return;
        };
        let tab = tab_for_stray(terminal_id, &terminal);
        let tree = tree.updating_pane(&pane_id, &|pane| {
            let mut pane = pane.clone();
            // In the background unless asked: the user's own tab stays put.
            if wants_focus || pane.selected_tab_id.is_none() {
                pane.selected_tab_id = Some(tab.id.clone());
            }
            pane.tabs.push(tab.clone());
            pane
        });
        self.trees.insert(worktree.clone(), tree);
        self.drop_closed_terminals(cx);
        self.save_tree(&worktree, cx);
        if wants_focus {
            self.route_focus_terminal(terminal_id.to_owned(), cx);
        }
    }

    /// Store an agent's session id on its tab, bound strictly to the terminal's
    /// expected worktree and agent kind so a remote terminal can never overwrite
    /// a local tab (or a tab of a different kind/host) on an id collision.
    pub(super) fn remember_session(
        &mut self,
        terminal_id: &str,
        expected_worktree: &str,
        expected_kind: &str,
        session: &str,
        cx: &mut Context<Self>,
    ) {
        // A session PR Review started for a pull request: asking about
        // that pull request again goes to it, even once its tab is closed.
        if self.review_sessions.record_session(terminal_id, expected_worktree, session) {
            self.save_review_sessions(cx);
        }
        let mut updated = false;
        let mut is_omlx = self.hosted_omlx.contains(terminal_id);
        if let Some(tree) = self.trees.get(expected_worktree)
            && let Some((pane_id, tab_id, tab_omlx)) =
                tree.all_panes().into_iter().find_map(|pane| {
                    pane.tabs
                        .iter()
                        .find(|tab| {
                            tab.terminal_id.as_deref() == Some(terminal_id)
                                && tab_matches_agent_kind(tab.kind, expected_kind)
                        })
                        .map(|tab| (pane.id.clone(), tab.id.clone(), tab.use_omlx))
                })
        {
            is_omlx |= tab_omlx;
            let already = tree.find_pane(&pane_id).is_some_and(|pane| {
                pane.tabs
                    .iter()
                    .any(|tab| tab.id == tab_id && tab.session_id.as_deref() == Some(session))
            });
            if !already {
                let tree = tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                        tab.session_id = Some(session.to_owned());
                    }
                    pane
                });
                self.trees.insert(expected_worktree.to_owned(), tree);
                self.save_tree(expected_worktree, cx);
                updated = true;
            }
        }
        // Also check detached windows associated with `expected_worktree`.
        for record in &mut self.windows {
            if record.worktree.as_deref() != Some(expected_worktree) {
                continue;
            }
            let Some(tree) = record.detached_tree.as_ref() else {
                continue;
            };
            let Some((pane_id, tab_id, tab_omlx)) = tree.all_panes().into_iter().find_map(|pane| {
                pane.tabs
                    .iter()
                    .find(|tab| {
                        tab.terminal_id.as_deref() == Some(terminal_id)
                            && tab_matches_agent_kind(tab.kind, expected_kind)
                    })
                    .map(|tab| (pane.id.clone(), tab.id.clone(), tab.use_omlx))
            }) else {
                continue;
            };
            is_omlx |= tab_omlx;
            let already = tree.find_pane(&pane_id).is_some_and(|pane| {
                pane.tabs
                    .iter()
                    .any(|tab| tab.id == tab_id && tab.session_id.as_deref() == Some(session))
            });
            if !already {
                let next = tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                        tab.session_id = Some(session.to_owned());
                    }
                    pane
                });
                record.detached_tree = Some(next);
                updated = true;
            }
        }
        if is_omlx {
            self.record_omlx_session(expected_kind, session, cx);
        }
        if updated {
            self.save_windows_state(cx);
            let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
            let wt = expected_worktree.to_owned();
            cx.defer(move |cx| {
                for view in views {
                    let _ = view.update(cx, |v, cx| v.sync_vcs_session(&wt, cx));
                }
            });
        }
    }

    pub(super) fn tab_activity(&self, tab: &PaneTab) -> Option<Activity> {
        self.hosted.get(tab.terminal_id.as_ref()?)?.activity()
    }

    /// One activity for all of a worktree's agents (`Activity::summary`).
    pub(super) fn worktree_activity(&self, worktree_path: &str) -> Option<Activity> {
        if tempest_core::cloud_worktrees::is_cloud_path(worktree_path) {
            return self.cloud_activity(worktree_path);
        }
        Activity::summary(
            self.hosted.values().filter(|hosted| hosted.worktree == worktree_path).filter_map(
                |hosted| {
                    let asks = tempest_core::attention::reports_needing_input(&hosted.kind);
                    Some((hosted.activity()?, asks))
                },
            ),
        )
    }

    /// The user is looking at these terminals: whatever they finished is
    /// now seen. Recorded as a label, so it holds across launches.
    pub(super) fn mark_seen(&mut self, visible: &[String]) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let mut updates = Vec::new();
        for id in visible {
            if let Some(hosted) = self.hosted.get_mut(id)
                && hosted.turn > hosted.seen_turn
                && hosted.state.as_deref() != Some("working")
            {
                hosted.seen_turn = hosted.turn;
                updates.push((hosted.address.clone(), hosted.turn));
            }
        }
        if updates.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            for (address, turn) in updates {
                let labels = BTreeMap::from([(LABEL_SEEN.to_owned(), turn.to_string())]);
                let _ = host.client().label(&address, &labels);
            }
        });
    }

    /// What to run for a tab, and the kind to label its terminal with.
    /// `None` while an agent's command is being worked out in the
    /// background (the view is told when it is ready), or when it cannot
    /// be: `tab_errors` then says why.
    pub(super) fn launch_for_tab(
        &mut self,
        tab: &PaneTab,
        terminal_id: &str,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<(AgentCommand, &'static str)> {
        let cloud_session = tempest_core::cloud_worktrees::session_id_of(worktree_path);
        if cloud_session.is_some() && tab.kind != PaneTabKind::Claude {
            self.tab_errors.entry(tab.id.clone()).or_insert_with(|| {
                "A Claude Cloud session runs only Claude: its files are not on this Mac.".to_owned()
            });
            return None;
        }
        let cloud_session = cloud_session.map(str::to_owned);
        let kind = match tab.kind {
            PaneTabKind::Shell => {
                let launch_key = (worktree_path.to_owned(), terminal_id.to_owned());
                if let Some((prepared_kind, command)) = self.prepared.remove(&launch_key)
                    && prepared_kind == "shell"
                {
                    return Some((command, "shell"));
                }
                if self.launching.contains(&launch_key) || self.tab_errors.contains_key(&tab.id) {
                    return None;
                }
                if let Some(ant_session_id) = self
                    .launch_overrides
                    .get(&launch_key)
                    .and_then(|ov| ov.ant_connect_session_id.clone())
                {
                    self.launching.insert(launch_key.clone());
                    self.launch_overrides.remove(&launch_key);
                    let config = self.config.clone();
                    let paths = self.paths.clone();
                    let cloud_client = self.cloud_client.clone();
                    let allow_keychain = self.live;
                    let tab_id = tab.id.clone();
                    cx.spawn(async move |this, cx| {
                        let built = cx
                            .background_executor()
                            .spawn(async move {
                                let resolver = PathResolver::default();
                                let launcher = AgentLauncher::new(&config, &resolver, &paths);
                                let api_key = if !allow_keychain && cloud_client.is_system_default()
                                {
                                    None
                                } else {
                                    cloud_client.managed_api_key_for_terminal(allow_keychain)
                                };
                                launcher
                                    .ant_connect(&ant_session_id, api_key)
                                    .map_err(|err| err.to_string())
                            })
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            this.launching.remove(&launch_key);
                            match built {
                                Ok(command) => {
                                    this.prepared.insert(launch_key, ("shell".to_owned(), command));
                                }
                                Err(error) => {
                                    this.tab_errors.insert(tab_id, error);
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                    return None;
                }
                #[cfg(test)]
                let command = if self.live {
                    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
                    vec![shell, "-l".into()]
                } else {
                    vec!["/bin/zsh".into(), "-f".into()]
                };
                #[cfg(not(test))]
                let command = {
                    let shell = std::env::var("SHELL")
                        .unwrap_or_else(|_| tempest_core::shell::login_shell().into());
                    vec![shell, "-l".into()]
                };
                return Some((AgentCommand { command, ..Default::default() }, "shell"));
            }
            PaneTabKind::Claude => "claude",
            PaneTabKind::Codex => "codex",
            PaneTabKind::Pi => "pi",
            PaneTabKind::Antigravity => "antigravity",
            PaneTabKind::Vibe => "vibe",
            // A file in the user's terminal editor.
            PaneTabKind::Editor => {
                let path = tab.editor_file_path.as_deref()?;
                let editor = self
                    .config
                    .editor
                    .as_deref()
                    .filter(|editor| !editor.is_empty() && *editor != "monaco")
                    .unwrap_or("nvim");
                let command = editor_command(editor, path, tab.editor_line_number);
                return Some((AgentCommand { command, ..Default::default() }, "editor"));
            }
            _ => return None,
        };
        // Already running locally in the core for this exact worktree and kind:
        // attach instead of starting anew (never matched against a colliding
        // remote terminal with the same id).
        if self.hosted.get(terminal_id).is_some_and(|hosted| {
            !tempest_term::hosted::is_remote(&hosted.address)
                && hosted.worktree == worktree_path
                && hosted.kind == kind
        }) {
            return Some((AgentCommand::default(), kind));
        }
        let launch_key = (worktree_path.to_owned(), terminal_id.to_owned());
        if let Some((prepared_kind, command)) = self.prepared.remove(&launch_key)
            && prepared_kind == kind
        {
            return Some((command, kind));
        }
        if self.tab_errors.contains_key(&tab.id) || !self.launching.insert(launch_key.clone()) {
            return None;
        }

        // Finding the program, reading the Keychain and asking Codex about
        // its hooks all take time, so none of it happens on this thread.
        let config = self.config.clone();
        let paths = self.paths.clone();
        let hook = self.hook_binary.clone();
        let tab_kind = tab.kind;
        let launch_override = self.launch_overrides.remove(&launch_key);
        let teleport_session_id =
            launch_override.as_ref().and_then(|o| o.teleport_session_id.clone());
        let mut mcp_env = BTreeMap::new();
        if tab_kind == PaneTabKind::Vibe {
            let worktree =
                self.worktrees.values().flatten().find(|worktree| worktree.path == worktree_path);
            let repo =
                worktree.and_then(|wt| self.repos.iter().find(|repo| repo.path == wt.repo_path));
            mcp_env.extend(tempest_core::agents::terminal_context_env(
                terminal_id,
                worktree_path,
                worktree.map(|wt| (wt.id.as_str(), wt.name.as_str())),
                repo.map(|repo| repo.id.as_str()),
                kind,
            ));
            mcp_env.insert(
                "TEMPEST_CONFIG_DIR".to_owned(),
                self.paths.root().to_string_lossy().into_owned(),
            );
            mcp_env.insert("TEMPEST_HC_SESSION".to_owned(), tempest_hc::session_name());
        }
        let params = LaunchParams {
            worktree_path: worktree_path.to_owned(),
            terminal_id: Some(terminal_id.to_owned()),
            // A tab that had a session picks it up again.
            resume: tab.resume || tab.session_id.is_some(),
            session_id: tab.session_id.clone(),
            // What the agent was started to do, if anything. Kept until creation
            // is confirmed so hiding/reopening a hosted tab before creation
            // completes does not lose the prompt.
            prompt: self
                .first_prompts
                .get(&launch_key)
                .cloned()
                .or_else(|| launch_override.as_ref().and_then(|o| o.prompt.clone())),
            model: launch_override.as_ref().and_then(|o| o.model.clone()),
            effort: launch_override.as_ref().and_then(|o| o.effort.clone()),
            with_channel: tab_kind == PaneTabKind::Claude
                && self.pr_monitor.store.is_monitoring(worktree_path),
            mcp_env,
            use_omlx: tab.use_omlx,
            ..Default::default()
        };
        let tab_id = tab.id.clone();
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move {
                    if let Some(session_id) = cloud_session {
                        build_cloud_attach_command(&config, &paths, &session_id)
                    } else if let Some(session_id) = teleport_session_id {
                        build_teleport_command(
                            &config,
                            &paths,
                            hook.as_deref(),
                            &session_id,
                            &params.worktree_path,
                        )
                    } else {
                        build_command(tab_kind, &config, &paths, hook.as_deref(), &params)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.launching.remove(&launch_key);
                match built {
                    Ok(command) => {
                        if let Some(reason) = &command.hooks_disabled_reason {
                            eprintln!("tempest: {kind} is running without hooks: {reason}");
                        }
                        this.prepared.insert(launch_key, (kind.to_owned(), command));
                    }
                    Err(error) => {
                        eprintln!("tempest: could not start {kind}: {error}");
                        this.tab_errors.insert(tab_id, error.clone());
                        if this
                            .pending_launch_comments
                            .get(&launch_key.1)
                            .is_some_and(|p| p.worktree == launch_key.0)
                        {
                            this.fail_pending_launch_comments(&launch_key.1, error.clone(), cx);
                        }
                        if this
                            .pending_check_fix_launches
                            .get(&launch_key.1)
                            .is_some_and(|p| p.worktree == launch_key.0)
                        {
                            this.fail_pending_check_fix_launch(&launch_key.1, error, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        None
    }
}

impl AppView {
    /// Bring a terminal's tab forward, in its worktree, at the next frame:
    /// a click on its notification. Routes to the window that owns the
    /// terminal or its worktree when multiple windows are open.
    pub fn focus_terminal(&mut self, terminal_id: String, cx: &mut Context<Self>) {
        let other_owner = {
            let core = self.core.read(cx);
            core.window_owning_terminal(&terminal_id)
                .or_else(|| {
                    let path = core
                        .locate_run_terminal(&terminal_id)
                        .map(|(p, _)| p)
                        .or_else(|| core.locate_terminal(&terminal_id).map(|(p, _, _)| p))
                        .or_else(|| core.hosted.get(&terminal_id).map(|h| h.worktree.clone()));
                    path.as_deref().and_then(|p| core.primary_window_for_worktree(p))
                })
                .filter(|w| w.handle != self.window_handle)
                .map(|w| w.handle)
        };
        if other_owner.is_some() {
            self.core.update(cx, |core, cx| core.route_focus_terminal(terminal_id, cx));
            return;
        }
        self.focus_request = Some(terminal_id);
        cx.notify();
    }

    /// Reveal a terminal tab by leaving overlays and Git/jj view and clearing
    /// any conflicting pane maximization.
    pub(super) fn reveal_terminal_tab(
        &mut self,
        path: &str,
        pane_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;
        self.vcs_mode.remove(path);
        if self.maximized_panes.get(path).is_some_and(|maximized| maximized != pane_id) {
            self.maximized_panes.remove(path);
        }
        // Only switch worktree if this window isn't already showing the pane
        // (e.g. a detached window holding `pane_id`).
        let already_in_this_window =
            self.current_tree(cx).is_some_and(|(_, tree)| tree.find_pane(pane_id).is_some());
        if !already_in_this_window {
            self.select_worktree(path, window, cx);
        }
        self.select_tab(pane_id, tab_id, window, cx);
    }

    /// Bring forward the tab `focus_request` names. Its worktree may not
    /// have been opened this run (a notification can be about any terminal
    /// herdr-core holds), and at launch, when the click on a banner is what
    /// started Tempest, nothing is loaded yet: the request waits for that.
    pub(super) fn answer_focus_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut terminal_id) = self.focus_request.take() else {
            return;
        };
        if self.core.read(cx).manager.is_none() {
            self.focus_request = Some(terminal_id);
            return;
        }
        // A cloud session goes by its worktree path.
        if tempest_core::cloud_worktrees::is_cloud_path(&terminal_id) {
            let other = {
                let core = self.core.read(cx);
                if core.cloud_worktrees.find(&terminal_id).is_none() {
                    return;
                }
                core.primary_window_for(&terminal_id)
                    .filter(|w| w.id != self.window_id)
                    .map(|w| (w.handle, w.view.clone()))
            };
            if let Some((handle, view)) = other {
                cx.defer(move |cx| {
                    let _ = view.update(cx, |app, cx| {
                        app.focus_request = Some(terminal_id);
                        cx.notify();
                    });
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                });
                return;
            }
            self.select_worktree(&terminal_id, window, cx);
            self.reveal_selected_worktree(window, cx);
            // Go to the Claude tab that shows it: the one in front, or any.
            let in_front = self.current_pane(cx).and_then(|pane| pane.selected_tab()).cloned();
            let tabs = self.core.read(cx).trees.get(&terminal_id).map(|tree| {
                tree.all_panes().into_iter().flat_map(|pane| pane.tabs.clone()).collect::<Vec<_>>()
            });
            let shown = in_front
                .into_iter()
                .chain(tabs.into_iter().flatten())
                .find(|tab| tab.kind == PaneTabKind::Claude)
                .and_then(|tab| tab.terminal_id);
            match shown {
                Some(shown) => terminal_id = shown,
                None => return,
            }
        }
        // If another window owns this terminal (e.g. a detached window or
        // another primary window showing its worktree), hand off and activate it.
        let other_owner = {
            let core = self.core.read(cx);
            core.window_owning_terminal(&terminal_id)
                .filter(|w| w.handle != self.window_handle)
                .map(|w| w.handle)
        };
        if other_owner.is_some() {
            self.core.update(cx, |core, cx| core.route_focus_terminal(terminal_id, cx));
            return;
        }
        let run_loc = self.core.read(cx).locate_run_terminal(&terminal_id);
        if let Some((path, run_tab_id)) = run_loc {
            // If another primary window owns this worktree, route there.
            let other_primary = self
                .core
                .read(cx)
                .primary_window_for_worktree(&path)
                .filter(|w| w.handle != self.window_handle);
            if other_primary.is_some() {
                self.core.update(cx, |core, cx| core.route_focus_terminal(terminal_id, cx));
                return;
            }
            // A full-window modal (Settings, dialog, About) covers the Run pane;
            // hold the reveal until the modal closes rather than withdrawing the
            // banner behind it.
            if self.has_blocking_overlay() {
                self.focus_request = Some(terminal_id);
                return;
            }
            let exists = self.core.read(cx).worktrees.values().flatten().any(|w| w.path == path);
            if !exists {
                self.core.update(cx, |core, cx| core.forget_run_pane(&path, cx));
                return;
            }
            self.reveal_run_tab(&path, &run_tab_id, window, cx);
            if window.is_window_active() {
                self.core.update(cx, |core, cx| core.mark_terminal_seen(&terminal_id, cx));
            }
            return;
        }
        // Check this window's detached tree first, then primary trees.
        let local_detached = if self.detached {
            self.current_tree(cx).and_then(|(path, tree)| {
                let path = path.to_owned();
                tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane
                        .tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id.as_str()))?;
                    Some((path.clone(), pane.id.clone(), tab.id.clone()))
                })
            })
        } else {
            None
        };
        let (found, worktree) = if let Some(loc) = local_detached {
            (Some(loc), None)
        } else {
            self.core.update(cx, |core, cx| {
                let mut found = core.locate_terminal(&terminal_id);
                let worktree = core.hosted.get(&terminal_id).map(|hosted| hosted.worktree.clone());
                if found.is_none()
                    && let Some(path) = &worktree
                {
                    core.ensure_worktree_tree(path, cx);
                    found = core.locate_terminal(&terminal_id);
                }
                (found, worktree)
            })
        };
        // If another primary window owns the target worktree, hand off to it.
        let target_path = found.as_ref().map(|(p, _, _)| p.as_str()).or(worktree.as_deref());
        if let Some(path) = target_path
            && !self.detached
            && self
                .core
                .read(cx)
                .primary_window_for_worktree(path)
                .is_some_and(|w| w.handle != self.window_handle)
        {
            self.core.update(cx, |core, cx| core.route_focus_terminal(terminal_id, cx));
            return;
        }
        match (found, worktree) {
            (Some((path, pane_id, tab_id)), _) => {
                self.reveal_terminal_tab(&path, &pane_id, &tab_id, window, cx);
                if window.is_window_active() {
                    self.core.update(cx, |core, cx| core.mark_terminal_seen(&terminal_id, cx));
                }
            }
            // The worktree is there, but no tab shows this terminal.
            (None, Some(path)) if self.core.read(cx).trees.contains_key(&path) => {
                self.set_pr_review_open(false, window, cx);
                self.set_pr_triage_open(false, window, cx);
                self.managing = None;
                self.fan_out_view = None;
                self.scheduled_work = None;
                self.claude_cloud = None;
                self.change_reviews = None;
                self.architecture = None;
                self.vcs_mode.remove(&path);
                self.select_worktree(&path, window, cx);
            }
            (None, _) => {}
        }
    }

    /// Development aid: post a notification about the selected
    /// worktree's last terminal tab, as a program in it would
    /// (TEMPEST_SMOKE_NOTIFY).
    pub fn post_smoke_notification(&mut self, cx: &mut Context<Self>) {
        let terminal_id = self.current_tree(cx).and_then(|(_, tree)| {
            tree.all_panes()
                .into_iter()
                .flat_map(|pane| pane.tabs.iter().filter_map(|tab| tab.terminal_id.clone()))
                .last()
        });
        let Some(terminal_id) = terminal_id else {
            eprintln!("tempest: TEMPEST_SMOKE_NOTIFY found no terminal to notify about");
            return;
        };
        self.core.update(cx, |core, cx| {
            let identifier =
                core.attention.terminal_notification_identifier(&terminal_id, core.now_ms());
            if let Some(evicted) =
                core.attention.record_osc_delivered(&terminal_id, identifier.clone())
            {
                core.perform(vec![evicted], cx);
            }
            native::post_notification(&identifier, "Tempest", "A test notification: click it", cx);
        });
    }

    /// Show the agent that has waited longest for the user, preferring
    /// those that need input.
    pub(super) fn go_to_next_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let terminal_id = {
            let core = self.core.read(cx);
            let waiting = core.attention.waiting();
            waiting
                .iter()
                .find(|agent| !core.attention.is_looking_at(&agent.terminal_id))
                .or(waiting.first())
                .map(|agent| agent.terminal_id.clone())
        };
        let Some(terminal_id) = terminal_id else {
            return;
        };
        if tempest_core::cloud_worktrees::is_cloud_path(&terminal_id) {
            return self.focus_terminal(terminal_id, cx);
        }
        // If another window owns this terminal or its worktree, activate that window.
        let other_owner = {
            let core = self.core.read(cx);
            core.window_owning_terminal(&terminal_id)
                .or_else(|| {
                    let path = core
                        .locate_terminal(&terminal_id)
                        .map(|(p, _, _)| p)
                        .or_else(|| core.hosted.get(&terminal_id).map(|h| h.worktree.clone()));
                    path.as_deref().and_then(|p| core.primary_window_for_worktree(p))
                })
                .filter(|w| w.handle != self.window_handle)
                .map(|w| w.handle)
        };
        if other_owner.is_some() {
            self.core.update(cx, |core, cx| core.route_focus_terminal(terminal_id, cx));
            return;
        }
        let found = self.core.update(cx, |core, cx| {
            let mut found = core.locate_terminal(&terminal_id);
            if found.is_none()
                && let Some(worktree) = core.hosted.get(&terminal_id).map(|h| h.worktree.clone())
            {
                core.ensure_worktree_tree(&worktree, cx);
                found = core.locate_terminal(&terminal_id);
            }
            found
        });
        let Some((path, pane_id, tab_id)) = found else {
            return;
        };
        self.reveal_terminal_tab(&path, &pane_id, &tab_id, window, cx);
    }

    /// The sidebar's list of agents doing or wanting something, most
    /// urgent first. Clicking one goes to it.
    pub(super) fn render_attention_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let core = self.core.read(cx);
        let now = core.now_ms();
        let silenced = core.notifications_config().silenced;
        let mut list =
            div().id("attention-list").flex_1().overflow_y_scroll().p_2().flex().flex_col().gap_1();
        let active = core.attention.active();
        if active.is_empty() {
            list = list.child(
                div().p_2().text_color(theme::overlay()).child("No agents need you right now."),
            );
        }
        for agent in active {
            let terminal_id = agent.terminal_id.clone();
            let state = match agent.state {
                Activity::NeedsInput => "Needs input",
                Activity::DoneUnseen => "Finished",
                Activity::Working => "Working",
                Activity::Idle => "Idle",
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("attention-{}", agent.terminal_id)))
                    .px_2()
                    .py_1p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.focus_terminal(terminal_id.clone(), cx);
                    }))
                    .child(
                        div()
                            .size(px(7.))
                            .flex_none()
                            .rounded_full()
                            .bg(activity_color(agent.state)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .child(div().truncate().child(agent.subject.agent_display()))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .child(agent.subject.worktree_display()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(format!("{state} · {}", elapsed(agent.since, now))),
                    ),
            );
        }
        let link = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .cursor_pointer()
                .text_color(theme::subtext())
                .hover(|style| style.text_color(theme::text()))
                .child(label)
        };
        div()
            .w_full()
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::crust())
            .border_r_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_size(px(11.))
                    .child(div().flex_1().text_color(theme::overlay()).child("ATTENTION"))
                    .child(
                        link("attention-silence", if silenced { "Unsilence" } else { "Silence" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.core.update(cx, |core, cx| core.toggle_silence(cx));
                            })),
                    ),
            )
            .child(list)
    }

    /// Quit, asking first if that would stop something that is busy.
    ///
    /// With sessions kept on quit (the default) nothing stops: they run on
    /// in herdr-core. With `sessionsOnQuit: "stop"`, working agents and
    /// running commands would be killed, so the user chooses.
    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let already = self.core.update(cx, |core, _| std::mem::replace(&mut core.quitting, true));
        if already {
            return;
        }
        let (host, stopping, dirty_snapshots) = {
            let core = self.core.read(cx);
            (
                core.host.clone(),
                core.sessions_on_quit == SessionsOnQuit::Stop,
                core.dirty_editor_snapshots(cx),
            )
        };
        if host.is_none() && dirty_snapshots.is_empty() {
            // Without herdr-core and with no unsaved editors, quit immediately.
            // `cx.on_app_quit` reaps port forwards asynchronously off the main thread.
            cx.quit();
            return;
        }
        let core_entity = self.core.clone();
        cx.spawn_in(window, async move |_this, cx| {
            // Revisions explicitly approved for discard by the user in this quit flow.
            let mut approved_discard: HashMap<gpui_kit::EntityId, u64> = HashMap::new();
            let mut hosted_decided: Option<(SessionsOnQuit, usize)> = None;

            loop {
                // 1. Check for any dirty editors not yet approved for discard at
                //    their current revision (including edits made while an async
                //    prompt or hosted-session query was running).
                let unapproved: Vec<(gpui_kit::EntityId, String, u64)> = core_entity
                    .read_with(cx, |core, cx| {
                        core.dirty_editor_snapshots(cx)
                            .into_iter()
                            .filter(|(id, _, rev)| approved_discard.get(id) != Some(rev))
                            .collect()
                    });
                if !unapproved.is_empty() {
                    let dirty_names: Vec<&str> =
                        unapproved.iter().map(|(_, name, _)| name.as_str()).collect();
                    let detail = if dirty_names.len() == 1 {
                        format!(
                            "{} has unsaved changes. Quitting now will discard them.",
                            dirty_names[0]
                        )
                    } else {
                        let preview: Vec<&str> = dirty_names.iter().take(4).copied().collect();
                        let extra = dirty_names.len().saturating_sub(preview.len());
                        let list = if extra > 0 {
                            format!("{}, and {extra} more", preview.join(", "))
                        } else {
                            preview.join(", ")
                        };
                        format!(
                            "{} editors have unsaved changes ({list}). Quitting now will discard them.",
                            dirty_names.len()
                        )
                    };
                    let answer = cx.update(|window, cx| {
                        window.prompt(
                            gpui_kit::PromptLevel::Warning,
                            "Quit with unsaved changes?",
                            Some(&detail),
                            &["Save All and Quit", "Discard Changes and Quit", "Cancel"],
                            cx,
                        )
                    });
                    let answer = match answer {
                        Ok(answer) => answer.await.ok(),
                        Err(_) => None,
                    };
                    match answer {
                        Some(0) => {
                            // Save ONLY editors covered by the current prompt (not
                            // revisions the user already explicitly approved to discard).
                            let save_targets: std::collections::HashSet<gpui_kit::EntityId> =
                                unapproved.iter().map(|(id, _, _)| *id).collect();
                            let dirty_editors: Vec<
                                gpui_kit::Entity<crate::editor_view::EditorView>,
                            > = core_entity.read_with(cx, |core, cx| {
                                core.editors
                                    .values()
                                    .filter(|ed| {
                                        save_targets.contains(&ed.entity_id())
                                            && ed.read(cx).is_dirty()
                                    })
                                    .cloned()
                                    .collect()
                            });
                            let mut save_tasks = Vec::with_capacity(dirty_editors.len());
                            for ed in dirty_editors {
                                if let Ok(task) = cx.update(|window, cx| {
                                    ed.update(cx, |ed, cx| ed.save(window, cx))
                                }) {
                                    save_tasks.push(task);
                                }
                            }
                            let mut any_failed = false;
                            for task in save_tasks {
                                if !task.await {
                                    any_failed = true;
                                }
                            }
                            // Only abort on failed saves for the targeted editors;
                            // previously approved discards stay discarded, and any
                            // brand-new edits made during save are caught by the loop.
                            let target_still_dirty = core_entity.read_with(cx, |core, cx| {
                                core.dirty_editor_snapshots(cx).into_iter().any(|(id, _, rev)| {
                                    save_targets.contains(&id)
                                        && unapproved
                                            .iter()
                                            .any(|(uid, _, urev)| *uid == id && *urev == rev)
                                })
                            });
                            if any_failed || target_still_dirty {
                                core_entity.update(cx, |core, cx| {
                                    core.quitting = false;
                                    core.updates.quit_cancelled();
                                    core.show_notice(
                                        "Quit cancelled: some unsaved changes could not be saved."
                                            .to_owned(),
                                        cx,
                                    );
                                });
                                return;
                            }
                        }
                        Some(1) => {
                            for (id, _, rev) in &unapproved {
                                approved_discard.insert(*id, *rev);
                            }
                        }
                        _ => {
                            core_entity.update(cx, |core, _| {
                                core.quitting = false;
                                core.updates.quit_cancelled();
                            });
                            return;
                        }
                    }
                }

                // 2. Ask about running hosted sessions once, if applicable.
                if hosted_decided.is_none()
                    && let Some(host) = host.clone()
                {
                    let hosted = cx
                        .background_executor()
                        .spawn(async move { host.hosted().unwrap_or_default() })
                        .await;
                    // Stopping is for what runs on this machine. What runs on a
                    // host stays, whatever the setting: it is ended by closing its tab.
                    let hosted: BTreeMap<String, HcTerminal> = hosted
                        .into_iter()
                        .filter(|(_, terminal)| {
                            !stopping || !tempest_term::hosted::is_remote(&terminal.address)
                        })
                        .collect();
                    let is_agent = |terminal: &HcTerminal| {
                        matches!(
                            terminal.labels.get(LABEL_KIND).map(String::as_str),
                            Some("claude" | "codex" | "pi" | "antigravity" | "vibe")
                        )
                    };
                    let agents = hosted
                        .values()
                        .filter(|terminal| is_agent(terminal))
                        .filter(|terminal| terminal.reported_state() == Some("working"))
                        .count();
                    let commands = hosted
                        .values()
                        .filter(|terminal| !is_agent(terminal))
                        .filter(|terminal| {
                            terminal
                                .foreground
                                .as_ref()
                                .is_some_and(|program| !is_shell_name(&program.name))
                        })
                        .count();

                    let mut choice =
                        if stopping { SessionsOnQuit::Stop } else { SessionsOnQuit::Keep };
                    if stopping && agents + commands > 0 {
                        let detail = format!(
                            "{}. Quitting now will stop them.",
                            describe_busy(agents, commands)
                        );
                        let answer = cx.update(|window, cx| {
                            window.prompt(
                                gpui_kit::PromptLevel::Warning,
                                "Stop sessions that are still running?",
                                Some(&detail),
                                &["Stop and Quit", "Keep Running and Quit", "Cancel"],
                                cx,
                            )
                        });
                        let answer = match answer {
                            Ok(answer) => answer.await.ok(),
                            // Never stop busy sessions on a question that could not be asked.
                            Err(_) => Some(1),
                        };
                        choice = match answer {
                            Some(0) => SessionsOnQuit::Stop,
                            Some(1) => SessionsOnQuit::Keep,
                            _ => {
                                core_entity.update(cx, |core, _| {
                                    core.quitting = false;
                                    core.updates.quit_cancelled();
                                });
                                return;
                            }
                        };
                    }
                    hosted_decided = Some((choice, hosted.len()));
                }

                // 3. Final UI-thread revalidation before quitting: if any editor
                //    was dirtied (or further edited past an approved discard
                //    revision) while prompts or queries ran, loop back and ask!
                let new_unapproved = core_entity.read_with(cx, |core, cx| {
                    core.dirty_editor_snapshots(cx)
                        .into_iter()
                        .any(|(id, _, rev)| approved_discard.get(&id) != Some(&rev))
                });
                if new_unapproved {
                    continue;
                }

                let keep_notice = matches!(
                    hosted_decided,
                    Some((SessionsOnQuit::Keep, count)) if count > 0
                );
                if let Some((choice, count)) = hosted_decided {
                    core_entity.update(cx, |core, cx| {
                        core.sessions_on_quit = choice;
                        if keep_notice {
                            native::post_notification(
                                native::SESSIONS_KEPT_NOTIFICATION,
                                "Tempest",
                                &format!(
                                    "{count} {} still running in the background. Reopen Tempest to pick up where you left off, or run `tempest sessions stop --all`.",
                                    if count == 1 { "session is" } else { "sessions are" }
                                ),
                                cx,
                            );
                        }
                    });
                }
                if keep_notice {
                    native::notifications_posted(cx, Duration::from_secs(1)).await;
                }
                // Re-check once more after the notification wait before final quit.
                let edited_during_notify = core_entity.read_with(cx, |core, cx| {
                    core.dirty_editor_snapshots(cx)
                        .into_iter()
                        .any(|(id, _, rev)| approved_discard.get(&id) != Some(&rev))
                });
                if edited_during_notify {
                    continue;
                }
                core_entity.update(cx, |_, cx| {
                    cx.quit();
                });
                return;
            }
        })
        .detach();
    }
}

/// Build the command that shows a running cloud session. Slow, as below.
fn build_cloud_attach_command(
    config: &AppConfig,
    paths: &Paths,
    session_id: &str,
) -> Result<AgentCommand, String> {
    let resolver = PathResolver::default();
    let keychain = MacKeychain::from_env()
        .map_err(|error| format!("Invalid Keychain configuration: {error}"))?;
    let launcher =
        AgentLauncher { secrets: Some(&keychain), ..AgentLauncher::new(config, &resolver, paths) };
    launcher.claude_cloud_attach(session_id).map_err(|error| error.to_string())
}

fn build_teleport_command(
    config: &AppConfig,
    paths: &Paths,
    hook_binary: Option<&Path>,
    session_id: &str,
    worktree_path: &str,
) -> Result<AgentCommand, String> {
    let resolver = PathResolver::default();
    let keychain = MacKeychain::from_env()
        .map_err(|error| format!("Invalid Keychain configuration: {error}"))?;
    let tempest = hook_binary
        .and_then(|hook| Some(hook.parent()?.join("tempest")))
        .filter(|tempest| tempest.is_file());
    let launcher = AgentLauncher {
        hook_binary,
        mcp_binary: tempest.as_deref(),
        secrets: Some(&keychain),
        ..AgentLauncher::new(config, &resolver, paths)
    };
    launcher.claude_teleport(session_id, worktree_path).map_err(|error| error.to_string())
}

/// Build an agent's command line. Slow: call it off the main thread.
fn build_command(
    kind: PaneTabKind,
    config: &AppConfig,
    paths: &Paths,
    hook_binary: Option<&Path>,
    params: &LaunchParams,
) -> Result<AgentCommand, String> {
    let resolver = PathResolver::default();
    let keychain = MacKeychain::from_env()
        .map_err(|error| format!("Invalid Keychain configuration: {error}"))?;
    let probe = |codex: &Path, hooks: &str, cwd: &str| {
        probe_codex_hook_trust(codex, hooks, cwd, resolver.search_path())
    };
    // `tempest`, installed beside the hook helper, serves the MCP tools.
    let tempest = hook_binary
        .and_then(|hook| Some(hook.parent()?.join("tempest")))
        .filter(|tempest| tempest.is_file());
    let launcher = AgentLauncher {
        hook_binary,
        mcp_binary: tempest.as_deref(),
        secrets: Some(&keychain),
        codex_trust: Some(&probe),
        ..AgentLauncher::new(config, &resolver, paths)
    };
    match kind {
        PaneTabKind::Claude => launcher.claude(params),
        PaneTabKind::Codex => launcher.codex(params),
        PaneTabKind::Pi => launcher.pi(params),
        PaneTabKind::Antigravity => launcher.antigravity(params),
        PaneTabKind::Vibe => launcher.vibe(params),
        other => return Err(format!("{other:?} tabs do not run a program.")),
    }
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gpui_kit::TestAppContext;
    use serde_json::json;
    use tempest_core::pane::{Pane, PaneNode, PaneTab};
    use tempest_core::types::PaneTabKind;
    use tempest_hc::{HcEvent, HcTerminal, labels};

    use super::super::test_support::{app_on_repo, eventually, git};
    use super::{Activity, AppCore, LABEL_SEEN};

    fn launched_terminal(
        address: &str,
        terminal_id: &str,
        worktree: &str,
        kind: &str,
        label: &str,
        focus: bool,
        created_ms: u64,
    ) -> HcTerminal {
        let mut terminal_labels = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), terminal_id.to_owned()),
            (labels::WORKTREE.to_owned(), worktree.to_owned()),
            (labels::KIND.to_owned(), kind.to_owned()),
            (labels::LABEL.to_owned(), label.to_owned()),
        ]);
        if focus {
            terminal_labels.insert(labels::FOCUS.to_owned(), "1".to_owned());
        }
        HcTerminal {
            address: address.to_owned(),
            state: "live".to_owned(),
            cwd: worktree.to_owned(),
            labels: terminal_labels,
            created_ms,
            ..Default::default()
        }
    }

    fn created_event(terminal: &HcTerminal) -> HcEvent {
        HcEvent {
            seq: 1,
            kind: "created".to_owned(),
            terminal: Some(terminal.address.clone()),
            data: json!({
                "address": terminal.address,
                "state": terminal.state,
                "cwd": terminal.cwd,
                "labels": terminal.labels,
                "created_ms": terminal.created_ms,
            }),
        }
    }

    #[gpui_kit::test]
    fn a_turn_seen_on_a_phone_is_seen_here(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.repo.to_string_lossy().into_owned();
        let mut terminal =
            launched_terminal("t1", "agent-1", &worktree, "claude", "Claude", false, 100);
        terminal.turn = 3;
        let seen = |turn: &str| HcEvent {
            seq: 2,
            kind: "labels".to_owned(),
            terminal: Some("t1".to_owned()),
            data: json!({ "labels": { LABEL_SEEN: turn } }),
        };
        let event = |kind: &str, data: serde_json::Value| HcEvent {
            seq: 3,
            kind: kind.to_owned(),
            terminal: Some("t1".to_owned()),
            data,
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_snapshot(vec![terminal.clone()], cx);
                let idle = json!({ "status": { "state": "idle" } });
                core.apply_hosted_event(event("status", idle), cx);
                let dot = |core: &AppCore| core.hosted["agent-1"].activity();
                assert_eq!(dot(core), Some(Activity::DoneUnseen));
                // An earlier turn than the last one: still unseen.
                core.apply_hosted_event(seen("2"), cx);
                assert_eq!(dot(core), Some(Activity::DoneUnseen));
                core.apply_hosted_event(seen("3"), cx);
                assert_eq!(dot(core), Some(Activity::Idle));
                // Late word of an older one changes nothing, and the next
                // turn is news again.
                core.apply_hosted_event(seen("1"), cx);
                assert_eq!(dot(core), Some(Activity::Idle));
                core.apply_hosted_event(event("turn", json!({ "turn": 4 })), cx);
                assert_eq!(dot(core), Some(Activity::DoneUnseen));
            });
        });
    }

    #[gpui_kit::test]
    fn new_worktree_with_launched_agent_opens_only_that_tab(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("sibling-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        let terminal = launched_terminal(
            "t1",
            "agent-antigravity-1",
            &sibling,
            "antigravity",
            "Antigravity",
            false,
            100,
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(created_event(&terminal), cx));
        });
        view.update_in(cx, |app, window, cx| app.select_worktree(&sibling, window, cx));
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&sibling).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            let tabs = &panes[0].tabs;
            assert_eq!(
                tabs.len(),
                1,
                "expected only the requested agent tab, got: {:?}",
                tabs.iter().map(|tab| (tab.kind, &tab.label)).collect::<Vec<_>>()
            );
            assert_eq!(tabs[0].kind, PaneTabKind::Antigravity);
            assert_eq!(tabs[0].label, "Antigravity");
            assert_eq!(tabs[0].terminal_id.as_deref(), Some("agent-antigravity-1"));
            assert_eq!(panes[0].selected_tab_id.as_deref(), Some(tabs[0].id.as_str()));
        });
    }

    #[gpui_kit::test]
    fn new_worktree_with_running_agent_at_startup_opens_only_that_tab(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("startup-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        // Simulate a terminal already running in herdr-core when Tempest opened.
        let terminal = launched_terminal(
            "t2",
            "agent-antigravity-2",
            &sibling,
            "antigravity",
            "Antigravity",
            false,
            200,
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_snapshot(vec![terminal.clone()], cx);
                core.running.insert("agent-antigravity-2".to_owned(), terminal);
            });
        });
        view.update_in(cx, |app, window, cx| app.select_worktree(&sibling, window, cx));
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&sibling).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            let tabs = &panes[0].tabs;
            assert_eq!(
                tabs.len(),
                1,
                "expected only the running agent tab, got: {:?}",
                tabs.iter().map(|tab| (tab.kind, &tab.label)).collect::<Vec<_>>()
            );
            assert_eq!(tabs[0].kind, PaneTabKind::Antigravity);
            assert_eq!(tabs[0].terminal_id.as_deref(), Some("agent-antigravity-2"));
            assert_eq!(panes[0].selected_tab_id.as_deref(), Some(tabs[0].id.as_str()));
        });
    }

    #[gpui_kit::test]
    fn new_worktree_with_launched_agent_and_focus_switches_to_it(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("focused-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        let terminal = launched_terminal(
            "t3",
            "agent-antigravity-3",
            &sibling,
            "antigravity",
            "Worker",
            true,
            300,
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(created_event(&terminal), cx));
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(sibling.as_str()));
            let tree = app.core.read(cx).trees.get(&sibling).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            assert_eq!(panes[0].tabs.len(), 1);
            assert_eq!(panes[0].tabs[0].kind, PaneTabKind::Antigravity);
            assert_eq!(panes[0].tabs[0].label, "Worker");
            assert_eq!(panes[0].selected_tab_id.as_deref(), Some(panes[0].tabs[0].id.as_str()));
        });
    }

    #[gpui_kit::test]
    fn a_clicked_notification_opens_a_worktree_not_yet_open(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("clicked-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        // Running in herdr-core since before Tempest opened; its worktree
        // has not been opened in this run.
        let terminal =
            launched_terminal("t4", "agent-claude-4", &sibling, "claude", "Claude", false, 400);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_snapshot(vec![terminal.clone()], cx);
                core.running.insert("agent-claude-4".to_owned(), terminal);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
            assert!(!app.core.read(cx).trees.contains_key(&sibling));
        });

        let id = tempest_core::attention::notification_terminal("tempest-attention-agent-claude-4")
            .unwrap()
            .to_owned();
        view.update(cx, |app, cx| app.focus_terminal(id, cx));
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(app.selected.as_deref(), Some(sibling.as_str()));
            let (_, pane_id, tab_id) = core.locate_terminal("agent-claude-4").expect("its tab");
            let tree = core.trees.get(&sibling).unwrap();
            let pane = tree.all_panes().into_iter().find(|pane| pane.id == pane_id).unwrap();
            assert_eq!(pane.selected_tab_id.as_deref(), Some(tab_id.as_str()));
            assert!(app.focus_request.is_none());
        });
    }

    #[gpui_kit::test]
    fn new_worktree_without_agent_keeps_default_tab(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("plain-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        view.update_in(cx, |app, window, cx| app.select_worktree(&sibling, window, cx));
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&sibling).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            assert_eq!(panes[0].tabs.len(), 1);
            assert_eq!(panes[0].tabs[0].kind, PaneTabKind::Shell);
        });
    }

    #[gpui_kit::test]
    fn worktree_with_saved_layout_keeps_saved_tabs_and_adopts_launched_agent(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("saved-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        // Persist a layout for a worktree that has not been clicked yet in this run.
        let saved_tree =
            PaneNode::Leaf(Pane::new(Some(PaneTab::new(PaneTabKind::KeymapHelp, "Shortcuts"))));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.session.as_mut().unwrap().save_pane_state(&sibling, saved_tree.to_state());
            });
        });

        let terminal = launched_terminal(
            "t4",
            "agent-antigravity-4",
            &sibling,
            "antigravity",
            "Antigravity",
            false,
            400,
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(created_event(&terminal), cx));
        });
        view.update_in(cx, |app, window, cx| app.select_worktree(&sibling, window, cx));
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&sibling).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            let kinds: Vec<PaneTabKind> = panes[0].tabs.iter().map(|tab| tab.kind).collect();
            assert_eq!(kinds, vec![PaneTabKind::KeymapHelp, PaneTabKind::Antigravity]);
            assert_eq!(panes[0].selected_tab().unwrap().kind, PaneTabKind::KeymapHelp);
        });
    }

    #[gpui_kit::test]
    fn already_open_worktree_keeps_existing_tab_and_adopts_launched_agent(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let open = scratch.worktree.clone();

        let terminal =
            launched_terminal("t5", "agent-codex-5", &open, "codex", "Codex", false, 500);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(created_event(&terminal), cx));
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&open).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            let kinds: Vec<PaneTabKind> = panes[0].tabs.iter().map(|tab| tab.kind).collect();
            assert_eq!(kinds, vec![PaneTabKind::Shell, PaneTabKind::Codex]);
            assert_eq!(panes[0].selected_tab().unwrap().kind, PaneTabKind::Shell);
        });
    }

    #[gpui_kit::test]
    fn externally_created_worktree_with_agent_refreshes_sidebar_and_keeps_one_tab(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        // Create a real worktree outside `app.manager`, as `tempest-control` does
        // in its own process when handling MCP/CLI `create_worktree`.
        let worktree = scratch.repo.parent().unwrap().join("agent-branch");
        let worktree_str = worktree.to_string_lossy().into_owned();
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "agent-branch", &worktree_str]);
        let created_path = worktree.canonicalize().unwrap().to_string_lossy().into_owned();

        let terminal = launched_terminal(
            "t6",
            "agent-antigravity-6",
            &created_path,
            "antigravity",
            "Antigravity",
            false,
            600,
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(created_event(&terminal), cx));
        });

        eventually(cx, "sidebar lists the externally created worktree", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).worktrees.values().flatten().any(|ws| ws.path == created_path)
            })
        });

        view.update_in(cx, |app, window, cx| app.select_worktree(&created_path, window, cx));
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&created_path).expect("worktree tree");
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 1);
            assert_eq!(panes[0].tabs.len(), 1);
            assert_eq!(panes[0].tabs[0].kind, PaneTabKind::Antigravity);
            assert_eq!(panes[0].tabs[0].terminal_id.as_deref(), Some("agent-antigravity-6"));
        });
    }

    #[gpui_kit::test]
    fn osc_banners_are_withdrawn_when_their_tab_is_seen_or_closed(cx: &mut TestAppContext) {
        use tempest_core::attention::Effect;

        let (scratch, view, cx) = app_on_repo(cx);
        let open = scratch.worktree.clone();

        // Add two background shell tabs beside the initial selected shell tab.
        let mut bg_seen = PaneTab::new(PaneTabKind::Shell, "Build");
        bg_seen.terminal_id = Some("shell-seen".into());
        let bg_seen_id = bg_seen.id.clone();

        let mut bg_closed = PaneTab::new(PaneTabKind::Shell, "Tests");
        bg_closed.terminal_id = Some("shell-closed".into());
        let bg_closed_id = bg_closed.id.clone();

        let pane_id = view.update_in(cx, |app, window, cx| {
            window.activate_window();
            let tree = app.core.read(cx).trees.get(&open).unwrap().clone();
            let pane_id = tree.all_panes()[0].id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                pane.tabs.push(bg_seen.clone());
                pane.tabs.push(bg_closed.clone());
                pane
            });
            app.set_tree(tree, window, cx);
            pane_id
        });
        cx.run_until_parked();

        // Post OSC 9/99 notifications on both background tabs.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification("shell-seen", "Build done", Some("ok"), cx);
                core.terminal_notification("shell-closed", "Tests done", Some("ok"), cx);
            });
        });
        let (seen_banner, closed_banner) = view.read_with(cx, |app, cx| {
            let posted: Vec<String> = app
                .core
                .read(cx)
                .performed_effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::Notify(n) => Some(n.identifier.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(posted.len(), 2);
            (posted[0].clone(), posted[1].clone())
        });

        // Switching to `bg_seen` withdraws only its OSC banner.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.select_tab(&pane_id, &bg_seen_id, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(
                effects.contains(&Effect::Withdraw(seen_banner.clone())),
                "expected {seen_banner} to be withdrawn, got {:?}",
                effects
            );
            assert!(
                !effects.contains(&Effect::Withdraw(closed_banner.clone())),
                "unseen tab's banner must remain"
            );
        });

        // Closing `bg_closed` withdraws its OSC banner immediately.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.close_tab_now(&pane_id, &bg_closed_id, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(
                effects.contains(&Effect::Withdraw(closed_banner.clone())),
                "expected {closed_banner} to be withdrawn on close, got {:?}",
                effects
            );
        });
    }

    #[gpui_kit::test]
    fn leftover_banners_from_before_restart_are_reconciled_and_withdrawn_on_focus(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::{BODY_TURN_FINISHED, DeliveredBanner, Effect};

        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("restart-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        // A waiting agent and a background shell still running in herdr-core
        // across a restart.
        let mut waiting_agent =
            launched_terminal("t10", "agent-claude-10", &sibling, "claude", "Claude", false, 100);
        waiting_agent.status =
            Some(tempest_hc::Status { state: "idle".into(), ..Default::default() });
        waiting_agent.turn = 2;
        let bg_shell = launched_terminal("t11", "shell-11", &sibling, "shell", "Shell", false, 200);

        view.update_in(cx, |app, window, cx| {
            window.activate_window();
            app.core.update(cx, |core, cx| {
                core.apply_hosted_snapshot(vec![waiting_agent.clone(), bg_shell.clone()], cx);
                core.running.insert("agent-claude-10".to_owned(), waiting_agent);
                core.running.insert("shell-11".to_owned(), bg_shell);
                core.performed_effects.clear();
                core.reconcile_delivered_notifications(
                    vec![
                        DeliveredBanner::new("tempest-sessions-kept", None),
                        DeliveredBanner::new(
                            "tempest-attention-gone-99",
                            Some(BODY_TURN_FINISHED.into()),
                        ),
                        DeliveredBanner::new("tempest-osc-gone-98-100-1", None),
                        DeliveredBanner::new(
                            "tempest-attention-agent-claude-10",
                            Some(BODY_TURN_FINISHED.into()),
                        ),
                        DeliveredBanner::new("tempest-osc-shell-11-200-1", None),
                    ],
                    cx,
                );
            });
        });
        cx.run_until_parked();

        // Dead banners are withdrawn immediately; live background ones wait.
        view.read_with(cx, |app, cx| {
            assert_eq!(
                app.core.read(cx).performed_effects,
                vec![
                    Effect::Withdraw("tempest-attention-gone-99".into()),
                    Effect::Withdraw("tempest-osc-gone-98-100-1".into()),
                ]
            );
        });

        // Focusing the waiting agent withdraws its adopted pre-restart banner.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal("agent-claude-10".into(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(
                effects.contains(&Effect::Withdraw("tempest-attention-agent-claude-10".into())),
                "expected adopted agent banner to be withdrawn, got {:?}",
                effects
            );
            assert!(
                !effects.contains(&Effect::Withdraw("tempest-osc-shell-11-200-1".into())),
                "shell banner must stay until its tab is seen"
            );
        });

        // Focusing the background shell withdraws its adopted pre-restart OSC banner.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal("shell-11".into(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(
                effects.contains(&Effect::Withdraw("tempest-osc-shell-11-200-1".into())),
                "expected adopted OSC banner to be withdrawn, got {:?}",
                effects
            );
        });
    }

    #[gpui_kit::test]
    fn startup_reconciliation_waits_for_subscription_after_failed_initial_list(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::{BODY_TURN_FINISHED, DeliveredBanner, Effect};

        let (scratch, view, cx) = app_on_repo(cx);
        let sibling = scratch.repo.parent().unwrap().join("deferred-ws");
        std::fs::create_dir_all(&sibling).unwrap();
        let sibling = sibling.to_string_lossy().into_owned();

        // Simulate a failed initial `host.hosted()` listing: Notification Center
        // returns BEFORE `watch_session_host` delivers the real snapshot.
        view.update_in(cx, |app, window, cx| {
            window.activate_window();
            app.core.update(cx, |core, cx| {
                core.hosted_snapshot_ready = false;
                core.performed_effects.clear();
                core.reconcile_delivered_notifications(
                    vec![
                        DeliveredBanner::new(
                            "tempest-attention-agent-live",
                            Some(BODY_TURN_FINISHED.into()),
                        ),
                        DeliveredBanner::new(
                            "tempest-attention-agent-dead",
                            Some(BODY_TURN_FINISHED.into()),
                        ),
                    ],
                    cx,
                );
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.performed_effects.is_empty(),
                "must not withdraw banners before an authoritative snapshot arrives: {:?}",
                core.performed_effects
            );
            assert!(core.pending_delivered_reconcile.is_some());
        });

        // Now the subscription snapshot arrives with `agent-live` still waiting.
        let mut live_agent =
            launched_terminal("t20", "agent-live", &sibling, "claude", "Claude", false, 100);
        live_agent.status = Some(tempest_hc::Status { state: "idle".into(), ..Default::default() });
        live_agent.turn = 3;
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.running.insert("agent-live".to_owned(), live_agent.clone());
                core.apply_hosted_snapshot(vec![live_agent], cx);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.pending_delivered_reconcile.is_none());
            assert!(
                core.performed_effects
                    .contains(&Effect::Withdraw("tempest-attention-agent-dead".into()))
            );
            assert!(
                !core
                    .performed_effects
                    .contains(&Effect::Withdraw("tempest-attention-agent-live".into()))
            );
        });

        // Focusing `agent-live` withdraws its adopted banner.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal("agent-live".into(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(
                app.core
                    .read(cx)
                    .performed_effects
                    .contains(&Effect::Withdraw("tempest-attention-agent-live".into()))
            );
        });
    }

    #[gpui_kit::test]
    fn clicking_a_banner_leaves_git_view_and_clears_other_pane_maximization(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::Effect;

        let (scratch, view, cx) = app_on_repo(cx);
        let open = scratch.worktree.clone();

        // Build a two-pane split: left pane (maximized) and right pane (target shell).
        let left_tab = PaneTab::new(PaneTabKind::Shell, "Left");
        let left_pane = Pane::new(Some(left_tab));
        let left_pane_id = left_pane.id.clone();

        let mut right_tab = PaneTab::new(PaneTabKind::Shell, "Right");
        right_tab.terminal_id = Some("shell-right".into());
        let right_pane = Pane::new(Some(right_tab));

        let split = PaneNode::Split {
            id: "split-1".into(),
            children: vec![PaneNode::Leaf(left_pane), PaneNode::Leaf(right_pane)],
            ratios: vec![0.5, 0.5],
        };

        view.update_in(cx, |app, window, cx| {
            window.activate_window();
            app.set_tree(split, window, cx);
            app.maximized_panes.insert(open.clone(), left_pane_id.clone());
            app.vcs_mode.insert(open.clone());
        });
        cx.run_until_parked();

        // Post an OSC banner on the hidden right pane while in Git view and maximized on left.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification("shell-right", "Right build done", None, cx);
            });
        });
        let banner_id = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .performed_effects
                .iter()
                .find_map(|effect| match effect {
                    Effect::Notify(n) => Some(n.identifier.clone()),
                    _ => None,
                })
                .expect("posted banner")
        });

        // Clicking the banner reveals the right pane: leaves Git view, clears
        // maximization of the other pane, and withdraws the banner.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.performed_effects.clear());
            app.focus_terminal("shell-right".into(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let effects = &app.core.read(cx).performed_effects;
            assert!(!app.vcs_mode.contains(&open), "must leave Git view to reveal target tab");
            assert!(
                !app.maximized_panes.contains_key(&open),
                "must clear conflicting maximization of another pane"
            );
            assert!(
                effects.contains(&Effect::Withdraw(banner_id.clone())),
                "expected {banner_id} to be withdrawn once revealed, got {:?}",
                effects
            );
        });
    }

    #[gpui_kit::test]
    fn stale_run_banners_withdraw_before_herdr_core_snapshot_arrives(cx: &mut TestAppContext) {
        use tempest_core::attention::{BODY_TURN_FINISHED, DeliveredBanner, Effect};

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let choice = crate::palette::ScriptChoice {
            source: "Custom",
            name: "live-run".to_owned(),
            script: Some("sleep 30".to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: tempest_core::types::ScriptOutputBehavior::KeepOpen,
        };
        view.update_in(cx, |app, window, cx| {
            app.run_script(worktree.clone(), choice, window, cx);
        });
        eventually(cx, "live run tab exists", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).run_terminal_ids().next().is_some())
        });
        let live_run_term = view.read_with(cx, |app, cx| {
            app.core.read(cx).run_terminal_ids().next().unwrap().to_owned()
        });
        let live_run_banner = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.terminal_notification(&live_run_term, "Live run", None, cx);
                core.performed_effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::Notify(n) => Some(n.identifier.clone()),
                        _ => None,
                    })
                    .expect("live run banner")
            })
        });

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted_snapshot_ready = false;
                core.performed_effects.clear();
                core.reconcile_delivered_notifications(
                    vec![
                        DeliveredBanner::new("tempest-osc-run-stale-uuid-100-1", None),
                        DeliveredBanner::new(live_run_banner.clone(), None),
                        DeliveredBanner::new(
                            "tempest-attention-agent-deferred",
                            Some(BODY_TURN_FINISHED.into()),
                        ),
                    ],
                    cx,
                );
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(
                core.performed_effects,
                vec![Effect::Withdraw("tempest-osc-run-stale-uuid-100-1".into())],
                "stale Run banner must withdraw immediately while live Run and hosted banners stay"
            );
            let deferred = core.pending_delivered_reconcile.as_ref().expect("deferred banners");
            assert_eq!(deferred.len(), 1);
            assert_eq!(deferred[0].identifier, "tempest-attention-agent-deferred");
        });
    }

    #[gpui_kit::test]
    fn quiet_launched_agent_suppresses_completion_notifications_but_not_needs_input(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::attention::{Activity, Effect};

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();

        // Background window so notifications and badges would fire normally.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.attention_visibility(false, &[], cx);
                core.performed_effects.clear();
            });
        });

        let mut terminal =
            launched_terminal("t-review", "review-1", &worktree, "codex", "Code Review", false, 10);
        terminal.labels.insert(labels::NOTIFY_ON_COMPLETE.to_owned(), "0".to_owned());

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(created_event(&terminal), cx);
                assert!(!core.hosted["review-1"].notify_on_complete);
                core.apply_hosted_event(
                    HcEvent {
                        seq: 2,
                        kind: "status".to_owned(),
                        terminal: Some("t-review".to_owned()),
                        data: json!({ "status": { "state": "working" } }),
                    },
                    cx,
                );
                core.performed_effects.clear();
                // Finish a turn: no pending notification, no Dock badge, not in `waiting()`.
                core.apply_hosted_event(
                    HcEvent {
                        seq: 3,
                        kind: "turn".to_owned(),
                        terminal: Some("t-review".to_owned()),
                        data: json!({ "turn": 1 }),
                    },
                    cx,
                );
                core.apply_hosted_event(
                    HcEvent {
                        seq: 4,
                        kind: "status".to_owned(),
                        terminal: Some("t-review".to_owned()),
                        data: json!({ "status": { "state": "done" } }),
                    },
                    cx,
                );
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.attention.state("review-1"), Some(Activity::DoneUnseen));
            assert_eq!(core.attention.next_due(), None, "must not schedule a completion banner");
            assert!(core.attention.waiting().is_empty(), "quiet completion must not enter waiting");
            assert!(
                !core
                    .performed_effects
                    .iter()
                    .any(|e| matches!(e, Effect::Notify(_) | Effect::Badge(_))),
                "must not notify or badge on completion, got {:?}",
                core.performed_effects
            );
        });

        // Permission prompt (`blocked`) STILL schedules a notification, badges the
        // Dock, and enters `waiting()`.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.performed_effects.clear();
                core.apply_hosted_event(
                    HcEvent {
                        seq: 5,
                        kind: "status".to_owned(),
                        terminal: Some("t-review".to_owned()),
                        data: json!({ "status": { "state": "blocked" } }),
                    },
                    cx,
                );
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.attention.state("review-1"), Some(Activity::NeedsInput));
            assert!(core.attention.next_due().is_some(), "needs_input must still notify");
            assert_eq!(core.attention.waiting().len(), 1);
            assert_eq!(core.attention.waiting()[0].terminal_id, "review-1");
            assert!(
                core.performed_effects.contains(&Effect::Badge("1".into())),
                "needs_input must still badge the Dock, got {:?}",
                core.performed_effects
            );
        });

        // Re-enabling completion notifications via a `labels` event restores
        // `notify_on_complete` and counts an unseen finished turn again.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_event(
                    HcEvent {
                        seq: 6,
                        kind: "status".to_owned(),
                        terminal: Some("t-review".to_owned()),
                        data: json!({ "status": { "state": "done" } }),
                    },
                    cx,
                );
                core.performed_effects.clear();
                core.apply_hosted_event(
                    HcEvent {
                        seq: 7,
                        kind: "labels".to_owned(),
                        terminal: Some("t-review".to_owned()),
                        data: json!({ "labels": { labels::NOTIFY_ON_COMPLETE: "1" } }),
                    },
                    cx,
                );
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.hosted["review-1"].notify_on_complete);
            assert_eq!(core.attention.waiting().len(), 1);
            assert!(core.performed_effects.contains(&Effect::Badge("1".into())));
        });
    }

    #[gpui_kit::test]
    fn omlx_command_opens_labelled_tab_and_adopts_stray_omlx_terminal(cx: &mut TestAppContext) {
        let (_dir, view, cx) = app_on_repo(cx);
        let worktree = view.read_with(cx, |app, _| app.selected.clone().unwrap());

        view.update_in(cx, |app, window, cx| {
            app.run_command("new-claude-omlx", window, cx);
        });

        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&worktree).unwrap();
            let pane = tree.all_panes()[0];
            let tab = pane.selected_tab().expect("selected oMLX tab");
            assert_eq!(tab.kind, PaneTabKind::Claude);
            assert_eq!(tab.label, "Claude (oMLX)");
            assert!(tab.use_omlx);

            let cmd = tempest_core::agents::AgentCommand {
                command: vec!["/bin/sh".into()],
                hooks_active: true,
                ..Default::default()
            };
            let recorded = super::launch_labels(tab, "claude", &cmd);
            assert_eq!(recorded.get(labels::OMLX).map(String::as_str), Some("1"));
            assert_eq!(recorded.get(labels::LABEL).map(String::as_str), Some("Claude (oMLX)"));
        });

        // Adopting a stray terminal launched with `tempest agent launch codex --omlx`
        // preserves `use_omlx = true` so restarting Tempest keeps it on oMLX.
        let mut stray = launched_terminal(
            "local/t-omlx",
            "omlx-1",
            &worktree,
            "codex",
            "Codex (oMLX)",
            false,
            100,
        );
        stray.labels.insert(labels::OMLX.to_owned(), "1".to_owned());
        let adopted = super::tab_for_stray("omlx-1", &stray);
        assert_eq!(adopted.kind, PaneTabKind::Codex);
        assert_eq!(adopted.label, "Codex (oMLX)");
        assert!(adopted.use_omlx);
    }

    #[gpui_kit::test]
    fn chat_history_resumes_recorded_omlx_session_through_omlx(cx: &mut TestAppContext) {
        let (_dir, view, cx) = app_on_repo(cx);
        let worktree = view.read_with(cx, |app, _| app.selected.clone().unwrap());

        // Start a Claude (oMLX) tab and record a session ID via `remember_session`.
        view.update_in(cx, |app, window, cx| {
            app.run_command("new-claude-omlx", window, cx);
        });
        let term_id = view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&worktree).unwrap();
            let tab = tree.all_panes()[0].selected_tab().unwrap();
            tab.terminal_id.clone().expect("oMLX tab terminal_id")
        });
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.remember_session(&term_id, &worktree, "claude", "sess-omlx-1", cx);
            });
        });

        // Resuming the recorded oMLX session from Chat History opens a Claude (oMLX) tab.
        view.update_in(cx, |app, window, cx| {
            app.resume_session(
                tempest_history::ProviderId::Claude,
                "sess-omlx-1".into(),
                window,
                cx,
            );
        });
        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&worktree).unwrap();
            let tab = tree.all_panes()[0].selected_tab().unwrap();
            assert_eq!(tab.kind, PaneTabKind::Claude);
            assert_eq!(tab.label, "Claude (oMLX)");
            assert!(tab.use_omlx);
            assert!(tab.resume);
            assert_eq!(tab.session_id.as_deref(), Some("sess-omlx-1"));
        });

        // Resuming an ordinary Claude session not in `omlx_sessions` opens a non-oMLX tab.
        view.update_in(cx, |app, window, cx| {
            app.resume_session(
                tempest_history::ProviderId::Claude,
                "sess-cloud-1".into(),
                window,
                cx,
            );
        });
        view.read_with(cx, |app, cx| {
            let tree = app.core.read(cx).trees.get(&worktree).unwrap();
            let tab = tree.all_panes()[0].selected_tab().unwrap();
            assert_eq!(tab.kind, PaneTabKind::Claude);
            assert_eq!(tab.label, "Claude");
            assert!(!tab.use_omlx);
            assert!(tab.resume);
            assert_eq!(tab.session_id.as_deref(), Some("sess-cloud-1"));
        });
    }
}
