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
pub const FEATURES: &[&str] = &[
    "worktrees",
    "agents",
    "events",
    "pairing",
    "terminals",
    "read",
    "input",
    "seen",
    "terminal-stream",
    "terminal-input",
    "launch",
    "create-worktree",
    "notifications",
];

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
    /// What this daemon can do: `worktrees`, `agents`, `events`, `pairing`,
    /// `terminals` (`GET /v1/terminals`, and terminals in the events),
    /// `read` (an agent's `screen` and `history`), `input` (its `send`,
    /// `keys` and `interrupt`), `seen`, `terminal-stream`
    /// (`GET /v1/terminals/{id}/stream`), `terminal-input` (typing on that
    /// stream), `launch` (`GET /v1/launch-options`, `POST /v1/agents`),
    /// `create-worktree` (`POST /v1/worktrees`), `notifications`
    /// (`/v1/notifications` and what is under it), and later others.
    /// Unknown names are ignored.
    pub features: Vec<String>,
    /// Whether the Mac's user has turned on "Allow typing into shells".
    /// While it is off, only agents take input. Given only to a caller
    /// with a session; absent means off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_input: Option<bool>,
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
    /// What the app calls this status.
    pub fn of(activity: tempest_core::attention::Activity) -> AgentStatus {
        use tempest_core::attention::Activity;
        match activity {
            Activity::NeedsInput => AgentStatus::NeedsInput,
            Activity::Working => AgentStatus::Working,
            Activity::DoneUnseen => AgentStatus::FinishedUnseen,
            Activity::Idle => AgentStatus::Idle,
        }
    }

    /// How soon it needs the person, lowest first, for a worktree's
    /// `status`. A kind that never reports `needsInput` (Antigravity, Pi):
    /// the person may be stopped at a prompt while `working`, so its
    /// `working` comes after a finished turn.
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
    Vibe,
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
            AgentKind::Vibe => "vibe",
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
            Kind::Vibe => AgentKind::Vibe,
        }
    }
}

/// Whether Tempest's window has a tab for a terminal, as its Session
/// Manager says. A phone must treat a value it does not know as `noTab`,
/// since new values may be added.
///
/// The daemon reads this from the tabs Tempest saves in its data folder
/// (`session-state.json`), which the app rewrites within about a second of
/// any change. While Tempest is closed, the file holds the tabs it had when
/// it quit, which it shows again when it opens: so `inTab` then means a tab
/// will show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Placement {
    /// A tab in Tempest shows it (Session Manager: "In a tab").
    InTab,
    /// It runs in the background: it is in a worktree Tempest has, but no
    /// tab shows it. Tempest gives it a tab when that worktree is next
    /// opened (Session Manager: "No tab open").
    NoTab,
    /// Nothing in Tempest can show it: its worktree is not one Tempest has,
    /// or it has ended with no tab (Session Manager: "Orphaned").
    Orphaned,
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
    /// Whether a tab in Tempest shows it. Null when the daemon could not
    /// read Tempest's saved tabs; absent from daemons older than
    /// Tempest 0.37.
    #[serde(default)]
    pub placement: Option<Placement>,
    /// How its program ended, once `exited`, if known.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Whether the agent has reported a status since it started; once
    /// true it stays true, after it exits too. Tempest's sidebar draws no
    /// dot for one that has not (it is `idle` here). Null from daemons
    /// older than Tempest 0.37.
    #[serde(default)]
    pub reports_status: Option<bool>,
    /// How many turns it has finished. What `seen` takes, though the one
    /// in an `AgentScreen` is the one to send: it goes with what was read.
    /// Null from daemons older than Tempest 0.45.
    #[serde(default)]
    pub turn: Option<u64>,
    /// The `requestId` of the phone's request that started it, so that a
    /// phone can tell what came of one after the daemon has restarted. Null
    /// for an agent no phone started, and from daemons without `launch`.
    #[serde(default)]
    pub request_id: Option<String>,
}

