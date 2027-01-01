//! Moving a local Git worktree's work to an SSH host and carrying its agent on there.
//!
//! Coordinates preflight inspection, host-target identity/link binding through launch and
//! readiness, safe explicit-refspec Git pushing bound to reviewed WIP snapshots, host worktree
//! creation & post-prepare HEAD verification, per-move `AppCore` recovery & reservation state,
//! opt-in `0600` transcript transfer over `machine.exec` stdin (Claude Code and Pi) or
//! structured hand-off prompt generation, stopping the local agent ONLY after positive
//! host-agent readiness AND positive local-agent idle/identity verification (or explicit
//! confirmation for hookless agents), and keeping the local worktree marked as moved with a
//! one-click jump to the host folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, SharedString, Window, div, px};
use tempest_core::config::home_dir;
use tempest_core::host_helpers::HostHelpersStatus;
use tempest_core::host_worktrees::{HostRunner, RunOutput};
use tempest_core::hosts;
use tempest_core::move_to_host::{
    self, CreatedHostWorktree, HandoffContext, HostMoveInspect, HostWorktreeSetup,
    LocalMoveInspect, LocalPushParams, LocalPushResult, MoveBlocker, MoveStepError,
    MovedWorktreeRecord, PushSummary, RemoteTranscriptArtifact, SharedRemote, TranscriptPrepError,
};
use tempest_core::pane::PaneTab;
use tempest_core::time::{iso8601, now_ms};
use tempest_core::types::{PaneTabKind, VcsType};
use tempest_core::worktree::{SourceRepo, Worktree};
use tempest_history::message::{MessageKind, ParsedMessage};
use tempest_term::hosted::SessionHost;

use super::core::AppCore;
use super::dialogs::{Dialog, DialogState};
use super::hosts::HostHelperUiState;
use super::{AppView, tree_without_tab};
use crate::{host_fs, theme};

/// Grace period for hookless host launches before transitioning to manual local-agent
/// confirmation (long enough for an immediate `/bin/sh` exit 127 to fire `Exited`).
const HOOKLESS_SETTLE_GRACE: Duration = Duration::from_millis(600);

/// Pinned SSH host identity and repository link captured at preflight/selection time,
/// verified before host mutations, result application, launch preparation, prompt handover,
/// readiness stop, and abandonment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostTargetBinding {
    pub(super) machine: String,
    pub(super) machine_id: String,
    pub(super) target: String,
    pub(super) host_repo: String,
    pub(super) launch_epoch: u64,
}

/// Composite recovery key strictly isolating incomplete-move cleanup and prepare authority
/// per `(local_worktree, machine, machine_id, target, host_repo)`.
/// A rebound alias or different host target can NEVER inherit cleanup authority from another host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct MoveRecoveryKey {
    pub(super) local_worktree: String,
    pub(super) machine: String,
    pub(super) machine_id: String,
    pub(super) target: String,
    pub(super) host_repo: String,
}

impl MoveRecoveryKey {
    pub(super) fn new(local_worktree: &str, binding: &HostTargetBinding) -> Self {
        Self {
            local_worktree: local_worktree.to_owned(),
            machine: binding.machine.clone(),
            machine_id: binding.machine_id.clone(),
            target: binding.target.clone(),
            host_repo: binding.host_repo.clone(),
        }
    }
}

/// Process-wide recovery state retained on `AppCore` across dialog close/reopen and across
/// windows until a move to that exact host target completes cleanly or is abandoned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MoveRecoveryState {
    pub(super) binding: HostTargetBinding,
    pub(super) created_host_worktree: Option<CreatedHostWorktree>,
    /// True once a host worktree was created/reused whose prepare script has not yet succeeded.
    pub(super) prepare_incomplete: bool,
    /// Partial temp file or uncertain finalization left on the host after a transport failure.
    pub(super) transcript_artifact: Option<RemoteTranscriptArtifact>,
    pub(super) last_error: String,
}

/// `HostRunner` pinned to a verified [`HostTargetBinding`] and atomic `host_launch_epoch`.
struct BoundHcRunner {
    host: SessionHost,
    binding: HostTargetBinding,
    epoch_atom: Arc<AtomicU64>,
}

impl BoundHcRunner {
    fn verify_live(&self) -> Result<(), String> {
        if self.epoch_atom.load(Ordering::SeqCst) != self.binding.launch_epoch {
            return Err(format!(
                "Host '{}' configuration, repository link, or registration changed during the move; aborted before running on the host.",
                self.binding.machine
            ));
        }
        let machines = self
            .host
            .client()
            .machines()
            .map_err(|error| host_fs::hc_error(&self.binding.machine, error))?;
        let matches = machines.iter().any(|m| {
            m.name == self.binding.machine
                && m.id == self.binding.machine_id
                && m.target == self.binding.target
                && m.is_connected()
        });
        if !matches {
            return Err(format!(
                "Host '{}' disconnected or was rebound to a different target during the move.",
                self.binding.machine
            ));
        }
        Ok(())
    }
}

impl HostRunner for BoundHcRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        self.run_inner(argv, cwd, None, within)
    }

    fn run_with_stdin(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        stdin: &[u8],
        within: Duration,
    ) -> Result<RunOutput, String> {
        self.run_inner(argv, cwd, Some(stdin), within)
    }
}

impl BoundHcRunner {
    fn run_inner(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        stdin: Option<&[u8]>,
        within: Duration,
    ) -> Result<RunOutput, String> {
        self.verify_live()?;
        let out = self
            .host
            .client()
            .posix_only()
            .exec_argv(
                Some(&self.binding.machine),
                argv,
                cwd,
                &host_fs::agent_env(&self.binding.machine),
                stdin,
                within,
            )
            .map_err(|error| host_fs::hc_error(&self.binding.machine, error))?;
        let stdout_lossy = std::str::from_utf8(&out.stdout).is_err();
        Ok(RunOutput {
            code: if out.timed_out { None } else { out.code },
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            truncated: out.truncated,
            stdout_lossy,
        })
    }
}

/// Explicit opt-in hand-off fallback preserved when an exact-resume pre-launch probe or
/// host launch fails. Never triggers automatically: the user must click "Continue with
/// Hand-off Prompt", which verifies `failed_move_id`, host identity, AND live host checkout
/// registration/branch/HEAD off-thread before starting a fresh agent clearly recorded as a
/// hand-off (only after readiness, never exact resume).
#[derive(Clone, Debug)]
pub(super) struct FailedExactResumeFallback {
    /// Unique ID of the failed move handover that produced this fallback button.
    pub(super) failed_move_id: String,
    pub(super) local_worktree: String,
    pub(super) local_repo: String,
    pub(super) host_worktree: String,
    /// Raw path of the host checkout (without `ssh://host`) verified off-thread before dispatch.
    pub(super) host_checkout_path: String,
    /// Stable `(dev:ino)` identity of `binding.host_repo`'s canonical `git-common-dir` captured
    /// at the original move, verified off-thread to detect replaced primary checkouts too.
    pub(super) expected_common_dir_id: String,
    pub(super) binding: HostTargetBinding,
    pub(super) branch: String,
    pub(super) expected_commit: String,
    pub(super) agent_kind: PaneTabKind,
    pub(super) agent_name: &'static str,
    pub(super) local_agent_terminal_id: Option<String>,
    pub(super) local_agent_session: Option<String>,
    pub(super) local_agent_turn: Option<u64>,
    pub(super) handoff_prompt: String,
    pub(super) warnings: Vec<String>,
}

/// Explicit confirmation payload presented when launching a moved oMLX session
/// through oMLX on the target SSH host fails (either pre-launch or on startup).
/// Never auto-downgrades: the user chooses whether to continue without oMLX.
#[derive(Clone, Debug)]
pub(super) struct FailedOmlxMoveFallback {
    pub(super) failed_move_id: String,
    pub(super) local_worktree: String,
    pub(super) local_repo: String,
    pub(super) host_worktree: String,
    pub(super) host_checkout_path: String,
    pub(super) expected_common_dir_id: String,
    pub(super) binding: HostTargetBinding,
    pub(super) branch: String,
    pub(super) expected_commit: String,
    pub(super) agent_kind: PaneTabKind,
    pub(super) agent_name: &'static str,
    pub(super) local_agent_terminal_id: Option<String>,
    pub(super) local_agent_session: Option<String>,
    pub(super) local_agent_turn: Option<u64>,
    pub(super) exact_session_id: Option<String>,
    pub(super) expected_session_sha256: Option<String>,
    pub(super) initial_handoff_prompt: Option<String>,
    pub(super) fallback_handoff_prompt: Option<String>,
    pub(super) warnings: Vec<String>,
    pub(super) reason: String,
}

/// In-flight handover waiting for positive provider startup/readiness (or explicit confirmation
/// on hookless launches) before stopping the local agent in the source worktree.
#[derive(Clone, Debug)]
pub(super) struct PendingMoveHandover {
    /// Unique reservation ID tying this handover to its exact `moves_in_flight` entry.
    pub(super) move_id: String,
    pub(super) local_worktree: String,
    pub(super) local_repo: String,
    pub(super) host_worktree: String,
    /// Raw path of the host checkout (without `ssh://host`) for checkout verification on fallback.
    pub(super) host_checkout_path: String,
    /// Stable `(dev:ino)` identity of `binding.host_repo`'s canonical `git-common-dir` captured
    /// at setup time for fallback verification.
    pub(super) expected_common_dir_id: Option<String>,
    /// Original pinned host binding verified through launch preparation, dispatch, and readiness.
    pub(super) binding: HostTargetBinding,
    pub(super) branch: String,
    pub(super) expected_commit: String,
    pub(super) agent_kind: PaneTabKind,
    pub(super) agent_name: &'static str,
    pub(super) local_agent_terminal_id: Option<String>,
    pub(super) local_agent_session: Option<String>,
    pub(super) local_agent_turn: Option<u64>,
    pub(super) agent_carry_description: String,
    pub(super) warnings: Vec<String>,
    /// True when this specific host launch actually has active hooks (`AgentCommand.hooks_active`).
    pub(super) expect_hooks: bool,
    /// True once `TerminalViewEvent::Started` fired on the host terminal.
    pub(super) started: bool,
    /// True when this handover used opt-in exact resume and MUST fail closed if the uploaded
    /// session is missing on the host (never silently downgrading to a fresh session).
    pub(super) require_exact_session: bool,
    /// Post-rewrite SHA-256 of the uploaded transcript verified by the FD-bound strict probe
    /// right before launching the remote agent.
    pub(super) expected_session_sha256: Option<String>,
    /// Pre-built hand-off prompt offered ONLY if the user explicitly clicks "Continue with
    /// Hand-off Prompt" after an exact-resume probe or launch failure (never auto-sent).
    pub(super) fallback_handoff_prompt: Option<String>,
    /// When this handover itself IS an explicit hand-off fallback launch, holds the fallback
    /// record so a launch failure reinstates the retry button and readiness persists `handoff`.
    pub(super) fallback_on_failure: Option<FailedExactResumeFallback>,
    /// True when automatic local-agent stop was deferred (hookless host OR unverified/hookless
    /// local agent), exposing an explicit "Stop Local Agent" action tied to this terminal ID.
    pub(super) awaiting_confirmation: bool,
    /// True when this handover attempts to launch the agent through oMLX on the
    /// target host; if that fails, the user is asked whether to continue without oMLX.
    pub(super) use_omlx: bool,
    /// Exact session id requested on the host (preserved if retrying without oMLX).
    pub(super) exact_session_id: Option<String>,
    /// Hand-off prompt queued for this launch (preserved if retrying without oMLX).
    pub(super) initial_handoff_prompt: Option<String>,
    /// Retire the host tab on startup failure even for non-exact/non-oMLX retries
    /// (such as a confirmed "Continue without oMLX" launch) so a promptless tab
    /// never remains in the saved pane tree.
    pub(super) retire_on_failure: bool,
}

/// One candidate SSH host shown in the Move Worktree to Host dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostCandidate {
    pub(super) machine: String,
    pub(super) machine_id: String,
    pub(super) target: String,
    pub(super) connected: bool,
    pub(super) takes_work: bool,
    pub(super) linked_repo: Option<String>,
}

/// Exact-resume transcript details disclosed to the user (Claude Code and Pi only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExactResumeOffer {
    pub(super) session_id: String,
    pub(super) expected_root: PathBuf,
    pub(super) local_transcript: PathBuf,
    pub(super) transcript_bytes: u64,
    /// SHA-256 of the approved local transcript bytes captured at preflight.
    pub(super) transcript_sha256: String,
}

/// Agent detected in the local worktree to carry on to the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct MoveAgentOffer {
    pub(super) kind: Option<PaneTabKind>,
    pub(super) terminal_id: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) turn: Option<u64>,
    pub(super) exact_resume: Option<ExactResumeOffer>,
    pub(super) last_user_request: Option<String>,
    pub(super) last_assistant_summary: Option<String>,
    pub(super) handoff_reason: String,
    pub(super) use_omlx: bool,
}

/// Full state of the Move Worktree to Host preflight / execution dialog.
pub(super) struct MoveToHostDialogState {
    pub(super) worktree: Worktree,
    pub(super) repo: SourceRepo,
    pub(super) candidates: Vec<HostCandidate>,
    pub(super) selected_machine: Option<String>,
    /// Pinned host identity & link captured when preflight ran for the selected host.
    pub(super) host_binding: Option<HostTargetBinding>,
    pub(super) preflight_gen: u64,
    pub(super) preflight_loading: bool,
    pub(super) local_inspect: Option<LocalMoveInspect>,
    pub(super) host_inspect: Option<HostMoveInspect>,
    pub(super) local_error: Option<String>,
    pub(super) host_error: Option<String>,
    pub(super) commit_wip: bool,
    /// Opt-in consent to copy the local Claude/Pi transcript (`0600`) to the selected host.
    /// Always defaults to `false` and resets on host switch or preflight refresh.
    pub(super) copy_transcript: bool,
    /// Opt-in consent to continue without oMLX when moving an oMLX session to a
    /// host where oMLX was not found. Always defaults to `false` and resets on
    /// host switch or preflight refresh.
    pub(super) continue_without_omlx: bool,
    pub(super) waiting_for_agent: bool,
    pub(super) agent_offer: MoveAgentOffer,
    pub(super) last_step_error: Option<MoveStepError>,
}

impl MoveToHostDialogState {
    pub(super) fn selected_candidate(&self) -> Option<&HostCandidate> {
        let machine = self.selected_machine.as_deref()?;
        self.candidates.iter().find(|c| c.machine == machine)
    }

    /// Reason `python3` 3.6+ is unavailable on the selected host (greys out exact resume).
    pub(super) fn python3_unavailable_reason(&self) -> Option<&str> {
        self.host_inspect.as_ref()?.python3_unavailable_reason.as_deref()
    }

    /// Disclosed destination transcript path on the selected host (uses an existing host
    /// worktree's real path when reusing one, or the planned destination path otherwise).
    pub(super) fn remote_transcript_dest(&self) -> Option<String> {
        let offer = self.agent_offer.exact_resume.as_ref()?;
        let kind = agent_kind_str(self.agent_offer.kind?)?;
        let host = self.host_inspect.as_ref()?;
        let effective_host_wt = host
            .existing_worktree
            .as_ref()
            .map(|e| e.path.as_str())
            .unwrap_or(host.dest_path.as_str());
        move_to_host::remote_transcript_dest(
            kind,
            &host.remote_home,
            effective_host_wt,
            &offer.session_id,
            &offer.local_transcript,
        )
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn agent_kind_str(kind: PaneTabKind) -> Option<&'static str> {
    match kind {
        PaneTabKind::Claude => Some("claude"),
        PaneTabKind::Codex => Some("codex"),
        PaneTabKind::Pi => Some("pi"),
        PaneTabKind::Antigravity => Some("antigravity"),
        PaneTabKind::Vibe => Some("vibe"),
        _ => None,
    }
}

fn agent_display_name(kind: PaneTabKind) -> &'static str {
    match kind {
        PaneTabKind::Claude => "Claude",
        PaneTabKind::Codex => "Codex",
        PaneTabKind::Pi => "Pi",
        PaneTabKind::Antigravity => "Antigravity",
        PaneTabKind::Vibe => "Mistral Vibe",
        _ => "Agent",
    }
}

fn kind_from_str(kind: &str) -> Option<PaneTabKind> {
    match kind {
        "claude" => Some(PaneTabKind::Claude),
        "codex" => Some(PaneTabKind::Codex),
        "pi" => Some(PaneTabKind::Pi),
        "antigravity" => Some(PaneTabKind::Antigravity),
        "vibe" => Some(PaneTabKind::Vibe),
        _ => None,
    }
}

/// Extract the last non-empty user request and assistant reply from parsed messages.
fn last_user_and_assistant(messages: &[ParsedMessage]) -> (Option<String>, Option<String>) {
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.kind == MessageKind::User)
        .and_then(|m| m.text_content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let last_assistant = messages
        .iter()
        .rev()
        .find(|m| m.kind == MessageKind::Assistant)
        .and_then(|m| m.text_content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (last_user, last_assistant)
}

/// Find a local Codex rollout file matching `session_id` under `~/.codex/sessions` (for reading
/// hand-off context ONLY — transcripts are never copied to the host).
fn find_local_codex_rollout(codex_home: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || !session_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let sessions = codex_home.join("sessions");
    fn walk(dir: &Path, depth: usize, suffix_plain: &str, suffix_zst: &str) -> Option<PathBuf> {
        if depth > 5 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if let Some(found) = walk(&path, depth + 1, suffix_plain, suffix_zst) {
                    return Some(found);
                }
            } else if kind.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(suffix_plain) || name.ends_with(suffix_zst) {
                    return Some(path);
                }
            }
        }
        None
    }
    let suffix_plain = format!("-{session_id}.jsonl");
    let suffix_zst = format!("-{session_id}.jsonl.zst");
    walk(&sessions, 0, &suffix_plain, &suffix_zst)
}

