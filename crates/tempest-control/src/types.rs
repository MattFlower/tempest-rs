//! The requests, results and errors of agent control. Field names on the
//! wire are camelCase, as in Tempest 2, so `--json` output is unchanged.

use serde::{Deserialize, Serialize};
use tempest_core::agents::PermissionMode;
pub use tempest_core::archive_request::BusyTab;
pub use tempest_core::fan_out::{ContestantSpec, FanOutContestant, FanOutRun};
pub use tempest_core::types::AgentKind;
pub use tempest_core::vcs::BaseSpec;

fn default_true() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// What an agent is doing, as far as Tempest can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityLabel {
    Working,
    NeedsInput,
    Idle,
    Unknown,
}

/// Which activity states Tempest can observe for an agent. They differ by
/// agent, and a caller that waits for a state the agent never reports
/// should be told so instead of waiting for nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityCapabilities {
    pub working: bool,
    pub idle: bool,
    pub needs_input: bool,
    /// Why activity cannot be observed for this agent or session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What is only partly covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitations: Option<Vec<String>>,
}

impl ActivityCapabilities {
    /// What can be observed for an agent. `hooks_active` is `Some(false)`
    /// when the session is known to have started without Tempest's hooks.
    pub fn of(
        kind: AgentKind,
        hooks_active: Option<bool>,
        hooks_disabled_reason: Option<&str>,
    ) -> ActivityCapabilities {
        let none = |default_reason: &str| ActivityCapabilities {
            reason: Some(hooks_disabled_reason.unwrap_or(default_reason).to_owned()),
            ..Default::default()
        };
        let all = ActivityCapabilities {
            working: true,
            idle: true,
            needs_input: true,
            ..Default::default()
        };
        match kind {
            AgentKind::Claude if hooks_active == Some(false) => {
                none("Claude hooks were not enabled for this session")
            }
            AgentKind::Claude => all,
            AgentKind::Codex if hooks_active == Some(false) => none(
                "Codex launched without Tempest hooks (older Codex CLI, hook probe failed, or codexArgs overrides hooks)",
            ),
            AgentKind::Codex => all,
            AgentKind::Antigravity if hooks_active == Some(false) => none(
                "Antigravity launched without Tempest hooks (injected directory did not sort after worktree path)",
            ),
            AgentKind::Antigravity => ActivityCapabilities {
                needs_input: false,
                limitations: Some(vec![
                    "Antigravity (agy) has no permission-prompt hook; pending approvals appear as working"
                        .to_owned(),
                ]),
                ..all
            },
            AgentKind::Pi => ActivityCapabilities {
                reason: Some(
                    "Pi does not emit turn-completion or permission hooks (Tempest only receives session_start for resume)"
                        .to_owned(),
                ),
                ..Default::default()
            },
            AgentKind::Vibe if hooks_active == Some(false) => {
                none("Mistral Vibe launched without Tempest hooks")
            }
            AgentKind::Vibe => all,
        }
    }
}

/// How `tempest agent wait` ends, as a process exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCode {
    Idle = 0,
    Error = 1,
    NeedsInput = 2,
    Exited = 3,
    Unsupported = 4,
    Message = 5,
    Timeout = 124,
}

impl Serialize for ExitCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for ExitCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match u8::deserialize(deserializer)? {
            0 => ExitCode::Idle,
            2 => ExitCode::NeedsInput,
            3 => ExitCode::Exited,
            4 => ExitCode::Unsupported,
            5 => ExitCode::Message,
            124 => ExitCode::Timeout,
            _ => ExitCode::Error,
        })
    }
}

/// A request that could not be carried out. `status` follows HTTP's
/// numbering (404 not found, 403 not an agent, 400 bad request), which
/// Tempest 2's `--json` errors exposed.
#[derive(Clone, Debug, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
#[serde(rename_all = "camelCase")]
pub struct ControlError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub exit_code: ExitCode,
    /// The agent that was to be started, or one of a fan-out run's, may be
    /// running all the same. The message says so too, and which to look for.
    #[serde(default, skip_serializing_if = "is_false")]
    pub agent_may_be_running: bool,
    /// Secret values extracted while redacting `message` (in-memory only,
    /// never serialized) so callers such as fan-out can mask bare copies of
    /// those secrets in sibling errors too. Boxed to keep `ControlError` small.
    #[serde(skip)]
    pub collected_secrets: Option<Box<tempest_core::redact::CollectedSecrets>>,
}