/// A terminal of Tempest's that runs no coding agent: a shell, or a kind
/// of terminal this daemon does not know as an agent. Its id never names
/// an agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Terminal {
    /// The terminal's id, the one Tempest's tab refers to it by. Stable for
    /// the terminal's life.
    pub id: String,
    /// `shell` for a shell. Other words may appear; show them as a
    /// terminal.
    pub kind: String,
    /// The tab's title in Tempest, as it was last saved, or `Shell`.
    pub label: String,
    /// `exited` once its program has ended; otherwise what the program in
    /// it reports, by the same rules as an agent's. A shell that reports
    /// nothing is `idle`, and has no dot in Tempest's sidebar
    /// (`reportsStatus`).
    pub status: AgentStatus,
    /// Whether what runs in it has reported a status since it started;
    /// once true it stays true, after it exits too. Tempest's sidebar draws
    /// a dot only for a terminal that has.
    pub reports_status: bool,
    /// When `status` last changed, in milliseconds since 1970, if known.
    pub status_since: Option<u64>,
    /// How its program ended, once `exited`, if known.
    pub exit_code: Option<i32>,
    /// The folder of the worktree it belongs to. On an SSH host, a host
    /// folder (`ssh://host/path`).
    pub worktree_path: String,
    /// The worktree's id, when Tempest knows the worktree.
    pub worktree_id: Option<String>,
    pub worktree_name: Option<String>,
    /// The machine it runs on, for a terminal on an SSH host; null on this
    /// Mac.
    pub host: Option<String>,
    /// When it started, in milliseconds since 1970.
    pub created_at: Option<u64>,
    /// Whether a tab in Tempest shows it. Null when the daemon could not
    /// read Tempest's saved tabs.
    pub placement: Option<Placement>,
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
    /// Pi) comes after `finishedUnseen`; null with no agents. Not quite
    /// the sidebar's dot: see `dot`.
    pub status: Option<AgentStatus>,
    /// The dot beside it in Tempest's sidebar: the first of `needsInput`,
    /// `working`, `finishedUnseen`, `idle` that any of its running agents
    /// and terminals reports now, in the order `status` uses. Only running
    /// ones that report a status count, so it is never `exited`, and null
    /// when none does. The sidebar draws `idle` as it draws null (an empty
    /// dot); `idle` still says something there is running and waiting.
    /// Null from daemons older than Tempest 0.37.
    #[serde(default)]
    pub dot: Option<AgentStatus>,
    /// For a folder on an SSH host, the machine's name; null for a
    /// worktree on this Mac. Its `id` is its `path` (`ssh://host/path`).
    /// Its `repoId` and `repoName` are where Tempest's sidebar lists it:
    /// the repository here that its own is the same project as; else its
    /// repository there (`ssh://host/repo-path`); else, for a plain
    /// folder, the machine (`ssh://host`, named for the machine).
    #[serde(default)]
    pub host: Option<String>,
    /// Whether the user hid it from Tempest's sidebar.
    #[serde(default)]
    pub hidden: bool,
    /// What the sidebar calls it in place of `name`, when the user or an
    /// agent has given it a title; null when it has none, and from daemons
    /// older than Tempest 0.45.
    #[serde(default)]
    pub title: Option<String>,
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

/// `GET /v1/terminals`: Tempest's terminals that run no coding agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TerminalList {
    pub terminals: Vec<Terminal>,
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
        /// Absent from daemons that do not offer `terminals`.
        #[serde(default)]
        terminals: Vec<Terminal>,
    },
    /// An agent appeared or changed. Replace any agent with the same id.
    Agent { seq: u64, agent: Agent },
    /// An agent's terminal was removed.
    AgentRemoved { seq: u64, id: String },
    /// The list of worktrees changed (or their summaries did).
    Worktrees { seq: u64, worktrees: Vec<Worktree> },
    /// A terminal appeared or changed. Replace any terminal with the same id.
    Terminal { seq: u64, terminal: Terminal },
    /// A terminal was removed.
    TerminalRemoved { seq: u64, id: String },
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
            | Event::Terminal { seq, .. }
            | Event::TerminalRemoved { seq, .. }
            | Event::Heartbeat { seq } => *seq,
        }
    }
}

/// Why a `screen` message was sent. A phone treats a value it does not
/// know like any other: it resizes and lets the repaint replace what it
/// showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ScreenReason {
    /// The stream has just opened.
    Open,
    /// The terminal's size changed.
    Resized,
    /// The phone was too slow, and output was skipped.
    Lagged,
    /// The daemon lost the terminal (its program was lost and replaced,
    /// herdr-core restarted, an SSH host's link dropped) and found it again.
    Reattached,
}

/// Why a stream ended. A phone treats a value it does not know as
/// `unavailable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EndReason {
    /// The terminal's program ended.
    Exited,
    /// The terminal could not be reached for a minute.
    Unavailable,
}

