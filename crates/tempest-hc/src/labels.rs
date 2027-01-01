//! The labels Tempest puts on its terminals in herdr-core. They are what
//! Tempest knows about a terminal beyond what the core tracks itself, and
//! because the core keeps them, they outlive the app.

/// Marks a terminal as one of Tempest's (value `1`).
pub const OWNER: &str = "tempest";
/// The terminal id a tab refers to it by. For an agent, also its agent id.
pub const TERMINAL: &str = "tempest.terminal";
/// The path of the worktree it belongs to. Still `tempest.workspace`, the
/// name it had before worktrees were called that, so terminals that are
/// already running keep their worktree.
pub const WORKTREE: &str = "tempest.workspace";
/// The tab kind: shell, claude, codex, pi, antigravity.
pub const KIND: &str = "tempest.kind";
/// The tab's label, when it was started from outside the app.
pub const LABEL: &str = "tempest.label";
/// The agent that launched this one.
pub const PARENT: &str = "tempest.parent";
/// The agent that last sent this one a message.
pub const SENDER: &str = "tempest.sender";
/// Whether the agent reports its activity through hooks: `1` or `0`.
pub const HOOKS: &str = "tempest.hooks";
/// Why not, when it does not.
pub const HOOKS_REASON: &str = "tempest.hooks-reason";
/// `1` asks the app to bring the terminal's tab forward when it adopts it.
pub const FOCUS: &str = "tempest.focus";
/// `0` suppresses turn-completion notifications (and Dock/Attention badge
/// counts on completion) for this terminal; permission prompts that need user
/// input still notify. Absent or any other value keeps normal notifications.
pub const NOTIFY_ON_COMPLETE: &str = "tempest.notify-on-complete";
/// The agent's own session id, reported by its hooks.
pub const SESSION: &str = "tempest.session";
/// The agent's transcript or session file, reported by its hooks.
pub const TRANSCRIPT: &str = "tempest.transcript";
/// A status the hook helper could not report through the terminal (no
/// `/dev/tty`, as under some sandboxes): the state, or `state:kind`.
pub const STATUS: &str = "tempest.status";
/// When that status was left, in milliseconds since the epoch.
pub const STATUS_AT: &str = "tempest.status-at";
/// The turn the user last looked at.
pub const SEEN: &str = "tempest.seen";
/// A page the terminal's agent wants shown: a counter, a colon, and the
/// file's path. The counter makes showing the same page again a change.
pub const SHOW: &str = "tempest.show";
/// A browser RPC request sent by an agent running on an SSH host:
/// `<counter>:<16-hex-request-id>`. The request payload lives in the host
/// herdr-core doc `tempest-brq-<id>`, and the Mac writes its reply to
/// `tempest-brp-<id>`.
pub const BROWSER_RPC: &str = "tempest.browser-rpc";
/// Per-terminal random instance nonce stamped when Tempest creates a hosted
/// terminal, so reconnects and exact-target sends can distinguish the original
/// terminal from a replacement reusing the same short address and labels.
pub const INSTANCE: &str = "tempest.instance";
/// When the terminal's agent last gave a worktree a title, in milliseconds
/// since the epoch. The titles are in a file; this tells the app to read it.
pub const TITLED: &str = "tempest.titled";
/// The terminal's agent asks for its worktree to be archived: an
/// `ArchiveRequest` of `tempest-core::archive_request`.
pub const ARCHIVE: &str = "tempest.archive";
/// What the app answered to that, an `ArchiveAnswer`. Whoever asked takes it
/// off once it has read it, so one that is still there was not read.
pub const ARCHIVE_ANSWER: &str = "tempest.archive-answer";
/// The schedule id that launched this terminal, when started by Scheduled Work.
pub const SCHEDULE: &str = "tempest.schedule";
/// The run id of the Scheduled Work invocation that launched this terminal.
pub const SCHEDULE_RUN: &str = "tempest.schedule-run";
/// `1` when this agent was started so as to keep its permission checks,
/// whatever the user has set. What it starts is held to the same.
pub const REFUSE_BYPASS: &str = "tempest.refuse-bypass";
/// The `requestId` of the phone's request that started this agent, so that
/// what came of it can be told after the companion daemon has restarted.
pub const REQUEST: &str = "tempest.request";
/// `1` when this coding-agent terminal was launched through oMLX (`omlx-cli launch`).
pub const OMLX: &str = "tempest.omlx";