/// Inspect the local agent's transcript off the main thread to extract hand-off context
/// (last user request and last assistant summary) without copying any transcript to the host.
fn inspect_local_agent(
    kind: Option<PaneTabKind>,
    terminal_id: Option<String>,
    session_id: Option<String>,
    turn: Option<u64>,
    use_omlx: bool,
    local_worktree: &str,
    home: PathBuf,
) -> MoveAgentOffer {
    let Some(kind) = kind else {
        return MoveAgentOffer {
            handoff_reason: "No agent is open in this worktree.".to_owned(),
            ..Default::default()
        };
    };
    let kind_name = agent_display_name(kind);
    let Some(kind_str) = agent_kind_str(kind) else {
        return MoveAgentOffer::default();
    };

    let mut exact_resume: Option<ExactResumeOffer> = None;
    let mut last_user = None;
    let mut last_assistant = None;

    if let Some(sid) = session_id.as_deref().filter(|s| !s.is_empty()) {
        match kind {
            PaneTabKind::Claude => {
                let claude_dir = home.join(".claude");
                if let Some(snap) =
                    move_to_host::find_local_claude_transcript(&claude_dir, local_worktree, sid)
                {
                    // Parse hand-off excerpts strictly from the verified snapshot bytes (never
                    // reopening the pathname on disk, preventing TOCTOU substitution or FIFO hangs).
                    let msgs = tempest_history::claude::parse_text(&snap.text);
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                    exact_resume = Some(ExactResumeOffer {
                        session_id: sid.to_owned(),
                        expected_root: claude_dir.join("projects"),
                        local_transcript: snap.path,
                        transcript_bytes: snap.bytes,
                        transcript_sha256: snap.sha256,
                    });
                }
            }
            PaneTabKind::Pi => {
                let pi_sessions = home.join(".pi/agent/sessions");
                if let Some(snap) = move_to_host::validate_local_pi_transcript(
                    &pi_sessions,
                    local_worktree,
                    Path::new(sid),
                ) {
                    let msgs = tempest_history::pi::parse_text(&snap.text);
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                    exact_resume = Some(ExactResumeOffer {
                        session_id: sid.to_owned(),
                        expected_root: pi_sessions,
                        local_transcript: snap.path,
                        transcript_bytes: snap.bytes,
                        transcript_sha256: snap.sha256,
                    });
                }
            }
            PaneTabKind::Codex => {
                let codex_home = std::env::var_os("CODEX_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".codex"));
                if let Some(path) = find_local_codex_rollout(&codex_home, sid)
                    && let Ok(msgs) = tempest_history::codex::parse_file(&path)
                {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            PaneTabKind::Antigravity => {
                let brain = home.join(".gemini/antigravity-cli/brain");
                let paths = tempest_history::antigravity::transcript_paths_for(sid, &brain);
                let chosen = paths
                    .truncated
                    .is_file()
                    .then_some(paths.truncated)
                    .or_else(|| paths.full.is_file().then_some(paths.full));
                if let Some(path) = chosen
                    && let Ok(msgs) = tempest_history::antigravity::parse_file(&path)
                {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            PaneTabKind::Vibe => {
                let vibe_home = std::env::var_os("VIBE_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".vibe"));
                let msgs = tempest_history::parse_vibe_session_by_id(&vibe_home, sid);
                if !msgs.is_empty() {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            _ => {}
        }
    }

    let handoff_reason = if exact_resume.is_some() {
        format!(
            "Default: start a fresh {kind_name} on the host with a hand-off prompt (branch, recent commits, last request, and where things stand), or opt in below to copy its transcript (0600) for exact resume."
        )
    } else if move_to_host::supports_exact_resume(kind_str) {
        format!(
            "No local {kind_name} transcript was found for this session; Tempest will start a fresh {kind_name} on the host with a hand-off prompt."
        )
    } else {
        format!(
            "Exact cross-machine resume is not offered for {kind_name}; Tempest will start a fresh {kind_name} on the host with a hand-off prompt."
        )
    };

    MoveAgentOffer {
        kind: Some(kind),
        terminal_id,
        session_id,
        turn,
        exact_resume,
        last_user_request: last_user,
        last_assistant_summary: last_assistant,
        handoff_reason,
        use_omlx: use_omlx && kind.supports_omlx(),
    }
}

/// Where the agent of a move is to start, when that is not the path its folder is kept by in
/// the sidebar: in the checkout git was asked about, by git's own path. An exact session is
/// looked for by that path, and a link at the other could lead elsewhere by now.
fn start_folder(host_worktree: &str, host_checkout_path: &str) -> Option<String> {
    let (_, kept_path) = hosts::parse_host_path(host_worktree)?;
    (kept_path != host_checkout_path).then(|| host_checkout_path.to_owned())
}

struct MoveExecutionOutcome {
    move_id: String,
    binding: HostTargetBinding,
    push: LocalPushResult,
    setup: HostWorktreeSetup,
    copied_transcript_dest: Option<String>,
    agent_kind: Option<PaneTabKind>,
    local_agent_terminal_id: Option<String>,
    local_agent_session: Option<String>,
    local_agent_turn: Option<u64>,
    exact_session_id: Option<String>,
    expected_session_sha256: Option<String>,
    handoff_prompt: Option<String>,
    fallback_handoff_prompt: Option<String>,
    use_omlx: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalStopOutcome {
    NoLocalAgent,
    Stopped,
    BusyOrChanged,
    UnverifiedNeedsConfirmation,
}

impl AppCore {
    /// Acquire a per-worktree move reservation keyed by a unique `move_id`.
    pub(super) fn acquire_move_in_flight(&mut self, local_worktree: &str) -> Option<String> {
        if self.moves_in_flight.contains_key(local_worktree) {
            return None;
        }
        let move_id = uuid::Uuid::new_v4().to_string();
        self.moves_in_flight.insert(local_worktree.to_owned(), move_id.clone());
        Some(move_id)
    }

    /// Release a move reservation ONLY if it still belongs to `move_id`, so an older
    /// hookless handover exiting or reporting readiness can never unlock a newer move.
    pub(super) fn release_move_in_flight(&mut self, local_worktree: &str, move_id: &str) {
        if self.moves_in_flight.get(local_worktree).map(String::as_str) == Some(move_id) {
            self.moves_in_flight.remove(local_worktree);
        }
    }

    /// Record or merge per-target recovery state on `AppCore` strictly keyed by full host
    /// identity `(local_worktree, machine, machine_id, target, host_repo)`. A rebound alias
    /// or replacement host NEVER inherits another host's `created_host_worktree` or prepare state.
    pub(super) fn record_move_recovery(
        &mut self,
        local_worktree: &str,
        binding: HostTargetBinding,
        err: &MoveStepError,
    ) {
        let key = MoveRecoveryKey::new(local_worktree, &binding);
        let prev = self.move_recovery.get(&key).cloned();
        let created = err
            .created_host_worktree
            .clone()
            .or_else(|| prev.as_ref().and_then(|p| p.created_host_worktree.clone()));
        let prepare_incomplete =
            err.prepare_incomplete || prev.as_ref().is_some_and(|p| p.prepare_incomplete);
        let transcript_artifact = err
            .transcript_artifact
            .clone()
            .or_else(|| prev.as_ref().and_then(|p| p.transcript_artifact.clone()));
        if created.is_some() || prepare_incomplete || transcript_artifact.is_some() {
            self.move_recovery.insert(
                key,
                MoveRecoveryState {
                    binding,
                    created_host_worktree: created,
                    prepare_incomplete,
                    transcript_artifact,
                    last_error: err.describe(),
                },
            );
        }
    }

    /// Save `moved-worktrees.json` off the main thread in strictly serialized monotonic order
    /// so an older background write can never overwrite a newer mark, clear, or rename.
    pub(super) fn save_moved_worktrees(&self, cx: &mut Context<Self>) {
        *self.moved_worktrees_latest.lock() = self.moved_worktrees.clone();
        let latest = self.moved_worktrees_latest.clone();
        let save_lock = self.moved_worktrees_save_lock.clone();
        let paths = self.paths.clone();
        cx.background_executor()
            .spawn(async move {
                let _guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
                let snapshot = latest.lock().clone();
                if let Err(error) = snapshot.save(&paths) {
                    eprintln!("tempest: could not save moved-worktrees.json: {error}");
                }
            })
            .detach();
    }

    /// Verify that a pinned host binding still matches the live machine registration, target,
    /// launch epoch, and repository link in `AppCore`.
    pub(super) fn verify_move_host_binding(
        &self,
        local_repo: &str,
        binding: &HostTargetBinding,
    ) -> Result<(), String> {
        let live_epoch = self.host_launch_epoch.get(&binding.machine).copied().unwrap_or(0);
        if live_epoch != binding.launch_epoch {
            return Err(format!(
                "Host '{}' settings, link, or registration changed during the move; handover cancelled.",
                binding.machine
            ));
        }
        let live_machine = self.machines.iter().any(|m| {
            m.name == binding.machine
                && m.id == binding.machine_id
                && m.target == binding.target
                && m.is_connected()
        });
        if !live_machine {
            return Err(format!(
                "Host '{}' disconnected or was rebound to a different target during the move; handover cancelled.",
                binding.machine
            ));
        }
        let still_linked = self
            .host_folders
            .repos_linked_to(local_repo)
            .any(|r| r.machine == binding.machine && r.path == binding.host_repo);
        if !still_linked {
            return Err(format!(
                "Repository link to {} on '{}' was removed during the move; handover cancelled.",
                binding.host_repo, binding.machine
            ));
        }
        Ok(())
    }

    /// Check whether any live agent in `worktree_path` is mid-turn (`working`) or waiting at
    /// a permission prompt (`blocked`).
    pub(super) fn busy_agent_in_worktree(&self, worktree_path: &str) -> Option<(String, bool)> {
        let mut working: Vec<&str> = Vec::new();
        let mut blocked: Vec<&str> = Vec::new();
        for hosted in self.hosted.values() {
            if hosted.worktree != worktree_path || kind_from_str(&hosted.kind).is_none() {
                continue;
            }
            match hosted.state.as_deref() {
                Some("blocked") => blocked.push(hosted.kind.as_str()),
                Some("working") => working.push(hosted.kind.as_str()),
                _ => {}
            }
        }
        if let Some(first) = blocked.first() {
            let label = kind_from_str(first).map(agent_display_name).unwrap_or("An agent");
            return Some((format!("{label} in this worktree"), true));
        }
        if let Some(first) = working.first() {
            let label = kind_from_str(first).map(agent_display_name).unwrap_or("An agent");
            return Some((format!("{label} in this worktree"), false));
        }
        None
    }

    /// Complete the Git/worktree half of a move directly on `AppCore` so closing the initiating
    /// window mid-move never drops state persistence, link verification, or lock release.
    fn complete_move_execution(
        &mut self,
        local_worktree_path: &str,
        local_repo: &str,
        outcome: MoveExecutionOutcome,
        cx: &mut Context<Self>,
    ) -> Result<(String, Option<String>), String> {
        // Re-verify host identity, launch epoch, and repository link BEFORE applying results
        // or handing off any prompt containing local transcript excerpts.
        if let Err(reason) = self.verify_move_host_binding(local_repo, &outcome.binding) {
            self.release_move_in_flight(local_worktree_path, &outcome.move_id);
            self.show_notice(
                format!("{reason} Your local worktree and local agent were left untouched."),
                cx,
            );
            cx.notify();
            return Err(reason);
        }

        // The main checkout of a clone that was moved is in the sidebar by another path than
        // git's. Tabs and the record go by that one; what git is asked about goes by its own.
        let kept_path = self
            .host_folders
            .kept_path_of(
                &outcome.binding.machine,
                &outcome.binding.host_repo,
                &outcome.setup.listed,
                &outcome.setup.host_worktree_path,
            )
            .to_owned();
        let Some(host_wt_path) = hosts::host_path(&outcome.binding.machine, &kept_path) else {
            self.release_move_in_flight(local_worktree_path, &outcome.move_id);
            return Err("Invalid host worktree path.".to_owned());
        };

        // Git & prepare succeeded on this exact host target: clear its recovery & any stale
        // fallback pointing at either this source worktree or destination host worktree.
        self.move_recovery.remove(&MoveRecoveryKey::new(local_worktree_path, &outcome.binding));
        self.failed_exact_resume_fallbacks
            .retain(|k, f| k != local_worktree_path && f.host_worktree != host_wt_path);

        let agent_carry_tag = match (&outcome.agent_kind, &outcome.exact_session_id) {
            (Some(_), Some(_)) => Some("exact_resume".to_owned()),
            (Some(_), None) => Some("handoff".to_owned()),
            (None, _) => Some("none".to_owned()),
        };
        let record = MovedWorktreeRecord {
            local_path: local_worktree_path.to_owned(),
            machine: outcome.binding.machine.clone(),
            host_path: kept_path,
            branch: outcome.push.branch.clone(),
            commit: outcome.push.commit.clone(),
            remote: outcome.push.remote.clone(),
            moved_at: iso8601(now_ms()),
            agent_carry: agent_carry_tag,
        };

        // Add the listed worktrees to the EXISTING linked host repo without re-adding a removed
        // link, and persist both `host_folders` and `moved_worktrees`. Ones that are gone are
        // left to `sync_host_repos`, which also closes what is open in them.
        if !self.host_folders.is_another_machine(
            &outcome.binding.machine,
            &outcome.binding.target,
            &outcome.binding.machine_id,
        ) {
            let bound = self.host_folders.bind_machine(
                &outcome.binding.machine,
                &outcome.binding.target,
                &outcome.binding.machine_id,
            );
            let replaced = self.hand_over_made_worktree(
                &outcome.binding.machine,
                &outcome.binding.host_repo,
                &record.host_path,
                &outcome.setup.host_worktree_path,
                &outcome.setup.listed,
            );
            let handed_over = replaced.is_some();
            if let Some(replaced) = replaced {
                self.forget_replaced_worktrees(&[replaced], cx);
            }
            let added = self.host_folders.add_listed_uncontested(
                &outcome.binding.machine,
                &outcome.binding.host_repo,
                &outcome.setup.listed,
            );
            if bound || handed_over || added {
                self.save_host_folders(cx);
            }
        }
        self.moved_worktrees.set(record);
        self.save_moved_worktrees(cx);

        // Close any stale MoveToHost dialogs for this worktree across all open windows.
        let all_windows: Vec<_> = self.windows.iter().map(|w| (w.handle, w.view.clone())).collect();
        let moved_local = local_worktree_path.to_owned();
        let moved_machine = outcome.binding.machine.clone();
        if !all_windows.is_empty() {
            cx.defer(move |cx| {
                for (handle, view) in all_windows {
                    let _ = handle.update(cx, |_, win, cx| {
                        let _ = view.update(cx, |other, cx| {
                            let same = matches!(
                                &other.dialog,
                                Some(DialogState { dialog: Dialog::MoveToHost(s), .. })
                                if s.worktree.path == moved_local
                            );
                            if same {
                                other.close_dialog(win, cx);
                                other
                                    .notice
                                    .set(format!("This worktree was moved to {moved_machine}."));
                                cx.notify();
                            }
                        });
                    });
                }
            });
        }

        let warnings = outcome.setup.warnings.clone();
        let mut launched_host_term_id = None;
        if let Some(kind) = outcome.agent_kind {
            // Hydrate any saved layout for a reused host worktree BEFORE appending our tab.
            self.ensure_worktree_tree(&host_wt_path, cx);

            let host_term_id = uuid::Uuid::new_v4().to_string();
            let agent_name = agent_display_name(kind);
            let tab_label = if outcome.use_omlx {
                format!("{agent_name} (oMLX)")
            } else {
                agent_name.to_owned()
            };
            let mut tab = PaneTab::new(kind, tab_label);
            tab.terminal_id = Some(host_term_id.clone());
            tab.shell_cwd = start_folder(&host_wt_path, &outcome.setup.host_worktree_path);
            tab.use_omlx = outcome.use_omlx;
            let carry_description = if let Some(exact_sid) = &outcome.exact_session_id {
                tab.resume = true;
                tab.session_id = Some(exact_sid.clone());
                let tx_note = outcome
                    .copied_transcript_dest
                    .as_deref()
                    .map(|p| format!(" (copied transcript 0600 to {p})"))
                    .unwrap_or_default();
                if outcome.use_omlx {
                    format!("resumed exact {agent_name} (oMLX) session{tx_note}")
                } else {
                    format!("resumed exact {agent_name} session{tx_note}")
                }
            } else {
                tab.resume = false;
                tab.session_id = None;
                if outcome.use_omlx {
                    format!("started a fresh {agent_name} (oMLX) with a hand-off prompt")
                } else {
                    format!("started a fresh {agent_name} with a hand-off prompt")
                }
            };

            // Initial expectation; updated to the ACTUAL `prepared.command.hooks_active` once
            // `prepare_host_agent_launch` finishes for this launch.
            let expect_hooks = matches!(
                self.host_helpers.get(&outcome.binding.machine),
                Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
            );

            let handover = PendingMoveHandover {
                move_id: outcome.move_id.clone(),
                local_worktree: local_worktree_path.to_owned(),
                local_repo: local_repo.to_owned(),
                host_worktree: host_wt_path.clone(),
                host_checkout_path: outcome.setup.host_worktree_path.clone(),
                expected_common_dir_id: outcome.setup.host_common_dir_id.clone(),
                binding: outcome.binding.clone(),
                branch: outcome.push.branch.clone(),
                expected_commit: outcome.push.commit.clone(),
                agent_kind: kind,
                agent_name,
                local_agent_terminal_id: outcome.local_agent_terminal_id.clone(),
                local_agent_session: outcome.local_agent_session.clone(),
                local_agent_turn: outcome.local_agent_turn,
                agent_carry_description: carry_description.clone(),
                warnings,
                expect_hooks,
                started: false,
                require_exact_session: outcome.exact_session_id.is_some(),
                expected_session_sha256: outcome.expected_session_sha256.clone(),
                fallback_handoff_prompt: outcome.fallback_handoff_prompt.clone(),
                fallback_on_failure: None,
                awaiting_confirmation: false,
                use_omlx: outcome.use_omlx,
                exact_session_id: outcome.exact_session_id.clone(),
                initial_handoff_prompt: outcome.handoff_prompt.clone(),
                retire_on_failure: false,
            };

            if let Some(prompt) = outcome.handoff_prompt {
                self.first_prompts.insert((host_wt_path.clone(), host_term_id.clone()), prompt);
            }
            self.pending_move_handovers.insert(host_term_id.clone(), handover);
            launched_host_term_id = Some(host_term_id);

            let tree = self.trees.get(&host_wt_path).cloned().unwrap_or_else(|| {
                tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab.clone())))
            });
            let updated = if tree.all_panes().iter().any(|p| p.tabs.iter().any(|t| t.id == tab.id))
            {
                tree
            } else {
                let pane_id = tree.all_panes()[0].id.clone();
                tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    pane.selected_tab_id = Some(tab.id.clone());
                    pane.tabs.push(tab.clone());
                    pane
                })
            };
            self.trees.insert(host_wt_path.clone(), updated);
            self.save_tree(&host_wt_path, cx);

            // Keep `moves_in_flight` reserved under `move_id` until host agent confirms readiness,
            // exits, fails to spawn, or settles in hookless confirmation mode.
            self.show_notice(
                format!(
                    "Moved '{}' to {}. Starting {agent_name} on {} ({carry_description})…",
                    outcome.push.branch, outcome.binding.machine, outcome.binding.machine
                ),
                cx,
            );
        } else {
            self.release_move_in_flight(local_worktree_path, &outcome.move_id);
            let short_sha = &outcome.push.commit[..outcome.push.commit.len().min(8)];
            let mut parts = vec![format!(
                "Moved '{}' ({short_sha}) to {}. Your local worktree was kept and marked as moved.",
                outcome.push.branch, outcome.binding.machine
            )];
            parts.extend(warnings);
            self.show_notice(parts.join("\n"), cx);
        }

        // Retire any superseded earlier handovers for this source worktree so a stale
        // confirmation or delayed readiness snapshot from move A can never act after move B.
        let superseded: Vec<(String, String)> = self
            .pending_move_handovers
            .iter()
            .filter(|(_, h)| {
                h.local_worktree == local_worktree_path && h.move_id != outcome.move_id
            })
            .map(|(tid, h)| (tid.clone(), h.host_worktree.clone()))
            .collect();
        for (tid, wt) in superseded {
            self.pending_move_handovers.remove(&tid);
            self.first_prompts.remove(&(wt, tid));
        }
        self.latest_move_handover.insert(
            local_worktree_path.to_owned(),
            (outcome.move_id.clone(), launched_host_term_id.clone()),
        );
        cx.notify();
        Ok((host_wt_path, launched_host_term_id))
    }

    /// Return the host terminal ID for the toolbar "Stop Local Agent" button ONLY when the
    /// current move recorded for `local_worktree` (matching `moved`) is itself awaiting
    /// confirmation. Any superseded earlier handover is never surfaced under a newer moved badge.
    pub(super) fn stop_local_agent_button_target(
        &self,
        local_worktree: &str,
        moved: &MovedWorktreeRecord,
    ) -> Option<String> {
        let (latest_move_id, Some(latest_term_id)) =
            self.latest_move_handover.get(local_worktree)?
        else {
            return None;
        };
        let handover = self.pending_move_handovers.get(latest_term_id)?;
        if handover.move_id == *latest_move_id
            && handover.local_worktree == local_worktree
            && handover.awaiting_confirmation
            && moved.host_worktree_path().as_deref() == Some(handover.host_worktree.as_str())
        {
            Some(latest_term_id.clone())
        } else {
            None
        }
    }

    /// Called when the host terminal PTY fires `TerminalViewEvent::Started`.
    /// Never stops the local agent on raw `/bin/sh` launch alone (a missing binary still
    /// exits 127 immediately after `Started`): waits for positive hook readiness when this
    /// launch has active hooks (`expect_hooks == true`), or keeps the local agent running
    /// for explicit confirmation on hookless launches.
    pub(super) fn on_pending_move_handover_started(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(handover) = self
            .pending_move_handovers
            .get_mut(terminal_id)
            .filter(|p| p.host_worktree == worktree_path)
        else {
            return;
        };
        handover.started = true;
        if handover.expect_hooks {
            return;
        }
        // Hookless launch: allow a short grace window so an immediate `/bin/sh` exit 127 is
        // caught as a startup failure, then keep the local agent running for explicit confirmation.
        let tid = terminal_id.to_owned();
        let wt = worktree_path.to_owned();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOOKLESS_SETTLE_GRACE).await;
            let _ = this.update(cx, |core, cx| {
                let Some(handover) = core
                    .pending_move_handovers
                    .get_mut(&tid)
                    .filter(|p| p.host_worktree == wt && !p.expect_hooks && !p.awaiting_confirmation)
                else {
                    return;
                };
                handover.awaiting_confirmation = true;
                let move_id = handover.move_id.clone();
                let local_wt = handover.local_worktree.clone();
                let host_wt = handover.host_worktree.clone();
                let branch = handover.branch.clone();
                let machine = handover.binding.machine.clone();
                let agent_name = handover.agent_name;
                let has_local = handover.local_agent_terminal_id.is_some();
                let is_fallback_handoff = handover.fallback_on_failure.take().is_some();
                let require_exact_session = handover.require_exact_session;
                handover.fallback_handoff_prompt = None;
                let warnings = handover.warnings.clone();
                core.release_move_in_flight(&local_wt, &move_id);
                if let Some(mut rec) = core.moved_worktrees.get(&local_wt).cloned()
                    && rec.host_worktree_path().as_deref() == Some(host_wt.as_str())
                    && (is_fallback_handoff || rec.agent_carry.is_none())
                {
                    rec.agent_carry = Some(
                        if !is_fallback_handoff && require_exact_session {
                            "exact_resume"
                        } else {
                            "handoff"
                        }
                        .to_owned(),
                    );
                    core.moved_worktrees.set(rec);
                    core.save_moved_worktrees(cx);
                }

                let mut parts = vec![if has_local {
                    format!(
                        "Moved '{branch}' to {machine} and started {agent_name} (without active hooks). Your local agent was kept running — click 'Stop Local Agent' in the local worktree toolbar once you see it ready."
                    )
                } else {
                    format!("Moved '{branch}' to {machine} and started {agent_name}.")
                }];
                parts.extend(warnings);
                core.show_notice(parts.join("\n"), cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Called when the host agent reports positive hook/session readiness (`state`, `turn`, or
    /// `session` via `tempest-hook` / OSC 7501). Re-verifies the host binding AND requires
    /// positive local-agent live identity and idle evidence before stopping it automatically.
    pub(super) fn confirm_pending_move_handover_ready(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .pending_move_handovers
            .get(terminal_id)
            .is_some_and(|p| p.host_worktree == worktree_path);
        if !matches {
            return;
        }
        let Some(mut handover) = self.pending_move_handovers.remove(terminal_id) else {
            return;
        };
        self.release_move_in_flight(&handover.local_worktree, &handover.move_id);

        // If a newer move from the same local worktree has superseded this handover,
        // retire it silently and never stop its local agent automatically.
        let is_current =
            self.latest_move_handover.get(&handover.local_worktree).is_some_and(|(mid, tid)| {
                *mid == handover.move_id && tid.as_deref() == Some(terminal_id)
            });
        if !is_current {
            cx.notify();
            return;
        }

        // Re-verify host identity/link at readiness before taking any local stop action.
        if let Err(reason) = self.verify_move_host_binding(&handover.local_repo, &handover.binding)
        {
            self.show_notice(format!("{reason} Your local agent was left running."), cx);
            cx.notify();
            return;
        }

        // Persist `agent_carry = "handoff"` ONLY once an explicit hand-off fallback confirms readiness,
        // and clear any failure-fallback payloads so a later exit after readiness is never treated
        // as a startup failure.
        let is_fallback_handoff = handover.fallback_on_failure.take().is_some();
        handover.fallback_handoff_prompt = None;
        if let Some(mut rec) = self.moved_worktrees.get(&handover.local_worktree).cloned()
            && rec.host_worktree_path().as_deref() == Some(handover.host_worktree.as_str())
            && (is_fallback_handoff || rec.agent_carry.is_none())
        {
            rec.agent_carry = Some(
                if !is_fallback_handoff && handover.require_exact_session {
                    "exact_resume"
                } else {
                    "handoff"
                }
                .to_owned(),
            );
            self.moved_worktrees.set(rec);
            self.save_moved_worktrees(cx);
        }

        let stop_res = self.stop_moved_local_agent_if_safe(&handover, false, cx);
        let tail = match stop_res {
            LocalStopOutcome::NoLocalAgent => "",
            LocalStopOutcome::Stopped => " Stopped the local agent; your local worktree was kept.",
            LocalStopOutcome::BusyOrChanged => {
                " Your local agent became active or changed state during the move, so it was left running."
            }
            LocalStopOutcome::UnverifiedNeedsConfirmation => {
                // Fail closed when local agent status is unknown (missing hosted entry or hookless
                // local agent with `state: None`): keep it alive and offer explicit confirmation!
                handover.awaiting_confirmation = true;
                self.pending_move_handovers.insert(terminal_id.to_owned(), handover.clone());
                " Could not verify that the local agent is idle (no active status hook); kept it running — click 'Stop Local Agent' in the local worktree toolbar to stop it."
            }
        };
        let mut parts = vec![format!(
            "Moved '{}' to {}: {}.{}",
            handover.branch, handover.binding.machine, handover.agent_carry_description, tail
        )];
        parts.extend(handover.warnings);
        self.show_notice(parts.join("\n"), cx);
        cx.notify();
    }

    /// Revalidate local agent identity and idle status right before stopping it.
    /// When `allow_unverified_manual == false` (automatic stop on host readiness), FAILS CLOSED
    /// if the `hosted` entry is missing or reports no positive idle state (`"idle"` / `"done"`),
    /// keeping the local agent running for explicit user confirmation.
    fn stop_moved_local_agent_if_safe(
        &mut self,
        handover: &PendingMoveHandover,
        allow_unverified_manual: bool,
        cx: &mut Context<Self>,
    ) -> LocalStopOutcome {
        let Some(local_id) = handover.local_agent_terminal_id.as_deref() else {
            return LocalStopOutcome::NoLocalAgent;
        };

        if self.busy_agent_in_worktree(&handover.local_worktree).is_some() {
            return LocalStopOutcome::BusyOrChanged;
        }

        match self.hosted.get(local_id) {
            Some(hosted) => {
                let same_wt = hosted.worktree == handover.local_worktree;
                let same_session = handover
                    .local_agent_session
                    .as_deref()
                    .is_none_or(|expected| hosted.session.as_deref() == Some(expected));
                let same_turn =
                    handover.local_agent_turn.is_none_or(|expected| hosted.turn == expected);
                let busy = matches!(hosted.state.as_deref(), Some("working" | "blocked"));
                let positively_idle = matches!(hosted.state.as_deref(), Some("idle" | "done"));
                if !same_wt || !same_session || !same_turn || busy {
                    return LocalStopOutcome::BusyOrChanged;
                }
                if !allow_unverified_manual && !positively_idle {
                    return LocalStopOutcome::UnverifiedNeedsConfirmation;
                }
            }
            None => {
                if !allow_unverified_manual {
                    return LocalStopOutcome::UnverifiedNeedsConfirmation;
                }
            }
        }

        if let Some((detached_win, pane_id, tab_id)) =
            self.locate_terminal_in_any(&handover.local_worktree, local_id)
        {
            self.update_tree_for(
                detached_win.as_deref(),
                &handover.local_worktree,
                |tree| tree_without_tab(tree, &pane_id, &tab_id),
                cx,
            );
            self.progress.remove(local_id);
            self.drop_closed_terminals(cx);
            LocalStopOutcome::Stopped
        } else if let Some(host) = self.host.clone() {
            let local_id = local_id.to_owned();
            let local_wt = handover.local_worktree.clone();
            std::thread::spawn(move || {
                let _ = host.close_on(&local_id, None, Some(&local_wt));
            });
            LocalStopOutcome::Stopped
        } else {
            LocalStopOutcome::NoLocalAgent
        }
    }

    /// Called if the newly launched host agent terminal exits.
    /// Before readiness/settle (`!awaiting_confirmation`), an exit (for example `/bin/sh` exiting
    /// 127 when the agent CLI is not installed) is a startup failure; AFTER readiness/settle
    /// (`awaiting_confirmation == true`), the handover was only kept pending for manual
    /// "Stop Local Agent" confirmation, so a later normal host exit simply retires that pending
    /// confirmation without touching the completed host tab, `agent_carry`, or fallback state.
    pub(super) fn on_pending_move_handover_exited(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        code: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let Some(awaiting_confirmation) = self
            .pending_move_handovers
            .get(terminal_id)
            .filter(|p| p.host_worktree == worktree_path)
            .map(|p| p.awaiting_confirmation)
        else {
            return;
        };
        if awaiting_confirmation {
            self.pending_move_handovers.remove(terminal_id);
            cx.notify();
            return;
        }
        let reason = match code {
            Some(c) => format!("host agent exited with status {c} before confirming startup"),
            None => "host agent terminated before confirming startup".to_owned(),
        };
        self.fail_pending_move_handover(worktree_path, terminal_id, reason, cx);
    }

    /// Called if starting the host agent fails, exits early, or its tab is closed before ready.
    /// Leaves the local agent running, releases ONLY the matching `move_id` reservation, and
    /// reports clearly. If the handover already reached confirmed readiness / hookless settle
    /// (`awaiting_confirmation == true`), simply retires the pending manual-stop entry without
    /// treating it as a startup failure.
    pub(super) fn fail_pending_move_handover(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .pending_move_handovers
            .get(terminal_id)
            .is_some_and(|p| p.host_worktree == worktree_path);
        if !matches {
            return;
        }
        let Some(handover) = self.pending_move_handovers.remove(terminal_id) else {
            return;
        };
        if handover.awaiting_confirmation {
            self.release_move_in_flight(&handover.local_worktree, &handover.move_id);
            cx.notify();
            return;
        }
        self.first_prompts.remove(&(worktree_path.to_owned(), terminal_id.to_owned()));
        self.release_move_in_flight(&handover.local_worktree, &handover.move_id);

        // Retire failed exact-resume, oMLX, or hand-off fallback tabs from the saved pane tree so a
        // later reconnect or restore can NEVER re-prepare the rejected resume tab without its
        // strict digest/existence requirements (or relaunch a promptless fallback tab).
        if (handover.require_exact_session
            || handover.use_omlx
            || handover.retire_on_failure
            || handover.fallback_on_failure.is_some())
            && let Some((detached_win, pane_id, tab_id)) =
                self.locate_terminal_in_any(&handover.host_worktree, terminal_id)
        {
            self.tab_errors.remove(&tab_id);
            self.update_tree_for(
                detached_win.as_deref(),
                &handover.host_worktree,
                |tree| tree_without_tab(tree, &pane_id, &tab_id),
                cx,
            );
            self.drop_closed_terminals(cx);
        }

        // If launching with oMLX on the host failed, ask the user explicitly
        // whether they want to continue without oMLX on that host instead of
        // silently switching providers (only when repository identity was captured
        // so fallback can verify the checkout before launching).
        if handover.use_omlx {
            if let Some(mut rec) = self.moved_worktrees.get(&handover.local_worktree).cloned()
                && rec.host_worktree_path().as_deref() == Some(handover.host_worktree.as_str())
                && rec.agent_carry.is_some()
            {
                rec.agent_carry = None;
                self.moved_worktrees.set(rec);
                self.save_moved_worktrees(cx);
            }
            if let Some(common_id) = handover.expected_common_dir_id.clone() {
                let fallback = FailedOmlxMoveFallback {
                    failed_move_id: handover.move_id.clone(),
                    local_worktree: handover.local_worktree.clone(),
                    local_repo: handover.local_repo.clone(),
                    host_worktree: handover.host_worktree.clone(),
                    host_checkout_path: handover.host_checkout_path.clone(),
                    expected_common_dir_id: common_id,
                    binding: handover.binding.clone(),
                    branch: handover.branch.clone(),
                    expected_commit: handover.expected_commit.clone(),
                    agent_kind: handover.agent_kind,
                    agent_name: handover.agent_name,
                    local_agent_terminal_id: handover.local_agent_terminal_id.clone(),
                    local_agent_session: handover.local_agent_session.clone(),
                    local_agent_turn: handover.local_agent_turn,
                    exact_session_id: handover.exact_session_id.clone(),
                    expected_session_sha256: handover.expected_session_sha256.clone(),
                    initial_handoff_prompt: handover.initial_handoff_prompt.clone(),
                    fallback_handoff_prompt: handover.fallback_handoff_prompt.clone(),
                    warnings: handover.warnings.clone(),
                    reason: reason.clone(),
                };
                let target_window = self
                    .primary_window_for_worktree(&handover.host_worktree)
                    .or_else(|| self.windows.iter().find(|w| !w.detached))
                    .or_else(|| self.windows.first())
                    .map(|w| (w.handle, w.view.clone()));
                if let Some((handle, view)) = target_window {
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = view.update(cx, |app, cx| {
                                app.open_dialog(
                                    Dialog::ConfirmContinueWithoutOmlx(Box::new(fallback)),
                                    window,
                                    cx,
                                );
                            });
                        });
                    });
                }
            }
            self.show_notice(
                format!(
                    "Could not start {} with oMLX on {}: {reason}. Your local worktree and local agent were left running.",
                    handover.agent_name, handover.binding.machine
                ),
                cx,
            );
            cx.notify();
            return;
        }

        // If an opt-in exact resume failed at pre-launch probe or launch, NEVER leave the
        // moved record claiming `exact_resume`; clear `agent_carry` and expose an explicit
        // user-chosen "Continue with Hand-off Prompt" button (leaving the local agent intact).
        // If an explicit hand-off fallback launch itself failed, reinstate its retry button
        // and leave `agent_carry` unset so it is never recorded as succeeded.
        let mut offered_fallback = false;
        if handover.require_exact_session {
            if let Some(mut rec) = self.moved_worktrees.get(&handover.local_worktree).cloned()
                && rec.host_worktree_path().as_deref() == Some(handover.host_worktree.as_str())
                && rec.agent_carry.as_deref() == Some("exact_resume")
            {
                rec.agent_carry = None;
                self.moved_worktrees.set(rec);
                self.save_moved_worktrees(cx);
            }
            if let Some(prompt) = handover.fallback_handoff_prompt.clone()
                && let Some(common_id) = handover.expected_common_dir_id.clone()
            {
                // Supersede any older fallback pointing at this same host worktree so the
                // toolbar always surfaces only the newest failed exact-resume handover.
                self.failed_exact_resume_fallbacks
                    .retain(|_, f| f.host_worktree != handover.host_worktree);
                self.failed_exact_resume_fallbacks.insert(
                    handover.local_worktree.clone(),
                    FailedExactResumeFallback {
                        failed_move_id: handover.move_id.clone(),
                        local_worktree: handover.local_worktree.clone(),
                        local_repo: handover.local_repo.clone(),
                        host_worktree: handover.host_worktree.clone(),
                        host_checkout_path: handover.host_checkout_path.clone(),
                        expected_common_dir_id: common_id,
                        binding: handover.binding.clone(),
                        branch: handover.branch.clone(),
                        expected_commit: handover.expected_commit.clone(),
                        agent_kind: handover.agent_kind,
                        agent_name: handover.agent_name,
                        local_agent_terminal_id: handover.local_agent_terminal_id.clone(),
                        local_agent_session: handover.local_agent_session.clone(),
                        local_agent_turn: handover.local_agent_turn,
                        handoff_prompt: prompt,
                        warnings: handover.warnings.clone(),
                    },
                );
                offered_fallback = true;
            }
        } else if let Some(fb) = handover.fallback_on_failure {
            self.failed_exact_resume_fallbacks.insert(fb.local_worktree.clone(), fb);
            offered_fallback = true;
        }
        let fallback_hint = if offered_fallback {
            " Click 'Continue with Hand-off Prompt' in the toolbar to start a fresh agent with a hand-off prompt instead."
        } else {
            ""
        };
        let mut msg = format!(
            "Branch '{}' was pushed and created on {}, but starting the host agent failed: {reason}. Your local worktree and local agent were left running.{fallback_hint}",
            handover.branch, handover.binding.machine
        );
        if !handover.warnings.is_empty() {
            msg.push('\n');
            msg.push_str(&handover.warnings.join("\n"));
        }
        self.show_notice(msg, cx);
        cx.notify();
    }

    /// Return `(local_worktree_key, failed_move_id, tooltip)` when `worktree_path` (either the
    /// host worktree or its source local worktree) has an explicit hand-off fallback available
    /// after a failed exact-resume probe or launch.
    pub(super) fn failed_exact_resume_fallback_for(
        &self,
        worktree_path: &str,
    ) -> Option<(String, String, String)> {
        let fb = self
            .failed_exact_resume_fallbacks
            .values()
            .find(|f| f.host_worktree == worktree_path || f.local_worktree == worktree_path)?;
        let tip = format!(
            "Exact resume failed; start a fresh {} on {} with a hand-off prompt instead (local agent stays running until confirmed)",
            fb.agent_name, fb.binding.machine
        );
        Some((fb.local_worktree.clone(), fb.failed_move_id.clone(), tip))
    }
}

impl AppView {
    /// Entry point for the command palette (`worktree.move-to-host`).
    pub(super) fn open_move_selected_worktree_to_host(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.selected.clone() else {
            self.notice.set("Select a local Git worktree first.".to_owned());
            cx.notify();
            return;
        };
        if hosts::is_host_path(&selected) {
            self.notice.set(
                "Moving a worktree from an SSH host is not supported yet (Mac → host only)."
                    .to_owned(),
            );
            cx.notify();
            return;
        }
        let worktree =
            self.core.read(cx).worktrees.values().flatten().find(|wt| wt.path == selected).cloned();
        let Some(worktree) = worktree else {
            self.notice.set("Select a local Git worktree first.".to_owned());
            cx.notify();
            return;
        };
        self.open_move_worktree_to_host(worktree, window, cx);
    }

    /// Open the Move Worktree to Host preflight dialog for `worktree`.
    pub(super) fn open_move_worktree_to_host(
        &mut self,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (repo, in_flight, candidates, recovery_machine) = {
            let core = self.core.read(cx);
            let Some(repo) = core.repos.iter().find(|r| r.path == worktree.repo_path).cloned()
            else {
                self.notice.set("Could not find this worktree's repository.".to_owned());
                cx.notify();
                return;
            };
            if repo.vcs_type != VcsType::Git {
                self.notice.set(MoveBlocker::NotGitRepository.message());
                cx.notify();
                return;
            }
            let in_flight = core.moves_in_flight.contains_key(&worktree.path);
            let candidates = build_move_host_candidates(&repo.path, core);
            // Prefer a candidate only when a recovery record matches its exact live identity.
            let recovery_machine = candidates
                .iter()
                .find(|c| {
                    let Some(linked) = c.linked_repo.as_deref() else {
                        return false;
                    };
                    core.move_recovery.keys().any(|k| {
                        k.local_worktree == worktree.path
                            && k.machine == c.machine
                            && k.machine_id == c.machine_id
                            && k.target == c.target
                            && k.host_repo == linked
                    })
                })
                .map(|c| c.machine.clone());
            (repo, in_flight, candidates, recovery_machine)
        };

        if in_flight {
            self.notice.set(MoveBlocker::MoveAlreadyInFlight.message());
            cx.notify();
            return;
        }

        let selected_machine = recovery_machine
            .filter(|m| candidates.iter().any(|c| &c.machine == m))
            .or_else(|| candidates.first().map(|c| c.machine.clone()));
        let state = MoveToHostDialogState {
            worktree,
            repo,
            candidates,
            selected_machine,
            host_binding: None,
            preflight_gen: 0,
            preflight_loading: true,
            local_inspect: None,
            host_inspect: None,
            local_error: None,
            host_error: None,
            commit_wip: false,
            copy_transcript: false,
            continue_without_omlx: false,
            waiting_for_agent: false,
            agent_offer: MoveAgentOffer::default(),
            last_step_error: None,
        };
        self.open_dialog(Dialog::MoveToHost(Box::new(state)), window, cx);
        self.refresh_move_preflight(cx);
    }

    /// Whether the local worktree's context menu should show "Move Worktree to Host…".
    pub(super) fn can_show_move_to_host_menu(&self, worktree: &Worktree, cx: &App) -> bool {
        let core = self.core.read(cx);
        let is_git = core
            .repos
            .iter()
            .find(|r| r.path == worktree.repo_path)
            .is_some_and(|r| r.vcs_type == VcsType::Git);
        if !is_git {
            return false;
        }
        core.host_folders.repos_linked_to(&worktree.repo_path).next().is_some()
            || !core.machines.is_empty()
    }

    /// Explicit user action to stop the specific local agent associated with `host_term_id`.
    pub(super) fn confirm_stop_moved_local_agent(
        &mut self,
        host_term_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| {
            let is_current = core.pending_move_handovers.get(host_term_id).is_some_and(|h| {
                h.awaiting_confirmation
                    && core.latest_move_handover.get(&h.local_worktree).is_some_and(|(mid, tid)| {
                        *mid == h.move_id && tid.as_deref() == Some(host_term_id)
                    })
            });
            if !is_current {
                return;
            }
            let Some(handover) = core.pending_move_handovers.remove(host_term_id) else {
                return;
            };
            let msg = match core.stop_moved_local_agent_if_safe(&handover, true, cx) {
                LocalStopOutcome::Stopped => {
                    "Stopped the local agent; your local worktree was kept.".to_owned()
                }
                LocalStopOutcome::BusyOrChanged => {
                    "Your local agent is active or changed state, so it was left running."
                        .to_owned()
                }
                LocalStopOutcome::NoLocalAgent | LocalStopOutcome::UnverifiedNeedsConfirmation => {
                    "Local agent was already closed.".to_owned()
                }
            };
            core.show_notice(msg, cx);
            cx.notify();
        });
    }

    /// Choose the primary agent in `worktree_path` (if any) to carry on to the host.
    fn pick_local_agent(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> (Option<PaneTabKind>, Option<String>, Option<String>, Option<u64>, bool) {
        let core = self.core.read(cx);
        let mut tabs: Vec<PaneTab> = Vec::new();
        if let Some(tree) = core.trees.get(worktree_path) {
            for pane in tree.all_panes() {
                if let Some(sel) = pane.selected_tab()
                    && agent_kind_str(sel.kind).is_some()
                {
                    tabs.push(sel.clone());
                }
                for tab in &pane.tabs {
                    if agent_kind_str(tab.kind).is_some() && !tabs.iter().any(|t| t.id == tab.id) {
                        tabs.push(tab.clone());
                    }
                }
            }
        }
        for win in &core.windows {
            if win.detached
                && win.worktree.as_deref() == Some(worktree_path)
                && let Some(tree) = &win.detached_tree
            {
                for pane in tree.all_panes() {
                    for tab in &pane.tabs {
                        if agent_kind_str(tab.kind).is_some()
                            && !tabs.iter().any(|t| t.id == tab.id)
                        {
                            tabs.push(tab.clone());
                        }
                    }
                }
            }
        }
        let chosen = tabs
            .iter()
            .find(|t| t.terminal_id.as_deref().is_some_and(|id| core.hosted.contains_key(id)))
            .or_else(|| tabs.first());
        if let Some(tab) = chosen {
            let term_id = tab.terminal_id.clone();
            let hosted = term_id.as_deref().and_then(|id| core.hosted.get(id));
            let session_id =
                hosted.and_then(|h| h.session.clone()).or_else(|| tab.session_id.clone());
            let turn = hosted.map(|h| h.turn);
            let use_omlx =
                tab.use_omlx || term_id.as_deref().is_some_and(|id| core.hosted_omlx.contains(id));
            return (Some(tab.kind), term_id, session_id, turn, use_omlx);
        }
        if let Some((term_id, hosted)) = core
            .hosted
            .iter()
            .find(|(_, h)| h.worktree == worktree_path && kind_from_str(&h.kind).is_some())
        {
            return (
                kind_from_str(&hosted.kind),
                Some(term_id.clone()),
                hosted.session.clone(),
                Some(hosted.turn),
                core.hosted_omlx.contains(term_id),
            );
        }
        (None, None, None, None, false)
    }

    /// Called when `AppCore` notifies; if the Move dialog is waiting for a busy agent
    /// to finish and no agent in the worktree is busy anymore, refresh preflight automatically.
    pub(super) fn sync_move_dialog_wait(&mut self, cx: &mut Context<Self>) {
        let waiting_path = match &self.dialog {
            Some(DialogState { busy: false, dialog: Dialog::MoveToHost(state), .. })
                if state.waiting_for_agent =>
            {
                Some(state.worktree.path.clone())
            }
            _ => None,
        };
        let Some(path) = waiting_path else {
            return;
        };
        if self.core.read(cx).busy_agent_in_worktree(&path).is_none() {
            if let Some(DialogState { busy: false, dialog: Dialog::MoveToHost(state), .. }) =
                &mut self.dialog
            {
                state.waiting_for_agent = false;
            }
            self.refresh_move_preflight(cx);
        }
    }

    /// Re-run preflight inspection off the main thread for the currently selected host.
    pub(super) fn refresh_move_preflight(&mut self, cx: &mut Context<Self>) {
        let (dialog_id, generation, worktree, repo, candidate, binding_and_atom, host_client) = {
            let Some(DialogState { id, dialog: Dialog::MoveToHost(state), error, .. }) =
                &mut self.dialog
            else {
                return;
            };
            state.preflight_gen = state.preflight_gen.wrapping_add(1);
            state.preflight_loading = true;
            state.local_error = None;
            state.host_error = None;
            state.host_inspect = None;
            state.host_binding = None;
            state.copy_transcript = false;
            state.continue_without_omlx = false;
            *error = None;
            let wt = state.worktree.clone();
            let repo = state.repo.clone();
            let selected = state.selected_machine.clone();
            let generation = state.preflight_gen;
            let dialog_id = *id;

            let (candidates, host_client) = {
                let core = self.core.read(cx);
                (build_move_host_candidates(&repo.path, core), core.host.clone())
            };
            state.candidates = candidates;
            if selected.as_deref().is_none_or(|m| !state.candidates.iter().any(|c| c.machine == m))
            {
                state.selected_machine = state.candidates.first().map(|c| c.machine.clone());
            }
            let cand = state.selected_candidate().cloned();
            let binding_and_atom = cand.as_ref().and_then(|c| {
                let host_repo = c.linked_repo.clone()?;
                if !c.connected {
                    return None;
                }
                let (epoch, atom) = self.core.update(cx, |core, _| {
                    let ep = core.host_launch_epoch.get(&c.machine).copied().unwrap_or(0);
                    let atom = core.host_launch_epoch_atom(&c.machine);
                    (ep, atom)
                });
                Some((
                    HostTargetBinding {
                        machine: c.machine.clone(),
                        machine_id: c.machine_id.clone(),
                        target: c.target.clone(),
                        host_repo,
                        launch_epoch: epoch,
                    },
                    atom,
                ))
            });
            (dialog_id, generation, wt, repo, cand, binding_and_atom, host_client)
        };
        let agent_pick = self.pick_local_agent(&worktree.path, cx);
        cx.notify();

        let (agent_kind, agent_term_id, agent_session_id, agent_turn, agent_use_omlx) = agent_pick;
        #[cfg(test)]
        let local_home = self.core.read(cx).home_override.clone().unwrap_or_else(home_dir);
        #[cfg(not(test))]
        let local_home = home_dir();
        let captured_binding = binding_and_atom.as_ref().map(|(b, _)| b.clone());
        cx.spawn(async move |this, cx| {
            let (local_res, host_res, agent_offer) = cx
                .background_executor()
                .spawn(async move {
                    let local_res = move_to_host::inspect_local(
                        Path::new(&worktree.path),
                        Path::new(&repo.path),
                    );
                    let agent_offer = inspect_local_agent(
                        agent_kind,
                        agent_term_id,
                        agent_session_id,
                        agent_turn,
                        agent_use_omlx,
                        &worktree.path,
                        local_home,
                    );
                    let host_res = match (&local_res, &candidate, binding_and_atom, &host_client) {
                        (Ok(local), Some(_), Some((binding, epoch_atom)), Some(host)) => {
                            let host_repo = binding.host_repo.clone();
                            let runner = BoundHcRunner { host: host.clone(), binding, epoch_atom };
                            Some(move_to_host::inspect_host(
                                &runner,
                                &host_repo,
                                Path::new(&worktree.path),
                                &worktree.name,
                                local,
                            ))
                        }
                        _ => None,
                    };
                    (local_res, host_res, agent_offer)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Some(DialogState { id, dialog: Dialog::MoveToHost(state), .. }) =
                    &mut this.dialog
                else {
                    return;
                };
                if *id != dialog_id || state.preflight_gen != generation {
                    return;
                }
                state.preflight_loading = false;
                state.agent_offer = agent_offer;
                if state.agent_offer.exact_resume.is_none() {
                    state.copy_transcript = false;
                }
                match local_res {
                    Ok(local) => {
                        if local.dirty_snapshot.files.is_empty() {
                            state.commit_wip = false;
                        }
                        state.local_inspect = Some(local);
                        state.local_error = None;
                    }
                    Err(err) => {
                        state.local_inspect = None;
                        state.local_error = Some(err);
                    }
                }
                match host_res {
                    Some(Ok(host)) => {
                        state.host_inspect = Some(host);
                        state.host_binding = captured_binding;
                        state.host_error = None;
                    }
                    Some(Err(err)) => {
                        state.host_inspect = None;
                        state.host_binding = None;
                        state.host_error = Some(err);
                    }
                    None => {
                        state.host_inspect = None;
                        state.host_binding = None;
                        state.host_error = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn select_move_host(&mut self, machine: String, cx: &mut Context<Self>) {
        let changed = match &mut self.dialog {
            Some(DialogState { busy: false, dialog: Dialog::MoveToHost(state), .. })
                if state.selected_machine.as_deref() != Some(machine.as_str()) =>
            {
                state.selected_machine = Some(machine);
                state.copy_transcript = false;
                state.continue_without_omlx = false;
                state.last_step_error = None;
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_move_preflight(cx);
        }
    }

    /// Compute the live blockers for the Move dialog right now.
    pub(super) fn move_dialog_blockers(
        &self,
        state: &MoveToHostDialogState,
        cx: &App,
    ) -> Vec<MoveBlocker> {
        let core = self.core.read(cx);
        let in_flight = core.moves_in_flight.contains_key(&state.worktree.path);
        let busy_agent = core.busy_agent_in_worktree(&state.worktree.path);
        let Some(cand) = state.selected_candidate() else {
            return vec![MoveBlocker::RepoNotLinked { machine: "any SSH host".to_owned() }];
        };
        let connected = core.machines.iter().any(|m| m.name == cand.machine && m.is_connected());
        let linked =
            core.host_folders.repos_linked_to(&state.repo.path).any(|r| r.machine == cand.machine);
        let Some(local) = state.local_inspect.as_ref() else {
            return Vec::new();
        };
        let mut blockers = move_to_host::evaluate_blockers(move_to_host::PreflightCheck {
            machine: &cand.machine,
            host_connected: connected,
            host_repo_linked: linked,
            in_flight,
            local,
            host: state.host_inspect.as_ref(),
            commit_wip: state.commit_wip,
            busy_agent,
        });
        if let Some(omlx_blocker) = move_to_host::evaluate_omlx_blocker(
            &cand.machine,
            state.host_inspect.as_ref(),
            state.agent_offer.use_omlx,
            state.agent_offer.kind.map(agent_display_name),
            state.continue_without_omlx,
        ) {
            blockers.push(omlx_blocker);
        }
        blockers
    }

    /// Whether the Move confirm button should currently be disabled.
    pub(super) fn move_dialog_disabled(&self, state: &MoveToHostDialogState, cx: &App) -> bool {
        if state.preflight_loading
            || state.local_error.is_some()
            || state.host_error.is_some()
            || state.local_inspect.is_none()
            || state.host_inspect.is_none()
            || state.host_binding.is_none()
        {
            return true;
        }
        !self.move_dialog_blockers(state, cx).is_empty()
    }

    /// Execute the move off the main thread: verify host binding -> push branch -> create &
    /// verify host worktree (gating on prepare script) -> complete on `AppCore` -> route to
    /// initiating or surviving window to launch host agent -> stop local agent ONLY once host
    /// agent confirms readiness AND local agent is positively idle.
    pub(super) fn submit_move_to_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (
            dialog_id,
            worktree,
            repo,
            binding,
            branch,
            shared_remote,
            worktree_name,
            approved_transcript_dest,
            prev_transcript_artifact,
            approved_wip,
            copy_transcript,
            host_use_omlx,
            retry_run_prepare,
            agent_offer,
            recent_commits,
            manager,
            host_client,
        ) = {
            let Some(DialogState { id, busy, dialog: Dialog::MoveToHost(state), .. }) =
                &self.dialog
            else {
                return;
            };
            if *busy || state.preflight_loading {
                return;
            }
            if let Some(err) = state.local_error.clone().or_else(|| state.host_error.clone()) {
                return self.fail_dialog(err, cx);
            }
            let blockers = self.move_dialog_blockers(state, cx);
            if let Some(first) = blockers.first() {
                return self.fail_dialog(first.message(), cx);
            }
            let Some(binding) = state.host_binding.clone() else {
                return self.fail_dialog("Host preflight has not completed yet.", cx);
            };
            if let Err(err) =
                self.core.read(cx).verify_move_host_binding(&state.repo.path, &binding)
            {
                return self.fail_dialog(err, cx);
            }
            let Some(local) = state.local_inspect.clone() else {
                return self.fail_dialog("Local preflight has not completed yet.", cx);
            };
            let Some(branch) = local.branch.clone() else {
                return self.fail_dialog(MoveBlocker::DetachedHead.message(), cx);
            };
            let Some(host_inspect) = state.host_inspect.clone() else {
                return self.fail_dialog("Host preflight has not completed yet.", cx);
            };
            let Some(shared_remote) = host_inspect.shared_remote.clone() else {
                return self.fail_dialog(
                    MoveBlocker::NoSharedRemote { branch, machine: binding.machine }.message(),
                    cx,
                );
            };
            let copy_transcript = state.copy_transcript
                && state.agent_offer.exact_resume.is_some()
                && state.python3_unavailable_reason().is_none();
            let host_use_omlx = state.agent_offer.use_omlx && !state.continue_without_omlx;
            let (live_kind, live_term, live_sid, _, live_use_omlx) =
                self.pick_local_agent(&state.worktree.path, cx);
            if state.agent_offer.use_omlx != live_use_omlx && live_use_omlx {
                self.refresh_move_preflight(cx);
                return self.fail_dialog(
                    "The active local agent switched to oMLX while this dialog was open; review the refreshed preflight before moving.",
                    cx,
                );
            }
            let approved_transcript_dest = if copy_transcript {
                let same_agent = live_kind == state.agent_offer.kind
                    && live_term == state.agent_offer.terminal_id
                    && live_sid == state.agent_offer.session_id
                    && state.agent_offer.exact_resume.is_some();
                if !same_agent {
                    self.refresh_move_preflight(cx);
                    return self.fail_dialog(
                        "The active local agent or session changed while this dialog was open; review the refreshed preflight before opting in to copy its transcript.",
                        cx,
                    );
                }
                let Some(dest) = state.remote_transcript_dest() else {
                    self.refresh_move_preflight(cx);
                    return self.fail_dialog(
                        "Could not verify the destination transcript path on the host; review the refreshed preflight.",
                        cx,
                    );
                };
                Some(dest)
            } else {
                None
            };
            let core = self.core.read(cx);
            let Some(host_client) = core.host.clone() else {
                return self.fail_dialog("herdr-core is not running.", cx);
            };
            // Read persistent recovery state ONLY for this exact pinned host target.
            let recovery_key = MoveRecoveryKey::new(&state.worktree.path, &binding);
            let recovery_entry = core.move_recovery.get(&recovery_key);
            let retry_run_prepare = recovery_entry.is_some_and(|r| r.prepare_incomplete);
            let prev_transcript_artifact =
                recovery_entry.and_then(|r| r.transcript_artifact.clone());
            // Clone only the `Arc` handle on the UI thread; never lock the manager mutex here.
            let manager = core.manager.clone();
            let approved_wip = state.commit_wip.then_some(local.dirty_snapshot);
            (
                *id,
                state.worktree.clone(),
                state.repo.clone(),
                binding,
                branch,
                shared_remote,
                host_inspect.worktree_name,
                approved_transcript_dest,
                prev_transcript_artifact,
                approved_wip,
                copy_transcript,
                host_use_omlx,
                retry_run_prepare,
                state.agent_offer.clone(),
                local.recent_commits,
                manager,
                host_client,
            )
        };

        // Process-wide reservation keyed by unique `move_id`.
        let (move_id_opt, epoch_atom) = self.core.update(cx, |core, _| {
            let id = core.acquire_move_in_flight(&worktree.path);
            let atom = core.host_launch_epoch_atom(&binding.machine);
            (id, atom)
        });
        let Some(move_id) = move_id_opt else {
            return self.fail_dialog(MoveBlocker::MoveAlreadyInFlight.message(), cx);
        };

        if let Some(DialogState { busy, error, dialog: Dialog::MoveToHost(state), .. }) =
            &mut self.dialog
        {
            *busy = true;
            *error = None;
            state.last_step_error = None;
        }
        cx.notify();

        let core_handle = self.core.clone();
        let local_wt_guard = worktree.path.clone();
        let local_repo_path = repo.path.clone();
        let binding_for_err = binding.clone();
        let move_id_for_err = move_id.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result: Result<MoveExecutionOutcome, Box<MoveStepError>> = cx
                .background_executor()
                .spawn(async move {
                    let prepare_script = manager
                        .as_ref()
                        .map(|m| m.lock().repo_settings(&repo.path).prepare_script)
                        .unwrap_or_default();

                    let runner =
                        BoundHcRunner { host: host_client, binding: binding.clone(), epoch_atom };

                    if let Err(err) = runner.verify_live() {
                        return Err(Box::new(MoveStepError {
                            message: err,
                            created_wip_commit: false,
                            pushed_branch: None,
                            created_host_worktree: None,
                            prepare_incomplete: false,
                            wip_drifted: false,
                            transcript_drifted: false,
                            copied_transcript: None,
                            transcript_artifact: None,
                        }));
                    }

                    // Clean up any leftover partial temporary transcript from an interrupted
                    // earlier attempt on this exact host target before proceeding. Fail closed on
                    // cleanup failure so recovery is preserved instead of stranding staging data.
                    if let Some(prev_art) = &prev_transcript_artifact
                        && prev_art.staged_temp_name.is_some()
                        && let Err(err) =
                            move_to_host::cleanup_remote_transcript_artifact(&runner, prev_art)
                    {
                        return Err(Box::new(MoveStepError {
                            message: format!(
                                "Could not clean up previous partial transcript on {}: {err}",
                                binding.machine
                            ),
                            created_wip_commit: false,
                            pushed_branch: None,
                            created_host_worktree: None,
                            prepare_incomplete: false,
                            wip_drifted: false,
                            transcript_drifted: false,
                            copied_transcript: None,
                            transcript_artifact: Some(prev_art.clone()),
                        }));
                    }

                    let push = move_to_host::prepare_and_push_local(LocalPushParams {
                        local_worktree: Path::new(&worktree.path),
                        local_repo: Path::new(&repo.path),
                        expected_branch: &branch,
                        shared_remote: &shared_remote,
                        machine: &binding.machine,
                        approved_wip: approved_wip.as_ref(),
                    })?;

                    let mut setup = move_to_host::setup_host_worktree(
                        &runner,
                        &binding.host_repo,
                        &shared_remote.host_name,
                        &worktree_name,
                        &push,
                        Some(&prepare_script),
                        retry_run_prepare,
                    )?;

                    let mut copied_transcript_dest = None;
                    let mut exact_session_id = None;
                    let mut expected_session_sha256 = None;
                    let mut handoff_prompt = None;
                    let mut fallback_handoff_prompt = None;

                    if let Some(kind) = agent_offer.kind {
                        let kind_str = agent_kind_str(kind).unwrap_or("");
                        let built_handoff = move_to_host::build_handoff_prompt(&HandoffContext {
                            repo_name: repo.name.clone(),
                            machine: binding.machine.clone(),
                            branch: push.branch.clone(),
                            commit: push.commit.clone(),
                            remote: push.remote.clone(),
                            created_wip_commit: push.created_wip_commit,
                            previous_agent_kind: Some(agent_display_name(kind).to_owned()),
                            last_user_request: agent_offer.last_user_request.clone(),
                            last_assistant_summary: agent_offer.last_assistant_summary.clone(),
                            recent_commits,
                        });
                        if copy_transcript
                            && move_to_host::supports_exact_resume(kind_str)
                            && let Some(offer) = &agent_offer.exact_resume
                        {
                            let make_tx_err =
                                |message: String,
                                 drifted: bool,
                                 artifact: Option<RemoteTranscriptArtifact>| {
                                    Box::new(MoveStepError {
                                        message,
                                        created_wip_commit: push.created_wip_commit,
                                        pushed_branch: Some((
                                            push.remote.clone(),
                                            push.branch.clone(),
                                            push.commit.clone(),
                                        )),
                                        created_host_worktree: setup.created_new.then(|| {
                                            CreatedHostWorktree {
                                                host_repo: binding.host_repo.clone(),
                                                path: setup.host_worktree_path.clone(),
                                                branch: push.branch.clone(),
                                                expected_head: setup.head_commit.clone(),
                                            }
                                        }),
                                        prepare_incomplete: false,
                                        wip_drifted: false,
                                        transcript_drifted: drifted,
                                        copied_transcript: None,
                                        transcript_artifact: artifact,
                                    })
                                };
                            if setup.host_common_dir_id.is_none() {
                                let common_id = move_to_host::host_git_common_dir_identity(
                                    &runner,
                                    &binding.host_repo,
                                )
                                .map_err(|e| {
                                    make_tx_err(
                                        format!(
                                            "Could not verify repository identity on {} before transcript transfer: {e}",
                                            binding.machine
                                        ),
                                        false,
                                        None,
                                    )
                                })?;
                                setup.host_common_dir_id = Some(common_id);
                            }
                            let Some(approved_dest) = approved_transcript_dest.as_deref() else {
                                return Err(make_tx_err(
                                    "Approved host transcript destination was missing; review the refreshed preflight."
                                        .to_owned(),
                                    true,
                                    None,
                                ));
                            };
                            let live_home =
                                move_to_host::canonical_host_home(&runner).map_err(|e| {
                                    make_tx_err(
                                        format!(
                                            "Could not determine home directory on {}: {e}",
                                            binding.machine
                                        ),
                                        false,
                                        None,
                                    )
                                })?;
                            let target = move_to_host::remote_transcript_target(
                                kind_str,
                                &live_home,
                                &setup.host_worktree_path,
                                &offer.session_id,
                                &offer.local_transcript,
                            )
                            .ok_or_else(|| {
                                make_tx_err(
                                    "Could not compute a safe destination transcript path on the host."
                                        .to_owned(),
                                    false,
                                    None,
                                )
                            })?;
                            // Compare the COMPLETE destination path (home + project dir + filename)
                            // against the exact preflight disclosure before uploading!
                            if target.full_path != approved_dest {
                                return Err(make_tx_err(
                                    format!(
                                        "Host transcript destination changed during the move ('{approved_dest}' → '{}'); review the refreshed preflight before opting in again.",
                                        target.full_path
                                    ),
                                    true,
                                    None,
                                ));
                            }
                            let prepared = move_to_host::prepare_transcript_bytes(
                                kind_str,
                                &offer.expected_root,
                                &offer.local_transcript,
                                &worktree.path,
                                &setup.host_worktree_path,
                                Some(&offer.transcript_sha256),
                            )
                            .map_err(|err| match err {
                                TranscriptPrepError::Drifted(msg) => make_tx_err(msg, true, None),
                                TranscriptPrepError::Failed(msg) => make_tx_err(
                                    format!("Could not prepare transcript for transfer: {msg}"),
                                    false,
                                    None,
                                ),
                            })?;
                            move_to_host::upload_transcript_to_host(
                                &runner,
                                &target,
                                &prepared.bytes,
                            )
                            .map_err(|err| {
                                make_tx_err(
                                    format!(
                                        "Failed to copy transcript to {}: {}",
                                        binding.machine, err.message
                                    ),
                                    false,
                                    err.artifact.map(|a| *a),
                                )
                            })?;
                            copied_transcript_dest = Some(target.full_path.clone());
                            expected_session_sha256 = Some(prepared.sha256);
                            fallback_handoff_prompt = Some(built_handoff);
                            exact_session_id = Some(if kind == PaneTabKind::Pi {
                                target.full_path
                            } else {
                                offer.session_id.clone()
                            });
                        } else {
                            handoff_prompt = Some(built_handoff);
                        }
                    }

                    Ok(MoveExecutionOutcome {
                        move_id,
                        binding,
                        push,
                        setup,
                        copied_transcript_dest,
                        agent_kind: agent_offer.kind,
                        local_agent_terminal_id: agent_offer.terminal_id,
                        local_agent_session: agent_offer.session_id,
                        local_agent_turn: agent_offer.turn,
                        exact_session_id,
                        expected_session_sha256,
                        handoff_prompt,
                        fallback_handoff_prompt,
                        use_omlx: host_use_omlx,
                    })
                })
                .await;

            match result {
                Ok(outcome) => {
                    let core_res = core_handle.update(cx, |core, cx| {
                        core.complete_move_execution(
                            &local_wt_guard,
                            &local_repo_path,
                            outcome,
                            cx,
                        )
                    });
                    match core_res {
                        Ok((host_wt_path, launched_term_id)) => {
                            let selected_in_origin = this
                                .update_in(cx, |this, window, cx| {
                                    if matches!(&this.dialog, Some(DialogState { id, .. }) if *id == dialog_id)
                                    {
                                        this.close_dialog(window, cx);
                                    }
                                    this.select_worktree(&host_wt_path, window, cx);
                                    cx.notify();
                                })
                                .is_ok();
                            // If the initiating window closed mid-move, route selection to a
                            // surviving window so the host agent tab renders and starts!
                            if !selected_in_origin {
                                let survivor = core_handle.read_with(cx, |core, _| {
                                    core.windows
                                        .iter()
                                        .find(|w| !w.detached)
                                        .or_else(|| core.windows.first())
                                        .map(|w| (w.handle, w.view.clone()))
                                });
                                if let Some((handle, view)) = survivor {
                                    let target_wt = host_wt_path.clone();
                                    let _ = handle.update(cx, |_, win, cx| {
                                        let _ = view.update(cx, |app, cx| {
                                            app.select_worktree(&target_wt, win, cx);
                                            cx.notify();
                                        });
                                    });
                                } else if let Some(tid) = launched_term_id {
                                    // No windows survive at all: clean up pending handover & guard.
                                    core_handle.update(cx, |core, cx| {
                                        core.fail_pending_move_handover(
                                            &host_wt_path,
                                            &tid,
                                            "no open window remained to start the host agent"
                                                .to_owned(),
                                            cx,
                                        );
                                    });
                                }
                            }
                        }
                        Err(reason) => {
                            // Un-busy the initiating dialog and surface the binding/link error.
                            let _ = this.update_in(cx, |this, _window, cx| {
                                if let Some(DialogState { id, busy, error, .. }) = &mut this.dialog
                                    && *id == dialog_id
                                {
                                    *busy = false;
                                    *error = Some(reason);
                                    cx.notify();
                                }
                            });
                        }
                    }
                }
                Err(step_err) => {
                    let message = step_err.describe();
                    let wip_drifted = step_err.wip_drifted;
                    let tx_drifted = step_err.transcript_drifted;
                    core_handle.update(cx, |core, cx| {
                        core.release_move_in_flight(&local_wt_guard, &move_id_for_err);
                        core.record_move_recovery(&local_wt_guard, binding_for_err, &step_err);
                        cx.notify();
                    });
                    let updated_dialog = this
                        .update_in(cx, |this, _window, cx| {
                            if let Some(DialogState {
                                id,
                                busy,
                                error,
                                dialog: Dialog::MoveToHost(state),
                                ..
                            }) = &mut this.dialog
                                && *id == dialog_id
                            {
                                *busy = false;
                                *error = Some(message.clone());
                                state.last_step_error = Some(*step_err);
                                if wip_drifted || tx_drifted {
                                    if wip_drifted {
                                        state.commit_wip = false;
                                    }
                                    if tx_drifted {
                                        state.copy_transcript = false;
                                    }
                                    this.refresh_move_preflight(cx);
                                    if let Some(DialogState { error, .. }) = &mut this.dialog {
                                        *error = Some(message.clone());
                                    }
                                }
                                cx.notify();
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                    if !updated_dialog {
                        core_handle.update(cx, |core, cx| {
                            core.show_notice(message, cx);
                            cx.notify();
                        });
                    }
                }
            }
        })
        .detach();
    }

    /// Safely abandon a host worktree created during a half-finished / failed move.
    /// Reads recovery identity from `AppCore::move_recovery`, guards with `moves_in_flight`,
    /// re-verifies host identity & `expected_head`, and never force-deletes.
    pub(super) fn abandon_failed_move_host_worktree(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (
            dialog_id,
            local_wt_path,
            local_repo_path,
            recovery_key,
            created,
            transcript_artifact,
            binding,
            host_client,
        ) = {
            let Some(DialogState { id, busy: false, dialog: Dialog::MoveToHost(state), .. }) =
                &self.dialog
            else {
                return;
            };
            let Some(displayed_binding) = state.host_binding.clone() else {
                return;
            };
            let recovery_key = MoveRecoveryKey::new(&state.worktree.path, &displayed_binding);
            let core = self.core.read(cx);
            let Some(recovery) = core.move_recovery.get(&recovery_key) else {
                return;
            };
            let created = recovery.created_host_worktree.clone();
            let transcript_artifact =
                recovery.transcript_artifact.clone().filter(|art| art.staged_temp_name.is_some());
            if created.is_none() && transcript_artifact.is_none() {
                return;
            }
            let binding = recovery.binding.clone();
            if let Some(created_wt) = &created
                && binding.host_repo != created_wt.host_repo
            {
                return self.fail_dialog("Host repository changed; refusing to abandon.", cx);
            }
            let Some(host_client) = core.host.clone() else {
                return;
            };
            (
                *id,
                state.worktree.path.clone(),
                state.repo.path.clone(),
                recovery_key,
                created,
                transcript_artifact,
                binding,
                host_client,
            )
        };

        if let Err(err) = self.core.read(cx).verify_move_host_binding(&local_repo_path, &binding) {
            return self.fail_dialog(err, cx);
        }

        let (move_id_opt, epoch_atom) = self.core.update(cx, |core, _| {
            let id = core.acquire_move_in_flight(&local_wt_path);
            let atom = core.host_launch_epoch_atom(&binding.machine);
            (id, atom)
        });
        let Some(move_id) = move_id_opt else {
            return self.fail_dialog(MoveBlocker::MoveAlreadyInFlight.message(), cx);
        };

        if let Some(DialogState { busy, error, .. }) = &mut self.dialog {
            *busy = true;
            *error = None;
        }
        cx.notify();

        let core_handle = self.core.clone();
        let guard_path = local_wt_path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let runner = BoundHcRunner { host: host_client, binding, epoch_atom };
                    if let Some(artifact) = &transcript_artifact {
                        move_to_host::cleanup_remote_transcript_artifact(&runner, artifact)?;
                    }
                    if let Some(created_wt) = &created {
                        move_to_host::abandon_host_worktree(&runner, created_wt)?;
                    }
                    Ok::<(), String>(())
                })
                .await;

            core_handle.update(cx, |core, cx| {
                core.release_move_in_flight(&guard_path, &move_id);
                if outcome.is_ok() {
                    core.move_recovery.remove(&recovery_key);
                }
                cx.notify();
            });

            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(()) => {
                    if matches!(&this.dialog, Some(DialogState { id, .. }) if *id == dialog_id) {
                        this.close_dialog(window, cx);
                    }
                    this.notice.set(
                        "Removed the incomplete host worktree. Any pushed branch remains on the remote; your local worktree is untouched."
                            .to_owned(),
                    );
                    cx.notify();
                }
                Err(err) => {
                    if let Some(DialogState { id, busy, error, .. }) = &mut this.dialog
                        && *id == dialog_id
                    {
                        *busy = false;
                        *error = Some(format!("Could not remove host worktree: {err}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Explicitly continue with a fresh host agent + hand-off prompt after an exact-resume
    /// pre-launch probe or launch failure (user-initiated button only; never automatic).
    /// Requires an exact `expected_failed_move_id` match (preventing cross-window stale clicks),
    /// revalidates the host checkout (registered worktree, branch, and HEAD commit) off-thread
    /// before dispatch, defers `agent_carry = "handoff"` until host readiness, and preserves the
    /// retry button if the fresh launch also fails.
    pub(super) fn continue_failed_exact_resume_with_handoff(
        &mut self,
        local_worktree_key: &str,
        expected_failed_move_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prepared = self.core.update(cx, |core, _| -> Result<_, String> {
            let Some(fb) = core
                .failed_exact_resume_fallbacks
                .get(local_worktree_key)
                .filter(|f| f.failed_move_id == expected_failed_move_id)
                .cloned()
            else {
                return Err("That failed exact-resume handover is no longer current.".to_owned());
            };
            core.verify_move_host_binding(&fb.local_repo, &fb.binding)?;
            let Some(host_client) = core.host.clone() else {
                return Err("herdr-core is not running.".to_owned());
            };
            let Some(move_id) = core.acquire_move_in_flight(&fb.local_worktree) else {
                return Err(MoveBlocker::MoveAlreadyInFlight.message());
            };
            let epoch_atom = core.host_launch_epoch_atom(&fb.binding.machine);
            Ok((fb, move_id, host_client, epoch_atom))
        });
        let (fb, move_id, host_client, epoch_atom) = match prepared {
            Ok(v) => v,
            Err(err) => {
                self.notice.set(err);
                cx.notify();
                return;
            }
        };

        let core_handle = self.core.clone();
        let key_owned = local_worktree_key.to_owned();
        let expected_id = expected_failed_move_id.to_owned();

        cx.spawn_in(window, async move |this, cx| {
            let binding_bg = fb.binding.clone();
            let checkout_bg = fb.host_checkout_path.clone();
            let common_id_bg = fb.expected_common_dir_id.clone();
            let branch_bg = fb.branch.clone();
            let commit_bg = fb.expected_commit.clone();
            let check = cx
                .background_executor()
                .spawn(async move {
                    let runner =
                        BoundHcRunner { host: host_client, binding: binding_bg.clone(), epoch_atom };
                    move_to_host::verify_host_worktree_for_fallback(
                        &runner,
                        &binding_bg.host_repo,
                        &checkout_bg,
                        &common_id_bg,
                        &branch_bg,
                        &commit_bg,
                    )
                })
                .await;

            let dispatched = core_handle.update(cx, |core, cx| -> Result<(String, String), String> {
                if let Err(err) = check {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    core.show_notice(
                        format!("{err} Your local worktree and local agent were left untouched."),
                        cx,
                    );
                    cx.notify();
                    return Err(err);
                }
                // Re-verify exact fallback ID AND live host binding after off-thread checkout check.
                let still_current = core
                    .failed_exact_resume_fallbacks
                    .get(&key_owned)
                    .is_some_and(|f| f.failed_move_id == expected_id);
                if !still_current {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    return Err("That failed exact-resume handover was superseded.".to_owned());
                }
                if let Err(err) = core.verify_move_host_binding(&fb.local_repo, &fb.binding) {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    core.show_notice(
                        format!("{err} Your local worktree and local agent were left untouched."),
                        cx,
                    );
                    cx.notify();
                    return Err(err);
                }

                // Consume the toolbar entry ONLY while the launch is in flight; `fallback_on_failure`
                // reinstates it automatically if starting the fresh host agent fails.
                let Some(consumed_fb) = core.failed_exact_resume_fallbacks.remove(&key_owned) else {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    return Err("No failed exact-resume handover is pending.".to_owned());
                };

                core.ensure_worktree_tree(&consumed_fb.host_worktree, cx);
                let host_term_id = uuid::Uuid::new_v4().to_string();
                let mut tab = PaneTab::new(consumed_fb.agent_kind, consumed_fb.agent_name);
                tab.terminal_id = Some(host_term_id.clone());
                tab.shell_cwd =
                    start_folder(&consumed_fb.host_worktree, &consumed_fb.host_checkout_path);
                tab.resume = false;
                tab.session_id = None;
                let carry_description =
                    format!("started a fresh {} with a hand-off prompt", consumed_fb.agent_name);
                let expect_hooks = matches!(
                    core.host_helpers.get(&consumed_fb.binding.machine),
                    Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
                );
                let prompt = consumed_fb.handoff_prompt.clone();
                let host_wt = consumed_fb.host_worktree.clone();
                let local_wt = consumed_fb.local_worktree.clone();
                let agent_name = consumed_fb.agent_name;
                let machine = consumed_fb.binding.machine.clone();
                let handover = PendingMoveHandover {
                    move_id: move_id.clone(),
                    local_worktree: local_wt.clone(),
                    local_repo: consumed_fb.local_repo.clone(),
                    host_worktree: host_wt.clone(),
                    host_checkout_path: consumed_fb.host_checkout_path.clone(),
                    expected_common_dir_id: Some(consumed_fb.expected_common_dir_id.clone()),
                    binding: consumed_fb.binding.clone(),
                    branch: consumed_fb.branch.clone(),
                    expected_commit: consumed_fb.expected_commit.clone(),
                    agent_kind: consumed_fb.agent_kind,
                    agent_name,
                    local_agent_terminal_id: consumed_fb.local_agent_terminal_id.clone(),
                    local_agent_session: consumed_fb.local_agent_session.clone(),
                    local_agent_turn: consumed_fb.local_agent_turn,
                    agent_carry_description: carry_description.clone(),
                    warnings: consumed_fb.warnings.clone(),
                    expect_hooks,
                    started: false,
                    require_exact_session: false,
                    expected_session_sha256: None,
                    fallback_handoff_prompt: None,
                    fallback_on_failure: Some(consumed_fb),
                    awaiting_confirmation: false,
                    use_omlx: false,
                    exact_session_id: None,
                    initial_handoff_prompt: None,
                    retire_on_failure: false,
                };
                core.first_prompts.insert((host_wt.clone(), host_term_id.clone()), prompt);
                // Retire any superseded earlier handovers for this source worktree.
                let superseded: Vec<(String, String)> = core
                    .pending_move_handovers
                    .iter()
                    .filter(|(_, h)| h.local_worktree == local_wt)
                    .map(|(tid, h)| (tid.clone(), h.host_worktree.clone()))
                    .collect();
                for (tid, wt) in superseded {
                    core.pending_move_handovers.remove(&tid);
                    core.first_prompts.remove(&(wt, tid));
                }
                core.pending_move_handovers.insert(host_term_id.clone(), handover);
                core.latest_move_handover
                    .insert(local_wt, (move_id.clone(), Some(host_term_id.clone())));
                let tree = core.trees.get(&host_wt).cloned().unwrap_or_else(|| {
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                        tab.clone(),
                    )))
                });
                let updated =
                    if tree.all_panes().iter().any(|p| p.tabs.iter().any(|t| t.id == tab.id)) {
                        tree
                    } else {
                        let pane_id = tree.all_panes()[0].id.clone();
                        tree.updating_pane(&pane_id, &|pane| {
                            let mut pane = pane.clone();
                            pane.selected_tab_id = Some(tab.id.clone());
                            pane.tabs.push(tab.clone());
                            pane
                        })
                    };
                core.trees.insert(host_wt.clone(), updated);
                core.save_tree(&host_wt, cx);
                core.show_notice(
                    format!(
                        "Starting a fresh {agent_name} on {machine} ({carry_description})… Your local agent stays running until confirmed."
                    ),
                    cx,
                );
                cx.notify();
                Ok((host_wt, host_term_id))
            });

            match dispatched {
                Ok((host_wt, launched_term_id)) => {
                    let selected_in_origin = this
                        .update_in(cx, |this, window, cx| {
                            this.select_worktree(&host_wt, window, cx);
                            cx.notify();
                        })
                        .is_ok();
                    // If the initiating window closed during the off-thread checkout check,
                    // route selection to a surviving window (or fail & reinstate cleanly if
                    // no windows survive at all).
                    if !selected_in_origin {
                        let survivor = core_handle.read_with(cx, |core, _| {
                            core.windows
                                .iter()
                                .find(|w| !w.detached)
                                .or_else(|| core.windows.first())
                                .map(|w| (w.handle, w.view.clone()))
                        });
                        if let Some((handle, view)) = survivor {
                            let target_wt = host_wt.clone();
                            let _ = handle.update(cx, |_, win, cx| {
                                let _ = view.update(cx, |app, cx| {
                                    app.select_worktree(&target_wt, win, cx);
                                    cx.notify();
                                });
                            });
                        } else {
                            core_handle.update(cx, |core, cx| {
                                core.fail_pending_move_handover(
                                    &host_wt,
                                    &launched_term_id,
                                    "no open window remained to start the host agent".to_owned(),
                                    cx,
                                );
                            });
                        }
                    }
                }
                Err(err) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.notice.set(err);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// Render the confirmation dialog asking whether to continue a moved oMLX
    /// session on the SSH host without oMLX after launching with oMLX failed.
    pub(super) fn render_confirm_continue_without_omlx_dialog(
        &self,
        fallback: &FailedOmlxMoveFallback,
    ) -> (SharedString, AnyElement, &'static str) {
        let machine = &fallback.binding.machine;
        let agent = fallback.agent_name;
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div().text_size(px(12.)).text_color(theme::subtext1()).child(format!(
                    "Could not start {agent} through oMLX on {machine}: {}",
                    fallback.reason
                )),
            )
            .child(div().text_size(px(12.)).text_color(theme::text()).child(format!(
                "Do you want to continue on {machine} without oMLX (using {machine}'s ordinary {agent} provider)?"
            )))
            .child(div().text_size(px(11.)).text_color(theme::overlay()).child(
                "Cancel to leave your local worktree and local agent running untouched.",
            ))
            .into_any_element();
        (format!("oMLX failed on {machine}").into(), body, "Continue without oMLX")
    }

    /// User confirmed continuing a moved oMLX session on the target SSH host
    /// without oMLX after oMLX launch on that host failed.
    pub(super) fn confirm_continue_without_omlx(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (dialog_id, fb, move_id, host_client, epoch_atom) = {
            let Some(DialogState {
                id, busy, dialog: Dialog::ConfirmContinueWithoutOmlx(fb), ..
            }) = &self.dialog
            else {
                return;
            };
            if *busy {
                return;
            }
            let fb = (**fb).clone();
            let dialog_id = *id;
            let prepared = self.core.update(cx, |core, _| -> Result<_, String> {
                let is_current = core
                    .latest_move_handover
                    .get(&fb.local_worktree)
                    .is_some_and(|(mid, _)| *mid == fb.failed_move_id);
                if !is_current {
                    return Err("That failed oMLX move is no longer current.".to_owned());
                }
                core.verify_move_host_binding(&fb.local_repo, &fb.binding)?;
                let Some(host_client) = core.host.clone() else {
                    return Err("herdr-core is not running.".to_owned());
                };
                let Some(move_id) = core.acquire_move_in_flight(&fb.local_worktree) else {
                    return Err(MoveBlocker::MoveAlreadyInFlight.message());
                };
                let epoch_atom = core.host_launch_epoch_atom(&fb.binding.machine);
                Ok((move_id, host_client, epoch_atom))
            });
            match prepared {
                Ok((move_id, host_client, epoch_atom)) => {
                    (dialog_id, fb, move_id, host_client, epoch_atom)
                }
                Err(err) => return self.fail_dialog(err, cx),
            }
        };

        if let Some(DialogState { id, busy, error, .. }) = &mut self.dialog
            && *id == dialog_id
        {
            *busy = true;
            *error = None;
        }
        cx.notify();

        let core_handle = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let binding_bg = fb.binding.clone();
            let checkout_bg = fb.host_checkout_path.clone();
            let common_id_bg = fb.expected_common_dir_id.clone();
            let branch_bg = fb.branch.clone();
            let commit_bg = fb.expected_commit.clone();
            let check = cx
                .background_executor()
                .spawn(async move {
                    let runner =
                        BoundHcRunner { host: host_client, binding: binding_bg.clone(), epoch_atom };
                    move_to_host::verify_host_worktree_for_fallback(
                        &runner,
                        &binding_bg.host_repo,
                        &checkout_bg,
                        &common_id_bg,
                        &branch_bg,
                        &commit_bg,
                    )
                })
                .await;

            let dispatched = core_handle.update(cx, |core, cx| -> Result<(String, String), String> {
                if let Err(err) = check {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    core.show_notice(
                        format!("{err} Your local worktree and local agent were left untouched."),
                        cx,
                    );
                    cx.notify();
                    return Err(err);
                }
                let still_current = core
                    .latest_move_handover
                    .get(&fb.local_worktree)
                    .is_some_and(|(mid, _)| *mid == fb.failed_move_id);
                if !still_current {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    return Err("That failed oMLX move was superseded.".to_owned());
                }
                if let Err(err) = core.verify_move_host_binding(&fb.local_repo, &fb.binding) {
                    core.release_move_in_flight(&fb.local_worktree, &move_id);
                    core.show_notice(
                        format!("{err} Your local worktree and local agent were left untouched."),
                        cx,
                    );
                    cx.notify();
                    return Err(err);
                }

                core.ensure_worktree_tree(&fb.host_worktree, cx);
                let host_term_id = uuid::Uuid::new_v4().to_string();
                let mut tab = PaneTab::new(fb.agent_kind, fb.agent_name);
                tab.terminal_id = Some(host_term_id.clone());
                tab.shell_cwd = start_folder(&fb.host_worktree, &fb.host_checkout_path);
                tab.use_omlx = false;
                let carry_description = if let Some(exact_sid) = &fb.exact_session_id {
                    tab.resume = true;
                    tab.session_id = Some(exact_sid.clone());
                    format!("resumed exact {} session without oMLX", fb.agent_name)
                } else {
                    tab.resume = false;
                    tab.session_id = None;
                    format!("started a fresh {} without oMLX", fb.agent_name)
                };
                let expect_hooks = matches!(
                    core.host_helpers.get(&fb.binding.machine),
                    Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
                );
                let host_wt = fb.host_worktree.clone();
                let local_wt = fb.local_worktree.clone();
                let agent_name = fb.agent_name;
                let machine = fb.binding.machine.clone();
                let handover = PendingMoveHandover {
                    move_id: move_id.clone(),
                    local_worktree: local_wt.clone(),
                    local_repo: fb.local_repo.clone(),
                    host_worktree: host_wt.clone(),
                    host_checkout_path: fb.host_checkout_path.clone(),
                    expected_common_dir_id: Some(fb.expected_common_dir_id.clone()),
                    binding: fb.binding.clone(),
                    branch: fb.branch.clone(),
                    expected_commit: fb.expected_commit.clone(),
                    agent_kind: fb.agent_kind,
                    agent_name,
                    local_agent_terminal_id: fb.local_agent_terminal_id.clone(),
                    local_agent_session: fb.local_agent_session.clone(),
                    local_agent_turn: fb.local_agent_turn,
                    agent_carry_description: carry_description.clone(),
                    warnings: fb.warnings.clone(),
                    expect_hooks,
                    started: false,
                    require_exact_session: fb.exact_session_id.is_some(),
                    expected_session_sha256: fb.expected_session_sha256.clone(),
                    fallback_handoff_prompt: fb.fallback_handoff_prompt.clone(),
                    fallback_on_failure: None,
                    awaiting_confirmation: false,
                    use_omlx: false,
                    exact_session_id: fb.exact_session_id.clone(),
                    initial_handoff_prompt: fb.initial_handoff_prompt.clone(),
                    retire_on_failure: true,
                };
                if let Some(prompt) = fb.initial_handoff_prompt.clone() {
                    core.first_prompts.insert((host_wt.clone(), host_term_id.clone()), prompt);
                }
                let superseded: Vec<(String, String)> = core
                    .pending_move_handovers
                    .iter()
                    .filter(|(_, h)| h.local_worktree == local_wt)
                    .map(|(tid, h)| (tid.clone(), h.host_worktree.clone()))
                    .collect();
                for (tid, wt) in superseded {
                    core.pending_move_handovers.remove(&tid);
                    core.first_prompts.remove(&(wt, tid));
                }
                core.pending_move_handovers.insert(host_term_id.clone(), handover);
                core.latest_move_handover
                    .insert(local_wt, (move_id.clone(), Some(host_term_id.clone())));
                let tree = core.trees.get(&host_wt).cloned().unwrap_or_else(|| {
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                        tab.clone(),
                    )))
                });
                let updated =
                    if tree.all_panes().iter().any(|p| p.tabs.iter().any(|t| t.id == tab.id)) {
                        tree
                    } else {
                        let pane_id = tree.all_panes()[0].id.clone();
                        tree.updating_pane(&pane_id, &|pane| {
                            let mut pane = pane.clone();
                            pane.selected_tab_id = Some(tab.id.clone());
                            pane.tabs.push(tab.clone());
                            pane
                        })
                    };
                core.trees.insert(host_wt.clone(), updated);
                core.save_tree(&host_wt, cx);
                core.show_notice(
                    format!(
                        "Starting {agent_name} on {machine} without oMLX ({carry_description})… Your local agent stays running until confirmed."
                    ),
                    cx,
                );
                cx.notify();
                Ok((host_wt, host_term_id))
            });

            match dispatched {
                Ok((host_wt, launched_term_id)) => {
                    let selected_in_origin = this
                        .update_in(cx, |this, window, cx| {
                            if matches!(&this.dialog, Some(DialogState { id, .. }) if *id == dialog_id)
                            {
                                this.close_dialog(window, cx);
                            }
                            this.select_worktree(&host_wt, window, cx);
                            cx.notify();
                        })
                        .is_ok();
                    if !selected_in_origin {
                        let survivor = core_handle.read_with(cx, |core, _| {
                            core.windows
                                .iter()
                                .find(|w| !w.detached)
                                .or_else(|| core.windows.first())
                                .map(|w| (w.handle, w.view.clone()))
                        });
                        if let Some((handle, view)) = survivor {
                            let target_wt = host_wt.clone();
                            let _ = handle.update(cx, |_, win, cx| {
                                let _ = view.update(cx, |app, cx| {
                                    app.select_worktree(&target_wt, win, cx);
                                    cx.notify();
                                });
                            });
                        } else {
                            core_handle.update(cx, |core, cx| {
                                core.fail_pending_move_handover(
                                    &host_wt,
                                    &launched_term_id,
                                    "no open window remained to start the host agent".to_owned(),
                                    cx,
                                );
                            });
                        }
                    }
                }
                Err(err) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        if let Some(DialogState { id, busy, error, .. }) = &mut this.dialog
                            && *id == dialog_id
                        {
                            *busy = false;
                            *error = Some(err);
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    /// Jump from a local worktree marked as moved to its host folder.
    pub(super) fn jump_to_moved_host_worktree(
        &mut self,
        local_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let record = self.core.read(cx).moved_worktrees.get(local_path).cloned();
        let Some(record) = record else {
            return;
        };
        let Some(host_wt) = record.host_worktree_path() else {
            return;
        };
        let exists = self.core.read(cx).host_folders.find(&host_wt).is_some();
        if !exists {
            self.notice.set(format!(
                "Host folder {} on {} is no longer in the sidebar.",
                record.host_path, record.machine
            ));
            cx.notify();
            return;
        }
        self.select_worktree(&host_wt, window, cx);
    }

    /// Clear the "moved to host" marker on a local worktree.
    pub(super) fn clear_moved_worktree_mark(&mut self, local_path: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| {
            if core.moved_worktrees.remove(local_path) {
                core.save_moved_worktrees(cx);
                cx.notify();
            }
        });
    }

    /// Render the Move Worktree to Host preflight dialog body.
    pub(super) fn render_move_to_host_dialog(
        &self,
        state: &MoveToHostDialogState,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> (SharedString, AnyElement, &'static str) {
        let mut body = div().flex().flex_col().gap_2p5();
        // Match recovery ONLY against the currently displayed target's exact identity.
        let recovery = state.host_binding.as_ref().and_then(|binding| {
            self.core
                .read(cx)
                .move_recovery
                .get(&MoveRecoveryKey::new(&state.worktree.path, binding))
                .cloned()
        });

        // 1. Target host selector.
        let mut host_chips = div().flex().flex_wrap().items_center().gap_1p5();
        if state.candidates.is_empty() {
            host_chips = host_chips.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child("No SSH hosts are configured. Add one in Settings → SSH Hosts first."),
            );
        } else {
            for cand in &state.candidates {
                let selected = state.selected_machine.as_deref() == Some(cand.machine.as_str());
                let machine = cand.machine.clone();
                let id = format!("move-host-{}", cand.machine);
                let sel_id = id.clone();
                let mut label = cand.machine.clone();
                if !cand.connected {
                    label.push_str(" (offline)");
                } else if cand.linked_repo.is_none() {
                    label.push_str(" (not linked)");
                }
                let btn = Button::new(SharedString::from(id))
                    .debug_selector(move || sel_id.clone())
                    .xsmall()
                    .disabled(busy)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_move_host(machine.clone(), cx);
                    }));
                host_chips = host_chips.child(if selected { btn.primary() } else { btn.outline() });
            }
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_size(px(11.)).text_color(theme::subtext()).child("Target host"))
                .child(host_chips),
        );

        // 2. Preflight summary (branch, push target, host path).
        if state.preflight_loading {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Checking branch, remote, and host status…"),
            );
        } else if let Some(err) = &state.local_error {
            body = body.child(div().text_size(px(12.)).text_color(theme::red()).child(err.clone()));
        } else if let Some(local) = &state.local_inspect {
            let branch_label = local.branch.as_deref().unwrap_or("(detached HEAD)");
            let sha_label =
                local.head_commit.as_deref().map(|s| &s[..s.len().min(8)]).unwrap_or("none");
            let mut summary = div()
                .p_2p5()
                .rounded_md()
                .bg(theme::mantle())
                .border_1()
                .border_color(theme::surface1())
                .flex()
                .flex_col()
                .gap_1()
                .text_size(px(12.))
                .child(format!("Branch: {branch_label} ({sha_label})"));

            if let Some(host_err) = &state.host_error {
                summary = summary.child(
                    div().text_color(theme::red()).child(format!("Host check failed: {host_err}")),
                );
            } else if let Some(host) = &state.host_inspect {
                if let Some(shared) = &host.shared_remote {
                    let push_desc = describe_push(
                        shared,
                        branch_label,
                        host.push_summary.as_ref(),
                        state.commit_wip && !local.dirty_snapshot.files.is_empty(),
                    );
                    summary = summary.child(push_desc);
                }
                let dest_line = if let Some(existing) = &host.existing_worktree {
                    format!(
                        "Host worktree: {} (existing checkout on '{}' — will verify HEAD)",
                        existing.path, existing.branch
                    )
                } else {
                    format!("Host worktree: {}", host.dest_path)
                };
                summary = summary.child(div().text_color(theme::subtext1()).child(dest_line));
            }
            body = body.child(summary);

            // 3. Uncommitted changes & explicit WIP commit opt-in (ALL files exposed, scrollable).
            if !local.dirty_snapshot.files.is_empty() {
                let count = local.dirty_snapshot.files.len();
                let mut files_box = div()
                    .id("move-dirty-files-list")
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .p_2()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface1())
                    .flex()
                    .flex_col()
                    .gap_1();
                for file in &local.dirty_snapshot.files {
                    files_box = files_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext1())
                            .child(format!("{} {}", file.status, file.path)),
                    );
                }
                let checked = state.commit_wip;
                let has_dirty_ignored = !local.dirty_snapshot.dirty_ignored_paths.is_empty();
                let mut dirty_section = div().flex().flex_col().gap_1p5().child(files_box);
                if !has_dirty_ignored {
                    dirty_section = dirty_section.child(
                        Checkbox::new("move-commit-wip")
                            .debug_selector(|| "move-commit-wip".to_owned())
                            .checked(checked)
                            .disabled(busy)
                            .label(format!(
                                "Commit these {count} reviewed uncommitted {} as a work-in-progress commit on '{}' and push it",
                                if count == 1 { "change" } else { "changes" },
                                branch_label
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(DialogState {
                                    busy: false,
                                    dialog: Dialog::MoveToHost(state),
                                    error,
                                    ..
                                }) = &mut this.dialog
                                {
                                    state.commit_wip = *checked;
                                    *error = None;
                                    cx.notify();
                                }
                            })),
                    );
                }
                body = body.child(dirty_section);
            }

            // 4. Agent carry-on section (opt-in exact resume for Claude/Pi, hand-off otherwise).
            let mut agent_box = div()
                .p_2p5()
                .rounded_md()
                .bg(theme::mantle())
                .border_1()
                .border_color(theme::surface1())
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::subtext())
                        .child("Agent carry-on"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::subtext1())
                        .child(state.agent_offer.handoff_reason.clone()),
                );
            if state.agent_offer.use_omlx
                && let Some(host_info) = state.host_inspect.as_ref()
            {
                let machine_name =
                    state.selected_machine.as_deref().unwrap_or("the host").to_owned();
                let agent_name = state.agent_offer.kind.map(agent_display_name).unwrap_or("agent");
                if host_info.omlx_cli_path.is_some() {
                    agent_box = agent_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::green())
                            .child(format!(
                                "This session uses oMLX. Tempest will try launching {agent_name} through oMLX on {machine_name}, and will ask before continuing without oMLX if it fails."
                            )),
                    );
                } else {
                    agent_box = agent_box.child(
                        Checkbox::new("move-continue-without-omlx")
                            .debug_selector(|| "move-continue-without-omlx".to_owned())
                            .checked(state.continue_without_omlx)
                            .disabled(busy)
                            .label(format!(
                                "oMLX was not found on {machine_name}. Continue without oMLX (uses {machine_name}'s ordinary {agent_name} provider)"
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(DialogState {
                                    busy: false,
                                    dialog: Dialog::MoveToHost(state),
                                    error,
                                    ..
                                }) = &mut this.dialog
                                {
                                    state.continue_without_omlx = *checked;
                                    *error = None;
                                    cx.notify();
                                }
                            })),
                    );
                }
            }
            if let Some(offer) = &state.agent_offer.exact_resume {
                let py_reason = state.python3_unavailable_reason().map(str::to_owned);
                let checked = state.copy_transcript && py_reason.is_none();
                let dest_note = state
                    .remote_transcript_dest()
                    .unwrap_or_else(|| "the agent's directory on the host".to_owned());
                let file_name = offer
                    .local_transcript
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("transcript.jsonl");
                let size_str = format_bytes(offer.transcript_bytes);
                let machine_name =
                    state.selected_machine.as_deref().unwrap_or("the host").to_owned();
                agent_box = agent_box.child(
                    Checkbox::new("move-copy-transcript")
                        .debug_selector(|| "move-copy-transcript".to_owned())
                        .checked(checked)
                        .disabled(busy || py_reason.is_some())
                        .label(format!(
                            "Copy {file_name} ({size_str}) to {machine_name} for exact resume (stores this conversation's contents on {machine_name}, mode 0600)"
                        ))
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(DialogState {
                                busy: false,
                                dialog: Dialog::MoveToHost(state),
                                error,
                                ..
                            }) = &mut this.dialog
                                && state.python3_unavailable_reason().is_none()
                            {
                                state.copy_transcript = *checked;
                                *error = None;
                                cx.notify();
                            }
                        })),
                );
                if let Some(reason) = py_reason {
                    agent_box = agent_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::yellow())
                            .child(format!(
                                "Exact resume unavailable on {machine_name}: {reason} (hand-off prompt remains available)."
                            )),
                    );
                } else {
                    agent_box = agent_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(format!(
                                "Destination on {machine_name}: {dest_note} (mode 0600; only this session file is copied)"
                            )),
                    );
                }
            }
            body = body.child(agent_box);

            // 5. Blockers & Wait-for-agent button.
            let blockers = self.move_dialog_blockers(state, cx);
            let has_busy_agent =
                blockers.iter().any(|b| matches!(b, MoveBlocker::AgentBusy { .. }));
            if !blockers.is_empty() {
                let mut blocker_box = div()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::red().opacity(0.4))
                    .bg(theme::red().opacity(0.08))
                    .flex()
                    .flex_col()
                    .gap_1();
                for b in &blockers {
                    blocker_box = blocker_box.child(
                        div().text_size(px(12.)).text_color(theme::red()).child(b.message()),
                    );
                }
                if has_busy_agent {
                    let waiting = state.waiting_for_agent;
                    blocker_box = blocker_box.child(
                        div().pt_1().child(
                            Button::new("move-wait-for-agent")
                                .debug_selector(|| "move-wait-for-agent".to_owned())
                                .xsmall()
                                .outline()
                                .disabled(busy || waiting)
                                .label(if waiting {
                                    "Waiting for agent to finish…"
                                } else {
                                    "Wait for Agent to Finish"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::MoveToHost(state),
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        state.waiting_for_agent = true;
                                        cx.notify();
                                    }
                                })),
                        ),
                    );
                }
                body = body.child(blocker_box);
            }

            // 6. Plain disclosure of what will NOT come along.
            let mut not_moved = vec![
                "• Running terminals, shells, and dev servers are not moved.",
                "• Gitignored files (such as .env or local secrets) are never committed by WIP or copied over SSH; only committed Git contents travel through the shared remote.",
                "• Your local worktree is kept on this Mac and marked as moved; its local agent stops only after the host agent confirms startup and the local agent is verified idle.",
            ];
            if local.has_worktree_include {
                not_moved.push(
                    "• .worktreeinclude is not copied to SSH hosts (matches host worktree creation).",
                );
            }
            let mut disclose = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::subtext())
                        .child("What will not come along"),
                );
            for line in not_moved {
                disclose = disclose.child(line);
            }
            body = body.child(disclose);
        }

        // 7. Recovery & explicit hand-off fallback actions strictly bound to the displayed target.
        let show_abandon = recovery.as_ref().is_some_and(|rec| {
            rec.created_host_worktree.is_some()
                || rec
                    .transcript_artifact
                    .as_ref()
                    .is_some_and(|art| art.staged_temp_name.is_some())
        });
        let show_handoff_fallback = state.copy_transcript
            && state.last_step_error.is_some()
            && state.agent_offer.kind.is_some();
        if show_abandon || show_handoff_fallback {
            let mut actions = div().flex().flex_wrap().items_center().gap_2();
            if show_handoff_fallback {
                actions = actions.child(
                    Button::new("move-continue-with-handoff")
                        .debug_selector(|| "move-continue-with-handoff".to_owned())
                        .xsmall()
                        .outline()
                        .disabled(busy)
                        .label("Continue with Hand-off Prompt Instead")
                        .tooltip(
                            "Skip copying the transcript and start a fresh agent on the host with a hand-off prompt (never reported as exact resume; local agent stays intact)",
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(DialogState {
                                busy: false,
                                dialog: Dialog::MoveToHost(state),
                                error,
                                ..
                            }) = &mut this.dialog
                            {
                                state.copy_transcript = false;
                                *error = None;
                                this.submit_move_to_host(window, cx);
                            }
                        })),
                );
            }
            if show_abandon && let Some(rec) = &recovery {
                let abandon_label = if rec.created_host_worktree.is_some() {
                    format!("Abandon Host Worktree on {}", rec.binding.machine)
                } else {
                    format!("Clean Up Partial Transcript on {}", rec.binding.machine)
                };
                let abandon_tip = if let Some(created) = &rec.created_host_worktree {
                    format!(
                        "Remove incomplete checkout {} on {} ({})",
                        created.path, rec.binding.machine, rec.binding.target
                    )
                } else {
                    format!(
                        "Safely remove our partial temporary transcript on {} ({})",
                        rec.binding.machine, rec.binding.target
                    )
                };
                actions = actions.child(
                    Button::new("move-abandon-host-worktree")
                        .debug_selector(|| "move-abandon-host-worktree".to_owned())
                        .xsmall()
                        .danger()
                        .disabled(busy)
                        .label(abandon_label)
                        .tooltip(abandon_tip)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.abandon_failed_move_host_worktree(window, cx);
                        })),
                );
            }
            body = body.child(actions);
        }

        let confirm = if state.last_step_error.is_some() || recovery.is_some() {
            "Retry Move"
        } else {
            "Move to Host"
        };
        (
            format!("Move '{}' to Host", state.worktree.label()).into(),
            body.into_any_element(),
            confirm,
        )
    }
}