/// One text message on `GET /v1/terminals/{id}/stream`, from the daemon to
/// the phone. Binary messages on that stream are the terminal's output,
/// and from the phone the bytes to type. A phone ignores a `type` it does
/// not know.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum StreamMessage {
    /// The terminal is this size, and the binary messages that follow
    /// begin with a whole repaint of it. Sent first, and before every
    /// later repaint.
    Screen { columns: u16, rows: u16, reason: ScreenReason },
    /// Whether typing would be refused now, with the error kind it would
    /// get (`shell_input_off`, `agent_not_running`); null when it would be
    /// taken. A hint: each thing typed is judged when it arrives.
    Input { refused: Option<String> },
    /// Something the phone sent was not typed, or not all of it. `kind` is
    /// an error kind, as in `ErrorReply`.
    Refused { kind: String, message: String },
    /// The stream is over; the daemon closes it after this.
    Ended {
        reason: EndReason,
        /// How the program ended, when `reason` is `exited`, if known.
        exit_code: Option<i32>,
    },
    /// Sent after 15 seconds with nothing else, so a phone can tell a
    /// quiet terminal from a dead connection.
    Heartbeat {},
}

/// `GET /v1/agents/{id}/screen`: what is on an agent's screen now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentScreen {
    pub agent_id: String,
    /// This run of the daemon, as in a `snapshot`. Input carries it back.
    pub epoch: String,
    /// Names what is on the screen, for `keys` to carry back. Opaque. It
    /// stays the same while only a spinner, a blinking dot or a clock
    /// moves.
    pub screen: String,
    /// Names this answer exactly, `colors` included, for the next
    /// `?since=`. Opaque.
    pub version: String,
    /// Whether `since` was this `version`. Then there is no `text` and
    /// there are no `colors`.
    pub unchanged: bool,
    /// The screen as plain text, without the spaces at the ends of lines
    /// or the empty lines at the end. Null when `unchanged`.
    pub text: Option<String>,
    /// How `text` is drawn. Null when that is not known just now, and when
    /// `unchanged`: draw the text plainly, and never with the colors of
    /// another answer. Absent from daemons older than Tempest 0.63.
    #[serde(default)]
    pub colors: Option<TextColors>,
    /// Whether the top of `text` was cut off for size.
    pub truncated: bool,
    /// The terminal's size in cells.
    pub columns: u16,
    pub rows: u16,
    pub status: AgentStatus,
    pub needs: Option<String>,
    /// How many turns it had finished when this was read, for `seen`.
    pub turn: u64,
    /// Why input would be refused now, as the error kind it would get
    /// (`shell_input_off`, `agent_not_running`); null when it would be
    /// taken. A value the phone does not know means refused.
    pub input_refused: Option<String>,
}

/// How the `text` beside it is drawn: its colors, and what is bold, dim and
/// the like. What no run covers is drawn plainly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TextColors {
    /// The styles the runs name, by their place here.
    pub styles: Vec<TextStyle>,
    /// The runs of each line of `text`, as many lists as `text` has lines
    /// (it is parted at each `\n`), an empty one for a line that is all
    /// plain.
    pub lines: Vec<Vec<StyleRun>>,
    /// Whether the top lines have no runs only because their colors were
    /// left out for size, or are not known.
    pub truncated: bool,
}

/// A stretch of one line that has one style: `[start, length, style]`.
/// `start` and `length` count UTF-16 code units of that line, as `NSString`,
/// Java and JavaScript do, and never part a character. `style` is a place in
/// `styles`. A line's runs go from left to right and do not overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StyleRun(pub u32, pub u32, pub u32);

/// One way text is drawn. What is absent is not so: no color is the
/// terminal's own, and the rest are false.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct TextStyle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreground: Option<TextColor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<TextColor>,
    #[serde(skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub dim: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub strikethrough: bool,
    /// The two colors change places, the terminal's own included.
    #[serde(skip_serializing_if = "is_false")]
    pub inverse: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// A color as the program chose it, `{"palette": 2}` or
/// `{"rgb": "#d77757"}`. A phone takes one that is neither for the
/// terminal's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TextColor {
    /// One of the terminal's 256 colors. 0 to 15 are the theme's (black,
    /// red, green, yellow, blue, magenta, cyan, white, then the same
    /// bright), and look as the phone's own theme has them.
    Palette(u8),
    /// `#rrggbb`, in lowercase.
    Rgb(String),
}

/// `GET /v1/agents/{id}/history`: an agent's screen and what is above it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentHistory {
    pub agent_id: String,
    pub text: String,
    /// How `text` is drawn. Null when that is not known: draw the text
    /// plainly. Absent from daemons older than Tempest 0.63.
    #[serde(default)]
    pub colors: Option<TextColors>,
    /// Whether the top of `text` was cut off for size.
    pub truncated: bool,
    /// False when there is more above that could not be read just now.
    pub complete: bool,
}