impl PartialEq for ControlError {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status
            && self.code == other.code
            && self.message == other.message
            && self.exit_code == other.exit_code
            && self.agent_may_be_running == other.agent_may_be_running
    }
}

impl Eq for ControlError {}

impl ControlError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
            exit_code: ExitCode::Error,
            agent_may_be_running: false,
            collected_secrets: None,
        }
    }

    pub fn with_collected_secrets(
        mut self,
        secrets: tempest_core::redact::CollectedSecrets,
    ) -> Self {
        if !secrets.is_empty() {
            self.collected_secrets = Some(Box::new(secrets));
        }
        self
    }

    pub fn take_collected_secrets(&mut self) -> tempest_core::redact::CollectedSecrets {
        self.collected_secrets.take().map(|b| *b).unwrap_or_default()
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "bad_request", message)
    }

    pub fn not_found(code: &str, message: impl Into<String>) -> Self {
        Self::new(404, code, message)
    }

    pub fn not_running() -> Self {
        Self::new(
            503,
            "tempest_not_running",
            "Could not connect to Tempest control API (is Tempest running?).",
        )
    }

    /// How `--json` and the MCP tools answer with an error.
    pub fn to_json(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut json = serde_json::Map::from_iter([
            ("ok".to_owned(), false.into()),
            ("code".to_owned(), self.code.clone().into()),
            ("error".to_owned(), self.message.clone().into()),
            ("exitCode".to_owned(), (self.exit_code as u8).into()),
        ]);
        if self.agent_may_be_running {
            json.insert("agentMayBeRunning".to_owned(), true.into());
        }
        json
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoInfo {
    pub id: String,
    pub name: String,
    pub path: String,
    pub vcs_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeInfo {
    pub id: String,
    pub name: String,
    pub path: String,
    pub repo_id: String,
    pub repo_name: String,
    pub repo_path: String,
    /// What it has been called, shown in the sidebar in place of its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The most urgent activity among its agents, or "none".
    pub activity_state: String,
    /// tempest2's `WorkspaceStatus`: "idle", "working" or "needsInput".
    #[serde(default)]
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub id: String,
    pub kind: AgentKind,
    pub label: String,
    pub worktree_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_name: Option<String>,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub activity_state: ActivityLabel,
    pub activity_capabilities: ActivityCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sender_agent_id: Option<String>,
    pub queued_message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_typing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Whether Tempest notifies when this agent finishes a turn.
    #[serde(default = "default_true")]
    pub notify_on_complete: bool,
    /// True when this agent was launched through oMLX (`omlx-cli launch`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub omlx: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LaunchAgentParams {
    pub agent: Option<AgentKind>,
    pub prompt: Option<String>,
    /// A worktree id, name or path; the caller's own when absent.
    pub worktree: Option<String>,
    pub cwd_fallback: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub plan_mode: bool,
    /// Launch the agent through oMLX to use locally hosted models (claude, codex, pi, vibe).
    #[serde(default, skip_serializing_if = "is_false")]
    pub omlx: bool,
    /// Explicit permission mode for scheduled runs; `None` keeps interactive defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Start the agent only if it keeps its permission checks, whatever the
    /// user has set; else `bypass_refused`
    /// (`tempest_core::agents::LaunchParams::refuse_bypass`). Not possible on
    /// an SSH host, whose settings cannot be checked.
    #[serde(default, skip_serializing_if = "is_false")]
    pub refuse_bypass: bool,
    /// The phone's request that started it (`tempest.request` label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub label: Option<String>,
    pub focus: bool,
    /// Whether Tempest notifies when this agent finishes a turn.
    /// `None` (default) means yes; `Some(false)` suppresses completion
    /// notifications while permission prompts still notify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_complete: Option<bool>,
    /// The sending agent, for the header on the prompt.
    pub from_agent_id: Option<String>,
    pub no_header: bool,
    /// Set when launched by Scheduled Work (`tempest.schedule` label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<String>,
    /// Set when launched by Scheduled Work (`tempest.schedule-run` label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_run_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchAgentResult {
    pub id: String,
    pub kind: AgentKind,
    pub label: String,
    pub worktree_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    pub activity_capabilities: ActivityCapabilities,
    pub header_attached: bool,
    /// Whether Tempest will notify when this agent finishes a turn.
    #[serde(default = "default_true")]
    pub notify_on_complete: bool,
    /// True when this agent was launched through oMLX (`omlx-cli launch`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub omlx: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CreateWorktreeParams {
    pub name: String,
    /// What to call it in the sidebar, when the name says too little.
    pub title: Option<String>,
    pub repo: Option<String>,
    pub caller_worktree: Option<String>,
    pub cwd_fallback: Option<String>,
    pub branch: Option<String>,
    pub use_existing_branch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_pr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_issue: Option<String>,
    pub agent: Option<AgentKind>,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub plan_mode: bool,
    /// Launch the agent through oMLX to use locally hosted models (claude, codex, pi, vibe).
    #[serde(default, skip_serializing_if = "is_false")]
    pub omlx: bool,
    pub label: Option<String>,
    pub focus: bool,
    /// Whether Tempest notifies when the launched agent finishes a turn.
    /// `None` (default) means yes; `Some(false)` suppresses completion
    /// notifications while permission prompts still notify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_complete: Option<bool>,
    pub from_agent_id: Option<String>,
    pub no_header: bool,
    /// Where to make it: `auto` (or absent), `here`, or an SSH host's
    /// name. Automatic is here unless this Mac is busy and a host that
    /// takes new worktrees, that the repository's settings allow and that
    /// keeps a clone of it, has room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorktreeResult {
    pub worktree: WorktreeInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_include: Option<tempest_core::worktree_include::WorktreeIncludeReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_script_error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prepare_script_skipped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<tempest_core::issue::LinkedIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// The title asked for was not given: why, and what it is called instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<LaunchAgentResult>,
    /// Why the agent asked for could not be started. The worktree was made
    /// all the same, and `agent` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_error: Option<String>,
    /// With a `launch_error`: it is not known whether the agent started, so it
    /// may be running there after all. The error says which to look for.
    #[serde(default, skip_serializing_if = "is_false")]
    pub agent_may_be_running: bool,
    /// The SSH host it was made on; absent when it was made on this Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Why it was made where it was, when that was not simply here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
}

impl CreateWorktreeResult {
    /// The error to answer with when the agent asked for could not be
    /// started, though the worktree is there. Its code is its own, so that a
    /// caller can tell this from a worktree that was not made.
    pub fn launch_failure(&self) -> Option<ControlError> {
        let error = self.launch_error.as_ref()?;
        let (what, next) = if self.agent_may_be_running {
            ("it is not known whether the agent started in it", "Do not create it again")
        } else {
            (
                "the agent could not be started in it",
                "Do not create it again: launch an agent in that worktree instead",
            )
        };
        // Printed, an escape sequence in it would take the rest with it.
        let path = self.worktree.path.replace('\x1b', "\\u{1b}");
        let message = format!(
            "The worktree was created at {path}, but {what}. {next}. The agent's error: {error}"
        );
        Some(ControlError {
            agent_may_be_running: self.agent_may_be_running,
            ..ControlError::new(500, "agent_launch_failed", message)
        })
    }

    /// This as JSON. With a [`launch_failure`](Self::launch_failure) it reads
    /// as any other error does, with the worktree beside it.
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        if let (Some(failure), Some(object)) = (self.launch_failure(), value.as_object_mut()) {
            object.extend(failure.to_json());
        }
        value
    }
}

/// What came of giving a worktree a title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWorktreeTitleResult {
    /// The worktree, with the title it has now.
    pub worktree: WorktreeInfo,
    /// False when the title the user chose themselves was kept instead.
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// What came of asking for the caller's worktree to be archived.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveWorktreeResult {
    /// True when Tempest is archiving it, which ends the caller's own
    /// terminal too. False when something has to be confirmed first.
    pub archiving: bool,
    /// The other tabs archiving would interrupt, when they are in the way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy_tabs: Vec<BusyTab>,
    /// Whether changes that are not committed are in the way.
    #[serde(default, skip_serializing_if = "is_false")]
    pub uncommitted_changes: bool,
    /// Whether commits or stashes that only a submodule in it has are in the way.
    #[serde(default, skip_serializing_if = "is_false")]
    pub submodule_commits: bool,
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SendMessageParams {
    pub target_id: String,
    pub message: String,
    pub from_agent_id: Option<String>,
    pub no_header: bool,
    /// Write the text exactly: no header, no cleaning.
    pub raw: bool,
    /// Write at once, even into a busy agent or a permission prompt.
    pub now: bool,
    /// Press Enter after the text. `None` means yes.
    pub enter: Option<bool>,
    /// Optional concrete herdr-core terminal address (`tN` or `machine/tN`).
    /// When set, `send` verifies the live terminal matches this exact address
    /// instead of falling back to another terminal with the same ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_address: Option<String>,
    /// Optional expected worktree path label on the target terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_worktree: Option<String>,
    /// Optional expected agent kind label (`claude`, `codex`, `pi`, `antigravity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_kind: Option<String>,
    /// Optional expected SSH machine target (`user@host` or `via` command)
    /// when targeting a remote hosted agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_machine_target: Option<String>,
    /// Optional expected permanent remote herdr-core id (`Machine.id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_machine_id: Option<String>,
    /// Optional expected per-terminal instance nonce (`tempest.instance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_instance: Option<String>,
    /// Optional expected terminal creation timestamp (`HcTerminal.created_ms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_created_ms: Option<u64>,
}

/// How a message reached, or will reach, its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Immediate,
    Queued,
    WokeWaiter,
    Held,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageResult {
    pub target_id: String,
    pub delivered: Delivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_length: Option<usize>,
    pub header_attached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadOutputResult {
    pub id: String,
    pub kind: AgentKind,
    pub running: bool,
    /// Where the text came from. Tempest 3 always reads the session
    /// daemon's screen, reported as "xterm" for compatibility.
    pub source: String,
    pub lines: Vec<String>,
    pub text: String,
}

/// What `agent wait` waits for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitTarget {
    #[default]
    Any,
    Idle,
    NeedsInput,
    Exit,
    Message,
}

impl WaitTarget {
    /// Parse the command line's spelling, which uses a hyphen.
    pub fn parse(text: &str) -> Option<WaitTarget> {
        Some(match text {
            "any" => WaitTarget::Any,
            "idle" => WaitTarget::Idle,
            "needs-input" | "needs_input" => WaitTarget::NeedsInput,
            "exit" => WaitTarget::Exit,
            "message" => WaitTarget::Message,
            _ => return None,
        })
    }
}

/// A message from another agent, as handed to a waiting caller.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingMessage {
    pub from_agent_id: String,
    pub from_kind: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_worktree_name: Option<String>,
    pub text: String,
    pub received_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxStatus {
    Queued,
    Held,
    Delivered,
    Dismissed,
    Failed,
}

/// A message kept in an agent's inbox, so one lost in the terminal can
/// still be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxMessage {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_kind: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "fromWorkspaceName")]
    // Inboxes written before worktrees were called that say `fromWorkspaceName`.
    pub from_worktree_name: Option<String>,
    pub text: String,
    pub received_at: String,
    pub status: InboxStatus,
    pub delivery_method: Delivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessagesResult {
    pub id: String,
    pub kind: AgentKind,
    pub running: bool,
    pub queued_message_count: usize,
    pub user_typing: bool,
    pub messages: Vec<InboxMessage>,
}

/// How a wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatus {
    Idle,
    NeedsInput,
    Exited,
    Unsupported,
    Message,
    /// The slice ended with nothing to report; the client asks again.
    Pending,
    Timeout,
}