fn build_move_host_candidates(local_repo: &str, core: &AppCore) -> Vec<HostCandidate> {
    let mut machines: Vec<String> = Vec::new();
    for linked in core.host_folders.repos_linked_to(local_repo) {
        if !machines.contains(&linked.machine) {
            machines.push(linked.machine.clone());
        }
    }
    for known in &core.machines {
        if !machines.contains(&known.name) {
            machines.push(known.name.clone());
        }
    }
    let mut candidates: Vec<HostCandidate> = machines
        .into_iter()
        .filter_map(|machine| {
            let live = core.machines.iter().find(|m| m.name == machine);
            let connected = live.is_some_and(|m| m.is_connected());
            let machine_id = live.map(|m| m.id.clone()).unwrap_or_default();
            let target = live.map(|m| m.target.clone()).unwrap_or_default();
            if core.host_folders.is_another_machine(&machine, &target, &machine_id) {
                return None;
            }
            let takes_work = core.host_folders.takes_work(&machine);
            let linked_repo = core
                .host_folders
                .repos_linked_to(local_repo)
                .find(|r| r.machine == machine)
                .map(|r| r.path.clone());
            Some(HostCandidate { machine, machine_id, target, connected, takes_work, linked_repo })
        })
        .collect();
    candidates
        .sort_by_key(|c| (c.linked_repo.is_none(), !c.connected, !c.takes_work, c.machine.clone()));
    candidates
}