/// A key `POST /v1/agents/{id}/keys` can press. Any other is refused as
/// `bad_request`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Key {
    Enter,
    Esc,
    Tab,
    ShiftTab,
    Up,
    Down,
    Left,
    Right,
    Space,
    Backspace,
    PageUp,
    PageDown,
    CtrlC,
    #[serde(rename = "0")]
    Digit0,
    #[serde(rename = "1")]
    Digit1,
    #[serde(rename = "2")]
    Digit2,
    #[serde(rename = "3")]
    Digit3,
    #[serde(rename = "4")]
    Digit4,
    #[serde(rename = "5")]
    Digit5,
    #[serde(rename = "6")]
    Digit6,
    #[serde(rename = "7")]
    Digit7,
    #[serde(rename = "8")]
    Digit8,
    #[serde(rename = "9")]
    Digit9,
    Y,
    N,
}

impl Key {
    /// What herdr-core calls it.
    pub fn name(self) -> &'static str {
        match self {
            Key::Enter => "enter",
            Key::Esc => "esc",
            Key::Tab => "tab",
            Key::ShiftTab => "shift+tab",
            Key::Up => "up",
            Key::Down => "down",
            Key::Left => "left",
            Key::Right => "right",
            Key::Space => "space",
            Key::Backspace => "backspace",
            Key::PageUp => "pageup",
            Key::PageDown => "pagedown",
            Key::CtrlC => "ctrl+c",
            Key::Digit0 => "0",
            Key::Digit1 => "1",
            Key::Digit2 => "2",
            Key::Digit3 => "3",
            Key::Digit4 => "4",
            Key::Digit5 => "5",
            Key::Digit6 => "6",
            Key::Digit7 => "7",
            Key::Digit8 => "8",
            Key::Digit9 => "9",
            Key::Y => "y",
            Key::N => "n",
        }
    }
}

/// The body of `POST /v1/agents/{id}/send`: a message from the user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SendRequest {
    /// Made by the phone, new for each thing its user does, and the same
    /// again only to retry one that got no answer: 8 to 64 letters,
    /// digits, `-` and `_`.
    pub request_id: String,
    /// The daemon's run, from an `AgentScreen` or a `snapshot`.
    pub epoch: String,
    /// What to type. Enter is pressed after it.
    pub text: String,
}

/// The body of `POST /v1/agents/{id}/keys`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeyRequest {
    /// As in `SendRequest`.
    pub request_id: String,
    /// As in `SendRequest`.
    pub epoch: String,
    /// The `screen` of the `AgentScreen` the user was looking at.
    pub screen: String,
    pub key: Key,
}

/// The body of `POST /v1/agents/{id}/interrupt`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InterruptRequest {
    /// As in `SendRequest`.
    pub request_id: String,
    /// As in `SendRequest`.
    pub epoch: String,
}

/// The reply to `send`, `keys` and `interrupt`: it was done.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InputReply {
    pub request_id: String,
    /// Whether it had been done already, for an earlier request with this
    /// id. Nothing was typed this time.
    pub repeated: bool,
    /// For `interrupt`, whether the agent was seen to stop; null when it
    /// does not report its status, and for the others.
    #[serde(default)]
    pub stopped: Option<bool>,
}

/// The body of `POST /v1/agents/{id}/seen`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SeenRequest {
    /// The `turn` of the `AgentScreen` the user looked at.
    pub turn: u64,
}

/// The reply to `POST /v1/agents/{id}/seen`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SeenReply {
    pub agent_id: String,
    /// The last turn marked as seen now.
    pub seen_turn: u64,
}

/// `GET /v1/launch-options`: what there is to start work with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOptions {
    /// Tempest's repositories, where worktrees can be made.
    pub repositories: Vec<Repository>,
    /// The agents installed on this Mac.
    pub agents: Vec<AgentOption>,
}

/// A repository Tempest has.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    /// The `repoId` of its worktrees.
    pub id: String,
    pub name: String,
    pub path: String,
    /// `git` or `jj`. Other words may appear.
    pub vcs: String,
}