impl WaitStatus {
    pub fn exit_code(self) -> ExitCode {
        match self {
            WaitStatus::Idle => ExitCode::Idle,
            WaitStatus::NeedsInput => ExitCode::NeedsInput,
            WaitStatus::Exited => ExitCode::Exited,
            WaitStatus::Unsupported => ExitCode::Unsupported,
            WaitStatus::Message => ExitCode::Message,
            WaitStatus::Pending | WaitStatus::Timeout => ExitCode::Timeout,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitResult {
    pub id: String,
    pub kind: AgentKind,
    pub status: WaitStatus,
    pub exit_code: ExitCode,
    pub activity_state: ActivityLabel,
    pub activity_capabilities: ActivityCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<IncomingMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitations: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhoamiResult {
    /// `null` when the caller is not an agent tab.
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sender_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_state: Option<ActivityLabel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_capabilities: Option<ActivityCapabilities>,
}

/// Where a running Tempest listens, as written to the discovery file that
/// `TEMPEST_CONTROL_INFO` points at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryInfo {
    pub socket_path: String,
    pub token: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub started_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FanOutParams {
    pub prompt: String,
    pub contestants: Vec<ContestantSpec>,
    pub base: BaseSpec,
    pub name: Option<String>,
    pub repo: Option<String>,
    pub from_agent_id: Option<String>,
    pub no_header: bool,
    /// Where the contestants go: `auto` (or absent) spreads them over this
    /// Mac and the SSH hosts that take new worktrees and that the
    /// repository's settings allow; `here` keeps them all on this Mac; an
    /// SSH host's name puts them all on that host.
    pub place: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_can_be_observed_differs_by_agent() {
        let claude = ActivityCapabilities::of(AgentKind::Claude, None, None);
        assert!(claude.working && claude.idle && claude.needs_input && claude.reason.is_none());

        let hookless = ActivityCapabilities::of(AgentKind::Codex, Some(false), None);
        assert!(!hookless.working && !hookless.idle && !hookless.needs_input);
        assert!(hookless.reason.unwrap().starts_with("Codex launched without Tempest hooks"));
        let told = ActivityCapabilities::of(
            AgentKind::Codex,
            Some(false),
            Some("codexArgs overrides Codex hooks"),
        );
        assert_eq!(told.reason.as_deref(), Some("codexArgs overrides Codex hooks"));

        let agy = ActivityCapabilities::of(AgentKind::Antigravity, Some(true), None);
        assert!(agy.working && agy.idle && !agy.needs_input);
        assert_eq!(agy.limitations.unwrap().len(), 1);

        // Pi reports nothing, hooks or no.
        let pi = ActivityCapabilities::of(AgentKind::Pi, Some(true), None);
        assert!(!pi.working && !pi.idle && !pi.needs_input && pi.reason.is_some());
    }

    #[test]
    fn wire_names_match_tempest_2() {
        let result = WaitResult {
            id: "a1".into(),
            kind: AgentKind::Antigravity,
            status: WaitStatus::NeedsInput,
            exit_code: WaitStatus::NeedsInput.exit_code(),
            activity_state: ActivityLabel::NeedsInput,
            activity_capabilities: ActivityCapabilities::of(AgentKind::Claude, None, None),
            process_exit_code: None,
            message: None,
            reason: None,
            limitations: None,
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({
                "id": "a1",
                "kind": "antigravity",
                "status": "needs_input",
                "exitCode": 2,
                "activityState": "needs_input",
                "activityCapabilities": { "working": true, "idle": true, "needsInput": true },
            })
        );
        assert_eq!(
            serde_json::from_value::<WaitResult>(serde_json::to_value(&result).unwrap()).unwrap(),
            result
        );

        assert_eq!(serde_json::to_value(Delivery::WokeWaiter).unwrap(), json!("woke_waiter"));
        assert_eq!(
            serde_json::to_value(WhoamiResult::default()).unwrap(),
            json!({ "agentId": null })
        );
        let send: SendMessageParams =
            serde_json::from_value(json!({ "targetId": "t", "message": "hi" })).unwrap();
        assert!(!send.raw && !send.now && send.enter.is_none());

        let old: InboxMessage = serde_json::from_value(json!({
            "id": "m", "fromWorkspaceName": "api", "text": "hi", "receivedAt": "",
            "status": "queued", "deliveryMethod": "immediate",
        }))
        .unwrap();
        assert_eq!(old.from_worktree_name.as_deref(), Some("api"));
    }

    #[test]
    fn exit_codes() {
        assert_eq!(WaitStatus::Timeout.exit_code() as u8, 124);
        assert_eq!(WaitStatus::Message.exit_code() as u8, 5);
        assert_eq!(serde_json::from_value::<ExitCode>(json!(124)).unwrap(), ExitCode::Timeout);
        assert_eq!(serde_json::from_value::<ExitCode>(json!(77)).unwrap(), ExitCode::Error);
        assert_eq!(WaitTarget::parse("needs-input"), Some(WaitTarget::NeedsInput));
        assert_eq!(WaitTarget::parse("soon"), None);
        assert_eq!(AgentKind::parse("pi"), Some(AgentKind::Pi));
        assert_eq!(AgentKind::parse("shell"), None);
    }
}