fn describe_push(
    shared: &SharedRemote,
    branch: &str,
    summary: Option<&PushSummary>,
    adding_wip: bool,
) -> String {
    let base = match summary {
        Some(PushSummary::NewRemoteBranch) => {
            format!(
                "Push: new branch 'refs/heads/{branch}' → {} ({})",
                shared.local_name, shared.normalized
            )
        }
        Some(PushSummary::Ahead(n)) => format!(
            "Push: {n} {} on 'refs/heads/{branch}' → {} ({})",
            if *n == 1 { "commit" } else { "commits" },
            shared.local_name,
            shared.normalized
        ),
        Some(PushSummary::UpToDate) => format!(
            "Push: 'refs/heads/{branch}' is up to date on {} ({})",
            shared.local_name, shared.normalized
        ),
        Some(PushSummary::Diverged { ahead, behind }) => format!(
            "Push: 'refs/heads/{branch}' diverged ({ahead} ahead, {behind} behind) from {} — non-fast-forward push will be rejected (never force-pushed)",
            shared.local_name
        ),
        None => format!("Push: 'refs/heads/{branch}' → {}", shared.local_name),
    };
    if adding_wip { format!("{base} (+ 1 WIP commit)") } else { base }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use gpui_kit::TestAppContext;
    use tempest_core::agents::claude_project_dir_name;
    use tempest_core::commands::get_command;
    use tempest_core::hosts::HostRepo;
    use tempest_hc::{Machine, RunParams};
    use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKTREE};

    use super::super::AVAILABLE_COMMANDS;
    use super::super::agents::Hosted;
    use super::super::test_support::{add_second_worktree, app_on_repo, eventually, git};
    use crate::host_fs::test_support::ScratchHost;

    fn write_fake_ssh(dir: &Path) -> String {
        let script = dir.join("fake-ssh.sh");
        std::fs::write(&script, "#!/bin/sh\nshift\nexec /bin/sh -c \"$1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    fn setup_shared_remote_and_host_repo(
        scratch: &super::super::test_support::Scratch,
        far_home: &Path,
        view: &gpui_kit::Entity<AppView>,
        host: &ScratchHost,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (PathBuf, String, SourceRepo) {
        std::fs::write(scratch.repo.join(".gitignore"), ".env\n").unwrap();
        git(&scratch.repo, &["add", ".gitignore"]);
        git(&scratch.repo, &["commit", "-q", "-m", "ignore env"]);

        let bare = scratch.repo.parent().unwrap().join("remote.git");
        let bare_canon = {
            git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
            bare.canonicalize().unwrap()
        };
        let fake_ssh = write_fake_ssh(scratch.repo.parent().unwrap());
        let shared_url = format!("ssh://git@example.test{}", bare_canon.display());
        git(&scratch.repo, &["config", "core.sshCommand", &fake_ssh]);
        git(&scratch.repo, &["remote", "add", "origin", &shared_url]);
        git(&scratch.repo, &["fetch", "-q", "origin"]);
        git(
            &scratch.repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"],
        );

        std::fs::write(far_home.join(".gitconfig"), format!("[core]\n\tsshCommand = {fake_ssh}\n"))
            .unwrap();
        let host_repo = far_home.join("tempest/repos/app");
        std::fs::create_dir_all(host_repo.parent().unwrap()).unwrap();
        let out = std::process::Command::new("git")
            .args(["clone", "-q", &shared_url, &host_repo.display().to_string()])
            .env("HOME", far_home)
            .env("GIT_CONFIG_GLOBAL", far_home.join(".gitconfig"))
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "host clone failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let host_repo_str = host_repo.canonicalize().unwrap().to_string_lossy().into_owned();

        let machines = host.client.machines().unwrap();
        let repo = view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                let repo = core.repos[0].clone();
                core.host_folders.add_repo(HostRepo {
                    machine: host.machine.clone(),
                    path: host_repo_str.clone(),
                    name: "app".to_owned(),
                    local_repo: Some(repo.path.clone()),
                    origin: tempest_core::host_worktrees::RemoteId::of(&shared_url),
                    managed: true,
                });
                repo
            })
        });
        (bare_canon, host_repo_str, repo)
    }

    fn install_stub_claude(far_home: &Path) -> PathBuf {
        let bin = far_home.join("stub-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log_file = far_home.join("claude-args.txt");
        let log_tmp = far_home.join("claude-args.txt.tmp");
        let stub = bin.join("claude");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {tmp} && mv {tmp} {dst}\nsleep 30\n",
                tmp = tempest_core::agents::shell_quote(&log_tmp.to_string_lossy()),
                dst = tempest_core::agents::shell_quote(&log_file.to_string_lossy()),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let line = format!("export PATH=\"{}:$PATH\"\n", bin.display());
        for rc in [".profile", ".zprofile", ".bash_profile", ".zshrc", ".bashrc"] {
            std::fs::write(far_home.join(rc), &line).unwrap();
        }
        log_file
    }

    fn install_missing_claude_env(far_home: &Path) {
        let empty = far_home.join("empty-bin");
        std::fs::create_dir_all(&empty).unwrap();
        let line = format!("export PATH=\"{}\"\n", empty.display());
        for rc in [".profile", ".zprofile", ".bash_profile", ".zshrc", ".bashrc"] {
            std::fs::write(far_home.join(rc), &line).unwrap();
        }
    }

    #[gpui_kit::test]
    fn move_to_host_command_registered_and_refused_on_host_folder(cx: &mut TestAppContext) {
        assert!(get_command("worktree.move-to-host").is_some());
        assert!(AVAILABLE_COMMANDS.contains(&"worktree.move-to-host"));

        let (_scratch, view, cx) = app_on_repo(cx);
        let host_wt = view.update_in(cx, |app, window, cx| {
            let wt =
                app.core.update(cx, |core, _| core.host_folders.add("box", "/srv/app").unwrap());
            app.select_worktree(&wt, window, cx);
            app.run_command("worktree.move-to-host", window, cx);
            wt
        });
        view.read_with(cx, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(host_wt.as_str()));
            assert!(app.dialog.is_none());
            assert!(app.notice.is_some());
        });
    }

    #[gpui_kit::test]
    fn move_to_host_second_window_prevents_doubled_move(cx: &mut TestAppContext) {
        let (scratch, view1, cx) = app_on_repo(cx);
        let feat_path = add_second_worktree(&scratch, "feat-win", &view1, cx);
        let core = view1.read_with(cx, |app, _| app.core.clone());

        view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "two windows open", |cx| core.read_with(cx, |c, _| c.windows.len() == 2));
        let (handle2, view2) = core.read_with(cx, |c, _| {
            let w = &c.windows[1];
            (w.handle, w.view.upgrade().unwrap())
        });

        let worktree = core.read_with(cx, |c, _| {
            c.worktrees.values().flatten().find(|w| w.path == feat_path).cloned().unwrap()
        });

        core.update(cx, |c, cx| {
            c.moves_in_flight.insert(feat_path.clone(), "move-1".into());
            cx.notify();
        });

        let _ = cx.update_window(handle2, |_, window, cx| {
            view2
                .update(cx, |app, cx| app.open_move_worktree_to_host(worktree.clone(), window, cx));
        });
        view2.read_with(cx, |app, _| {
            assert!(app.dialog.is_none());
            assert!(
                app.notice.as_deref().is_some_and(|n| n.contains("already being moved")),
                "{:?}",
                app.notice
            );
        });

        core.update(cx, |c, cx| {
            c.moves_in_flight.clear();
            c.machines.push(Machine {
                id: "m1".into(),
                name: "box".into(),
                target: "box".into(),
                state: "connected".into(),
                ..Default::default()
            });
            cx.notify();
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2
                .update(cx, |app, cx| app.open_move_worktree_to_host(worktree.clone(), window, cx));
        });
        eventually(cx, "preflight finished in window 2", |cx| {
            view2.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        core.update(cx, |c, cx| {
            c.moves_in_flight.insert(feat_path.clone(), "move-2".into());
            cx.notify();
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                    panic!("expected move dialog");
                };
                assert!(app.move_dialog_disabled(s, cx));
                app.submit_move_to_host(window, cx);
            });
        });
        view2.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|d| d.error.as_deref()).unwrap_or("");
            assert!(err.contains("already being moved"), "{err}");
        });
    }

    #[gpui_kit::test]
    fn move_to_host_preflight_refuses_default_branch_dirty_and_busy_agent_with_wait(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-pre") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let (_bare, _host_repo, _repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        let default_wt = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == scratch.worktree)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| {
            app.open_move_worktree_to_host(default_wt, window, cx);
        });
        eventually(cx, "default branch preflight finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let blockers = app.move_dialog_blockers(s, cx);
            assert!(
                blockers.iter().any(
                    |b| matches!(b, MoveBlocker::DefaultBranch { branch } if branch == "main")
                ),
                "{blockers:?}"
            );
            assert!(app.move_dialog_disabled(s, cx));
        });

        let feat_path = add_second_worktree(&scratch, "feat-check", &view, cx);
        std::fs::write(Path::new(&feat_path).join("draft.txt"), "wip\n").unwrap();
        std::fs::write(Path::new(&feat_path).join(".env"), "SECRET=1\n").unwrap();
        let feat_wt = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_path)
                .cloned()
                .unwrap()
        });

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    "agent-1".into(),
                    Hosted {
                        address: "t1".into(),
                        worktree: feat_path.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: None,
                        instance: None,
                        created_ms: 1,
                        notify_on_complete: true,
                    },
                );
            });
            app.open_move_worktree_to_host(feat_wt, window, cx);
        });
        eventually(cx, "feature preflight finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let local = s.local_inspect.as_ref().unwrap();
            assert_eq!(local.dirty_snapshot.files.len(), 1);
            assert_eq!(local.dirty_snapshot.files[0].path, "draft.txt");

            let blockers = app.move_dialog_blockers(s, cx);
            assert!(blockers.iter().any(|b| matches!(b, MoveBlocker::DirtyWorktree { count: 1 })));
            assert!(
                blockers
                    .iter()
                    .any(|b| matches!(b, MoveBlocker::AgentBusy { needs_permission: false, .. }))
            );
            assert!(app.move_dialog_disabled(s, cx));
        });

        view.update_in(cx, |app, _, _| {
            if let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog {
                s.commit_wip = true;
            }
        });
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.get_mut("agent-1").unwrap().state = Some("blocked".into());
            });
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let blockers = app.move_dialog_blockers(s, cx);
            assert!(
                blockers
                    .iter()
                    .any(|b| matches!(b, MoveBlocker::AgentBusy { needs_permission: true, .. }))
            );
        });
        view.update_in(cx, |app, _, _| {
            if let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog {
                s.waiting_for_agent = true;
            }
        });

        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.get_mut("agent-1").unwrap().state = Some("idle".into());
                cx.notify();
            });
        });
        eventually(cx, "waiting clears once agent is idle", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. })
                    if !s.waiting_for_agent && !s.preflight_loading && app.move_dialog_blockers(s, cx).is_empty())
            })
        });
    }

    #[gpui_kit::test]
    fn move_to_host_e2e_readiness_exit127_hookless_local_and_guard_isolation(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-e2e") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let stub_log = install_stub_claude(&far_home);
        let (scratch, view, cx) = app_on_repo(cx);
        let (bare, host_repo, repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        view.update_in(cx, |app, _, cx| {
            let mgr = app.core.read(cx).manager.clone().unwrap();
            let mut m = mgr.lock();
            let mut settings = m.repo_settings(&repo.path);
            settings.prepare_script = "echo prepared > .host-prepared".to_owned();
            m.save_repo_settings(&repo.path, &settings).unwrap();
        });

        let fake_local_home = tempfile::tempdir().unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.home_override = Some(fake_local_home.path().to_path_buf());
            });
        });

        // --- Part A: Positive provider readiness stops positively-idle local agent ---
        let feat_a = add_second_worktree(&scratch, "feat-handoff", &view, cx);
        std::fs::write(Path::new(&feat_a).join("change.txt"), "hello host\n").unwrap();
        std::fs::write(Path::new(&feat_a).join(".env"), "SECRET=stay-on-mac\n").unwrap();

        let local_agent_id = uuid::Uuid::new_v4().to_string();
        let sid_a = "11111111-2222-4333-8444-555555555555";
        let local_started = host
            .client
            .run(RunParams {
                on: None,
                argv: vec!["/bin/sleep".into(), "30".into()],
                cwd: Some(feat_a.clone()),
                env: BTreeMap::new(),
                labels: BTreeMap::from([
                    ("tempest".to_owned(), "1".to_owned()),
                    (LABEL_TERMINAL.to_owned(), local_agent_id.clone()),
                    (LABEL_WORKTREE.to_owned(), feat_a.clone()),
                    (LABEL_KIND.to_owned(), "claude".to_owned()),
                    ("tempest.session".to_owned(), sid_a.to_owned()),
                ]),
                cols: 80,
                rows: 24,
            })
            .unwrap();

        let claude_proj =
            fake_local_home.path().join(".claude/projects").join(claude_project_dir_name(&feat_a));
        std::fs::create_dir_all(&claude_proj).unwrap();
        std::fs::write(
            claude_proj.join(format!("{sid_a}.jsonl")),
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{feat_a}\",\"sessionId\":\"{sid_a}\",\"message\":{{\"role\":\"user\",\"content\":\"Implement retry backoff\"}}}}\n\
                 {{\"type\":\"assistant\",\"cwd\":\"{feat_a}\",\"sessionId\":\"{sid_a}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Drafted initial retry helper\"}}]}}}}\n"
            ),
        )
        .unwrap();

        let wt_a = view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(local_agent_id.clone());
            tab.session_id = Some(sid_a.to_owned());
            let wt = app.core.update(cx, |core, _| {
                core.hosted.insert(
                    local_agent_id.clone(),
                    Hosted {
                        address: local_started.address.clone(),
                        worktree: feat_a.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: Some(sid_a.to_owned()),
                        instance: None,
                        created_ms: 1,
                        notify_on_complete: true,
                    },
                );
                core.trees.insert(
                    feat_a.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_a).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt.clone(), window, cx);
            wt
        });

        eventually(cx, "preflight A finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });

        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            s.commit_wip = true;
            app.submit_move_to_host(window, cx);
        });

        let expected_host_wt_a = format!(
            "ssh://{}{}/tempest/worktrees/repos-app/wt-feat-handoff",
            host.machine,
            far_home.display()
        );
        eventually(cx, "worktree A moved and stub claude launched", |cx| {
            view.read_with(cx, |app, cx| {
                if let Some(DialogState { error: Some(err), .. }) = &app.dialog {
                    panic!("dialog error during move A: {err}");
                }
                let core = app.core.read(cx);
                app.selected.as_deref() == Some(expected_host_wt_a.as_str())
                    && stub_log.exists()
                    && core.pending_move_handovers.values().any(|h| h.started)
            })
        });

        let host_term_id_a = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.locate_terminal_in_any(&feat_a, &local_agent_id).is_some());
            assert!(core.moves_in_flight.contains_key(&feat_a));
            core.pending_move_handovers.keys().next().cloned().unwrap()
        });

        // Second submission while pending MUST be refused.
        view.update_in(cx, |app, window, cx| {
            app.open_move_worktree_to_host(wt_a.clone(), window, cx);
            assert!(app.dialog.is_none());
            assert!(app.notice.as_deref().is_some_and(|n| n.contains("already being moved")));
        });

        let host_dir_a = far_home.join("tempest/worktrees/repos-app/wt-feat-handoff");
        assert_eq!(std::fs::read_to_string(host_dir_a.join("change.txt")).unwrap(), "hello host\n");
        assert!(host_dir_a.join(".host-prepared").exists());
        assert!(!host_dir_a.join(".env").exists());
        let args_a = std::fs::read_to_string(&stub_log).unwrap();
        assert!(args_a.contains("Implement retry backoff"), "{args_a}");

        // Deliver positive host readiness -> stops positively-idle local agent!
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.confirm_hosted_agent_ready(&expected_host_wt_a, &host_term_id_a, cx);
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.pending_move_handovers.is_empty());
            assert!(!core.moves_in_flight.contains_key(&feat_a));
            let notice = core.notice.as_deref().unwrap_or("");
            assert!(notice.contains("Stopped the local agent"), "{notice}");
        });
        eventually(cx, "local agent stopped in hc", |_| {
            host.client
                .list(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), local_agent_id.clone())]))
                .map(|list| list.is_empty())
                .unwrap_or(false)
        });

        // --- Part B: Real local HOOKLESS agent (`state: None`) + host reporting readiness ->
        //             MUST NOT auto-kill; stays open for explicit confirmation! ---
        let local_hookless_id = uuid::Uuid::new_v4().to_string();
        let binding_live = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let m = core.machines.iter().find(|m| m.name == host.machine).unwrap();
            HostTargetBinding {
                machine: m.name.clone(),
                machine_id: m.id.clone(),
                target: m.target.clone(),
                host_repo: host_repo.clone(),
                launch_epoch: core.host_launch_epoch.get(&host.machine).copied().unwrap_or(0),
            }
        });
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some(local_hookless_id.clone());
                core.hosted.insert(
                    local_hookless_id.clone(),
                    Hosted {
                        address: "local-hookless".into(),
                        worktree: feat_a.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None, // hookless local agent -> unknown idle status!
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 1,
                        notify_on_complete: true,
                    },
                );
                core.trees.insert(
                    feat_a.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.pending_move_handovers.insert(
                    "host-term-hookless-local".into(),
                    PendingMoveHandover {
                        move_id: "move-hookless-local".into(),
                        local_worktree: feat_a.clone(),
                        local_repo: repo.path.clone(),
                        host_worktree: expected_host_wt_a.clone(),
                        host_checkout_path: "/srv/wt-a".into(),
                        expected_common_dir_id: None,
                        binding: binding_live.clone(),
                        branch: "feat-handoff".into(),
                        expected_commit: "0000000000000000000000000000000000000000".into(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: Some(local_hookless_id.clone()),
                        local_agent_session: None,
                        local_agent_turn: Some(0),
                        agent_carry_description: "handoff".into(),
                        warnings: Vec::new(),
                        expect_hooks: true,
                        started: true,
                        require_exact_session: false,
                        expected_session_sha256: None,
                        fallback_handoff_prompt: None,
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: false,
                        exact_session_id: None,
                        initial_handoff_prompt: None,
                        retire_on_failure: false,
                    },
                );
                core.latest_move_handover.insert(
                    feat_a.clone(),
                    ("move-hookless-local".into(), Some("host-term-hookless-local".into())),
                );
                core.confirm_hosted_agent_ready(
                    &expected_host_wt_a,
                    "host-term-hookless-local",
                    cx,
                );
                // Local hookless agent MUST STILL BE RUNNING and awaiting explicit confirmation!
                assert!(core.locate_terminal_in_any(&feat_a, &local_hookless_id).is_some());
                assert!(
                    core.pending_move_handovers
                        .get("host-term-hookless-local")
                        .is_some_and(|h| h.awaiting_confirmation)
                );
                let moved_rec = core.moved_worktrees.get(&feat_a).cloned().unwrap();
                assert_eq!(
                    core.stop_local_agent_button_target(&feat_a, &moved_rec).as_deref(),
                    Some("host-term-hookless-local"),
                    "active awaiting_confirmation handover must expose Stop Local Agent button"
                );

                // --- Superseded handover isolation: leave move A awaiting confirmation while
                //     move B starts and completes for the same source + host path with a different
                //     local agent; the button MUST disappear both while B is starting and after B
                //     completes and is removed from `pending_move_handovers`! ---
                let local_agent_b_id = uuid::Uuid::new_v4().to_string();
                let mut tab_b = PaneTab::new(PaneTabKind::Claude, "Claude B");
                tab_b.terminal_id = Some(local_agent_b_id.clone());
                core.hosted.insert(
                    local_agent_b_id.clone(),
                    Hosted {
                        address: "local-agent-b".into(),
                        worktree: feat_a.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: None,
                        instance: None,
                        created_ms: 2,
                        notify_on_complete: true,
                    },
                );
                let pane_id = core.trees.get(&feat_a).unwrap().all_panes()[0].id.clone();
                let tree_with_b = core.trees.get(&feat_a).unwrap().updating_pane(&pane_id, &|p| {
                    let mut p = p.clone();
                    p.tabs.push(tab_b.clone());
                    p
                });
                core.trees.insert(feat_a.clone(), tree_with_b);

                core.pending_move_handovers.insert(
                    "host-term-move-b".into(),
                    PendingMoveHandover {
                        move_id: "move-b".into(),
                        local_worktree: feat_a.clone(),
                        local_repo: repo.path.clone(),
                        host_worktree: expected_host_wt_a.clone(),
                        host_checkout_path: "/srv/wt-a".into(),
                        expected_common_dir_id: None,
                        binding: binding_live.clone(),
                        branch: "feat-handoff".into(),
                        expected_commit: "0000000000000000000000000000000000000000".into(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: Some(local_agent_b_id.clone()),
                        local_agent_session: None,
                        local_agent_turn: Some(1),
                        agent_carry_description: "handoff".into(),
                        warnings: Vec::new(),
                        expect_hooks: true,
                        started: true,
                        require_exact_session: false,
                        expected_session_sha256: None,
                        fallback_handoff_prompt: None,
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: false,
                        exact_session_id: None,
                        initial_handoff_prompt: None,
                        retire_on_failure: false,
                    },
                );
                core.latest_move_handover
                    .insert(feat_a.clone(), ("move-b".into(), Some("host-term-move-b".into())));
                // While B is starting (not awaiting confirmation), A's button must disappear!
                assert_eq!(
                    core.stop_local_agent_button_target(&feat_a, &moved_rec),
                    None,
                    "Stop Local Agent button must not fall back to superseded move A while B is starting"
                );
                // Now B confirms ready and is removed from `pending_move_handovers` while A remains.
                core.confirm_hosted_agent_ready(&expected_host_wt_a, "host-term-move-b", cx);
                assert!(!core.pending_move_handovers.contains_key("host-term-move-b"));
                assert!(
                    core.pending_move_handovers
                        .get("host-term-hookless-local")
                        .is_some_and(|h| h.awaiting_confirmation)
                );
                assert_eq!(
                    core.stop_local_agent_button_target(&feat_a, &moved_rec),
                    None,
                    "Stop Local Agent button must stay hidden after move B completes even while superseded move A remains"
                );
            });
            // Even a stale click targeting move A must be refused and leave move A's local agent alive.
            app.confirm_stop_moved_local_agent("host-term-hookless-local", cx);
            assert!(
                app.core.read(cx).locate_terminal_in_any(&feat_a, &local_hookless_id).is_some(),
                "stale confirmation click for superseded move A must not stop A's local agent"
            );
            // Even if A's local agent later reports `state: Some("idle")` and a readiness
            // snapshot fires again for superseded move A, automatic readiness MUST NOT stop A!
            app.core.update(cx, |core, cx| {
                if let Some(h) = core.hosted.get_mut(&local_hookless_id) {
                    h.state = Some("idle".into());
                }
                core.confirm_hosted_agent_ready(
                    &expected_host_wt_a,
                    "host-term-hookless-local",
                    cx,
                );
                assert!(
                    core.locate_terminal_in_any(&feat_a, &local_hookless_id).is_some(),
                    "superseded move A readiness snapshot must NEVER stop A's local agent"
                );
                assert!(
                    !core.pending_move_handovers.contains_key("host-term-hookless-local"),
                    "superseded move A must be retired when readiness arrives after B"
                );
            });
        });

        // Old hookless handover exiting MUST NOT release a newer move's `moves_in_flight` guard!
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.moves_in_flight.insert(feat_a.clone(), "newer-move-id".into());
                core.on_pending_move_handover_exited(
                    &expected_host_wt_a,
                    "host-term-hookless-local",
                    Some(1),
                    cx,
                );
                assert_eq!(
                    core.moves_in_flight.get(&feat_a).map(String::as_str),
                    Some("newer-move-id"),
                    "old handover exit must never unlock a newer move's reservation"
                );
                core.moves_in_flight.remove(&feat_a);
            });
        });

        // --- Part C: Real host shell exiting 127 (missing claude binary) leaves local agent alive! ---
        install_missing_claude_env(&far_home);
        let feat_127 = add_second_worktree(&scratch, "feat-127", &view, cx);
        std::fs::write(Path::new(&feat_127).join("f127.txt"), "127\n").unwrap();
        git(Path::new(&feat_127), &["add", "f127.txt"]);
        git(Path::new(&feat_127), &["commit", "-q", "-m", "commit 127"]);

        let local_127_id = uuid::Uuid::new_v4().to_string();
        let local_127_started = host
            .client
            .run(RunParams {
                on: None,
                argv: vec!["/bin/sleep".into(), "30".into()],
                cwd: Some(feat_127.clone()),
                env: BTreeMap::new(),
                labels: BTreeMap::from([
                    ("tempest".to_owned(), "1".to_owned()),
                    (LABEL_TERMINAL.to_owned(), local_127_id.clone()),
                    (LABEL_WORKTREE.to_owned(), feat_127.clone()),
                    (LABEL_KIND.to_owned(), "claude".to_owned()),
                ]),
                cols: 80,
                rows: 24,
            })
            .unwrap();

        view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(local_127_id.clone());
            let wt = app.core.update(cx, |core, _| {
                core.hosted.insert(
                    local_127_id.clone(),
                    Hosted {
                        address: local_127_started.address.clone(),
                        worktree: feat_127.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: None,
                        instance: None,
                        created_ms: 1,
                        notify_on_complete: true,
                    },
                );
                core.trees.insert(
                    feat_127.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_127).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt, window, cx);
        });
        eventually(cx, "preflight 127 finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        eventually(cx, "real shell exit 127 detected and local agent kept", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.pending_move_handovers.is_empty()
                    && !core.moves_in_flight.contains_key(&feat_127)
                    && core
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.contains("127") && n.contains("left running"))
            })
        });
        let still_running = host
            .client
            .list(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), local_127_id.clone())]))
            .unwrap();
        assert_eq!(still_running.len(), 1);

        // --- Part D: Alias rebind while launch is queued discards hand-off prompt! ---
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                let host_term = "queued-rebind-term".to_owned();
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some(host_term.clone());
                core.first_prompts.insert(
                    (expected_host_wt_a.clone(), host_term.clone()),
                    "PRIVATE LOCAL EXCERPT".into(),
                );
                core.pending_move_handovers.insert(
                    host_term.clone(),
                    PendingMoveHandover {
                        move_id: "move-rebind".into(),
                        local_worktree: feat_a.clone(),
                        local_repo: repo.path.clone(),
                        host_worktree: expected_host_wt_a.clone(),
                        host_checkout_path: "/srv/wt-a".into(),
                        expected_common_dir_id: None,
                        binding: binding_live.clone(),
                        branch: "feat-handoff".into(),
                        expected_commit: "0000000000000000000000000000000000000000".into(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: None,
                        local_agent_session: None,
                        local_agent_turn: None,
                        agent_carry_description: "handoff".into(),
                        warnings: Vec::new(),
                        expect_hooks: false,
                        started: false,
                        require_exact_session: false,
                        expected_session_sha256: None,
                        fallback_handoff_prompt: None,
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: false,
                        exact_session_id: None,
                        initial_handoff_prompt: None,
                        retire_on_failure: false,
                    },
                );
                core.trees.insert(
                    expected_host_wt_a.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                // Rebind machine target under the same alias!
                if let Some(m) = core.machines.iter_mut().find(|m| m.name == host.machine) {
                    m.target = "attacker@evil-host".into();
                }
            });
            app.select_worktree(&expected_host_wt_a, window, cx);
        });
        // Triggering terminal lookup MUST cancel handover and discard the queued prompt!
        view.update_in(cx, |app, _window, cx| {
            let tab = app.core.read(cx).trees.get(&expected_host_wt_a).unwrap().all_panes()[0].tabs
                [0]
            .clone();
            let res =
                app.core.update(cx, |core, cx| core.terminal_for(&tab, &expected_host_wt_a, cx));
            assert!(res.is_none());
            let core = app.core.read(cx);
            assert!(
                !core
                    .first_prompts
                    .contains_key(&(expected_host_wt_a.clone(), "queued-rebind-term".to_owned())),
                "hand-off prompt must be discarded on host rebind"
            );
            assert!(!core.pending_move_handovers.contains_key("queued-rebind-term"));

            // --- Part E: Recovery cleanup authority NEVER transfers across a rebound SSH host! ---
            let binding_a = HostTargetBinding {
                machine: "box".into(),
                machine_id: "id-host-A".into(),
                target: "alice@host-a".into(),
                host_repo: "/srv/app".into(),
                launch_epoch: 1,
            };
            let binding_b = HostTargetBinding {
                machine: "box".into(),
                machine_id: "id-host-B".into(),
                target: "bob@host-b".into(),
                host_repo: "/srv/app".into(),
                launch_epoch: 2,
            };
            let prep_err_a = MoveStepError {
                message: "prepare failed on A".into(),
                created_wip_commit: false,
                pushed_branch: None,
                created_host_worktree: Some(CreatedHostWorktree {
                    host_repo: "/srv/app".into(),
                    path: "/srv/wt".into(),
                    branch: "feat-handoff".into(),
                    expected_head: "a".repeat(40),
                }),
                prepare_incomplete: true,
                wip_drifted: false,
                transcript_drifted: false,
                copied_transcript: None,
                transcript_artifact: None,
            };
            let unrelated_err_b = MoveStepError {
                message: "push rejected on B".into(),
                created_wip_commit: false,
                pushed_branch: None,
                created_host_worktree: None,
                prepare_incomplete: false,
                wip_drifted: false,
                transcript_drifted: false,
                copied_transcript: None,
                transcript_artifact: None,
            };
            app.core.update(cx, |core, _| {
                core.record_move_recovery(&feat_a, binding_a.clone(), &prep_err_a);
                core.record_move_recovery(&feat_a, binding_b.clone(), &unrelated_err_b);
                let key_a = MoveRecoveryKey::new(&feat_a, &binding_a);
                let key_b = MoveRecoveryKey::new(&feat_a, &binding_b);
                assert!(core.move_recovery.get(&key_a).is_some_and(|r| {
                    r.created_host_worktree.is_some() && r.prepare_incomplete
                }));
                assert!(
                    !core.move_recovery.contains_key(&key_b),
                    "rebound host B must NEVER inherit host A's cleanup authority or prepare flag"
                );
            });
        });

        // Confirm bare remote's `main` was never touched by any move.
        let main_log = std::process::Command::new("git")
            .args(["log", "-n", "1", "--format=%s", "refs/heads/main"])
            .current_dir(&bare)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&main_log.stdout).trim(), "ignore env");
    }

    #[gpui_kit::test]
    fn move_to_host_handles_push_rejected_host_drop_and_link_removal(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-err") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let (bare, host_repo, repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        let feat_rej = add_second_worktree(&scratch, "feat-rej", &view, cx);
        std::fs::write(Path::new(&feat_rej).join("a.txt"), "local\n").unwrap();
        git(Path::new(&feat_rej), &["add", "a.txt"]);
        git(Path::new(&feat_rej), &["commit", "-q", "-m", "local commit"]);
        let other = scratch.repo.parent().unwrap().join("other-clone");
        git(
            scratch.repo.parent().unwrap(),
            &["clone", "-q", &bare.display().to_string(), &other.display().to_string()],
        );
        git(&other, &["checkout", "-q", "-b", "feat-rej"]);
        std::fs::write(other.join("b.txt"), "remote\n").unwrap();
        git(&other, &["add", "b.txt"]);
        git(&other, &["commit", "-q", "-m", "remote commit"]);
        git(&other, &["push", "-q", "origin", "feat-rej:feat-rej"]);

        let wt_rej = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_rej)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_move_worktree_to_host(wt_rej, window, cx));
        eventually(cx, "preflight rej finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        eventually(cx, "push rejected surfaces in dialog", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { busy: false, error: Some(_), .. }))
            })
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().unwrap().error.as_deref().unwrap();
            assert!(err.contains("Git push"), "{err}");
            assert!(app.core.read(cx).moves_in_flight.is_empty());
            assert!(app.core.read(cx).moved_worktrees.get(&feat_rej).is_none());
        });

        let feat_unlink = add_second_worktree(&scratch, "feat-unlink", &view, cx);
        std::fs::write(Path::new(&feat_unlink).join("u.txt"), "u\n").unwrap();
        git(Path::new(&feat_unlink), &["add", "u.txt"]);
        git(Path::new(&feat_unlink), &["commit", "-q", "-m", "unlink commit"]);
        let wt_unlink = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_unlink)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_move_worktree_to_host(wt_unlink, window, cx));
        eventually(cx, "preflight unlink finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders
                    .repos
                    .retain(|r| !(r.machine == host.machine && r.path == host_repo));
                core.bump_host_launch_epoch(&host.machine);
            });
            app.submit_move_to_host(window, cx);
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().and_then(|d| d.error.as_deref()).unwrap_or("");
            assert!(err.contains("not linked") || err.contains("changed"), "{err}");
            assert!(app.core.read(cx).host_folders.repos_linked_to(&repo.path).next().is_none());
        });

        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.add_repo(HostRepo {
                    machine: host.machine.clone(),
                    path: host_repo.clone(),
                    name: "app".to_owned(),
                    local_repo: Some(repo.path.clone()),
                    origin: None,
                    managed: true,
                });
            });
        });
        let feat_drop = add_second_worktree(&scratch, "feat-drop", &view, cx);
        std::fs::write(Path::new(&feat_drop).join("d.txt"), "drop\n").unwrap();
        git(Path::new(&feat_drop), &["add", "d.txt"]);
        git(Path::new(&feat_drop), &["commit", "-q", "-m", "drop commit"]);
        let wt_drop = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_drop)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_move_worktree_to_host(wt_drop, window, cx));
        eventually(cx, "preflight drop finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        host.client.remove_machine(&host.machine).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        eventually(cx, "host unreachable mid-move reported", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { busy: false, error: Some(_), .. }))
            })
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().unwrap().error.as_deref().unwrap();
            assert!(err.contains("disconnected") || err.contains("rebound"), "{err}");
            assert!(err.contains("left untouched"), "{err}");
            assert!(app.core.read(cx).moves_in_flight.is_empty());
        });
    }

    #[gpui_kit::test]
    fn move_to_host_e2e_exact_resume_claude_and_pi_opt_in_0600_and_consent_reset(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-exact") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let claude_log = install_stub_claude(&far_home);
        // Also install a stub `pi` binary alongside stub `claude` in `far_home/stub-bin`.
        let pi_log = far_home.join("pi-args.txt");
        let pi_tmp = far_home.join("pi-args.txt.tmp");
        let pi_stub = far_home.join("stub-bin/pi");
        std::fs::write(
            &pi_stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {tmp} && mv {tmp} {dst}\nsleep 30\n",
                tmp = tempest_core::agents::shell_quote(&pi_tmp.to_string_lossy()),
                dst = tempest_core::agents::shell_quote(&pi_log.to_string_lossy()),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pi_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_local_home = tempfile::tempdir().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let (_bare, host_repo, repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.home_override = Some(fake_local_home.path().to_path_buf());
                // Add a second dummy host candidate so we can test host-switch consent reset.
                core.machines.push(tempest_hc::Machine {
                    name: "other-box".into(),
                    id: "other-box-id".into(),
                    target: "other@example.invalid".into(),
                    state: "disconnected".into(),
                    ..Default::default()
                });
            });
        });

        // --- Part 1: Claude opt-in exact resume, host-switch consent reset, 0600 + cwd rewrite ---
        let feat_claude = add_second_worktree(&scratch, "feat-exact-claude", &view, cx);
        std::fs::write(Path::new(&feat_claude).join("c.txt"), "claude\n").unwrap();
        git(Path::new(&feat_claude), &["add", "c.txt"]);
        git(Path::new(&feat_claude), &["commit", "-q", "-m", "claude exact"]);

        let sid_c = "22222222-3333-4444-8555-666666666666";
        let claude_proj = fake_local_home
            .path()
            .join(".claude/projects")
            .join(claude_project_dir_name(&feat_claude));
        std::fs::create_dir_all(&claude_proj).unwrap();
        std::fs::write(
            claude_proj.join(format!("{sid_c}.jsonl")),
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{feat_claude}\",\"sessionId\":\"{sid_c}\",\"message\":{{\"role\":\"user\",\"content\":\"Secret word OCTOPUS\"}}}}\n"
            ),
        )
        .unwrap();

        let local_c_id = uuid::Uuid::new_v4().to_string();
        let wt_c = view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(local_c_id.clone());
            tab.session_id = Some(sid_c.to_owned());
            let wt = app.core.update(cx, |core, _| {
                core.trees.insert(
                    feat_claude.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_claude).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt.clone(), window, cx);
            wt
        });
        eventually(cx, "preflight claude exact finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, _window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(s.agent_offer.exact_resume.is_some());
            assert!(!s.copy_transcript, "transcript copy must default to off (opt-in)");
            let disclosed = s.remote_transcript_dest().unwrap();
            assert!(disclosed.ends_with(&format!("/{sid_c}.jsonl")), "{disclosed}");
            // Opt in, then switch host -> consent MUST reset to false!
            s.copy_transcript = true;
            app.select_move_host("other-box".into(), cx);
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(!s.copy_transcript, "switching target host must reset transcript consent");
            app.select_move_host(host.machine.clone(), cx);
        });
        eventually(cx, "preflight claude back on box finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState { dialog: Dialog::MoveToHost(s), .. })
                    if !s.preflight_loading && s.selected_machine.as_deref() == Some(host.machine.as_str())
                )
            })
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(!s.copy_transcript);
            s.copy_transcript = true;
            app.submit_move_to_host(window, cx);
        });
        let expected_host_wt_c = format!(
            "ssh://{}{}/tempest/worktrees/repos-app/wt-feat-exact-claude",
            host.machine,
            far_home.display()
        );
        eventually(cx, "claude exact resume moved and launched", |cx| {
            view.read_with(cx, |app, cx| {
                if let Some(DialogState { error: Some(err), .. }) = &app.dialog {
                    panic!("dialog error during claude exact move: {err}");
                }
                app.selected.as_deref() == Some(expected_host_wt_c.as_str())
                    && claude_log.exists()
                    && app.core.read(cx).pending_move_handovers.values().any(|h| h.started)
            })
        });
        let host_dir_c = far_home
            .join("tempest/worktrees/repos-app/wt-feat-exact-claude")
            .canonicalize()
            .unwrap();
        let copied_claude = far_home
            .join(".claude/projects")
            .join(claude_project_dir_name(&host_dir_c.to_string_lossy()))
            .join(format!("{sid_c}.jsonl"));
        assert!(copied_claude.is_file(), "expected {}", copied_claude.display());
        assert_eq!(std::fs::metadata(&copied_claude).unwrap().permissions().mode() & 0o777, 0o600);
        let content_c = std::fs::read_to_string(&copied_claude).unwrap();
        assert!(content_c.contains(&format!("\"cwd\":\"{}\"", host_dir_c.display())));
        let args_c = std::fs::read_to_string(&claude_log).unwrap();
        assert!(args_c.contains("--resume"), "{args_c}");
        assert!(args_c.contains(sid_c), "{args_c}");
        assert!(!args_c.contains("moved from the user's Mac"), "{args_c}");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(
                core.moved_worktrees.get(&feat_claude).and_then(|r| r.agent_carry.as_deref()),
                Some("exact_resume")
            );
            // Local agent is NOT stopped on raw shell launch alone!
            assert!(core.locate_terminal_in_any(&feat_claude, &local_c_id).is_some());
        });

        // Clear the pending reservation from Part 1 so we can cleanly test Part 2–4.
        let term_c = view.read_with(cx, |app, cx| {
            app.core.read(cx).pending_move_handovers.keys().next().cloned().unwrap()
        });
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.confirm_hosted_agent_ready(&expected_host_wt_c, &term_c, cx);
            });
        });

        // --- Part 2: Pi opt-in exact resume (`0600`, header cwd rewritten, `--session <dest>`) ---
        let feat_pi = add_second_worktree(&scratch, "feat-exact-pi", &view, cx);
        std::fs::write(Path::new(&feat_pi).join("p.txt"), "pi\n").unwrap();
        git(Path::new(&feat_pi), &["add", "p.txt"]);
        git(Path::new(&feat_pi), &["commit", "-q", "-m", "pi exact"]);

        let pi_sessions_dir = fake_local_home
            .path()
            .join(".pi/agent/sessions")
            .join(move_to_host::pi_project_dir_name(&feat_pi));
        std::fs::create_dir_all(&pi_sessions_dir).unwrap();
        let pi_local_file = pi_sessions_dir.join("2026-12-06T12-00-00-000Z_pi-sid.jsonl");
        std::fs::write(
            &pi_local_file,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-sid\",\"cwd\":\"{feat_pi}\"}}\n\
                 {{\"type\":\"message\",\"id\":\"m1\",\"message\":{{\"role\":\"user\",\"content\":\"Carry on in Pi\"}}}}\n"
            ),
        )
        .unwrap();

        view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Pi, "Pi");
            tab.terminal_id = Some(uuid::Uuid::new_v4().to_string());
            tab.session_id = Some(pi_local_file.to_string_lossy().into_owned());
            let wt = app.core.update(cx, |core, _| {
                core.trees.insert(
                    feat_pi.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_pi).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt, window, cx);
        });
        eventually(cx, "preflight pi exact finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(s.agent_offer.exact_resume.is_some());
            assert!(!s.copy_transcript);
            s.copy_transcript = true;
            app.submit_move_to_host(window, cx);
        });
        let expected_host_wt_pi = format!(
            "ssh://{}{}/tempest/worktrees/repos-app/wt-feat-exact-pi",
            host.machine,
            far_home.display()
        );
        eventually(cx, "pi exact resume moved and launched", |cx| {
            view.read_with(cx, |app, _| {
                if let Some(DialogState { error: Some(err), .. }) = &app.dialog {
                    panic!("dialog error during pi exact move: {err}");
                }
                app.selected.as_deref() == Some(expected_host_wt_pi.as_str()) && pi_log.exists()
            })
        });
        let host_dir_pi =
            far_home.join("tempest/worktrees/repos-app/wt-feat-exact-pi").canonicalize().unwrap();
        let copied_pi = far_home
            .join(".pi/agent/sessions")
            .join(move_to_host::pi_project_dir_name(&host_dir_pi.to_string_lossy()))
            .join("2026-12-06T12-00-00-000Z_pi-sid.jsonl");
        assert!(copied_pi.is_file(), "expected {}", copied_pi.display());
        assert_eq!(std::fs::metadata(&copied_pi).unwrap().permissions().mode() & 0o777, 0o600);
        let content_pi = std::fs::read_to_string(&copied_pi).unwrap();
        assert!(
            content_pi
                .lines()
                .next()
                .unwrap()
                .contains(&format!("\"cwd\":\"{}\"", host_dir_pi.display()))
        );
        let args_pi = std::fs::read_to_string(&pi_log).unwrap();
        let pi_argv: Vec<&str> = args_pi.lines().collect();
        let sess_idx = pi_argv.iter().position(|&a| a == "--session").expect(&args_pi);
        let passed_pi_path = Path::new(pi_argv[sess_idx + 1]).canonicalize().unwrap();
        assert_eq!(passed_pi_path, copied_pi.canonicalize().unwrap(), "{args_pi}");

        // --- Part 3: Changing active local agent session before submit refuses stale opt-in ---
        view.update_in(cx, |app, window, cx| {
            app.open_move_worktree_to_host(wt_c.clone(), window, cx);
        });
        eventually(cx, "preflight claude drift check finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            s.copy_transcript = true;
            // Mutate the local tab's session_id before submitting!
            app.core.update(cx, |core, _| {
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some(local_c_id.clone());
                tab.session_id = Some("99999999-9999-4999-8999-999999999999".into());
                core.trees.insert(
                    feat_claude.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
            });
            app.submit_move_to_host(window, cx);
            let Some(DialogState { error, dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(!s.copy_transcript, "consent must reset when local session drifted");
            assert!(
                error.as_deref().is_some_and(|e| e.contains("changed")),
                "expected drift error, got {error:?}"
            );
        });

        // --- Part 4: Codex NEVER offers exact resume ---
        let feat_codex = add_second_worktree(&scratch, "feat-codex-no-exact", &view, cx);
        std::fs::write(Path::new(&feat_codex).join("x.txt"), "x\n").unwrap();
        git(Path::new(&feat_codex), &["add", "x.txt"]);
        git(Path::new(&feat_codex), &["commit", "-q", "-m", "codex commit"]);
        view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Codex, "Codex");
            tab.terminal_id = Some(uuid::Uuid::new_v4().to_string());
            tab.session_id = Some("codex-sid-1".into());
            let wt = app.core.update(cx, |core, _| {
                core.trees.insert(
                    feat_codex.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_codex).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt, window, cx);
        });
        eventually(cx, "preflight codex finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(s.agent_offer.exact_resume.is_none());
            assert!(s.agent_offer.handoff_reason.contains("not offered for Codex"));
        });

        // --- Part 5: Host destination drift between preflight and upload refuses copy ---
        let feat_dest = add_second_worktree(&scratch, "feat-dest-drift", &view, cx);
        std::fs::write(Path::new(&feat_dest).join("d.txt"), "d\n").unwrap();
        git(Path::new(&feat_dest), &["add", "d.txt"]);
        git(Path::new(&feat_dest), &["commit", "-q", "-m", "dest drift commit"]);
        let sid_d = "33333333-4444-4555-8666-777777777777";
        let claude_proj_d = fake_local_home
            .path()
            .join(".claude/projects")
            .join(claude_project_dir_name(&feat_dest));
        std::fs::create_dir_all(&claude_proj_d).unwrap();
        let tx_d = claude_proj_d.join(format!("{sid_d}.jsonl"));
        std::fs::write(
            &tx_d,
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{feat_dest}\",\"sessionId\":\"{sid_d}\",\"message\":{{\"role\":\"user\",\"content\":\"Dest drift test\"}}}}\n"
            ),
        )
        .unwrap();
        let wt_d = view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(uuid::Uuid::new_v4().to_string());
            tab.session_id = Some(sid_d.to_owned());
            let wt = app.core.update(cx, |core, _| {
                core.trees.insert(
                    feat_dest.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_dest).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt.clone(), window, cx);
            wt
        });
        eventually(cx, "preflight dest drift finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        // Between preflight and submit, check out `feat-dest-drift` at a DIFFERENT path on host!
        let alt_host_wt = far_home.join("alt-checkout-drift");
        git(
            Path::new(&host_repo),
            &["worktree", "add", "-q", "-b", "feat-dest-drift", &alt_host_wt.display().to_string()],
        );
        let alt_host_wt_canon = alt_host_wt.canonicalize().unwrap();
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            s.copy_transcript = true;
            app.submit_move_to_host(window, cx);
        });
        eventually(cx, "dest drift error surfaced and consent cleared", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState { busy: false, error: Some(e), dialog: Dialog::MoveToHost(s), .. })
                    if !s.preflight_loading && e.contains("destination changed")
                )
            })
        });
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(!s.copy_transcript, "destination drift must clear transcript consent");
        });
        let alt_tx = far_home
            .join(".claude/projects")
            .join(claude_project_dir_name(&alt_host_wt_canon.to_string_lossy()))
            .join(format!("{sid_d}.jsonl"));
        assert!(
            !alt_tx.exists(),
            "must never upload to undisclosed destination {}",
            alt_tx.display()
        );

        // --- Part 6: Local transcript content drift after preflight refuses upload ---
        // Preflight has now refreshed to `alt_host_wt_canon`. Modify local transcript before submit!
        std::fs::write(
            &tx_d,
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{feat_dest}\",\"sessionId\":\"{sid_d}\",\"message\":{{\"role\":\"user\",\"content\":\"NEW UNREVIEWED SECRET\"}}}}\n"
            ),
        )
        .unwrap();
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            s.copy_transcript = true;
            app.submit_move_to_host(window, cx);
        });
        eventually(cx, "content drift error surfaced and consent cleared", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState { busy: false, error: Some(e), dialog: Dialog::MoveToHost(s), .. })
                    if !s.preflight_loading && e.contains("changed on disk")
                )
            })
        });
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            assert!(!s.copy_transcript, "content drift must clear transcript consent");
        });
        assert!(!alt_tx.exists(), "must never upload modified unreviewed transcript bytes");
        let _ = wt_d;

        // --- Part 7: Missing exact session before host launch fails closed & keeps local agent ---
        let missing_sid = "44444444-5555-4666-8777-888888888888";
        let host_term_missing = uuid::Uuid::new_v4().to_string();
        let local_keep_id = uuid::Uuid::new_v4().to_string();
        let binding_live = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let m = core.machines.iter().find(|m| m.name == host.machine).unwrap();
            HostTargetBinding {
                machine: m.name.clone(),
                machine_id: m.id.clone(),
                target: m.target.clone(),
                host_repo: host_repo.clone(),
                launch_epoch: core.host_launch_epoch.get(&host.machine).copied().unwrap_or(0),
            }
        });
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, _| {
                let mut local_tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                local_tab.terminal_id = Some(local_keep_id.clone());
                core.trees.insert(
                    feat_dest.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                        local_tab,
                    ))),
                );
                let mut host_tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                host_tab.terminal_id = Some(host_term_missing.clone());
                host_tab.resume = true;
                host_tab.session_id = Some(missing_sid.to_owned());
                core.trees.insert(
                    expected_host_wt_c.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                        host_tab,
                    ))),
                );
                core.pending_move_handovers.insert(
                    host_term_missing.clone(),
                    PendingMoveHandover {
                        move_id: "move-missing-exact".into(),
                        local_worktree: feat_dest.clone(),
                        local_repo: repo.path.clone(),
                        host_worktree: expected_host_wt_c.clone(),
                        host_checkout_path: host_dir_c.to_string_lossy().into_owned(),
                        expected_common_dir_id: None,
                        binding: binding_live,
                        branch: "feat-dest-drift".into(),
                        expected_commit: "0000000000000000000000000000000000000000".into(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: Some(local_keep_id.clone()),
                        local_agent_session: None,
                        local_agent_turn: None,
                        agent_carry_description: "resumed exact Claude session".into(),
                        warnings: Vec::new(),
                        expect_hooks: false,
                        started: false,
                        require_exact_session: true,
                        expected_session_sha256: Some(
                            "0000000000000000000000000000000000000000000000000000000000000000"
                                .into(),
                        ),
                        fallback_handoff_prompt: None,
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: false,
                        exact_session_id: None,
                        initial_handoff_prompt: None,
                        retire_on_failure: false,
                    },
                );
            });
            app.select_worktree(&expected_host_wt_c, window, cx);
        });
        eventually(cx, "missing exact session fails closed and keeps local agent", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.pending_move_handovers.contains_key(&host_term_missing)
                    && core.notice.as_deref().is_some_and(|n| {
                        n.contains("refused to start a fresh session") && n.contains("left running")
                    })
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(
                app.core.read(cx).locate_terminal_in_any(&feat_dest, &local_keep_id).is_some(),
                "local agent must stay alive when uploaded exact session disappeared before launch"
            );
        });

        // --- Part 8: Tampered transcript SHA-256 fails closed, retires resume tab across
        //     reconnect, and validates fallback ID, host checkout branch/HEAD, failure retry,
        //     and readiness-gated `agent_carry = handoff` ---
        let host_c_head = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(&host_dir_c)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let host_repo_common_id = {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(Path::new(&host_repo).join(".git")).unwrap();
            format!("{}:{}", meta.dev(), meta.ino())
        };
        let host_term_tampered = uuid::Uuid::new_v4().to_string();
        let binding_live_2 = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let m = core.machines.iter().find(|m| m.name == host.machine).unwrap();
            HostTargetBinding {
                machine: m.name.clone(),
                machine_id: m.id.clone(),
                target: m.target.clone(),
                host_repo: host_repo.clone(),
                launch_epoch: core.host_launch_epoch.get(&host.machine).copied().unwrap_or(0),
            }
        });
        let _ = std::fs::remove_file(&claude_log);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.notice.clear();
                let mut host_tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                host_tab.terminal_id = Some(host_term_tampered.clone());
                host_tab.resume = true;
                // `sid_c` exists on host (uploaded in Part 1), but pass a mismatched SHA-256!
                host_tab.session_id = Some(sid_c.to_owned());
                core.trees.insert(
                    expected_host_wt_c.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                        host_tab,
                    ))),
                );
                core.pending_move_handovers.insert(
                    host_term_tampered.clone(),
                    PendingMoveHandover {
                        move_id: "move-tampered-exact".into(),
                        local_worktree: feat_dest.clone(),
                        local_repo: repo.path.clone(),
                        host_worktree: expected_host_wt_c.clone(),
                        host_checkout_path: host_dir_c.to_string_lossy().into_owned(),
                        expected_common_dir_id: Some(host_repo_common_id),
                        binding: binding_live_2,
                        branch: "feat-exact-claude".into(),
                        expected_commit: host_c_head.clone(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: Some(local_keep_id.clone()),
                        local_agent_session: None,
                        local_agent_turn: None,
                        agent_carry_description: "resumed exact Claude session".into(),
                        warnings: Vec::new(),
                        expect_hooks: true,
                        started: false,
                        require_exact_session: true,
                        expected_session_sha256: Some(
                            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                                .into(),
                        ),
                        fallback_handoff_prompt: Some(
                            "Explicit fallback hand-off prompt for feat-dest-drift".into(),
                        ),
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: false,
                        exact_session_id: None,
                        initial_handoff_prompt: None,
                        retire_on_failure: false,
                    },
                );
                core.moved_worktrees.set(MovedWorktreeRecord {
                    local_path: feat_dest.clone(),
                    machine: host.machine.clone(),
                    host_path: host_dir_c.to_string_lossy().into_owned(),
                    branch: "feat-exact-claude".into(),
                    commit: host_c_head.clone(),
                    remote: "origin".into(),
                    moved_at: "2026-12-06T00:00:00Z".into(),
                    agent_carry: Some("exact_resume".into()),
                });
            });
            app.select_worktree(&expected_host_wt_c, window, cx);
        });
        eventually(cx, "tampered exact session sha256 fails closed and keeps local agent", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.pending_move_handovers.contains_key(&host_term_tampered)
                    && core.notice.as_deref().is_some_and(|n| {
                        n.contains("refused to start a fresh session")
                            && n.contains("left running")
                            && n.contains("Continue with Hand-off Prompt")
                    })
            })
        });
        // P1 verification: failed exact-resume tab MUST be retired from `core.trees`, so
        // reconnecting / clearing tab errors can NEVER relaunch the rejected transcript!
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                assert!(
                    core.locate_terminal_in_any(&expected_host_wt_c, &host_term_tampered).is_none(),
                    "failed exact-resume tab must be retired from the host worktree tree"
                );
                assert!(
                    core.locate_terminal_in_any(&feat_dest, &local_keep_id).is_some(),
                    "local agent must stay alive when host session file SHA-256 does not match uploaded bytes"
                );
                assert_eq!(
                    core.moved_worktrees.get(&feat_dest).and_then(|r| r.agent_carry.as_deref()),
                    None,
                    "failed exact resume must clear exact_resume tag so it is never reported as exact resume"
                );
                let fb_host = core.failed_exact_resume_fallback_for(&expected_host_wt_c).unwrap();
                let fb_local = core.failed_exact_resume_fallback_for(&feat_dest).unwrap();
                assert_eq!(fb_host.1, "move-tampered-exact");
                assert_eq!(fb_local.1, "move-tampered-exact");
                // Simulate reconnect with the host worktree selected.
                core.tab_errors.clear();
                cx.notify();
            });
            app.select_worktree(&expected_host_wt_c, window, cx);
        });
        std::thread::sleep(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(
            !claude_log.exists(),
            "reconnecting after digest rejection must NEVER launch the rejected resume tab"
        );

        // P2 verification: stale `failed_move_id` click (e.g. from another window) MUST be refused!
        view.update_in(cx, |app, window, cx| {
            app.continue_failed_exact_resume_with_handoff(
                &feat_dest,
                "stale-move-id-from-other-window",
                window,
                cx,
            );
        });
        view.read_with(cx, |app, cx| {
            assert!(
                app.notice.as_deref().is_some_and(|n| n.contains("no longer current")),
                "{:?}",
                app.notice
            );
            assert!(
                app.core.read(cx).failed_exact_resume_fallback_for(&feat_dest).is_some(),
                "stale click must leave the newer fallback intact"
            );
        });
        assert!(!claude_log.exists());

        // P2 verification: switching the host checkout to a different branch before clicking
        // fallback MUST refuse dispatch off-thread and keep local agent & fallback intact!
        git(&host_dir_c, &["checkout", "-q", "-b", "switched-branch"]);
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.notice.clear());
            app.continue_failed_exact_resume_with_handoff(
                &feat_dest,
                "move-tampered-exact",
                window,
                cx,
            );
        });
        eventually(cx, "fallback refused on switched host branch", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .notice
                    .as_deref()
                    .is_some_and(|n| n.contains("does not match expected branch"))
            })
        });
        assert!(
            !claude_log.exists(),
            "fallback must never dispatch prompt to a checkout whose branch changed"
        );
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).failed_exact_resume_fallback_for(&feat_dest).is_some());
            assert!(!app.core.read(cx).moves_in_flight.contains_key(&feat_dest));
        });

        // Switch host checkout back to the exact expected branch & commit.
        git(&host_dir_c, &["checkout", "-q", "feat-exact-claude"]);
        git(&host_dir_c, &["branch", "-D", "switched-branch"]);

        // Click fallback -> launches fresh Claude with hand-off prompt, does NOT set `agent_carry`
        // until readiness, and if it fails, reinstates retry button and leaves `agent_carry = None`!
        view.update_in(cx, |app, window, cx| {
            app.continue_failed_exact_resume_with_handoff(
                &feat_dest,
                "move-tampered-exact",
                window,
                cx,
            );
        });
        eventually(
            cx,
            "explicit hand-off fallback launched fresh claude with handoff prompt",
            |_cx| claude_log.exists(),
        );
        let fb_args = std::fs::read_to_string(&claude_log).unwrap();
        assert!(
            !fb_args.contains("--resume"),
            "explicit hand-off fallback must not pass --resume: {fb_args}"
        );
        assert!(
            fb_args.contains("Explicit fallback hand-off prompt for feat-dest-drift"),
            "explicit hand-off fallback must pass the hand-off prompt: {fb_args}"
        );
        let fb_term_id = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            // Must NOT mark `agent_carry = "handoff"` before host agent confirms readiness!
            assert_eq!(
                core.moved_worktrees.get(&feat_dest).and_then(|r| r.agent_carry.as_deref()),
                None,
                "agent_carry must remain None until fallback host agent confirms readiness"
            );
            assert!(
                core.locate_terminal_in_any(&feat_dest, &local_keep_id).is_some(),
                "local agent stays alive until fallback host agent confirms readiness"
            );
            core.pending_move_handovers
                .iter()
                .find(|(_, h)| h.local_worktree == feat_dest)
                .map(|(tid, _)| tid.clone())
                .expect("expected pending fallback handover")
        });
        // Simulate fallback launch failing -> retry button MUST be reinstated and `agent_carry` stays None!
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.fail_pending_move_handover(
                    &expected_host_wt_c,
                    &fb_term_id,
                    "simulated fallback exit".into(),
                    cx,
                );
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(
                core.moved_worktrees.get(&feat_dest).and_then(|r| r.agent_carry.as_deref()),
                None,
                "failed fallback must not record agent_carry = handoff"
            );
            assert!(
                core.failed_exact_resume_fallback_for(&feat_dest).is_some(),
                "failed fallback must reinstate retry button"
            );
        });

        // Retry fallback and confirm readiness -> NOW `agent_carry` becomes `Some("handoff")`!
        let _ = std::fs::remove_file(&claude_log);
        view.update_in(cx, |app, window, cx| {
            app.continue_failed_exact_resume_with_handoff(
                &feat_dest,
                "move-tampered-exact",
                window,
                cx,
            );
        });
        eventually(cx, "retried explicit hand-off fallback launched", |_cx| claude_log.exists());
        let fb_term_id_2 = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .pending_move_handovers
                .iter()
                .find(|(_, h)| h.local_worktree == feat_dest)
                .map(|(tid, _)| tid.clone())
                .expect("expected pending retried fallback handover")
        });
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.confirm_hosted_agent_ready(&expected_host_wt_c, &fb_term_id_2, cx);
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(
                core.moved_worktrees.get(&feat_dest).and_then(|r| r.agent_carry.as_deref()),
                Some("handoff"),
                "confirmed fallback must persist agent_carry = handoff"
            );
            assert!(core.failed_exact_resume_fallback_for(&feat_dest).is_none());
            // Because `local_keep_id` has no `hosted` entry (unverified local status), the
            // confirmed fallback remains pending strictly for manual local-stop confirmation.
            assert!(
                core.pending_move_handovers
                    .get(&fb_term_id_2)
                    .is_some_and(|h| h.awaiting_confirmation),
                "expected confirmed fallback to stay awaiting manual local-stop confirmation"
            );
        });
        // P2 verification: a later normal host exit AFTER readiness while manual local-stop
        // confirmation is pending MUST NOT retire the completed host tab, MUST NOT reinstate
        // the old fallback button, and MUST keep `agent_carry == Some("handoff")`!
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.on_pending_move_handover_exited(
                    &expected_host_wt_c,
                    &fb_term_id_2,
                    Some(0),
                    cx,
                );
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                !core.pending_move_handovers.contains_key(&fb_term_id_2),
                "normal exit after readiness must retire the pending manual-stop entry"
            );
            assert!(
                core.locate_terminal_in_any(&expected_host_wt_c, &fb_term_id_2).is_some(),
                "normal exit after readiness must NOT retire the completed host tab"
            );
            assert_eq!(
                core.moved_worktrees.get(&feat_dest).and_then(|r| r.agent_carry.as_deref()),
                Some("handoff"),
                "normal exit after readiness must keep agent_carry = handoff"
            );
            assert!(
                core.failed_exact_resume_fallback_for(&feat_dest).is_none(),
                "normal exit after readiness must NOT reinstate the old fallback button"
            );
        });
    }

    #[gpui_kit::test]
    fn a_move_into_a_moved_clone_goes_by_the_path_its_main_checkout_is_kept_by(
        cx: &mut TestAppContext,
    ) {
        let (_dir, view, cx) = app_on_repo(cx);
        let local_wt = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        let machine = serde_json::json!({
            "name": "devbox", "target": "devbox", "id": "m-1", "state": "connected",
        });
        // `/srv/app` was moved to `/data/app`, a link left in its place, and the branch that
        // is moved there is the one its main checkout has out.
        let asked = std::time::Instant::now();
        let listed = hosts::HostListing {
            asked,
            answered: asked,
            worktrees: vec![hosts::ListedHostWorktree {
                path: "/data/app".into(),
                branch: Some("feat".into()),
            }],
            unsure: Vec::new(),
            moved: Some(hosts::MovedMain {
                kept: "/srv/app".into(),
                path: "/data/app".into(),
                leads_elsewhere: false,
            }),
            linked: Vec::new(),
        };
        let outcome = MoveExecutionOutcome {
            move_id: "move-1".into(),
            binding: HostTargetBinding {
                machine: "devbox".into(),
                machine_id: "m-1".into(),
                target: "devbox".into(),
                host_repo: "/srv/app".into(),
                launch_epoch: 0,
            },
            push: LocalPushResult {
                branch: "feat".into(),
                commit: "deadbeef".into(),
                remote: "origin".into(),
                created_wip_commit: false,
            },
            setup: HostWorktreeSetup {
                host_worktree_path: "/data/app".into(),
                created_new: false,
                head_commit: "deadbeef".into(),
                host_common_dir_id: None,
                warnings: Vec::new(),
                listed,
            },
            copied_transcript_dest: None,
            agent_kind: Some(PaneTabKind::Claude),
            local_agent_terminal_id: None,
            local_agent_session: None,
            local_agent_turn: None,
            exact_session_id: Some("11111111-2222-4333-8444-555555555555".into()),
            expected_session_sha256: None,
            handoff_prompt: None,
            fallback_handoff_prompt: None,
            use_omlx: false,
        };
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, cx| {
                core.machines = vec![serde_json::from_value(machine).unwrap()];
                core.host_folders.add_repo(HostRepo {
                    machine: "devbox".into(),
                    path: "/srv/app".into(),
                    name: "app".into(),
                    local_repo: Some(local_wt.clone()),
                    origin: None,
                    managed: false,
                });
                let (folder, terminal) =
                    core.complete_move_execution(&local_wt, &local_wt, outcome, cx).unwrap();
                assert_eq!(folder, "ssh://devbox/srv/app");
                // The agent starts by git's path, which its transcript was copied for.
                let tab = core.trees[&folder].all_panes()[0].tabs.last().cloned().unwrap();
                assert_eq!(tab.terminal_id, terminal);
                assert_eq!(tab.shell_cwd.as_deref(), Some("/data/app"));
                assert_eq!(start_folder("ssh://devbox/data/app", "/data/app"), None);
                assert!(core.host_folders.find("ssh://devbox/srv/app").is_some());
                assert!(core.host_folders.find("ssh://devbox/data/app").is_none());
            });
            app.jump_to_moved_host_worktree(&local_wt, window, cx);
            assert_eq!(app.selected.as_deref(), Some("ssh://devbox/srv/app"));
        });
    }

    #[gpui_kit::test]
    fn failed_omlx_move_handover_retires_tab_and_opens_continue_without_omlx_dialog(
        cx: &mut TestAppContext,
    ) {
        let (_dir, view, cx) = app_on_repo(cx);
        let local_wt = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        let host_wt = "ssh://devbox/srv/wt/feat".to_owned();
        let host_term_id = "host-omlx-term-1".to_owned();

        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let mut tab = tempest_core::pane::default_omlx_tab(PaneTabKind::Claude);
                tab.terminal_id = Some(host_term_id.clone());
                core.trees.insert(
                    host_wt.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.moved_worktrees.set(MovedWorktreeRecord {
                    local_path: local_wt.clone(),
                    machine: "devbox".into(),
                    host_path: "/srv/wt/feat".into(),
                    branch: "feat".into(),
                    commit: "deadbeef".into(),
                    remote: "origin".into(),
                    moved_at: "2026-12-20T00:00:00Z".into(),
                    agent_carry: Some("handoff".into()),
                });
                core.moves_in_flight.insert(local_wt.clone(), "move-omlx-1".into());
                core.pending_move_handovers.insert(
                    host_term_id.clone(),
                    PendingMoveHandover {
                        move_id: "move-omlx-1".into(),
                        local_worktree: local_wt.clone(),
                        local_repo: local_wt.clone(),
                        host_worktree: host_wt.clone(),
                        host_checkout_path: "/srv/wt/feat".into(),
                        expected_common_dir_id: Some("1:2".into()),
                        binding: HostTargetBinding {
                            machine: "devbox".into(),
                            machine_id: "m-1".into(),
                            target: "devbox".into(),
                            host_repo: "/srv/app".into(),
                            launch_epoch: 1,
                        },
                        branch: "feat".into(),
                        expected_commit: "deadbeef".into(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: Some("local-term-1".into()),
                        local_agent_session: None,
                        local_agent_turn: None,
                        agent_carry_description: "started Claude (oMLX)".into(),
                        warnings: Vec::new(),
                        expect_hooks: true,
                        started: false,
                        require_exact_session: false,
                        expected_session_sha256: None,
                        fallback_handoff_prompt: None,
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: true,
                        exact_session_id: None,
                        initial_handoff_prompt: Some("continue here".into()),
                        retire_on_failure: false,
                    },
                );
                core.latest_move_handover
                    .insert(local_wt.clone(), ("move-omlx-1".into(), Some(host_term_id.clone())));
                core.fail_pending_move_handover(
                    &host_wt,
                    &host_term_id,
                    "omlx-cli exited 1".into(),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.locate_terminal_in_any(&host_wt, &host_term_id).is_none(),
                "failed host oMLX tab must be retired from the saved pane tree"
            );
            assert_eq!(
                core.moved_worktrees.get(&local_wt).and_then(|r| r.agent_carry.as_deref()),
                None,
                "failed oMLX launch must clear agent_carry"
            );
            assert!(
                !core.moves_in_flight.contains_key(&local_wt),
                "failed oMLX launch must release moves_in_flight"
            );
            match &app.dialog {
                Some(super::super::dialogs::DialogState {
                    dialog: Dialog::ConfirmContinueWithoutOmlx(fb),
                    ..
                }) => {
                    assert_eq!(fb.failed_move_id, "move-omlx-1");
                    assert_eq!(fb.expected_common_dir_id, "1:2");
                    assert_eq!(fb.binding.machine, "devbox");
                    assert_eq!(fb.agent_name, "Claude");
                    assert_eq!(fb.initial_handoff_prompt.as_deref(), Some("continue here"));
                    assert!(fb.reason.contains("omlx-cli exited 1"));
                }
                _ => panic!("expected ConfirmContinueWithoutOmlx dialog"),
            }
        });

        // If a newer move superseded `move-omlx-1`, confirming the stale dialog is refused.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.latest_move_handover.insert(local_wt.clone(), ("move-newer-2".into(), None));
            });
            app.confirm_continue_without_omlx(window, cx);
        });
        view.read_with(cx, |app, _| {
            let err = app
                .dialog
                .as_ref()
                .and_then(|d| d.error.as_deref())
                .expect("stale confirmation dialog must report an error");
            assert!(err.contains("no longer current"), "{err}");
        });

        // A failed ordinary-provider retry (`retire_on_failure: true`) also retires its tab
        // so a promptless tab cannot linger in the saved pane tree.
        let retry_term_id = "host-retry-term-2".to_owned();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some(retry_term_id.clone());
                core.trees.insert(
                    host_wt.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.first_prompts
                    .insert((host_wt.clone(), retry_term_id.clone()), "continue here".into());
                core.pending_move_handovers.insert(
                    retry_term_id.clone(),
                    PendingMoveHandover {
                        move_id: "move-retry-2".into(),
                        local_worktree: local_wt.clone(),
                        local_repo: local_wt.clone(),
                        host_worktree: host_wt.clone(),
                        host_checkout_path: "/srv/wt/feat".into(),
                        expected_common_dir_id: Some("1:2".into()),
                        binding: HostTargetBinding {
                            machine: "devbox".into(),
                            machine_id: "m-1".into(),
                            target: "devbox".into(),
                            host_repo: "/srv/app".into(),
                            launch_epoch: 1,
                        },
                        branch: "feat".into(),
                        expected_commit: "deadbeef".into(),
                        agent_kind: PaneTabKind::Claude,
                        agent_name: "Claude",
                        local_agent_terminal_id: Some("local-term-1".into()),
                        local_agent_session: None,
                        local_agent_turn: None,
                        agent_carry_description: "started fresh Claude without oMLX".into(),
                        warnings: Vec::new(),
                        expect_hooks: true,
                        started: false,
                        require_exact_session: false,
                        expected_session_sha256: None,
                        fallback_handoff_prompt: None,
                        fallback_on_failure: None,
                        awaiting_confirmation: false,
                        use_omlx: false,
                        exact_session_id: None,
                        initial_handoff_prompt: Some("continue here".into()),
                        retire_on_failure: true,
                    },
                );
                core.fail_pending_move_handover(
                    &host_wt,
                    &retry_term_id,
                    "claude exited 127".into(),
                    cx,
                );
            });
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.locate_terminal_in_any(&host_wt, &retry_term_id).is_none(),
                "failed ordinary-provider retry tab must be retired from saved pane tree"
            );
            assert!(!core.first_prompts.contains_key(&(host_wt.clone(), retry_term_id)));
        });
    }

    #[gpui_kit::test]
    fn move_to_host_candidates_exclude_a_host_whose_name_belongs_to_another_machine(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo;
        use tempest_core::hosts::HostRepo;
        use tempest_hc::Machine;

        let (_scratch, view, cx) = app_on_repo(cx);
        let repo_path = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].path.clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.add_repo(HostRepo {
                    machine: "box".into(),
                    path: "/srv/client-alpha".into(),
                    name: "client-alpha".into(),
                    local_repo: Some(repo_path.clone()),
                    origin: None,
                    managed: false,
                });
                assert!(core.host_folders.bind_machine("box", "host-a", "core-a"));
                core.machines.push(Machine {
                    name: "box".into(),
                    target: "host-b".into(),
                    id: "core-b".into(),
                    state: "connected".into(),
                    ..Default::default()
                });
                let candidates = build_move_host_candidates(&repo_path, core);
                assert!(
                    !candidates.iter().any(|c| c.machine == "box"),
                    "reassigned host must not be offered with the old machine's linked repo"
                );
            });
        });
    }

    /// Move Worktree to Host making a worktree where another repository had one
    /// forgets the old repository's ticket (in memory and `issue-links.json`)
    /// and pull request state/watch, persists the updated `hosts.json`, and
    /// leaves other paths in the listing (such as a locked worktree whose
    /// folder is gone, or a path a second concurrent move is completing) under
    /// their current owner without forgetting their state.
    #[gpui_kit::test]
    fn move_to_host_forgets_replaced_worktree_issue_and_pr_only_for_moved_path(
        cx: &mut TestAppContext,
    ) {
        use std::time::Instant;

        use super::super::worktree_links::IssueLinksOnDisk;

        let (_dir, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let local_wt = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        let paths = core.read_with(cx, |core, _| core.paths.clone());
        eventually(cx, "pr_watch loaded", |cx| core.read_with(cx, |core, _| core.pr_work.loaded));

        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let listing = |secs, entries: &[(&str, Option<&str>)]| hosts::HostListing {
            asked: at(secs),
            answered: at(secs + 1),
            worktrees: entries
                .iter()
                .map(|(p, b)| hosts::ListedHostWorktree {
                    path: (*p).to_owned(),
                    branch: b.map(str::to_owned),
                })
                .collect(),
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
        };
        let issue_json = |number: u64| {
            serde_json::json!({
                "source": "linear",
                "number": number,
                "title": format!("Issue {number}"),
                "url": format!("https://linear.app/tempest-rs/issue/TEM-{number}"),
                "identifier": format!("TEM-{number}"),
            })
        };
        let disk_issue_id = |wt: &str| -> Option<String> {
            let text = std::fs::read_to_string(paths.issue_links_file()).ok()?;
            let map: serde_json::Value = serde_json::from_str(&text).ok()?;
            map.get(wt)?.get("identifier")?.as_str().map(str::to_owned)
        };
        let machine: tempest_hc::Machine = serde_json::from_value(serde_json::json!({
            "name": "devbox", "target": "devbox", "id": "m-1", "state": "connected",
        }))
        .unwrap();

        let task = "ssh://devbox/w/task";
        let locked = "ssh://devbox/w/locked";
        let second = "ssh://devbox/w/second";
        let pull_task = "https://github.com/o/a/pull/21";
        let pull_locked = "https://github.com/o/a/pull/22";
        let pull_second = "https://github.com/o/a/pull/23";

        let initial_links = serde_json::json!({
            task: issue_json(17),
            locked: issue_json(18),
            second: issue_json(19),
            &local_wt: issue_json(99),
        });
        std::fs::write(paths.issue_links_file(), initial_links.to_string()).unwrap();

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.machines = vec![machine.clone()];
                core.host_folders = Default::default();
                core.host_folders.bind_machine("devbox", "devbox", "m-1");
                core.host_folders.add_repo(HostRepo {
                    machine: "devbox".into(),
                    path: "/a".into(),
                    name: "a".into(),
                    local_repo: None,
                    origin: None,
                    managed: false,
                });
                core.host_folders.add_repo(HostRepo {
                    machine: "devbox".into(),
                    path: "/b".into(),
                    name: "b".into(),
                    local_repo: Some(local_wt.clone()),
                    origin: None,
                    managed: false,
                });
                core.host_folders.add_listed(
                    "devbox",
                    "/a",
                    &listing(
                        0,
                        &[
                            ("/a", Some("main")),
                            ("/w/task", Some("a-task")),
                            ("/w/locked", Some("a-locked")),
                            ("/w/second", Some("a-second")),
                        ],
                    ),
                );
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
                for (wt, branch, pull) in [
                    (task, "a-task", pull_task),
                    (locked, "a-locked", pull_locked),
                    (second, "a-second", pull_second),
                ] {
                    core.discovered_branch_heads.insert(wt.into(), Some(branch.into()));
                    let watch = core.pr_watch.entry(pull);
                    watch.auto_archive = true;
                    watch.worktree_path = Some(wt.into());
                }
            });
            app.select_worktree(task, window, cx);
            app.select_worktree(locked, window, cx);
            app.select_worktree(second, window, cx);
        });
        eventually(cx, "old PR states saved in session", |cx| {
            core.update(cx, |core, cx| {
                for (wt, pull) in [(task, pull_task), (locked, pull_locked), (second, pull_second)]
                {
                    let open = serde_json::json!({ "prURL": pull });
                    core.remember_pr(wt, serde_json::from_value(open).unwrap(), cx);
                }
                core.session.as_ref().is_some_and(|s| {
                    s.pr_state(task).is_some()
                        && s.pr_state(locked).is_some()
                        && s.pr_state(second).is_some()
                })
            })
        });

        let make_outcome =
            |move_id: &str, host_repo: &str, host_wt: &str, listed: hosts::HostListing| {
                MoveExecutionOutcome {
                    move_id: move_id.into(),
                    binding: HostTargetBinding {
                        machine: "devbox".into(),
                        machine_id: "m-1".into(),
                        target: "devbox".into(),
                        host_repo: host_repo.into(),
                        launch_epoch: 0,
                    },
                    push: LocalPushResult {
                        branch: "feat".into(),
                        commit: "deadbeef".into(),
                        remote: "origin".into(),
                        created_wip_commit: false,
                    },
                    setup: HostWorktreeSetup {
                        host_worktree_path: host_wt.into(),
                        created_new: true,
                        head_commit: "deadbeef".into(),
                        host_common_dir_id: None,
                        warnings: Vec::new(),
                        listed,
                    },
                    copied_transcript_dest: None,
                    agent_kind: None,
                    local_agent_terminal_id: None,
                    local_agent_session: None,
                    local_agent_turn: None,
                    exact_session_id: None,
                    expected_session_sha256: None,
                    handoff_prompt: None,
                    fallback_handoff_prompt: None,
                    use_omlx: false,
                }
            };

        // 1. Move `/b` into `/w/task` (previously owned by `/a`), with `/w/locked`
        //    and a concurrent move's `/w/second` also present in `/b`'s listing.
        let listed_b = listing(
            2,
            &[
                ("/b", Some("main")),
                ("/w/task", Some("feat")),
                ("/w/locked", Some("b-locked")),
                ("/w/second", Some("b-second")),
            ],
        );
        let outcome = make_outcome("move-1", "/b", "/w/task", listed_b.clone());
        core.update(cx, |core, cx| {
            let (folder, _) =
                core.complete_move_execution(&local_wt, &local_wt, outcome, cx).unwrap();
            assert_eq!(folder, task);
        });
        eventually(cx, "old ticket forgotten on disk and hosts.json saved", |_| {
            let saved_hosts = hosts::HostFolders::load(&paths);
            disk_issue_id(task).is_none()
                && saved_hosts.find(task).and_then(|f| f.repo.as_deref()) == Some("/b")
        });
        core.read_with(cx, |core, _| {
            assert_eq!(core.host_folders.find(task).and_then(|f| f.repo.as_deref()), Some("/b"));
            assert!(!core.issue_links.contains_key(task));
            assert!(!core.discovered_branch_heads.contains_key(task));
            assert!(core.worktree_pr_state(task).is_none());
            assert!(core.session.as_ref().and_then(|s| s.pr_state(task)).is_none());
            let task_watch = core.pr_watch.get(pull_task);
            assert!(!task_watch.auto_archive);
            assert_eq!(task_watch.worktree_path, None);

            // `/w/locked` and `/w/second` remain under `/a` with their issues
            // and PR state intact; the local worktree's issue stays too.
            assert_eq!(core.host_folders.find(locked).and_then(|f| f.repo.as_deref()), Some("/a"));
            assert_eq!(core.host_folders.find(second).and_then(|f| f.repo.as_deref()), Some("/a"));
            assert_eq!(
                core.issue_links.get(locked).and_then(|l| l.identifier.as_deref()),
                Some("TEM-18")
            );
            assert_eq!(
                core.issue_links.get(second).and_then(|l| l.identifier.as_deref()),
                Some("TEM-19")
            );
            assert_eq!(
                core.issue_links.get(&local_wt).and_then(|l| l.identifier.as_deref()),
                Some("TEM-99")
            );
            assert!(core.discovered_branch_heads.contains_key(locked));
            assert!(core.worktree_pr_state(locked).is_some());
            assert!(core.session.as_ref().and_then(|s| s.pr_state(locked)).is_some());
            let locked_watch = core.pr_watch.get(pull_locked);
            assert!(locked_watch.auto_archive);
            assert_eq!(locked_watch.worktree_path.as_deref(), Some(locked));
        });
        assert_eq!(disk_issue_id(locked).as_deref(), Some("TEM-18"));
        assert_eq!(disk_issue_id(second).as_deref(), Some("TEM-19"));
        assert_eq!(disk_issue_id(&local_wt).as_deref(), Some("TEM-99"));

        // 1b. The concurrent second move into `/w/second` now completes: because
        //     move-1 did not steal `/w/second`, move-2 sees `/a` still owns it,
        //     hands it over to `/b`, and forgets `/a`'s ticket and PR watch.
        let outcome_second = make_outcome("move-1b", "/b", "/w/second", listed_b);
        core.update(cx, |core, cx| {
            let (folder, _) =
                core.complete_move_execution(&local_wt, &local_wt, outcome_second, cx).unwrap();
            assert_eq!(folder, second);
        });
        eventually(cx, "second concurrent move forgets /a's ticket on disk", |_| {
            disk_issue_id(second).is_none()
        });
        core.read_with(cx, |core, _| {
            assert_eq!(core.host_folders.find(second).and_then(|f| f.repo.as_deref()), Some("/b"));
            assert!(!core.issue_links.contains_key(second));
            assert!(core.worktree_pr_state(second).is_none());
            let watch = core.pr_watch.get(pull_second);
            assert!(!watch.auto_archive && watch.worktree_path.is_none());
        });

        // 2. Reusing `/w/task` for the same repo `/b` keeps `/b`'s own issue and PR watch.
        let pull_b = "https://github.com/o/b/pull/55";
        let with_b = serde_json::json!({
            task: issue_json(55),
            locked: issue_json(18),
            &local_wt: issue_json(99),
        });
        std::fs::write(paths.issue_links_file(), with_b.to_string()).unwrap();
        core.update(cx, |core, cx| {
            core.issue_links.show(IssueLinksOnDisk::read(&paths));
            core.discovered_branch_heads.insert(task.into(), Some("feat".into()));
            let watch = core.pr_watch.entry(pull_b);
            watch.auto_archive = true;
            watch.worktree_path = Some(task.into());
            core.remember_pr(
                task,
                serde_json::from_value(serde_json::json!({ "prURL": pull_b })).unwrap(),
                cx,
            );
            let same = make_outcome(
                "move-2",
                "/b",
                "/w/task",
                listing(4, &[("/b", Some("main")), ("/w/task", Some("feat"))]),
            );
            core.complete_move_execution(&local_wt, &local_wt, same, cx).unwrap();
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert_eq!(
                core.issue_links.get(task).and_then(|l| l.identifier.as_deref()),
                Some("TEM-55")
            );
            assert!(core.worktree_pr_state(task).is_some());
            let watch = core.pr_watch.get(pull_b);
            assert!(watch.auto_archive && watch.worktree_path.as_deref() == Some(task));
        });
        assert_eq!(disk_issue_id(task).as_deref(), Some("TEM-55"));

        // 3. A stale listing for another repo `/c` (older than `/b`'s `as_of`)
        //    neither takes `/w/task` over nor forgets `/b`'s issue or PR watch.
        core.update(cx, |core, cx| {
            core.host_folders.add_repo(HostRepo {
                machine: "devbox".into(),
                path: "/c".into(),
                name: "c".into(),
                local_repo: Some(local_wt.clone()),
                origin: None,
                managed: false,
            });
            let stale = make_outcome(
                "move-3",
                "/c",
                "/w/task",
                listing(1, &[("/c", Some("main")), ("/w/task", Some("feat"))]),
            );
            core.complete_move_execution(&local_wt, &local_wt, stale, cx).unwrap();
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert_eq!(core.host_folders.find(task).and_then(|f| f.repo.as_deref()), Some("/b"));
            assert_eq!(
                core.issue_links.get(task).and_then(|l| l.identifier.as_deref()),
                Some("TEM-55")
            );
            assert!(core.worktree_pr_state(task).is_some());
            let watch = core.pr_watch.get(pull_b);
            assert!(watch.auto_archive && watch.worktree_path.as_deref() == Some(task));
        });
        assert_eq!(disk_issue_id(task).as_deref(), Some("TEM-55"));

        // 4. When the machine is already bound and `/c`'s main checkout is
        //    already listed, `hand_over` alone still triggers saving `hosts.json`
        //    even though `add_listed_uncontested` sees no further changes.
        core.update(cx, |core, cx| {
            core.host_folders.add_listed("devbox", "/c", &listing(5, &[("/c", Some("main"))]));
            let hand_over_only = make_outcome(
                "move-4",
                "/c",
                "/w/task",
                listing(6, &[("/c", Some("main")), ("/w/task", Some("feat"))]),
            );
            core.complete_move_execution(&local_wt, &local_wt, hand_over_only, cx).unwrap();
        });
        eventually(cx, "hand_over alone persists hosts.json and forgets /b's issue", |_| {
            let saved_hosts = hosts::HostFolders::load(&paths);
            saved_hosts.find(task).and_then(|f| f.repo.as_deref()) == Some("/c")
                && disk_issue_id(task).is_none()
        });
    }
}