/// An agent installed on this Mac.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentOption {
    pub kind: AgentKind,
    pub name: String,
    /// Why it cannot be started from a phone, as the error kind that would
    /// give (`bypass_refused`); null when it can. A value the phone does not
    /// know means it cannot.
    pub refused: Option<String>,
    /// The same for people.
    pub message: Option<String>,
    /// Whether it takes the mode `plan`.
    pub plan_mode: bool,
    /// The efforts it takes. Empty when it takes none.
    pub efforts: Vec<String>,
    /// Models to suggest. Another may be typed. Empty when the agent did
    /// not say which it has.
    pub models: Vec<ModelOption>,
}

/// A model to suggest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    /// What `model` takes.
    pub id: String,
    pub name: String,
    /// The efforts this model takes, when they are not the agent's; null
    /// when they are.
    pub efforts: Option<Vec<String>>,
}

/// How an agent started from a phone begins. There is no other: any other
/// word is refused as `bad_request`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum StartMode {
    /// As the user's own settings have it, but never without permission
    /// checks.
    #[default]
    Normal,
    /// Planning, for an agent with `planMode`.
    Plan,
}

/// An agent to start.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentStart {
    pub kind: AgentKind,
    /// `normal` when absent.
    #[serde(default)]
    pub mode: StartMode,
    /// A `ModelOption`'s `id`, or another name; the agent's default when
    /// null.
    #[serde(default)]
    pub model: Option<String>,
    /// One of the `efforts` on offer; the agent's default when null.
    #[serde(default)]
    pub effort: Option<String>,
    /// What to ask of it first, as if typed on the Mac.
    #[serde(default)]
    pub prompt: Option<String>,
}

/// The body of `POST /v1/agents`: start an agent in a worktree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRequest {
    /// As in `SendRequest`.
    pub request_id: String,
    /// The daemon's run, from a `snapshot` or an `AgentScreen`.
    pub epoch: String,
    /// The `id` of a `Worktree` on this Mac.
    pub worktree_id: String,
    pub agent: AgentStart,
}

/// The body of `POST /v1/worktrees`: make a worktree, with an agent in it
/// if `agent` is there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorktreeRequest {
    /// As in `SendRequest`.
    pub request_id: String,
    /// As in `LaunchRequest`.
    pub epoch: String,
    /// The `id` of a `Repository`.
    pub repo_id: String,
    /// Its folder's name: letters, digits, `-` and `_`.
    pub name: String,
    /// What the sidebar calls it, if not its name.
    #[serde(default)]
    pub title: Option<String>,
    /// The branch it has out; when null, a new one called what it is.
    #[serde(default)]
    pub branch: Option<BranchChoice>,
    #[serde(default)]
    pub agent: Option<AgentStart>,
}

/// The branch of a new worktree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BranchChoice {
    pub name: String,
    /// Whether the repository has it already, here or on a remote.
    /// Otherwise it is made.
    #[serde(default)]
    pub existing: bool,
}

/// How far a start has come. A phone treats a value it does not know as
/// `working`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum StartState {
    /// Still going on: send the same request again to wait for it.
    Working,
    Done,
}

/// The reply to `POST /v1/agents` and `POST /v1/worktrees`. What failed
/// altogether is an `ErrorReply` instead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartReply {
    pub request_id: String,
    /// Whether an earlier request with this id began it. Nothing was
    /// started for this one.
    pub repeated: bool,
    pub state: StartState,
    /// The worktree, as the list has it now; null while `working`, or when
    /// it has gone since.
    pub worktree: Option<Worktree>,
    /// The agent's id, once it has been started.
    pub agent_id: Option<String>,
    /// The agent, as the list has it now; null if the list has yet to hear
    /// of it.
    pub agent: Option<Agent>,
    /// Why the agent asked for did not start, though the worktree was made.
    pub agent_error: Option<ApiError>,
    /// For people: what did not go as it should, such as a prepare script
    /// that failed.
    pub notes: Vec<String>,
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
    /// `herdr_core_unavailable`, `internal`, and with reading and
    /// answering an agent `agent_not_found`, `not_an_agent`,
    /// `agent_not_running`, `agent_changed`, `agent_needs_input`,
    /// `shell_input_off`, `screen_changed`, `epoch_changed`,
    /// `request_id_reused`, `delivery_unknown`, `multiline_unsafe`,
    /// `host_unreachable`, `herdr_core_too_old`, and with starting work
    /// `repository_not_found`, `worktree_not_found`, `branch_not_found`,
    /// `worktree_exists`, `create_failed`, `agent_not_available`,
    /// `bypass_refused`, `launch_failed`, `host_not_supported`. More kinds
    /// may be added; treat an unknown one as `internal`.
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

