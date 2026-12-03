//! The companion API's wire types: what a phone receives. They generate
//! `schema/v1.json`, and within `/v1` they only grow (`docs/companion-api.md`):
//! new types, new optional fields, new enum values, new event types.
//! Nothing here is removed, renamed or made to mean something else.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The API versions this daemon serves.
pub const API_VERSIONS: &[&str] = &["v1"];

/// What this daemon can do. A phone shows or hides what it offers from
/// these, never by comparing version numbers.
pub const FEATURES: &[&str] = &["worktrees", "agents", "events", "pairing"];

/// `GET /v1/hello`. Needs no session, so a phone can tell what a daemon
/// serves before it has one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    /// Always `tempest-companion`.
    pub name: String,
    /// The daemon's version, which is the Tempest version it shipped with.
    /// For display and bug reports only. Empty when asked without a
    /// session from another machine: strangers on the network are not
    /// told which build this is.
    pub version: String,
    /// The API versions served, such as `v1`.
    pub api_versions: Vec<String>,
    /// What this daemon can do: `worktrees`, `agents`, `events`, and later
    /// others. Unknown names are ignored.
    pub features: Vec<String>,
}

/// What an agent is doing, worked out on the Mac by the rules Tempest's
/// own sidebar uses. A phone must treat a value it does not know as
/// `unknown` (a grey dot), since new values may be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentStatus {
    /// Running a turn.
    Working,
    /// Waiting for the person: a permission prompt or a question.
    NeedsInput,
    /// Finished a turn the person has not looked at yet.
    FinishedUnseen,
    /// Waiting for a prompt, with nothing unseen.
    Idle,
    /// Its program has ended. The agent stays listed until its terminal is
    /// removed.
    Exited,
}

impl AgentStatus {
    /// The order a worktree's summary takes its agents in, lowest first: a
    /// question from any of them, then any still working, and a finished
    /// turn only when none is. An agent of a kind that cannot say it needs
    /// the person may be stopped at a prompt while `working`, so its
    /// `working` comes after a finished turn. The app's dots go the same
    /// way (`tempest_core::attention::Activity::summary`).
    pub fn urgency(self, kind: AgentKind) -> u8 {
        match self {
            AgentStatus::NeedsInput => 0,
            AgentStatus::Working if kind.reports_needing_input() => 1,
            AgentStatus::FinishedUnseen => 2,
            AgentStatus::Working => 3,
            AgentStatus::Idle => 4,
            AgentStatus::Exited => 5,
        }
    }
}

/// Which coding agent it is. A phone must treat a value it does not know
/// as a generic agent, since new kinds may be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentKind {
    Claude,
    Codex,
    Pi,
    Antigravity,
}

impl AgentKind {
    /// Whether this kind reports `needsInput` at all
    /// (`tempest_core::attention::reports_needing_input`).
    pub fn reports_needing_input(self) -> bool {
        let kind = match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Pi => "pi",
            AgentKind::Antigravity => "antigravity",
        };
        tempest_core::attention::reports_needing_input(kind)
    }

    pub fn of(kind: tempest_control::types::AgentKind) -> AgentKind {
        use tempest_control::types::AgentKind as Kind;
        match kind {
            Kind::Claude => AgentKind::Claude,
            Kind::Codex => AgentKind::Codex,
            Kind::Pi => AgentKind::Pi,
            Kind::Antigravity => AgentKind::Antigravity,
        }
    }
}

/// One coding agent in a Tempest terminal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    /// The agent's id: the same id `tempest agent list` shows and
    /// `TEMPEST_AGENT_ID` holds. Stable for the agent's life.
    pub id: String,
    pub kind: AgentKind,
    /// The tab's title in Tempest.
    pub label: String,
    pub status: AgentStatus,
    /// For `needsInput`, what it waits on when the agent said: `permission`,
    /// `question` or `auth`. Other words may appear.
    pub needs: Option<String>,
    /// When `status` last changed, in milliseconds since 1970, if known.
    pub status_since: Option<u64>,
    /// The folder of the worktree it belongs to. On an SSH host, a host
    /// folder (`ssh://host/path`).
    pub worktree_path: String,
    /// The worktree's id, when Tempest knows the worktree.
    pub worktree_id: Option<String>,
    pub worktree_name: Option<String>,
    /// The machine it runs on, for an agent on an SSH host; null on this Mac.
    pub host: Option<String>,
    /// The agent that launched this one, if any.
    pub parent_id: Option<String>,
    /// When it started, in milliseconds since 1970.
    pub created_at: Option<u64>,
}

/// A worktree of one of Tempest's repositories.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub id: String,
    pub name: String,
    pub path: String,
    pub repo_id: String,
    pub repo_name: String,
    /// One status for all its agents: the first of `needsInput`, `working`,
    /// `finishedUnseen`, `idle`, `exited` that any of them has, except that
    /// `working` from a kind that never reports `needsInput` (Antigravity,
    /// Pi) comes after `finishedUnseen`; null with no agents.
    pub status: Option<AgentStatus>,
}