/// `GET /v1/notifications`, and the answer to changing them: what the user
/// wants to be told about, on every phone alike, and whether it can work
/// on this Mac.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Notifications {
    /// Off until somebody turns them on from a phone.
    pub on: bool,
    /// When an agent waits at a prompt or a question.
    pub needs_input: bool,
    /// When an agent finished a turn.
    pub finished: bool,
    /// When an agent's program ended by itself.
    pub exited: bool,
    pub quiet_hours: QuietHours,
    /// Why notifications cannot work on this Mac now; null when they can.
    pub unavailable: Option<NotificationsUnavailable>,
    /// The same for people, when there is more to say.
    pub message: Option<String>,
    /// Which key they are sealed with now. A phone that has another, or
    /// none, fetches it (`GET /v1/notifications/key`). Null until a phone
    /// first has.
    pub key_id: Option<String>,
    /// The name of a record zone in the Mac's own private iCloud database.
    /// A phone that finds no zone of that name in its own is signed in to
    /// another Apple ID. Null while it has not been made.
    pub marker: Option<String>,
}

/// When nothing is sent. What is still true when they end is then sent as
/// one notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuietHours {
    pub on: bool,
    /// `HH:MM`, in `time_zone`.
    pub start: String,
    /// `HH:MM`. Earlier than `start` means the next morning.
    pub end: String,
    /// The phone's own time zone, such as `Europe/Amsterdam`. Without one,
    /// the Mac's.
    #[serde(default)]
    pub time_zone: Option<String>,
}

/// Why notifications cannot work. More may be added; treat an unknown one
/// as `unknown`, and show `message`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum NotificationsUnavailable {
    /// This Tempest is not signed for iCloud, as a development build is not.
    NotInThisBuild,
    /// The Mac is not signed in to iCloud.
    NoAccount,
    /// It is, but iCloud wants something of its user first.
    AccountNeedsAttention,
    /// Parental controls or a work profile forbid it.
    Restricted,
    /// iCloud refused: its storage is full, say. See `message`.
    Refused,
    /// iCloud cannot be reached, or asks to wait. What waits is sent later.
    Unreachable,
    /// Not found out yet.
    Unknown,
}

/// `POST /v1/notifications`: what to change. What is left out stays.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct NotificationsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_input: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exited: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
}

/// `GET /v1/notifications/key`: what opens this Mac's notifications. A
/// secret: for the Keychain, never for a log.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationKey {
    /// Names the key in each sealed text.
    pub key_id: String,
    /// 32 bytes, in base64.
    pub key: String,
}

impl std::fmt::Debug for NotificationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationKey").field("key_id", &self.key_id).finish_non_exhaustive()
    }
}

/// `GET /v1/notifications/log`: the last notifications, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationLog {
    pub notices: Vec<LoggedNotice>,
}

/// What became of one notification, and when by the Mac's clock. Nothing
/// says what it was about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoggedNotice {
    /// The record's name, which the push names too.
    pub id: String,
    pub decided_at: u64,
    pub written_at: Option<u64>,
    pub withdrawn_at: Option<u64>,
    /// How many times writing it was tried.
    pub attempts: u32,
    pub outcome: NoticeOutcome,
}

/// More may be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum NoticeOutcome {
    /// Not written yet.
    Waiting,
    /// In the database, as far as the daemon knows.
    Written,
    /// It was, and has been taken back.
    Withdrawn,
    /// Dealt with before it was written, or taken into a later one.
    NotNeeded,
    /// Given up, since it no longer mattered.
    TooOld,
    /// iCloud would not have it.
    Refused,
}

/// What the sealed text of a notification opens to. It travels through
/// iCloud, never through this API, and is here so that both sides agree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    /// The name of the record it was put in.
    pub id: String,
    /// When it was sealed, by the Mac's clock.
    pub sent_at: u64,
    pub title: String,
    pub body: String,
    /// The agents it is about, the most urgent first: at most eight.
    pub agents: Vec<NoticeAgent>,
    /// How many more there are.
    pub more: u32,
    /// Whether it takes the place of one sent a moment ago, and so need
    /// make no sound.
    pub update: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NoticeAgent {
    /// The agent's id, as in `GET /v1/agents`.
    pub id: String,
    pub kind: NoticeKind,
    /// When it began to wait, or ended.
    pub at: u64,
    pub worktree_id: Option<String>,
}

/// What an agent is to be noticed for. More may be added; an unknown one is
/// shown by the notification's own words.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum NoticeKind {
    NeedsInput,
    Finished,
    Exited,
}