/// `GET /v1/worktrees`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeList {
    pub worktrees: Vec<Worktree>,
}

/// `GET /v1/agents`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentList {
    pub agents: Vec<Agent>,
}

/// One message on `GET /v1/events`, from the daemon to the phone. A phone
/// ignores a `type` it does not know.
///
/// `seq` counts up by one for each change within one `epoch`. A
/// `snapshot` replaces everything the phone knew; the changes that follow
/// it apply in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Event {
    /// Everything, as it is now. Sent first, after a gap the daemon cannot
    /// fill, and whenever its own view of herdr-core had to be rebuilt.
    Snapshot {
        seq: u64,
        /// Names this run of the daemon. A `since` from another epoch
        /// cannot be resumed.
        epoch: String,
        worktrees: Vec<Worktree>,
        agents: Vec<Agent>,
    },
    /// An agent appeared or changed. Replace any agent with the same id.
    Agent { seq: u64, agent: Agent },
    /// An agent's terminal was removed.
    AgentRemoved { seq: u64, id: String },
    /// The list of worktrees changed (or their summaries did).
    Worktrees { seq: u64, worktrees: Vec<Worktree> },
    /// Sent every 15 seconds with the latest `seq`, so a phone can tell a
    /// quiet daemon from a dead connection.
    Heartbeat { seq: u64 },
}

impl Event {
    pub fn seq(&self) -> u64 {
        match self {
            Event::Snapshot { seq, .. }
            | Event::Agent { seq, .. }
            | Event::AgentRemoved { seq, .. }
            | Event::Worktrees { seq, .. }
            | Event::Heartbeat { seq } => *seq,
        }
    }
}

/// The body of every error reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorReply {
    pub error: ApiError,
}

/// What went wrong. Clients act on `kind`, which is stable; `message` is
/// for people and may change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiError {
    /// `unauthorized`, `not_paired`, `pairing_closed`, `approval_denied`,
    /// `approval_timeout`, `too_busy`, `not_found`, `bad_request`,
    /// `herdr_core_unavailable`, `internal`. More kinds may be added; treat
    /// an unknown one as `internal`.
    pub kind: String,
    pub message: String,
}

/// What a pairing QR code holds, as JSON. Shown by Settings → Phone on
/// the Mac; it never travels over the network.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PairingCode {
    /// Always 1: the version of this QR code's format.
    pub tempest: u32,
    /// The Mac's name, to list it under.
    pub name: String,
    /// IPv4 addresses the daemon listens on. Try each.
    pub addresses: Vec<String>,
    pub port: u16,
    /// SHA-256 of the daemon's certificate, 64 lowercase hex characters.
    /// The phone accepts only that certificate.
    pub fingerprint: String,
    /// The one-time code: 32 lowercase hex characters, good for five
    /// minutes and one pairing.
    pub code: String,
}

/// The body of `POST /v1/pair`. The daemon ignores fields it does not
/// know, which is where a notification key will be added.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PairRequest {
    /// The code from the QR code.
    pub code: String,
    /// The phone's P-256 public key: the uncompressed point (65 bytes,
    /// X9.63) in standard base64.
    pub public_key: String,
    /// What to call the phone in Settings → Phone. At most 64 characters
    /// are kept.
    pub name: String,
    /// ECDSA P-256 with SHA-256, ASN.1 DER, in standard base64, over
    /// `tempest-companion pair v1\n<fingerprint>\n<code>\n<publicKey>`.
    pub signature: String,
}

/// The reply to `POST /v1/pair`, once the Mac's user has allowed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PairReply {
    /// The phone's id: the first 16 bytes of SHA-256 of its public key,
    /// in hex. The phone can work it out itself.
    pub phone_id: String,
    /// When it was paired, in milliseconds since 1970.
    pub paired_at: u64,
}

/// The reply to `POST /v1/auth/challenge`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChallengeReply {
    /// 32 random bytes in standard base64. Good for one
    /// `POST /v1/auth/session`.
    pub challenge: String,
    /// How many seconds it stays good.
    pub expires_in: u64,
}

/// The body of `POST /v1/auth/session`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionRequest {
    pub phone_id: String,
    /// The challenge, as it was given.
    pub challenge: String,
    /// ECDSA P-256 with SHA-256, ASN.1 DER, in standard base64, over
    /// `tempest-companion auth v1\n<fingerprint>\n<phoneId>\n<challenge>`.
    pub signature: String,
}

/// The reply to `POST /v1/auth/session`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionReply {
    /// Sent as `Authorization: Bearer <token>` on every other request.
    pub token: String,
    /// How many seconds the session lasts. It is not extended.
    pub expires_in: u64,
}
