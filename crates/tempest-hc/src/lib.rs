//! A client for herdr-core (`hc`), the daemon that hosts Tempest's
//! terminals so they outlive the app. See `docs/herdr-core-spike.md` for why.
//!
//! One connection carries everything: JSON-RPC calls on channel 0, and one
//! further channel per attached terminal for its raw bytes. A reader thread
//! owns the receiving side and hands replies, stream bytes and events to
//! whoever is waiting for them. Calls block, so make them off the main
//! thread; writing to an attached terminal does not wait for anything.

pub mod labels;
mod process;
mod spoilt;
pub mod windows;
mod wire;

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};

pub use process::{ancestry, is_shell_name};
pub use spoilt::Spoilt;
pub use windows::WindowsMachine;
use wire::{CLOSE, CREDIT, DATA, FOCUS, RESIZE};

/// How long a call waits for its reply.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a terminal that has been read may take to say that it can be
/// watched, when both were asked for at once.
const WATCHED_WITHIN: Duration = Duration::from_millis(250);
/// Dialling another machine is a login over the network.
const MACHINE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum HcError {
    /// `hc` is not installed, or its core could not be started or reached.
    #[error("herdr-core is unavailable: {0}")]
    Unavailable(String),
    /// The connection to the core was lost.
    #[error("the connection to herdr-core was lost")]
    Disconnected,
    /// No answer came in time. That does not say that nothing was done: the
    /// request may have been carried out, or be yet.
    #[error("herdr-core did not answer {0} in time")]
    Timeout(String),
    /// The core refused the call. `kind` is its stable error kind, such as
    /// `not_found` or `blocked`.
    #[error("{message}")]
    Refused { kind: String, message: String },
}

impl HcError {
    /// The core's stable name for a refusal, if this is one.
    pub fn kind(&self) -> Option<&str> {
        match self {
            HcError::Refused { kind, .. } => Some(kind),
            _ => None,
        }
    }

    /// Whether the core may have done what it was asked all the same: no
    /// answer came, or none that this version can read.
    pub fn may_be_done(&self) -> bool {
        /// How the core words it when nothing was sent to a machine.
        const NOT_SENT: [&str; 4] =
            [" is unreachable", "still connecting to ", " needs a login", " is not connected"];
        match self {
            HcError::Unavailable(_) => false,
            HcError::Disconnected | HcError::Timeout(_) => true,
            HcError::Refused { kind, message } => match kind.as_str() {
                "unreadable" => true,
                // A line to a machine that was lost during the call, or one that
                // was down before it. Only the words tell them apart.
                "unavailable" => {
                    message.contains("during the call")
                        || !NOT_SENT.iter().any(|words| message.contains(words))
                }
                _ => false,
            },
        }
    }
}

/// A status a program reported through OSC 7501.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Status {
    /// idle, working, done, blocked or error.
    pub state: String,
    /// permission, question or auth, when blocked and the program said.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub progress: Option<u8>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub msg: String,
}

/// What runs in a terminal's foreground right now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Foreground {
    pub pid: u32,
    pub name: String,
    /// The program and its arguments, as the machine has them.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
}

impl Foreground {
    /// Whether this is a shell waiting at its prompt. One that was given a
    /// script or a command (`bash build.sh`, `sh -c make`) is running it,
    /// under the shell's own name.
    pub fn is_shell_at_prompt(&self) -> bool {
        if !is_shell_name(&self.name) {
            return false;
        }
        let mut args = self.argv.iter().skip(1).map(String::as_str);
        while let Some(arg) = args.next() {
            // An option not known to take the next one leaves it to be looked
            // at: better to call a prompt busy than a command a prompt.
            let takes_the_next = matches!(
                arg,
                "-o" | "-O" | "--rcfile" | "--init-file" | "--config" | "--env-config"
            );
            let runs_something = match arg.strip_prefix('-') {
                None => true,
                Some(long) if long.starts_with('-') => long.starts_with("-command"),
                Some(letters) => letters.contains(['c', 'C']),
            };
            if runs_something {
                return false;
            }
            if takes_the_next {
                args.next();
            }
        }
        true
    }
}

/// A terminal as the core describes it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct HcTerminal {
    /// `t7`, the name to use in every other call.
    pub address: String,
    #[serde(default)]
    pub name: Option<String>,
    /// `live` or `finished`.
    pub state: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub cwd: String,
    /// What it was started with. The shell the core chose, for one started
    /// with an empty [`RunParams::argv`].
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub status: Option<Status>,
    /// Goes up each time the program stops working: a turn ended.
    #[serde(default)]
    pub turn: u64,
    /// When the status last changed, in milliseconds since the epoch.
    #[serde(default)]
    pub status_ms: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// The signal that ended it, if one did.
    #[serde(default)]
    pub signal: Option<i32>,
    /// Why it finished: `exited` by itself, `killed`, or `server_stop`.
    #[serde(default)]
    pub reason: Option<String>,
    /// When it finished, in milliseconds since the epoch.
    #[serde(default)]
    pub finished_ms: Option<u64>,
    #[serde(default)]
    pub foreground: Option<Foreground>,
    #[serde(default)]
    pub created_ms: u64,
}

impl HcTerminal {
    pub fn is_live(&self) -> bool {
        self.state == "live"
    }

    /// What the program was last said to be doing: idle, working, done,
    /// blocked or error. Usually the core's own status; the hook helper's
    /// label instead, where it could not reach the terminal and its word
    /// is the later one.
    pub fn reported_state(&self) -> Option<&str> {
        let own = self.status.as_ref().map(|status| status.state.as_str());
        match self.labelled_state() {
            Some((at, state)) if own.is_none() || at > self.status_ms.unwrap_or(0) => Some(state),
            _ => own,
        }
    }

    /// The status the hook helper left in the labels, and when.
    pub fn labelled_state(&self) -> Option<(u64, &str)> {
        labelled_state(|key| self.labels.get(key).map(String::as_str))
    }
}

/// The hook helper's status among some labels, and when it was left.
pub fn labelled_state<'a>(label: impl Fn(&str) -> Option<&'a str>) -> Option<(u64, &'a str)> {
    let status = label(labels::STATUS)?;
    let state = status.split_once(':').map_or(status, |(state, _)| state);
    let at = label(labels::STATUS_AT).and_then(|at| at.parse().ok()).unwrap_or(0);
    (!state.is_empty()).then_some((at, state))
}

/// What to start.
#[derive(Clone, Debug, Default)]
pub struct RunParams {
    /// Program and arguments. Empty starts the machine's shell.
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    /// Laid over the core's own login environment.
    pub env: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    /// Another machine to run it on (see [`HcClient::machines`]); its
    /// address is then `machine/t7`. `cwd` and `env` are that machine's.
    pub on: Option<String>,
}

/// Another machine this core reaches, over ssh or a command, and its
/// line now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Machine {
    /// What this core calls it: `rohan` in `rohan/t7`.
    pub name: String,
    /// How it is reached: an ssh target, or (`via`) a command.
    pub target: String,
    /// The remote core's permanent random id.
    #[serde(default)]
    pub id: String,
    /// What that machine calls itself.
    #[serde(default)]
    pub host: String,
    /// Its hc version when last seen.
    #[serde(default)]
    pub version: String,
    /// connecting, connected, needs_login or unreachable. Empty if the core did
    /// not say.
    #[serde(default)]
    pub state: String,
    /// Why it is not connected, when the core knows.
    #[serde(default)]
    pub why: Option<String>,
    #[serde(default)]
    pub via: bool,
    #[serde(default)]
    pub temporary: bool,
}

impl Machine {
    pub fn is_connected(&self) -> bool {
        self.connection() == Some(true)
    }

    /// Whether it is connected. None if the core did not say, or gave a state
    /// that this version does not know.
    pub fn connection(&self) -> Option<bool> {
        match self.state.as_str() {
            "connected" => Some(true),
            "connecting" | "needs_login" | "unreachable" => Some(false),
            _ => None,
        }
    }
}

/// The machines herdr-core said it has, as far as this version can read them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MachineList {
    pub machines: Vec<Machine>,
    /// Those left out of `machines`, as this version cannot read them or their name
    /// is blank, which is no machine's name: the name of each, if it has one that
    /// can be read.
    pub unread: Vec<Option<String>>,
}

impl MachineList {
    /// `Err` if there is no list in the answer. One machine that cannot be read
    /// does not keep the others from being used.
    fn read(answer: &Value) -> Result<Self, HcError> {
        let entries = answer["machines"].as_array().ok_or_else(Self::not_said)?;
        let mut list = Self::default();
        for entry in entries {
            let name = entry["name"].as_str().filter(|name| !name.trim().is_empty());
            match HcClient::machine(entry.clone()) {
                Ok(machine) if name.is_some() => list.machines.push(machine),
                _ => list.unread.push(name.map(str::to_owned)),
            }
        }
        Ok(list)
    }

    /// The machine called `name`, if there is one. `Err` if that cannot be told,
    /// as it may be one of those left out.
    pub fn named(&self, name: &str) -> Result<Option<&Machine>, HcError> {
        let found = self.machines.iter().find(|machine| machine.name == name);
        let is_it = |unread: &Option<String>| unread.as_deref().is_none_or(|it| it == name);
        if found.is_none() && self.unread.iter().any(is_it) {
            return Err(Self::not_said());
        }
        Ok(found)
    }

    /// Not of the kind `unreadable`, which says that what was asked for may have
    /// been done ([`HcError::may_be_done`]): the machines are also asked for
    /// before something else is, which is then not sent.
    fn not_said() -> HcError {
        HcError::Refused {
            kind: "machines_unreadable".into(),
            message: "herdr-core did not say which hosts are connected".into(),
        }
    }
}

/// What a program run without a terminal left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// Its exit code; none when a signal ended it or it ran out of time.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    /// True if stdout or stderr exceeded herdr-core's cap (8 MB / 1 MB).
    pub truncated: bool,
}

/// A text file read through herdr-core's `file.read`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileReadOutput {
    pub text: String,
    /// First and last line returned (1-based; `last < first` for an empty file).
    pub first: usize,
    pub last: usize,
    /// Total lines in the file.
    pub lines: usize,
}

impl FileReadOutput {
    /// Whether the file was too large for one read (herdr-core caps at 8 MB).
    pub fn is_truncated(&self) -> bool {
        self.lines > 0 && self.last < self.lines
    }
}

impl ExecOutput {
    pub fn succeeded(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    /// What it printed, as text, without the line end.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_owned()
    }
}

/// Receives an attached terminal's stream. Called on the reader thread, so
/// both methods must return quickly.
pub trait AttachSink: Send + 'static {
    /// The first paint, then the program's raw output.
    fn data(&mut self, bytes: &[u8]);
    /// The stream is over. `reason` is the core's, such as
    /// `{"reason":"exited","exit_code":0}`; null if the connection dropped.
    fn closed(&mut self, reason: Value);
    /// The terminal is this size, and a whole repaint at it follows. Only
    /// a watcher that asked for it ([`HcClient::watch`]) is told.
    fn resized(&mut self, _cols: u16, _rows: u16) {}
}

/// A change the core announced.
#[derive(Clone, Debug, PartialEq)]
pub struct HcEvent {
    pub seq: u64,
    /// created, finished, removed, status, turn, title, labels, size,
    /// foreground, lost, restarted, keep or doc.
    pub kind: String,
    pub terminal: Option<String>,
    pub data: Value,
}

/// What an event subscriber is told.
#[derive(Clone, Debug, PartialEq)]
pub enum HcNotice {
    Event(HcEvent),
    /// The subscriber fell behind, or the connection dropped: everything it
    /// knows may be stale and should be listed again.
    Resync,
}

type EventHandler = Box<dyn FnMut(HcNotice) + Send>;

enum Pending {
    Call(mpsc::Sender<Result<Value, HcError>>),
    /// An attach, whose sink must be in place before the reply is handed
    /// back, because stream frames may follow it in the same read.
    Attach(mpsc::Sender<Result<Value, HcError>>, Box<dyn AttachSink>),
    /// A subscription, whose event channel must be known before the reply
    /// is handed back, for the same reason.
    Subscribe(mpsc::Sender<Result<Value, HcError>>),
    /// A call that gave up waiting. If its reply opens a stream after all,
    /// nobody holds it, so it is closed at once.
    Abandoned,
}

/// A call that was sent, and where its answer comes.
struct Asked {
    id: u64,
    method: String,
    answer: mpsc::Receiver<Result<Value, HcError>>,
}

struct Inner {
    /// The release of the core at the other end, if it could be told.
    version: Option<[u32; 3]>,
    writer: Mutex<UnixStream>,
    pending: Mutex<HashMap<u64, Pending>>,
    streams: Mutex<HashMap<u32, Box<dyn AttachSink>>>,
    events: Mutex<Option<EventHandler>>,
    /// The channel event notifications arrive on, once subscribed.
    events_channel: AtomicU64,
    next_id: AtomicU64,
    closed: AtomicBool,
    /// What machines were found to run, by name, each with its core's id: a
    /// name can be given to another machine.
    systems: Mutex<HashMap<String, (String, System)>>,
}

/// What a machine runs, as far as it matters to what can be run there.
#[derive(Clone)]
enum System {
    /// It has a `/bin/sh` of its own.
    Posix,
    Windows(WindowsMachine),
}

impl Inner {
    /// A machine that was taken for a Windows one is to be asked again.
    fn forget_windows(&self, machine: &str) {
        let mut systems = self.systems.lock();
        if let Some((_, System::Windows(_))) = systems.get(machine) {
            systems.remove(machine);
        }
    }

    fn send(&self, frame: &[u8]) -> Result<(), HcError> {
        self.write(&mut self.writer.lock(), frame)
    }

    /// A write that fails is the end of the connection, though the reader can
    /// still have answers to hand over that came before.
    fn write(&self, writer: &mut UnixStream, frame: &[u8]) -> Result<(), HcError> {
        writer.write_all(frame).map_err(|_| {
            self.closed.store(true, Ordering::Release);
            HcError::Disconnected
        })
    }

    /// [`Self::send`], unless it is `until` before the frame can be sent. That
    /// is looked at with the connection in hand, since other threads' frames
    /// can take a while. False if the time was up, and nothing was sent.
    fn send_before(&self, until: Instant, frame: &[u8]) -> Result<bool, HcError> {
        let Some(mut writer) = self.writer.try_lock_until(until) else {
            return Ok(false);
        };
        if Instant::now() >= until {
            return Ok(false);
        }
        self.write(&mut writer, frame).map(|()| true)
    }

    /// Fail everything that is waiting; the connection is gone.
    fn fail_all(&self) {
        self.closed.store(true, Ordering::Release);
        for (_, pending) in self.pending.lock().drain() {
            match pending {
                Pending::Call(reply) => drop(reply.send(Err(HcError::Disconnected))),
                Pending::Attach(reply, _) | Pending::Subscribe(reply) => {
                    drop(reply.send(Err(HcError::Disconnected)))
                }
                Pending::Abandoned => {}
            }
        }
        for (_, mut sink) in self.streams.lock().drain() {
            sink.closed(Value::Null);
        }
        if let Some(handler) = self.events.lock().as_mut() {
            handler(HcNotice::Resync);
        }
    }

    fn handle_message(&self, message: Value) {
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let Some(pending) = self.pending.lock().remove(&id) else {
                return;
            };
            let result = match message.get("error") {
                Some(error) => Err(HcError::Refused {
                    kind: error["data"]["kind"].as_str().unwrap_or("error").to_owned(),
                    message: error["message"]
                        .as_str()
                        .unwrap_or("herdr-core refused the call")
                        .to_owned(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            match pending {
                Pending::Call(reply) => drop(reply.send(result)),
                Pending::Attach(reply, sink) => {
                    if let Some(channel) = result.as_ref().ok().and_then(|r| r["channel"].as_u64())
                    {
                        self.streams.lock().insert(channel as u32, sink);
                    }
                    let _ = reply.send(result);
                }
                Pending::Subscribe(reply) => {
                    if let Some(channel) = result.as_ref().ok().and_then(|r| r["channel"].as_u64())
                    {
                        self.events_channel.store(channel, Ordering::Release);
                    }
                    let _ = reply.send(result);
                }
                Pending::Abandoned => {
                    if let Some(channel) = result.as_ref().ok().and_then(|r| r["channel"].as_u64())
                    {
                        let _ = self.send(&wire::frame(channel as u32, CLOSE, &[]));
                    }
                }
            }
            return;
        }
        let notice = match message.get("method").and_then(Value::as_str) {
            Some("event") => {
                let params = &message["params"];
                HcNotice::Event(HcEvent {
                    seq: params["seq"].as_u64().unwrap_or(0),
                    kind: params["type"].as_str().unwrap_or_default().to_owned(),
                    terminal: params["terminal"].as_str().map(str::to_owned),
                    data: params.get("data").cloned().unwrap_or(Value::Null),
                })
            }
            Some("missed") => HcNotice::Resync,
            _ => return,
        };
        if let Some(handler) = self.events.lock().as_mut() {
            handler(notice);
        }
    }

    fn read_loop(&self, mut reader: BufReader<UnixStream>) {
        let mut events: Vec<u8> = Vec::new();
        while let Some(frame) = wire::read_frame(&mut reader) {
            match (frame.channel, frame.kind) {
                (0, DATA) => {
                    if let Ok(message) = serde_json::from_slice(&frame.payload) {
                        self.handle_message(message);
                    }
                }
                (channel, DATA) => {
                    if channel as u64 == self.events_channel.load(Ordering::Acquire) {
                        // In framed mode, events have a channel of their own:
                        // a stream of JSON messages, one per line. A frame may
                        // hold several, or end part-way through one.
                        events.extend_from_slice(&frame.payload);
                        while let Some(end) = events.iter().position(|&byte| byte == b'\n') {
                            let line: Vec<u8> = events.drain(..=end).collect();
                            if let Ok(message) = serde_json::from_slice(&line) {
                                self.handle_message(message);
                            }
                        }
                    } else if let Some(sink) = self.streams.lock().get_mut(&channel) {
                        sink.data(&frame.payload);
                    }
                    // Tell the core these bytes are consumed, so it keeps sending.
                    let consumed = (frame.payload.len() as u32).to_le_bytes();
                    if self.send(&wire::frame(channel, CREDIT, &consumed)).is_err() {
                        break;
                    }
                }
                (channel, RESIZE) => {
                    if let (Some(sink), [c0, c1, r0, r1]) =
                        (self.streams.lock().get_mut(&channel), frame.payload.as_slice())
                    {
                        sink.resized(
                            u16::from_le_bytes([*c0, *c1]),
                            u16::from_le_bytes([*r0, *r1]),
                        );
                    }
                }
                (channel, CLOSE) => {
                    if let Some(mut sink) = self.streams.lock().remove(&channel) {
                        sink.closed(serde_json::from_slice(&frame.payload).unwrap_or(Value::Null));
                    }
                }
                _ => {}
            }
        }
        self.fail_all();
    }
}

/// The state directory core uses for a session.
fn state_dir(session: &str) -> PathBuf {
    let home = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
    });
    home.join("herdr-core").join(session)
}

/// The herdr-core session a build keeps its terminals in when nothing
/// says otherwise: `tempest` for a released build (`TEMPEST_CHANNEL=stable`
/// at compile time, as `scripts/bundle.sh` sets it), and one of its own for
/// a development build, so that the two never share terminals.
pub fn default_session() -> &'static str {
    match option_env!("TEMPEST_CHANNEL") {
        Some("stable") => "tempest",
        _ => "tempest3-dev",
    }
}

/// The session to use: `TEMPEST_HC_SESSION` if set; else one of its own
/// for a data directory that is not the usual one; else the default.
pub fn session_name() -> String {
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    // The directory as it really is: the same place written two ways
    // (a `.` in it, a link to it) is the same set of terminals.
    let config_dir = var("TEMPEST_CONFIG_DIR").map(|dir| real_path(&dir));
    // The usual directory as it really is too: it may itself be a link.
    let usual = var("HOME").map(|home| {
        real_path(&format!("{}/.config/{}", home.trim_end_matches('/'), default_session()))
    });
    session_for(var("TEMPEST_HC_SESSION"), config_dir, usual)
}

/// The default herdr-core session for a specific Tempest data directory,
/// computed strictly from `config_dir` and this build's channel — ignoring any
/// caller `TEMPEST_HC_SESSION` environment override.
pub fn session_name_for_config_dir(config_dir: &Path) -> String {
    let dir = real_path(&config_dir.to_string_lossy());
    let usual = std::env::var("HOME").ok().filter(|value| !value.is_empty()).map(|home| {
        real_path(&format!("{}/.config/{}", home.trim_end_matches('/'), default_session()))
    });
    session_for(None, Some(dir), usual)
}

/// A directory's path as it really is, whether or not the directory has
/// been made yet: the same before and after, so that the name taken from
/// it does not change when the app first writes its settings there.
fn real_path(dir: &str) -> String {
    let path = Path::new(dir);
    if let Ok(real) = std::fs::canonicalize(path) {
        return real.to_string_lossy().into_owned();
    }
    // Not there yet: the nearest part of it that is, and the rest as
    // written, less the parts that mean "here".
    let mut rest = Vec::new();
    let mut there = path;
    loop {
        match (there.parent(), there.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                there = parent;
                if let Ok(real) = std::fs::canonicalize(there) {
                    let whole = rest.iter().rev().fold(real, |path, name| path.join(name));
                    return whole.to_string_lossy().into_owned();
                }
            }
            _ => return dir.to_owned(),
        }
    }
}

/// Two data directories are two sets of terminals: were they to share a
/// session, stopping the sessions of one would end the other's.
fn session_for(named: Option<String>, config_dir: Option<String>, usual: Option<String>) -> String {
    if let Some(named) = named {
        return named;
    }
    let usual = usual.as_deref().map(|usual| usual.trim_end_matches('/'));
    match config_dir {
        Some(dir) if Some(dir.trim_end_matches('/')) != usual => {
            // FNV-1a: the name only has to be the same every time.
            let hash =
                dir.trim_end_matches('/').bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
                });
            format!("tempest3-{:08x}", hash as u32)
        }
        _ => default_session().to_owned(),
    }
}

/// Where core listens for a session, by its documented rules: `HC_SOCKET`
/// if set; else under `$XDG_RUNTIME_DIR/herdr-core/`; else under
/// `/run/user/<uid>/herdr-core/` if that exists; else in the state directory.
pub fn socket_path(session: &str) -> PathBuf {
    if let Some(explicit) = std::env::var_os("HC_SOCKET").filter(|path| !path.is_empty()) {
        return PathBuf::from(explicit);
    }
    let name = format!("{session}.sock");
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(runtime).join("herdr-core").join(name);
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let run_user = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    if run_user.is_dir() {
        return run_user.join("herdr-core").join(name);
    }
    state_dir(session).join(name)
}

/// Where a test's own core for `session` listens: inside its scratch
/// state directory (`XDG_STATE_HOME=state_home`). Tests give core this as
/// `HC_SOCKET`, since without it core would choose `/run/user/<uid>` on
/// Linux, beside the user's own sessions, whatever `XDG_STATE_HOME` says.
pub fn scratch_socket(state_home: &Path, session: &str) -> PathBuf {
    state_home.join("herdr-core").join(session).join(format!("{session}.sock"))
}

/// Environment variable that turns missing or too-old `hc` test skips into
/// hard failures. Set in CI so `hc`-dependent tests never silently pass by
/// returning early.
pub const REQUIRE_HC_ENV: &str = "TEMPEST_REQUIRE_HC";

/// Whether [`REQUIRE_HC_ENV`] (`TEMPEST_REQUIRE_HC`) is set to a truthy value,
/// requiring `hc`-dependent tests to fail instead of skipping.
pub fn hc_required() -> bool {
    hc_required_from(std::env::var(REQUIRE_HC_ENV).ok().as_deref())
}

fn hc_required_from(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "TRUE" | "yes" | "YES"))
}

/// Find `hc` on `PATH` for a test. Returns `None` so local runs without `hc`
/// can skip, unless [`REQUIRE_HC_ENV`] (`TEMPEST_REQUIRE_HC=1`) is set, in
/// which case a missing `hc` panics instead of skipping.
pub fn find_hc_for_test() -> Option<PathBuf> {
    find_hc_for_test_in(&std::env::var("PATH").unwrap_or_default(), hc_required())
}

fn find_hc_for_test_in(search_path: &str, required: bool) -> Option<PathBuf> {
    let found = find_hc(search_path);
    if found.is_none() && required {
        panic!(
            "{REQUIRE_HC_ENV} is set, but `hc` was not found on PATH ({search_path:?}); \
             refusing to skip hc-dependent test"
        );
    }
    found
}

/// Whether the `hc` a test would start is older than `needed`, the first
/// release that does what the test is about. Says so, for a test to be skipped
/// as it is without `hc`. A version that cannot be told is not taken for an old
/// one: the test is run.
///
/// When [`REQUIRE_HC_ENV`] (`TEMPEST_REQUIRE_HC=1`) is set, a missing,
/// unrunnable, unparseable, or older `hc` panics instead of skipping.
pub fn skipped_for_old_hc(needed: [u32; 3]) -> bool {
    skipped_for_old_hc_in(needed, &std::env::var("PATH").unwrap_or_default(), hc_required())
}

fn skipped_for_old_hc_in(needed: [u32; 3], search_path: &str, required: bool) -> bool {
    let [major, minor, patch] = needed;
    let Some(hc) = find_hc_for_test_in(search_path, required) else {
        return false;
    };
    let output = match Command::new(&hc).arg("--version").output() {
        Ok(output) => output,
        Err(error) => {
            if required {
                panic!(
                    "{REQUIRE_HC_ENV} is set, but `{} --version` failed to run: {error}",
                    hc.display()
                );
            }
            return false;
        }
    };
    let said = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        if required {
            panic!(
                "{REQUIRE_HC_ENV} is set, but `{} --version` exited with {}",
                hc.display(),
                output.status
            );
        }
        return false;
    }
    let Some(version) = hc_version(&said) else {
        if required {
            panic!(
                "{REQUIRE_HC_ENV} is set, but could not parse `hc --version` output from {}",
                hc.display()
            );
        }
        return false;
    };
    let is_old = version < needed;
    if is_old {
        let [cur_major, cur_minor, cur_patch] = version;
        if required {
            panic!(
                "{REQUIRE_HC_ENV} is set, but `hc` at {} is too old: needs {major}.{minor}.{patch} or later, found {cur_major}.{cur_minor}.{cur_patch}",
                hc.display()
            );
        }
        eprintln!(
            "skipped: needs hc {major}.{minor}.{patch} or later, not hc {cur_major}.{cur_minor}.{cur_patch}"
        );
    }
    is_old
}

/// The version in what `hc --version` prints: `hc 0.1.22`.
fn hc_version(said: &str) -> Option<[u32; 3]> {
    version_numbers(said.trim().strip_prefix("hc ")?)
}

/// The first core that withdraws a waiting `terminal.send` when whoever sent
/// it hangs up.
const WITHDRAWS_FROM: [u32; 3] = [0, 1, 20];

/// [`HcClient::withdraws_on_hang_up`], for a core reached some other way that
/// says it is of `version`.
pub fn version_withdraws_on_hang_up(version: &str) -> bool {
    version_numbers(version).is_some_and(|version| version >= WITHDRAWS_FROM)
}

/// The numbers of a version: `0.1.22`.
fn version_numbers(version: &str) -> Option<[u32; 3]> {
    // Without what can follow the numbers, as in `0.2.0-beta.1`.
    let numbers = version.split(['-', '+', ' ']).next()?;
    let numbers: Vec<u32> = numbers.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    numbers.try_into().ok()
}

/// A herdr-core of a test's own, in a scratch state directory, that is
/// stopped when this is dropped: when the test ends, and also when it
/// panics. A core is a daemon, so one that is not stopped outlives the
/// test, and once the scratch directory is deleted nothing can reach its
/// socket to stop it. Make this after the directory, so that it is dropped
/// first.
pub struct ScratchCore {
    hc: PathBuf,
    session: String,
    state_home: PathBuf,
    /// For a far core: the local core whose link reaches it, stopped first.
    local: Option<Box<ScratchCore>>,
}

impl ScratchCore {
    /// Start a core named `session` with `state_home` as its
    /// `XDG_STATE_HOME`, and wait until it takes connections.
    pub fn start(hc: &Path, session: &str, state_home: &Path) -> Result<ScratchCore, String> {
        let core = ScratchCore::watch(hc, session, state_home);
        let started = core
            .command()
            .args(["server", "start"])
            .output()
            .map_err(|error| format!("cannot run {}: {error}", hc.display()))?;
        if !started.status.success() {
            return Err(format!(
                "hc server start failed: {}",
                String::from_utf8_lossy(&started.stderr).trim()
            ));
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut wait = Duration::from_millis(5);
        loop {
            match HcClient::connect_socket(&core.socket()) {
                Ok(_) => return Ok(core),
                Err(error) if std::time::Instant::now() >= deadline => {
                    return Err(error.to_string());
                }
                Err(_) => {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_millis(25));
                }
            }
        }
    }

    /// Stop on drop a core that something else starts, or may start, there:
    /// a far core started through a stand-in for ssh, say.
    pub fn watch(hc: &Path, session: &str, state_home: &Path) -> ScratchCore {
        ScratchCore {
            hc: hc.to_owned(),
            session: session.to_owned(),
            state_home: state_home.to_owned(),
            local: None,
        }
    }

    /// As [`ScratchCore::watch`], for a far core that `local` reaches through
    /// a link (a stand-in for ssh). Dropping it stops `local` first and waits
    /// for the programs `local` had started, its links among them, to end;
    /// then it stops the far core. Stopped while `local` still ran, the far
    /// core would be started again by `local` reconnecting, and outlive the
    /// test. `local` is stopped again when it is dropped, which does nothing.
    pub fn watch_far(
        hc: &Path,
        session: &str,
        state_home: &Path,
        local: &ScratchCore,
    ) -> ScratchCore {
        let mut far = ScratchCore::watch(hc, session, state_home);
        far.local =
            Some(Box::new(ScratchCore::watch(&local.hc, &local.session, &local.state_home)));
        far
    }

    /// Where the core listens.
    pub fn socket(&self) -> PathBuf {
        scratch_socket(&self.state_home, &self.session)
    }

    /// A new connection to the core.
    pub fn connect(&self) -> Result<HcClient, HcError> {
        HcClient::connect_socket(&self.socket())
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    /// A socket that passes on all that is said to and by this core, but for
    /// its answers to launches. The terminals are started all the same.
    pub fn spoiling_launch_answers(&self, how: Spoilt) -> PathBuf {
        self.spoiling_answers(move |method| (method == "terminal.run").then_some(how))
    }

    /// A socket that passes on all that is said to and by this core, but for
    /// the answers `spoils` picks. It is told the method of each call before
    /// the core is.
    pub fn spoiling_answers(
        &self,
        spoils: impl Fn(&str) -> Option<Spoilt> + Send + Sync + 'static,
    ) -> PathBuf {
        self.relayed(None, spoils)
    }

    /// A socket that passes on all that is said to and by this core, which
    /// says there that it is of `version`.
    pub fn claiming_version(&self, version: &'static str) -> PathBuf {
        self.relayed(Some(version), |_| None)
    }

    fn relayed(
        &self,
        version: Option<&'static str>,
        spoils: impl Fn(&str) -> Option<Spoilt> + Send + Sync + 'static,
    ) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let socket = self.state_home.join(format!("spoilt-{number}.sock"));
        spoilt::listen(&socket, self.socket(), version, spoils);
        socket
    }

    /// Stop the core and every terminal in it now; nothing if it is not
    /// running. Dropping this does it again.
    pub fn stop(&self) {
        let _ = self.command().args(["server", "stop"]).output();
    }

    /// Restart the core, as after an update: its terminals' programs run
    /// on, and every connection to it drops.
    pub fn restart(&self) -> bool {
        self.command().args(["server", "restart"]).output().is_ok_and(|done| done.status.success())
    }

    /// Stop the core, then wait (ten seconds at most) for the programs it
    /// had started to end.
    fn stop_and_wait_for_its_programs(&self) {
        let started = self.pid().map(descendants).unwrap_or_default();
        self.stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut wait = Duration::from_millis(5);
        while started.iter().any(|&pid| is_process_alive(pid))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(25));
        }
    }

    /// The core's process, if it is running.
    fn pid(&self) -> Option<libc::pid_t> {
        let status = self.command().args(["server", "status", "--json"]).output().ok()?;
        let status: Value = serde_json::from_slice(&status.stdout).ok()?;
        status["pid"].as_i64().and_then(|pid| libc::pid_t::try_from(pid).ok())
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.hc);
        command
            .env("HC_SESSION", &self.session)
            .env("XDG_STATE_HOME", &self.state_home)
            .env_remove("XDG_RUNTIME_DIR")
            .env("HC_SOCKET", self.socket())
            .stdin(Stdio::null());
        command
    }
}

impl Drop for ScratchCore {
    fn drop(&mut self) {
        if let Some(local) = &self.local {
            local.stop_and_wait_for_its_programs();
        }
        self.stop();
    }
}

/// Whether `pid` is still running (excluding zombie processes, which
/// `kill(pid, 0)` still reports as present until reaped).
fn is_process_alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only asks whether the process is there.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some((_, rest)) = stat.rsplit_once(')')
    {
        return !matches!(rest.trim_start().as_bytes().first(), Some(b'Z' | b'X'));
    }
    #[cfg(not(target_os = "linux"))]
    if let Ok(out) = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output() {
        let state = String::from_utf8_lossy(&out.stdout);
        let state = state.trim();
        return !state.is_empty() && !state.starts_with('Z');
    }
    true
}

/// Every process descended from `root`, as `ps` lists them now.
fn descendants(root: libc::pid_t) -> Vec<libc::pid_t> {
    let Ok(listed) = Command::new("ps").args(["-axo", "pid=,ppid="]).output() else {
        return Vec::new();
    };
    let pairs: Vec<(libc::pid_t, libc::pid_t)> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse::<libc::pid_t>);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .collect();
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for &(pid, ppid) in &pairs {
            if ppid == parent && !found.contains(&pid) {
                found.push(pid);
                parents.push(pid);
            }
        }
    }
    found
}

/// The sessions whose socket is on disk, by name, with that socket, by the
/// same rules as [`socket_path`]. A socket left by a core that has since
/// died is listed too: only connecting tells. With `HC_SOCKET` set there is
/// one socket and so one session, `current`.
pub fn sessions_on_disk(current: &str) -> Vec<(String, PathBuf)> {
    if std::env::var_os("HC_SOCKET").is_some_and(|path| !path.is_empty()) {
        return vec![(current.to_owned(), socket_path(current))];
    }
    // Where all sockets share a directory, each is `<session>.sock`.
    let shared = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join("herdr-core"))
        .or_else(|| {
            // SAFETY: getuid has no preconditions and cannot fail.
            let run_user = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
            run_user.is_dir().then(|| run_user.join("herdr-core"))
        });
    sessions_in(shared.as_deref(), &state_dir(""))
}

/// The sessions with a socket in `shared` (each `<session>.sock`), or,
/// without one, in a state directory of their own under `state_base`
/// (`<session>/<session>.sock`).
fn sessions_in(shared: Option<&Path>, state_base: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    match shared {
        Some(dir) => {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
                // A core's holder has a socket beside it, not a session's.
                if let Some(session) =
                    name.strip_suffix(".sock").filter(|session| !session.contains(".holder."))
                {
                    found.push((session.to_owned(), path.clone()));
                }
            }
        }
        None => {
            for entry in std::fs::read_dir(state_base).into_iter().flatten().flatten() {
                let Some(session) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let socket = entry.path().join(format!("{session}.sock"));
                if std::fs::symlink_metadata(&socket).is_ok() {
                    found.push((session, socket));
                }
            }
        }
    }
    found.sort();
    found
}

/// How long finding out what a machine runs may take: PowerShell can take
/// seconds to start on a busy one.
const LOOK_WITHIN: Duration = Duration::from_secs(30);

/// Refuses what is not for Windows.
fn not_on_windows(machine: &str) -> HcError {
    HcError::Refused {
        kind: windows::NOT_ON_WINDOWS.to_owned(),
        message: format!("{machine} runs Windows, where Tempest cannot do this yet"),
    }
}

/// What a machine said of itself to [`windows::LOOK_SCRIPT`], `None` if it is
/// not Windows.
fn read_look(machine: &str, looked: &ExecOutput) -> Result<Option<WindowsMachine>, HcError> {
    // Half an answer would be one without Git.
    if !looked.succeeded() || looked.truncated {
        return Err(HcError::Refused {
            kind: windows::NO_ANSWER.to_owned(),
            message: format!("{machine} did not say what it runs"),
        });
    }
    Ok(windows::parse_look(&String::from_utf8_lossy(&looked.stdout)))
}

/// Whether a program is not there. Also said of a working directory that is not.
fn is_not_started<T>(result: &Result<T, HcError>) -> bool {
    matches!(result, Err(error) if error.kind() == Some("spawn_failed"))
}

/// How long to wait for `method`, which may take `usual`, on behalf of a caller
/// who stops waiting at `until`. With no time left it is not to be called.
fn time_left(until: Option<Instant>, usual: Duration, method: &str) -> Result<Duration, HcError> {
    let Some(until) = until else {
        return Ok(usual);
    };
    match until.saturating_duration_since(Instant::now()).min(usual) {
        Duration::ZERO => Err(HcError::Timeout(method.to_owned())),
        left => Ok(left),
    }
}

/// The methods a [`HcClient::posix_only`] connection refuses on a machine that
/// runs Windows, when they name one (`on`).
const POSIX_ONLY_METHODS: [&str; 4] = ["machine.exec", "terminal.run", "file.read", "file.write"];

/// A connection to a core. Cheap to clone.
#[derive(Clone)]
pub struct HcClient {
    inner: Arc<Inner>,
    /// See [`HcClient::posix_only`].
    posix_only: bool,
    /// Closes the connection when the last copy of the client goes. (The
    /// reader thread keeps `inner`, and would otherwise hold the socket
    /// open until the core closed its end.)
    _hangup: Arc<Hangup>,
}

struct Hangup(UnixStream);

impl Drop for Hangup {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

impl HcClient {
    /// Connect to the core for `session`, starting it with `hc server start`
    /// if nothing is listening. `hc_path` is the `hc` binary.
    pub fn connect(session: &str, hc_path: &Path) -> Result<HcClient, HcError> {
        let socket = socket_path(session);
        if let Ok(client) = Self::connect_socket(&socket) {
            return Ok(client);
        }
        let started = Command::new(hc_path)
            .args(["server", "start"])
            .env("HC_SESSION", session)
            .env_remove("TEMPEST_BROWSER_CLI_TOKEN")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| {
                HcError::Unavailable(format!("cannot run {}: {error}", hc_path.display()))
            })?;
        if !started.status.success() {
            let detail = String::from_utf8_lossy(&started.stderr).trim().to_owned();
            return Err(HcError::Unavailable(format!("hc server start failed: {detail}")));
        }
        // The core may still be binding its socket.
        let mut last = HcError::Unavailable("no socket".into());
        for _ in 0..50 {
            match Self::connect_socket(&socket) {
                Ok(client) => return Ok(client),
                Err(error) => last = error,
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(last)
    }

    /// Connect to a core that is already listening on `socket`.
    pub fn connect_socket(socket: &Path) -> Result<HcClient, HcError> {
        let unavailable =
            |error: std::io::Error| HcError::Unavailable(format!("{}: {error}", socket.display()));
        let mut stream = UnixStream::connect(socket).map_err(unavailable)?;
        // The connection starts in plain mode, one JSON message per line;
        // hello switches it to frames after its reply.
        let hello =
            json!({ "jsonrpc": "2.0", "id": 0, "method": "hello", "params": { "framed": true } });
        stream.write_all(format!("{hello}\n").as_bytes()).map_err(unavailable)?;
        stream.set_read_timeout(Some(CALL_TIMEOUT)).map_err(unavailable)?;
        let mut reader = BufReader::new(stream.try_clone().map_err(unavailable)?);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(unavailable)?;
        let reply: Value = serde_json::from_str(&line)
            .map_err(|_| HcError::Unavailable("herdr-core sent an unreadable hello".into()))?;
        if reply["result"]["framed"] != true {
            return Err(HcError::Unavailable(format!("herdr-core refused framed mode: {reply}")));
        }
        stream.set_read_timeout(None).map_err(unavailable)?;

        let hangup = Arc::new(Hangup(stream.try_clone().map_err(unavailable)?));
        let inner = Arc::new(Inner {
            version: reply["result"]["version"].as_str().and_then(version_numbers),
            writer: Mutex::new(stream),
            pending: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            events: Mutex::new(None),
            events_channel: AtomicU64::new(u64::MAX),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            systems: Mutex::default(),
        });
        let for_reader = inner.clone();
        std::thread::Builder::new()
            .name("hc-reader".into())
            .spawn(move || for_reader.read_loop(reader))
            .map_err(unavailable)?;
        Ok(HcClient { inner, posix_only: false, _hangup: hangup })
    }

    /// Whether the connection is still up.
    pub fn is_connected(&self) -> bool {
        !self.inner.closed.load(Ordering::Acquire)
    }

    /// Send a call and wait `timeout` for its result, but no longer than
    /// `until`, if that is given. It is not sent once that has passed.
    fn start_call(
        &self,
        method: &str,
        params: Value,
        pending: impl FnOnce(mpsc::Sender<Result<Value, HcError>>) -> Pending,
        timeout: Duration,
        until: Option<Instant>,
    ) -> Result<Value, HcError> {
        let asked = self.ask(method, params, pending, until)?;
        let timeout = until
            .map_or(timeout, |until| until.saturating_duration_since(Instant::now()).min(timeout));
        self.answer(asked, timeout)
    }

    /// Send a call, unless it is `until` before it can be sent. What it gives
    /// must be handed to [`Self::answer`]: a stream that opens for a call
    /// nobody waits for is never closed.
    fn ask(
        &self,
        method: &str,
        params: Value,
        pending: impl FnOnce(mpsc::Sender<Result<Value, HcError>>) -> Pending,
        until: Option<Instant>,
    ) -> Result<Asked, HcError> {
        if !self.is_connected() {
            return Err(HcError::Disconnected);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, wait) = mpsc::channel();
        self.inner.pending.lock().insert(id, pending(reply));
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let frame = wire::frame(0, DATA, message.to_string().as_bytes());
        let sent = match until {
            Some(until) => self.inner.send_before(until, &frame),
            None => self.inner.send(&frame).map(|()| true),
        };
        if !matches!(sent, Ok(true)) {
            self.inner.pending.lock().remove(&id);
            return Err(sent.err().unwrap_or_else(|| HcError::Timeout(method.to_owned())));
        }
        Ok(Asked { id, method: method.to_owned(), answer: wait })
    }

    /// Wait `timeout` for the answer to a call that was sent.
    fn answer(&self, asked: Asked, timeout: Duration) -> Result<Value, HcError> {
        let Asked { id, method, answer: wait } = asked;
        match wait.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                let mut pending = self.inner.pending.lock();
                if pending.remove(&id).is_some() {
                    // The reply may still come, and open a stream.
                    pending.insert(id, Pending::Abandoned);
                } else if let Ok(Ok(late)) = wait.try_recv()
                    && let Some(channel) = late["channel"].as_u64()
                {
                    // It came just now: a stream nobody will hold.
                    drop(pending);
                    if let Some(mut sink) = self.inner.streams.lock().remove(&(channel as u32)) {
                        sink.closed(Value::Null);
                    }
                    let _ = self.inner.send(&wire::frame(channel as u32, CLOSE, &[]));
                }
                Err(HcError::Timeout(method))
            }
        }
    }

    /// Call any API method and wait for its result. On a [`Self::posix_only`]
    /// connection, what it refuses is refused here too.
    pub fn call(&self, method: &str, params: Value) -> Result<Value, HcError> {
        self.call_within(method, params, CALL_TIMEOUT)
    }

    /// Call a method that is slow by design, such as `terminal.wait` or a
    /// `terminal.send` that waits out a person's unfinished draft.
    pub fn call_within(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HcError> {
        let until = if POSIX_ONLY_METHODS.contains(&method) {
            self.refuse_windows(params.get("on").and_then(Value::as_str), timeout)?
        } else {
            None
        };
        self.send_call(method, params, timeout, until)
    }

    /// [`Self::call_within`] without the check for [`Self::posix_only`], for
    /// what has checked already, or is how a machine is asked what it runs.
    fn send_call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        until: Option<Instant>,
    ) -> Result<Value, HcError> {
        self.start_call(method, params, Pending::Call, timeout, until)
    }

    fn terminal(value: Value) -> Result<HcTerminal, HcError> {
        serde_json::from_value(value).map_err(|error| HcError::Refused {
            kind: "unreadable".into(),
            message: format!("herdr-core sent a terminal this version cannot read: {error}"),
        })
    }

    /// The terminals in an answer to `terminal.list`. `Err` if there is no list
    /// in it: that is not to be taken for nothing running. One that this version
    /// cannot read is left out.
    fn terminals(answer: &Value) -> Result<Vec<HcTerminal>, HcError> {
        // Not of the kind `unreadable`, as for `MachineList::not_said`.
        let entries = answer["terminals"].as_array().ok_or_else(|| HcError::Refused {
            kind: "terminals_unreadable".into(),
            message: "herdr-core did not say which terminals there are".into(),
        })?;
        Ok(entries.iter().filter_map(|entry| Self::terminal(entry.clone()).ok()).collect())
    }

    /// Start a program in a new terminal and return at once.
    pub fn run(&self, params: RunParams) -> Result<HcTerminal, HcError> {
        self.run_inner(params, false)
    }

    /// Start a short-lived helper terminal that `herdr-core` removes as soon
    /// as it exits (`rm: true`, `notify: false`).
    pub fn run_ephemeral(&self, params: RunParams) -> Result<HcTerminal, HcError> {
        self.run_inner(params, true)
    }

    fn run_inner(&self, params: RunParams, ephemeral: bool) -> Result<HcTerminal, HcError> {
        let until = self.refuse_windows(params.on.as_deref(), CALL_TIMEOUT)?;
        let mut request = json!({
            "argv": params.argv,
            "env": params.env,
            "labels": params.labels,
            // Tempest decides what belongs together; nothing is anyone's child.
            "no_parent": true,
        });
        if ephemeral {
            request["rm"] = Value::Bool(true);
            request["notify"] = Value::Bool(false);
        }
        if let Some(cwd) = params.cwd {
            request["cwd"] = Value::from(cwd);
        }
        if params.cols > 0 && params.rows > 0 {
            request["size"] = json!({ "cols": params.cols, "rows": params.rows });
        }
        if let Some(machine) = params.on {
            request["on"] = Value::from(machine);
        }
        Self::terminal(self.send_call("terminal.run", request, CALL_TIMEOUT, until)?)
    }

    /// Live terminals carrying all of `labels`.
    pub fn list(&self, labels: &BTreeMap<String, String>) -> Result<Vec<HcTerminal>, HcError> {
        self.list_matching(labels, false)
    }

    /// Terminals carrying all of `labels`, finished ones included. A
    /// finished terminal keeps its last screen until it is removed.
    pub fn list_all(&self, labels: &BTreeMap<String, String>) -> Result<Vec<HcTerminal>, HcError> {
        self.list_matching(labels, true)
    }

    fn list_matching(
        &self,
        labels: &BTreeMap<String, String>,
        all: bool,
    ) -> Result<Vec<HcTerminal>, HcError> {
        Self::terminals(&self.call("terminal.list", json!({ "labels": labels, "all": all }))?)
    }

    pub fn get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        Self::terminal(self.call("terminal.get", json!({ "terminal": terminal }))?)
    }

    /// End a terminal's program.
    pub fn kill(&self, terminal: &str) -> Result<(), HcError> {
        // A terminal that is already gone or finished counts as done.
        match self.call("terminal.kill", json!({ "terminal": terminal })) {
            Err(error) if !matches!(error.kind(), Some("not_found" | "finished")) => Err(error),
            _ => Ok(()),
        }
    }

    /// Forget a finished terminal and its saved screen.
    pub fn remove(&self, terminal: &str) -> Result<(), HcError> {
        match self.call("terminal.rm", json!({ "terminal": terminal })) {
            Err(error) if error.kind() != Some("not_found") => Err(error),
            _ => Ok(()),
        }
    }

    /// Set labels; an empty value removes one.
    pub fn label(&self, terminal: &str, labels: &BTreeMap<String, String>) -> Result<(), HcError> {
        self.call("terminal.label", json!({ "terminal": terminal, "labels": labels })).map(drop)
    }

    /// The screen plus `lines` of history, as text.
    pub fn read(&self, terminal: &str, lines: u32) -> Result<String, HcError> {
        let result = self.call("terminal.read", json!({ "terminal": terminal, "lines": lines }))?;
        Ok(result["text"].as_str().unwrap_or_default().to_owned())
    }

    /// Press named keys (`enter`, `esc`, `shift+tab`, …), encoded for the
    /// program's keyboard modes, once a person has not typed there for
    /// three seconds. With no keys, only wait for that.
    pub fn keys(&self, terminal: &str, keys: &[&str], timeout: Duration) -> Result<(), HcError> {
        let params = json!({ "terminal": terminal, "keys": keys });
        self.call_within("terminal.keys", params, timeout).map(drop)
    }

    /// Whether this core withdraws a waiting `terminal.send` when whoever
    /// sent it hangs up ([`Self::hang_up`]), as it does from 0.1.20. It is
    /// the running core that is asked, not the `hc` on `PATH`. One whose
    /// version cannot be told is taken not to.
    pub fn withdraws_on_hang_up(&self) -> bool {
        self.inner.version.is_some_and(|version| version >= WITHDRAWS_FROM)
    }

    /// Close the connection now, for every copy of this client. A call
    /// still waiting fails as disconnected, and herdr-core withdraws a
    /// `terminal.send` that is still waiting for a person's draft to clear,
    /// if [`Self::withdraws_on_hang_up`]. An older one types it all the same.
    pub fn hang_up(&self) {
        let _ = self._hangup.0.shutdown(std::net::Shutdown::Both);
    }

    /// Open a terminal's stream. The sink first receives a repaint of the
    /// screen with up to `history` lines above it, then the live output.
    pub fn attach(
        &self,
        terminal: &str,
        cols: u16,
        rows: u16,
        history: u32,
        sink: Box<dyn AttachSink>,
    ) -> Result<Attachment, HcError> {
        let params =
            json!({ "terminal": terminal, "cols": cols, "rows": rows, "history": history });
        let result = self.start_call(
            "terminal.attach",
            params,
            |reply| Pending::Attach(reply, sink),
            CALL_TIMEOUT,
            None,
        )?;
        let channel = result["channel"].as_u64().ok_or(HcError::Disconnected)? as u32;
        Ok(Attachment { inner: self.inner.clone(), channel, detached: AtomicBool::new(false) })
    }

    /// Open a terminal's stream and return both the bound channel
    /// [`Attachment`] and the exact [`HcTerminal`] metadata that `herdr-core`
    /// atomically bound to that channel. When `resumed` is true, `herdr-core`
    /// does not resize the PTY until the viewer becomes active.
    pub fn attach_checked(
        &self,
        terminal: &str,
        cols: u16,
        rows: u16,
        history: u32,
        resumed: bool,
        sink: Box<dyn AttachSink>,
    ) -> Result<(Attachment, HcTerminal), HcError> {
        let mut params =
            json!({ "terminal": terminal, "cols": cols, "rows": rows, "history": history });
        if resumed {
            params["resumed"] = Value::Bool(true);
        }
        let result = self.start_call(
            "terminal.attach",
            params,
            |reply| Pending::Attach(reply, sink),
            CALL_TIMEOUT,
            None,
        )?;
        let channel = result["channel"].as_u64().ok_or(HcError::Disconnected)? as u32;
        let attachment =
            Attachment { inner: self.inner.clone(), channel, detached: AtomicBool::new(false) };
        let bound = match result
            .get("terminal")
            .cloned()
            .ok_or(HcError::Disconnected)
            .and_then(Self::terminal)
        {
            Ok(bound) => bound,
            Err(err) => {
                attachment.detach();
                return Err(err);
            }
        };
        Ok((attachment, bound))
    }

    /// Watch a terminal's stream without ever typing into it or resizing
    /// it. The sink first receives a repaint of the screen, at the
    /// terminal's own size, with up to `history` lines above it, then the
    /// live output; nothing marks where the one ends. Returns the terminal
    /// as the core bound it, with its size.
    pub fn observe(
        &self,
        terminal: &str,
        history: u32,
        sink: Box<dyn AttachSink>,
    ) -> Result<(Attachment, HcTerminal), HcError> {
        // The size is the viewer's, which a watcher never imposes.
        let params = json!({
            "terminal": terminal, "cols": 80, "rows": 24, "history": history, "observe": true,
        });
        let result = self.start_call(
            "terminal.attach",
            params,
            |reply| Pending::Attach(reply, sink),
            CALL_TIMEOUT,
            None,
        )?;
        let channel = result["channel"].as_u64().ok_or(HcError::Disconnected)? as u32;
        let attachment =
            Attachment { inner: self.inner.clone(), channel, detached: AtomicBool::new(false) };
        let bound = result
            .get("terminal")
            .cloned()
            .ok_or(HcError::Disconnected)
            .and_then(Self::terminal)?;
        Ok((attachment, bound))
    }

    /// Watch a terminal as [`HcClient::observe`] does, and be told its size
    /// ([`AttachSink::resized`]): before the first repaint, and whenever it
    /// changes, before a whole new repaint at that size. The last of what
    /// is returned says whether the core, and every core on the way to the
    /// terminal, does that; one that does not sends neither the sizes nor
    /// the repaints, and the watcher must follow the size itself.
    pub fn watch(
        &self,
        terminal: &str,
        history: u32,
        sink: Box<dyn AttachSink>,
    ) -> Result<(Attachment, HcTerminal, bool), HcError> {
        // No size: a watcher has none to impose.
        let params = json!({
            "terminal": terminal, "cols": 0, "rows": 0, "history": history,
            "observe": true, "resize_notifications": true,
        });
        let result = self.start_call(
            "terminal.attach",
            params,
            |reply| Pending::Attach(reply, sink),
            CALL_TIMEOUT,
            None,
        )?;
        let channel = result["channel"].as_u64().ok_or(HcError::Disconnected)? as u32;
        let attachment =
            Attachment { inner: self.inner.clone(), channel, detached: AtomicBool::new(false) };
        let told = result["resize_notifications"].as_bool().unwrap_or(false);
        let bound = result
            .get("terminal")
            .cloned()
            .ok_or(HcError::Disconnected)
            .and_then(Self::terminal)?;
        Ok((attachment, bound, told))
    }

    /// Read a terminal, as `terminal.read` with `lines` of history, and have
    /// it painted for a watcher ([`Self::observe`]) with `painted` lines of
    /// history. Both are asked for at once, so that there is next to no time
    /// between them, on another machine too: the read has no colours, and the
    /// paint is where they are.
    ///
    /// Waits `timeout` for the read, which is all that can fail this. The
    /// watching ends when the attachment is dropped; there is none if the
    /// terminal could not be watched, as one that has ended cannot.
    pub fn read_and_watch(
        &self,
        terminal: &str,
        lines: usize,
        painted: usize,
        sink: Box<dyn AttachSink>,
        timeout: Duration,
    ) -> Result<(Value, Option<Attachment>), HcError> {
        let watch = json!({
            "terminal": terminal, "cols": 0, "rows": 0, "history": painted, "observe": true,
        });
        let watching =
            self.ask("terminal.attach", watch, |reply| Pending::Attach(reply, sink), None);
        let read = self.call_within(
            "terminal.read",
            json!({ "terminal": terminal, "lines": lines }),
            timeout,
        );
        // Answered whatever became of the read, or the stream would stay open.
        let attachment = watching
            .and_then(|asked| self.answer(asked, WATCHED_WITHIN))
            .ok()
            .and_then(|result| result["channel"].as_u64())
            .map(|channel| Attachment {
                inner: self.inner.clone(),
                channel: channel as u32,
                detached: AtomicBool::new(false),
            });
        Ok((read?, attachment))
    }

    /// Hear about every change to terminals carrying all of `labels`.
    /// Returns the terminals as they are now. One subscription per client.
    pub fn subscribe(
        &self,
        labels: &BTreeMap<String, String>,
        handler: impl FnMut(HcNotice) + Send + 'static,
    ) -> Result<Vec<HcTerminal>, HcError> {
        *self.inner.events.lock() = Some(Box::new(handler));
        let result = self.start_call(
            "events.subscribe",
            json!({ "labels": labels }),
            Pending::Subscribe,
            CALL_TIMEOUT,
            None,
        )?;
        let terminals =
            result.get("terminals").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(terminals.into_iter().filter_map(|terminal| Self::terminal(terminal).ok()).collect())
    }

    /// Hear about changes to named documents (each entry may end with `*` as a
    /// prefix). One subscription per client.
    pub fn subscribe_docs(
        &self,
        docs: &[&str],
        handler: impl FnMut(HcNotice) + Send + 'static,
    ) -> Result<(), HcError> {
        *self.inner.events.lock() = Some(Box::new(handler));
        self.start_call(
            "events.subscribe",
            json!({ "docs": docs }),
            Pending::Subscribe,
            CALL_TIMEOUT,
            None,
        )?;
        Ok(())
    }

    /// Every terminal carrying all of `labels`, finished ones too, and
    /// the machines as they were in that same answer. A machine the
    /// answer does not show as connected had its terminals left out, so
    /// their absence says nothing.
    pub fn list_with_machines(
        &self,
        labels: &BTreeMap<String, String>,
    ) -> Result<(Vec<HcTerminal>, Vec<Machine>), HcError> {
        let result = self.call("terminal.list", json!({ "labels": labels, "all": true }))?;
        let machines =
            result.get("machines").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok((
            Self::terminals(&result)?,
            machines.into_iter().filter_map(|value| Self::machine(value).ok()).collect(),
        ))
    }

    fn machine(value: Value) -> Result<Machine, HcError> {
        serde_json::from_value(value).map_err(|error| HcError::Refused {
            kind: "unreadable".into(),
            message: format!("herdr-core sent a machine this version cannot read: {error}"),
        })
    }

    /// The other machines this core has been given, and whether each is
    /// connected. One that is not is listed, not waited for. One that this
    /// version cannot read, or that has no name, is left out:
    /// [`Self::machine_list`] tells of those.
    pub fn machines(&self) -> Result<Vec<Machine>, HcError> {
        Ok(self.machine_list()?.machines)
    }

    /// [`Self::machines`], for a caller to whom it matters that one is not there.
    pub fn machine_list(&self) -> Result<MachineList, HcError> {
        self.machine_list_by(None)
    }

    /// [`Self::machine_list`], for a caller who stops waiting at `until`.
    fn machine_list_by(&self, until: Option<Instant>) -> Result<MachineList, HcError> {
        let answer = self.send_call("machine.list", json!({}), CALL_TIMEOUT, until)?;
        let list = MachineList::read(&answer)?;
        self.inner.systems.lock().retain(|name, (id, _)| {
            let mut machines = list.machines.iter();
            machines.any(|now| now.name == *name && (now.id == *id || now.id.is_empty()))
        });
        Ok(list)
    }

    /// Add a machine reached with ssh (`vps`, `me@10.0.0.7:2222`, a Host
    /// of `~/.ssh/config`): the core dials it and checks that hc answers
    /// there. Refused with kind `hc_missing` or `incompatible` when it has
    /// no hc, or one too old; `unreachable` when ssh could not get there.
    /// Slow: it is a login to another machine.
    pub fn add_machine(
        &self,
        target: &str,
        name: Option<&str>,
        session: Option<&str>,
    ) -> Result<Machine, HcError> {
        let mut request = json!({ "target": target });
        if let Some(name) = name {
            request["name"] = Value::from(name);
        }
        // The hc session to use there, rather than that account's default.
        if let Some(session) = session {
            request["session"] = Value::from(session);
        }
        Self::machine(self.call_within("machine.add", request, MACHINE_TIMEOUT)?)
    }

    /// Add a machine reached with a command instead of ssh: it is given a
    /// shell line to run there as its last argument, as ssh is.
    pub fn add_machine_via(
        &self,
        command: &str,
        name: &str,
        session: Option<&str>,
    ) -> Result<Machine, HcError> {
        let mut request = json!({ "via": command, "name": name });
        if let Some(session) = session {
            request["session"] = Value::from(session);
        }
        Self::machine(self.call_within("machine.add", request, MACHINE_TIMEOUT)?)
    }

    /// Dial a machine now rather than at the core's next try.
    pub fn connect_machine(&self, name: &str) -> Result<Machine, HcError> {
        Self::machine(self.call_within(
            "machine.connect",
            json!({ "machine": name }),
            MACHINE_TIMEOUT,
        )?)
    }

    /// Forget a machine. Its terminals keep running there.
    pub fn remove_machine(&self, name: &str) -> Result<(), HcError> {
        self.inner.systems.lock().remove(name);
        self.call("machine.rm", json!({ "machine": name })).map(drop)
    }

    /// Run a POSIX shell line without a terminal, here or on a machine, and
    /// return what it wrote. A failing program is a result, not an error.
    pub fn exec(
        &self,
        on: Option<&str>,
        line: &str,
        cwd: Option<&str>,
        timeout: Duration,
    ) -> Result<ExecOutput, HcError> {
        if on.is_some() {
            // Given a line, herdr-core would have Windows' `cmd` read it.
            let argv = ["/bin/sh", "-c", line];
            return self.exec_argv(on, &argv, cwd, &BTreeMap::new(), None, timeout);
        }
        let mut request = json!({ "line": line, "timeout": timeout.as_secs_f64() });
        if let Some(cwd) = cwd {
            request["cwd"] = Value::from(cwd);
        }
        self.finish_exec(request, timeout + CALL_TIMEOUT, None)
    }

    /// Run a program and its arguments directly (no shell), here or on a
    /// machine, with optional environment overrides and stdin bytes (up to
    /// 8 MB raw). A failing program is a result, not an error.
    ///
    /// On a machine that runs Windows, `/bin/sh` and `git` are those of Git for
    /// Windows; without it they are refused as [`windows::NO_GIT_FOR_WINDOWS`].
    pub fn exec_argv(
        &self,
        on: Option<&str>,
        argv: &[&str],
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ExecOutput, HcError> {
        // One that has not been asked need not be for `/bin/sh`: that it starts
        // is the answer. One taken for Windows may be another machine by now.
        let starting_says = argv.first() == Some(&"/bin/sh")
            && on.is_none_or(|machine| self.known_windows(machine).is_none());
        let timeout = if starting_says {
            timeout
        } else {
            time_left(self.refuse_windows(on, timeout)?, timeout, "machine.exec")?
        };
        match on {
            Some(machine) if windows::needs_git_for_windows(argv) => {
                self.exec_posix(machine, argv, cwd, env, input, timeout)
            }
            _ => self.exec_given(on, argv, cwd, env, input, timeout),
        }
    }

    /// [`Self::exec_argv`], with exactly the program given.
    fn exec_given(
        &self,
        on: Option<&str>,
        argv: &[&str],
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ExecOutput, HcError> {
        use base64::Engine;
        let mut request = json!({ "argv": argv, "timeout": timeout.as_secs_f64() });
        if let Some(machine) = on {
            request["on"] = Value::from(machine);
        }
        if let Some(cwd) = cwd {
            request["cwd"] = Value::from(cwd);
        }
        if !env.is_empty() {
            request["env"] = json!(env);
        }
        if let Some(bytes) = input {
            request["input"] = Value::from(base64::engine::general_purpose::STANDARD.encode(bytes));
        }
        self.finish_exec(request, timeout + CALL_TIMEOUT, None)
    }

    /// This connection for what has only been written for POSIX systems (much
    /// of it changes files, and relies on how they are named there): on a
    /// machine that runs Windows, running a program and reading or writing a
    /// file are refused as [`windows::NOT_ON_WINDOWS`], whether or not they
    /// would work there. That holds for [`Self::call`] and [`Self::call_within`]
    /// too, given `machine.exec`, `terminal.run`, `file.read` or `file.write`.
    /// A machine is asked what it runs before the first of them, once for all
    /// copies of the connection, and again when its name leads to another one.
    /// The time that takes comes out of what the operation was given.
    pub fn posix_only(&self) -> HcClient {
        HcClient { posix_only: true, ..self.clone() }
    }

    /// Refuse what is about to be done on a machine if this connection is
    /// [`Self::posix_only`] and the machine runs Windows, or does not say.
    /// Otherwise, when `timeout` is over if finding out was part of it: what is
    /// to be done must be sent before that. `None` if there was nothing to ask.
    fn refuse_windows(
        &self,
        on: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<Instant>, HcError> {
        let Some(machine) = on.filter(|_| self.posix_only) else {
            return Ok(None);
        };
        let until = Instant::now().checked_add(timeout);
        // Any connection can give the name to another machine, and herdr-core
        // tells nobody. It answers this from memory, without the machine. An id
        // that is not known says nothing of whose answer is remembered.
        let id = self.machine_id(machine, until)?;
        let known = match self.inner.systems.lock().get(machine) {
            Some((of, system)) if *of == id && !id.is_empty() => Some(system.clone()),
            _ => None,
        };
        match known.map_or_else(|| self.ask_system(machine, until), Ok)? {
            System::Posix => Ok(until),
            System::Windows(_) => Err(not_on_windows(machine)),
        }
    }

    /// What the last look at a machine found, if it runs Windows. Asks
    /// nothing: known once a script has been run there on this connection.
    pub fn known_windows(&self, machine: &str) -> Option<WindowsMachine> {
        match self.inner.systems.lock().get(machine) {
            Some((_, System::Windows(known))) => Some(known.clone()),
            _ => None,
        }
    }

    /// Take a machine for one that runs Windows, as if it had said so.
    #[doc(hidden)]
    pub fn remember_windows(&self, machine: &str, found: WindowsMachine) -> Result<(), HcError> {
        let id = self.machine_id(machine, None)?;
        self.inner.systems.lock().insert(machine.to_owned(), (id, System::Windows(found)));
        Ok(())
    }

    /// The id of the core a name leads to now, empty if that is not known.
    fn machine_id(&self, name: &str, until: Option<Instant>) -> Result<String, HcError> {
        let machines = self.machine_list_by(until)?.machines;
        let known = machines.into_iter().find(|known| known.name == name);
        Ok(known.map(|known| known.id).unwrap_or_default())
    }

    /// A machine that runs Windows, asked if that is not known; `None` for one
    /// that has a POSIX shell of its own.
    pub fn windows_machine(&self, machine: &str) -> Result<Option<WindowsMachine>, HcError> {
        self.windows_machine_by(machine, None)
    }

    /// [`Self::windows_machine`], for a caller who stops waiting at `until`.
    fn windows_machine_by(
        &self,
        machine: &str,
        until: Option<Instant>,
    ) -> Result<Option<WindowsMachine>, HcError> {
        if let Some(known) = self.known_windows(machine).filter(|known| known.git_root.is_some()) {
            return Ok(Some(known));
        }
        match self.ask_system(machine, until) {
            Ok(System::Windows(found)) => Ok(Some(found)),
            Ok(System::Posix) => Ok(None),
            Err(error) if error.kind() == Some("spawn_failed") => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Ask a machine what it runs. For one that has no `/bin/sh` and does not
    /// say that it is Windows, the error is that its shell cannot be started.
    /// All of it is over at `until`, if that is given.
    fn ask_system(&self, machine: &str, until: Option<Instant>) -> Result<System, HcError> {
        let ask = |argv: &[&str]| {
            let wait = time_left(until, LOOK_WITHIN + CALL_TIMEOUT, "machine.exec")?;
            let timeout = wait.min(LOOK_WITHIN).as_secs_f64();
            self.finish_exec(
                json!({ "on": machine, "argv": argv, "timeout": timeout }),
                wait,
                until,
            )
        };
        let id = self.machine_id(machine, until)?;
        // A machine that has `/bin/sh` can have PowerShell as well, and one that
        // reaches into Windows from inside it (WSL) runs Windows' own.
        let shell = ask(&["/bin/sh", "-c", ":"]).map(|_| System::Posix);
        let system = if is_not_started(&shell) {
            let look = windows::powershell_argv(windows::LOOK_SCRIPT);
            let looked = ask(&look.iter().map(String::as_str).collect::<Vec<_>>());
            match looked.and_then(|looked| read_look(machine, &looked)) {
                Ok(Some(found)) => Ok(System::Windows(found)),
                Err(error) if error.kind() != Some("spawn_failed") => Err(error),
                _ => shell,
            }
        } else {
            shell
        };
        match self.machine_id(machine, until) {
            Ok(now) if now == id => {}
            // The name was given to another machine, which has not been asked.
            Ok(_) => return self.ask_system(machine, until),
            // What went wrong before it says more.
            Err(error) => return Err(system.err().unwrap_or(error)),
        }
        let system = system?;
        self.inner.systems.lock().insert(machine.to_owned(), (id, system.clone()));
        Ok(system)
    }

    /// Run what [`windows::needs_git_for_windows`] on a machine that may be one.
    fn exec_posix(
        &self,
        machine: &str,
        argv: &[&str],
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
        input: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ExecOutput, HcError> {
        // All that can come of asking is to refuse, for a `posix_only` one. For
        // others it is how this is to be run, which is worth waiting for.
        let until = self.posix_only.then(|| Instant::now().checked_add(timeout)).flatten();
        let on_windows = |windows: &WindowsMachine| {
            if self.posix_only {
                return Err(not_on_windows(machine));
            }
            let (argv, env) = windows.instead_of(argv, env).ok_or_else(|| HcError::Refused {
                kind: windows::NO_GIT_FOR_WINDOWS.to_owned(),
                message: windows::needs_git(machine),
            })?;
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            self.exec_given(Some(machine), &argv, cwd, &env, input, timeout)
        };
        // One without Git may have it by now, which only matters if it is used.
        let is_enough = |known: &WindowsMachine| known.git_root.is_some() || self.posix_only;
        if let Some(known) = self.known_windows(machine).filter(is_enough) {
            let ran = on_windows(&known);
            if !is_not_started(&ran) {
                return ran;
            }
            // Git may have been moved, or the name lead to another machine by now.
            self.inner.forget_windows(machine);
        }
        let ran = self.exec_given(Some(machine), argv, cwd, env, input, timeout);
        if !is_not_started(&ran) {
            if ran.is_ok() {
                self.inner.forget_windows(machine);
            }
            return ran;
        }
        match self.windows_machine_by(machine, until) {
            Ok(Some(windows)) => on_windows(&windows),
            _ => ran,
        }
    }

    /// Send a `machine.exec` and wait for what came of it, as
    /// [`Self::start_call`] does.
    fn finish_exec(
        &self,
        request: Value,
        wait: Duration,
        until: Option<Instant>,
    ) -> Result<ExecOutput, HcError> {
        use base64::Engine;
        // Unchecked: this is also how a machine is asked what it runs.
        let result = self.send_call("machine.exec", request, wait, until)?;
        let decode = |field: &str| {
            base64::engine::general_purpose::STANDARD
                .decode(result[field].as_str().unwrap_or_default())
                .unwrap_or_default()
        };
        Ok(ExecOutput {
            code: result["code"].as_i64().map(|code| code as i32),
            stdout: decode("stdout"),
            stderr: decode("stderr"),
            timed_out: result["timed_out"].as_bool().unwrap_or(false),
            truncated: result["truncated"].as_bool().unwrap_or(false),
        })
    }

    /// Read a text file here or on a machine (up to 8 MB JSON-encoded per call).
    /// Refused with `not_found`, `not_text`, `io`, or `unavailable`.
    pub fn file_read(
        &self,
        on: Option<&str>,
        path: &str,
        cwd: Option<&str>,
    ) -> Result<FileReadOutput, HcError> {
        self.file_read_range(on, path, cwd, None, None)
    }

    /// Read a range of 1-based lines from a text file here or on a machine.
    pub fn file_read_range(
        &self,
        on: Option<&str>,
        path: &str,
        cwd: Option<&str>,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<FileReadOutput, HcError> {
        let until = self.refuse_windows(on, CALL_TIMEOUT)?;
        let mut request = json!({ "path": path });
        if let Some(machine) = on {
            request["on"] = Value::from(machine);
        }
        if let Some(cwd) = cwd {
            request["cwd"] = Value::from(cwd);
        }
        if let Some(offset) = offset {
            request["offset"] = Value::from(offset);
        }
        if let Some(limit) = limit {
            request["limit"] = Value::from(limit);
        }
        let result = self.send_call("file.read", request, CALL_TIMEOUT, until)?;
        Ok(FileReadOutput {
            text: result["text"].as_str().unwrap_or_default().to_owned(),
            first: result["first"].as_u64().unwrap_or(0) as usize,
            last: result["last"].as_u64().unwrap_or(0) as usize,
            lines: result["lines"].as_u64().unwrap_or(0) as usize,
        })
    }

    /// Atomically write a file here or on a machine (up to 8 MB raw).
    /// Keeps an existing file's mode and follows symlinks.
    pub fn file_write(
        &self,
        on: Option<&str>,
        path: &str,
        cwd: Option<&str>,
        data: &[u8],
    ) -> Result<usize, HcError> {
        use base64::Engine;
        let until = self.refuse_windows(on, CALL_TIMEOUT)?;
        let mut request = json!({
            "path": path,
            "data": base64::engine::general_purpose::STANDARD.encode(data),
        });
        if let Some(machine) = on {
            request["on"] = Value::from(machine);
        }
        if let Some(cwd) = cwd {
            request["cwd"] = Value::from(cwd);
        }
        let result = self.send_call("file.write", request, CALL_TIMEOUT, until)?;
        Ok(result["bytes"].as_u64().unwrap_or(0) as usize)
    }

    /// Read an opaque JSON document and its version (0 when never written),
    /// here or on a remote machine (`on`).
    pub fn doc_get(&self, on: Option<&str>, name: &str) -> Result<(Value, u64), HcError> {
        let mut request = json!({ "name": name });
        if let Some(machine) = on {
            request["on"] = Value::from(machine);
        }
        let result = self.call("doc.get", request)?;
        Ok((
            result.get("value").cloned().unwrap_or(Value::Null),
            result["version"].as_u64().unwrap_or(0),
        ))
    }

    /// Atomically write an opaque JSON document (up to 1 MiB) if `version`
    /// matches (`Value::Null` deletes the value while retaining its version).
    /// Returns the new version.
    pub fn doc_set(
        &self,
        on: Option<&str>,
        name: &str,
        value: Value,
        version: u64,
    ) -> Result<u64, HcError> {
        let mut request = json!({
            "name": name,
            "value": value,
            "version": version,
        });
        if let Some(machine) = on {
            request["on"] = Value::from(machine);
        }
        let result = self.call("doc.set", request)?;
        Ok(result["version"].as_u64().unwrap_or(version + 1))
    }

    /// Stop the core and everything it hosts. For tests and scratch sessions.
    pub fn stop_server(&self) -> Result<(), HcError> {
        self.call("server.stop", json!({})).map(drop)
    }
}

/// An open stream to a terminal. Dropping it detaches; the program runs on.
pub struct Attachment {
    inner: Arc<Inner>,
    channel: u32,
    detached: AtomicBool,
}

impl Attachment {
    /// Send bytes to the program, as typed.
    pub fn write(&self, bytes: &[u8]) {
        let _ = self.write_checked(bytes);
    }

    /// Send bytes to the program, returning any transport error instead of
    /// silently discarding a dropped connection.
    pub fn write_checked(&self, bytes: &[u8]) -> Result<(), HcError> {
        self.inner.send(&wire::frame(self.channel, DATA, bytes))
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let mut payload = cols.to_le_bytes().to_vec();
        payload.extend_from_slice(&rows.to_le_bytes());
        let _ = self.inner.send(&wire::frame(self.channel, RESIZE, &payload));
    }

    /// Tell the core whether this viewer has keyboard focus.
    pub fn focus(&self, focused: bool) {
        let _ = self.inner.send(&wire::frame(self.channel, FOCUS, &[focused as u8]));
    }

    /// Stop viewing. The sink hears nothing more.
    pub fn detach(&self) {
        if !self.detached.swap(true, Ordering::AcqRel) {
            self.inner.streams.lock().remove(&self.channel);
            let _ = self.inner.send(&wire::frame(self.channel, CLOSE, &[]));
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Find the `hc` binary on a search path.
pub fn find_hc(search_path: &str) -> Option<PathBuf> {
    search_path
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join("hc"))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing more can be sent, while what the core said before can still be read:
    /// a call that finds that out leaves the connection known to have ended.
    #[test]
    fn a_connection_that_cannot_be_written_to_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hc.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let core = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut hello = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut hello).unwrap();
            stream.write_all(b"{\"result\":{\"framed\":true}}\n").unwrap();
            stream
        });
        let client = HcClient::connect_socket(&socket).unwrap();
        let _open = core.join().unwrap();
        assert!(client.is_connected());
        client.inner.writer.lock().shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(client.machines().unwrap_err(), HcError::Disconnected);
        assert!(!client.is_connected());
    }

    #[test]
    fn an_answer_without_a_list_of_machines_is_not_an_empty_list() {
        let list = |answer: Value| MachineList::read(&answer);
        assert_eq!(list(json!({ "machines": [] })), Ok(MachineList::default()));
        for answer in
            [json!({}), json!({ "machines": null }), json!({ "machines": {} }), json!(null)]
        {
            let error = list(answer.clone()).unwrap_err();
            assert_eq!(error.to_string(), "herdr-core did not say which hosts are connected");
            // It is also asked for before something that is then not sent.
            assert!(!error.may_be_done(), "{answer}");
        }
    }

    #[test]
    fn a_machine_that_cannot_be_read_is_told_of_and_keeps_no_other_back() {
        let read = |unread: Value| {
            let known = json!({ "name": "box", "target": "me@box", "state": "connected" });
            MachineList::read(&json!({ "machines": [unread, known] })).unwrap()
        };
        let named = |list: &MachineList, name: &str| {
            list.named(name).map(|found| found.map(|machine| machine.target.clone()))
        };
        let list = read(json!({ "name": "vps", "target": "me@vps", "state": null }));
        assert_eq!(list.unread, [Some("vps".to_owned())]);
        assert_eq!(named(&list, "box"), Ok(Some("me@box".to_owned())));
        assert_eq!(named(&list, "gone"), Ok(None));
        assert!(named(&list, "vps").is_err());
        // It may be any that is not there.
        for nameless in [
            json!({ "target": "me@vps" }),
            json!({ "name": 7 }),
            json!({ "name": "", "state": "connected" }),
            // All of this one can be read, but no machine is called that.
            json!({ "name": "", "target": "me@vps", "state": "connected" }),
            json!({ "name": " ", "target": "me@vps", "state": "connected" }),
            json!({ "name": " \t", "state": "connected" }),
            json!(null),
        ] {
            let list = read(nameless);
            assert_eq!(list.unread, [None]);
            assert_eq!(list.machines.len(), 1);
            assert_eq!(named(&list, "box"), Ok(Some("me@box".to_owned())));
            assert!(named(&list, "vps").is_err());
        }
    }

    #[test]
    fn a_machine_whose_state_is_not_known_is_not_said_to_be_connected_or_not() {
        let connection = |state: Value| {
            let mut machine = json!({ "name": "box", "target": "me@box" });
            if !state.is_null() {
                machine["state"] = state;
            }
            let list = MachineList::read(&json!({ "machines": [machine] })).unwrap();
            // It is one of the hosts all the same.
            assert_eq!(list.unread, []);
            let machine = &list.machines[0];
            assert_eq!(machine.is_connected(), machine.connection() == Some(true));
            machine.connection()
        };
        assert_eq!(connection(json!("connected")), Some(true));
        for state in ["connecting", "needs_login", "unreachable"] {
            assert_eq!(connection(json!(state)), Some(false), "{state}");
        }
        for state in [json!(null), json!(""), json!("resting")] {
            assert_eq!(connection(state.clone()), None, "{state}");
        }
    }

    #[test]
    fn versions_of_hc_are_compared_as_numbers() {
        assert_eq!(hc_version("hc 0.1.22\n"), Some([0, 1, 22]));
        assert_eq!(hc_version("hc 0.2.0-beta.1"), Some([0, 2, 0]));
        assert!(hc_version("hc 0.1.9") < hc_version("hc 0.1.22"));
        for unknown in ["", "0.1.22", "hc", "hc 0.1", "hc 0.1.x", "herdr 0.1.22"] {
            assert_eq!(hc_version(unknown), None, "{unknown:?}");
        }
        assert_eq!(version_numbers("0.1.22"), Some([0, 1, 22]), "as a core says it");
        assert!(version_withdraws_on_hang_up("0.1.20") && version_withdraws_on_hang_up("0.2.0"));
        for old_or_unknown in ["0.1.19", "0.1.9", "", "new"] {
            assert!(!version_withdraws_on_hang_up(old_or_unknown), "{old_or_unknown:?}");
        }
    }

    #[test]
    fn require_hc_flag_only_enables_for_truthy_values() {
        for truthy in ["1", " 1 ", "true", "TRUE", "yes", "YES"] {
            assert!(hc_required_from(Some(truthy)), "{truthy:?}");
        }
        for falsy in [None, Some(""), Some("0"), Some("false"), Some("no"), Some("2")] {
            assert!(!hc_required_from(falsy), "{falsy:?}");
        }
    }

    #[test]
    fn find_hc_for_test_skips_unless_required() {
        let empty = tempfile::tempdir().unwrap();
        let search = empty.path().to_str().unwrap();
        assert_eq!(find_hc_for_test_in(search, false), None);

        let panicked = std::panic::catch_unwind(|| find_hc_for_test_in(search, true));
        assert!(panicked.is_err(), "missing hc must fail when TEMPEST_REQUIRE_HC is set");
    }

    #[test]
    fn skipped_for_old_hc_panics_when_required_and_missing_old_or_broken() {
        use std::os::unix::fs::PermissionsExt as _;

        let write_fake_hc = |dir: &Path, body: &str, mode: u32| {
            let hc = dir.join("hc");
            std::fs::write(&hc, body).unwrap();
            std::fs::set_permissions(&hc, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        // Missing hc: returns false when optional, panics when required.
        let missing = tempfile::tempdir().unwrap();
        let missing_path = missing.path().to_str().unwrap();
        assert!(!skipped_for_old_hc_in([0, 1, 22], missing_path, false));
        assert!(
            std::panic::catch_unwind(|| { skipped_for_old_hc_in([0, 1, 22], missing_path, true) })
                .is_err()
        );

        // Older hc: skips when optional, panics when required.
        let old = tempfile::tempdir().unwrap();
        write_fake_hc(old.path(), "#!/bin/sh\necho 'hc 0.1.21'\n", 0o755);
        let old_path = old.path().to_str().unwrap();
        assert!(skipped_for_old_hc_in([0, 1, 22], old_path, false));
        assert!(
            std::panic::catch_unwind(|| { skipped_for_old_hc_in([0, 1, 22], old_path, true) })
                .is_err()
        );

        // Non-zero exit from `hc --version`: optional runs test, required panics
        // without echoing child stdout/stderr.
        let failing = tempfile::tempdir().unwrap();
        write_fake_hc(
            failing.path(),
            "#!/bin/sh\necho 'Authorization: Bearer secret-tok' >&2\nexit 1\n",
            0o755,
        );
        let failing_path = failing.path().to_str().unwrap();
        assert!(!skipped_for_old_hc_in([0, 1, 22], failing_path, false));
        let failing_panic =
            std::panic::catch_unwind(|| skipped_for_old_hc_in([0, 1, 22], failing_path, true))
                .unwrap_err();
        let failing_msg = failing_panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| failing_panic.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(!failing_msg.contains("secret-tok"), "panic leaked stderr: {failing_msg}");

        // Unparseable version output: optional runs test, required panics
        // without echoing raw stdout.
        let garbage = tempfile::tempdir().unwrap();
        write_fake_hc(garbage.path(), "#!/bin/sh\necho 'Bearer raw-secret'\n", 0o755);
        let garbage_path = garbage.path().to_str().unwrap();
        assert!(!skipped_for_old_hc_in([0, 1, 22], garbage_path, false));
        let garbage_panic =
            std::panic::catch_unwind(|| skipped_for_old_hc_in([0, 1, 22], garbage_path, true))
                .unwrap_err();
        let garbage_msg = garbage_panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| garbage_panic.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(!garbage_msg.contains("raw-secret"), "panic leaked stdout: {garbage_msg}");

        // Non-executable `hc`: optional runs test, required panics.
        let nonexec = tempfile::tempdir().unwrap();
        write_fake_hc(nonexec.path(), "#!/bin/sh\necho 'hc 0.1.22'\n", 0o644);
        let nonexec_path = nonexec.path().to_str().unwrap();
        assert!(!skipped_for_old_hc_in([0, 1, 22], nonexec_path, false));
        assert!(
            std::panic::catch_unwind(|| { skipped_for_old_hc_in([0, 1, 22], nonexec_path, true) })
                .is_err()
        );

        // Exact or newer version passes in both modes.
        let ok = tempfile::tempdir().unwrap();
        write_fake_hc(ok.path(), "#!/bin/sh\necho 'hc 0.1.22'\n", 0o755);
        let ok_path = ok.path().to_str().unwrap();
        assert!(!skipped_for_old_hc_in([0, 1, 22], ok_path, false));
        assert!(!skipped_for_old_hc_in([0, 1, 22], ok_path, true));
        assert!(!skipped_for_old_hc_in([0, 1, 20], ok_path, true));
    }

    #[test]
    fn what_was_asked_may_be_done_unless_it_was_refused_or_not_sent() {
        let refused = |kind: &str, message: &str| {
            HcError::Refused { kind: kind.into(), message: message.into() }.may_be_done()
        };
        assert!(HcError::Disconnected.may_be_done());
        assert!(HcError::Timeout("terminal.run".into()).may_be_done());
        assert!(!HcError::Unavailable("not installed".into()).may_be_done());
        assert!(refused("unreadable", "no address"));
        assert!(!refused("spawn_failed", "cannot start claude"));
        assert!(!refused("unavailable", "box is unreachable: the connection closed"));
        assert!(!refused("unavailable", "still connecting to box"));
        assert!(refused("unavailable", "lost the line to box during the call"));
        assert!(refused("unavailable", "lost the line during the call: box is not connected"));
        assert!(refused("unavailable", "in words that are not known"));
    }

    #[test]
    fn a_data_directory_of_its_own_has_terminals_of_its_own() {
        let text = |value: &str| Some(value.to_owned());
        let home = "/Users/me/.config/usual";
        assert_eq!(session_for(text("named"), text("/x"), text(home)), "named");
        assert_eq!(session_for(None, None, text(home)), default_session());
        let usual = format!("/Users/me/.config/{}/", default_session());
        assert_eq!(
            session_for(None, text(&usual), text(usual.trim_end_matches('/'))),
            default_session()
        );
        let one = session_for(None, text("/tmp/one"), text(home));
        assert_eq!(one, session_for(None, text("/tmp/one/"), None));
        assert_ne!(one, session_for(None, text("/tmp/two"), text(home)));
        assert!(one.starts_with("tempest3-") && one.len() == 17, "{one}");
    }

    #[test]
    fn a_directory_not_yet_made_has_the_path_it_will_have() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        let written = format!("{}/./new/config", dir.path().display());
        let before = real_path(&written);
        assert_eq!(before, real.join("new/config").to_string_lossy());
        std::fs::create_dir_all(dir.path().join("new/config")).unwrap();
        assert_eq!(real_path(&written), before);
    }

    #[test]
    fn the_later_of_the_two_statuses_is_the_one_reported() {
        let mut terminal: HcTerminal = serde_json::from_value(json!({
            "id": "t", "address": "a", "state": "live",
        }))
        .unwrap();
        assert_eq!(terminal.reported_state(), None);
        terminal.labels.insert(labels::STATUS.into(), "blocked:permission".into());
        terminal.labels.insert(labels::STATUS_AT.into(), "2000".into());
        assert_eq!(terminal.reported_state(), Some("blocked"));
        terminal.status = serde_json::from_value(json!({ "state": "working" })).ok();
        assert!(terminal.status.is_some());
        terminal.status_ms = Some(1000);
        assert_eq!(terminal.reported_state(), Some("blocked"));
        terminal.status_ms = Some(3000);
        assert_eq!(terminal.reported_state(), Some("working"));
    }

    /// What the machine of a [`StandIn`] is.
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Posix,
        /// Has `git`, `python3` and files too: only refusing keeps them unused.
        Windows,
        WindowsWithoutGit,
        /// PowerShell stops before the end of its answer.
        WindowsCutOff,
        /// Has neither a `/bin/sh` nor a PowerShell.
        Neither,
    }

    /// A core with one machine, `box`, which no Mac can be when it is one that
    /// runs Windows. Notes all that reaches that machine.
    struct StandIn {
        client: HcClient,
        machine: Arc<Mutex<(&'static str, Kind)>>,
        /// What takes [`SLOW`] to answer: programs, or methods without one.
        slow: Arc<Mutex<Vec<&'static str>>>,
        reached: Arc<Mutex<Vec<Reached>>>,
        _dir: tempfile::TempDir,
    }

    /// A program and the seconds it was given, or a method without one.
    type Reached = (String, Option<f64>);

    const SLOW: Duration = Duration::from_millis(300);

    impl StandIn {
        fn new(kind: Kind) -> StandIn {
            let dir = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
            let socket = dir.path().join("s.sock");
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let machine = Arc::new(Mutex::new(("one", kind)));
            let reached = Arc::new(Mutex::new(Vec::new()));
            let slow = Arc::new(Mutex::new(Vec::new()));
            let (its_machine, its_reached) = (machine.clone(), reached.clone());
            let its_slow = slow.clone();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                reader.read_line(&mut String::new()).unwrap();
                stream.write_all(b"{\"result\":{\"framed\":true}}\n").unwrap();
                while let Some(frame) = wire::read_frame(&mut reader) {
                    let call: Value = serde_json::from_slice(&frame.payload).unwrap();
                    let (id, kind) = *its_machine.lock();
                    if its_slow.lock().contains(&Self::what(&call)) {
                        std::thread::sleep(SLOW);
                    }
                    let mut reply = Self::answer(id, kind, &call, &mut its_reached.lock());
                    reply["id"] = call["id"].clone();
                    let _ = stream.write_all(&wire::frame(0, DATA, reply.to_string().as_bytes()));
                }
            });
            let client = HcClient::connect_socket(&socket).unwrap();
            StandIn { client, machine, slow, reached, _dir: dir }
        }

        /// The program a call is to run, or its method.
        fn what(call: &Value) -> &str {
            let program = call["params"]["argv"][0].as_str();
            program.or(call["method"].as_str()).unwrap()
        }

        fn answer(id: &str, kind: Kind, call: &Value, reached: &mut Vec<Reached>) -> Value {
            use base64::Engine;
            let (method, params) = (call["method"].as_str().unwrap(), &call["params"]);
            if method == "machine.list" {
                let machine = json!({ "name": "box", "target": "box", "id": id });
                return json!({ "result": { "machines": [machine] } });
            }
            assert_eq!(params["on"], "box", "{call}");
            let program = Self::what(call);
            reached.push((program.to_owned(), params["timeout"].as_f64()));
            let is_there = match program {
                "/bin/sh" => kind == Kind::Posix,
                "powershell.exe" => !matches!(kind, Kind::Posix | Kind::Neither),
                _ => true,
            };
            if !is_there {
                let message = format!("cannot start {program}");
                let data = json!({ "kind": "spawn_failed" });
                return json!({ "error": { "code": 1, "message": message, "data": data } });
            }
            let said = match (program, kind) {
                ("powershell.exe", Kind::Windows) => {
                    "TEMPEST_WINDOWS\nAMD64\nC:\\Users\\me\nC:\\Git\n"
                }
                ("powershell.exe", Kind::WindowsWithoutGit) => {
                    "TEMPEST_WINDOWS\nAMD64\nC:\\Users\\me\n\n"
                }
                _ => "",
            };
            let code = i32::from(kind == Kind::WindowsCutOff);
            let said = base64::engine::general_purpose::STANDARD.encode(said);
            json!({ "result": {
                "code": code, "stdout": said, "text": "", "address": "t1", "state": "live",
            } })
        }

        fn reached(&self) -> Vec<String> {
            std::mem::take(&mut *self.reached.lock()).into_iter().map(|(what, _)| what).collect()
        }

        /// Once all it was sent so far is done.
        fn reached_in_the_end(&self) -> Vec<String> {
            self.client.machines().unwrap();
            self.reached()
        }
    }

    type Attempt = fn(&HcClient) -> Result<(), HcError>;

    fn attempt(client: &HcClient, program: &str) -> Result<(), HcError> {
        let within = Duration::from_secs(5);
        client.exec_argv(Some("box"), &[program], None, &BTreeMap::new(), None, within).map(drop)
    }

    /// All that can be done on a machine, and what of it reaches the machine.
    const ATTEMPTS: [(&str, Attempt); 12] = [
        ("/bin/sh", |client| client.exec(Some("box"), ":", None, Duration::from_secs(5)).map(drop)),
        ("git", |client| attempt(client, "git")),
        ("env", |client| attempt(client, "env")),
        ("python3", |client| attempt(client, "python3")),
        ("file.read", |client| client.file_read(Some("box"), "C:/a", None).map(drop)),
        ("file.write", |client| client.file_write(Some("box"), "C:/a", None, b"").map(drop)),
        ("python3", |client| client.run(python_there()).map(drop)),
        ("python3", |client| client.run_ephemeral(python_there()).map(drop)),
        // The same, asked for by name.
        ("python3", |client| client.call("machine.exec", python_on_box()).map(drop)),
        ("python3", |client| {
            client.call_within("terminal.run", python_on_box(), Duration::from_secs(5)).map(drop)
        }),
        ("file.read", |client| {
            client.call("file.read", json!({ "on": "box", "path": "C:/a" })).map(drop)
        }),
        ("file.write", |client| {
            let params = json!({ "on": "box", "path": "C:/a", "data": "" });
            client.call_within("file.write", params, Duration::from_secs(5)).map(drop)
        }),
    ];

    fn python_on_box() -> Value {
        json!({ "on": "box", "argv": ["python3"], "timeout": 5.0 })
    }

    fn python_there() -> RunParams {
        RunParams {
            argv: vec!["python3".into()],
            cwd: None,
            env: BTreeMap::new(),
            labels: BTreeMap::new(),
            cols: 80,
            rows: 24,
            on: Some("box".into()),
        }
    }

    #[test]
    fn what_is_only_for_posix_systems_never_reaches_a_windows_machine() {
        // Each as the first thing done there on a connection, and then again.
        let kinds = [Kind::Windows, Kind::WindowsWithoutGit];
        for (kind, (name, attempt)) in kinds.iter().flat_map(|kind| ATTEMPTS.map(|a| (*kind, a))) {
            let core = StandIn::new(kind);
            let client = core.client.posix_only();
            let refused = attempt(&client).unwrap_err();
            assert_eq!(refused.kind(), Some(windows::NOT_ON_WINDOWS), "{name}: {refused}");
            assert!(refused.to_string().starts_with("box runs Windows"), "{refused}");
            let asked = core.reached();
            assert_eq!(asked.last().unwrap(), "powershell.exe", "{name}");
            assert!(
                asked.iter().all(|one| one == "/bin/sh" || one == "powershell.exe"),
                "{asked:?}"
            );
            // It has said so once, to all copies of the connection.
            for (name, attempt) in ATTEMPTS {
                let refused = attempt(&core.client.posix_only()).unwrap_err();
                assert_eq!(refused.kind(), Some(windows::NOT_ON_WINDOWS), "{name}: {refused}");
            }
            assert_eq!(core.reached(), [""; 0], "{name}");
            // What is for Windows too is not refused.
            core.client.file_read(Some("box"), "C:/a", None).unwrap();
            self::attempt(&core.client, "python3").unwrap();
            assert_eq!(core.reached(), ["file.read", "python3"]);
        }
    }

    #[test]
    fn a_posix_machine_is_asked_what_it_runs_no_more_than_once() {
        for (first, attempt) in ATTEMPTS {
            let core = StandIn::new(Kind::Posix);
            // Nothing is asked for what may run on any machine.
            attempt(&core.client).unwrap();
            assert_eq!(core.reached(), [first]);
            // That a script runs says enough.
            let client = core.client.posix_only();
            attempt(&client).unwrap();
            let asked = core.reached();
            assert_eq!(asked[asked.len() - 1], first);
            let expected: &[&str] = if first == "/bin/sh" { &[] } else { &["/bin/sh"] };
            assert_eq!(asked[..asked.len() - 1], *expected);
            self::attempt(&client, "git").unwrap();
            core.reached();
            for (name, attempt) in ATTEMPTS {
                attempt(&core.client.posix_only()).unwrap();
                assert_eq!(core.reached(), [name], "after {first}");
            }
        }
    }

    #[test]
    fn a_name_given_to_another_machine_is_not_taken_for_the_one_before() {
        // Nothing tells this connection that another one gave it away, and a
        // core that gives no ids does not show it either.
        let ids = [["one", "two", "three"], [""; 3]];
        for ([one, two, three], (name, attempt)) in
            ids.iter().flat_map(|ids| ATTEMPTS.map(|attempt| (*ids, attempt)))
        {
            let core = StandIn::new(Kind::Posix);
            *core.machine.lock() = (one, Kind::Posix);
            let client = core.client.posix_only();
            self::attempt(&client, "git").unwrap();
            core.reached();
            *core.machine.lock() = (two, Kind::Windows);
            let refused = attempt(&client).unwrap_err();
            assert_eq!(refused.kind(), Some(windows::NOT_ON_WINDOWS), "{name}: {refused}");
            let asked = core.reached();
            assert!(
                asked.iter().all(|one| one == "/bin/sh" || one == "powershell.exe"),
                "{name}: {asked:?}"
            );
            // Nor is a POSIX machine refused for a Windows one before it.
            *core.machine.lock() = (three, Kind::Posix);
            attempt(&client).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(core.reached(), ["/bin/sh", name]);
        }
    }

    #[test]
    fn what_cannot_be_sent_before_the_deadline_is_not_sent_after_it() {
        let core = StandIn::new(Kind::Posix);
        let client = core.client.posix_only();
        attempt(&client, "git").unwrap();
        core.reached();
        core.slow.lock().push("machine.list");
        let write = std::thread::spawn(move || {
            let params = json!({ "on": "box", "path": "/a", "data": "" });
            client.call_within("file.write", params, SLOW * 2)
        });
        // Once it has asked which machine this is, and until its time is up,
        // the connection is taken: it gets that far, and is held up there.
        std::thread::sleep(SLOW / 2);
        let taken = core.client.inner.writer.lock();
        std::thread::sleep(SLOW * 2);
        // It does not wait for the connection longer than it was given.
        assert!(write.is_finished());
        drop(taken);
        let result = write.join().unwrap();
        assert_eq!(result, Err(HcError::Timeout("file.write".into())));
        assert_eq!(core.reached_in_the_end(), [""; 0]);
        assert!(core.client.inner.pending.lock().is_empty());
    }

    #[test]
    fn asking_a_machine_what_it_runs_comes_out_of_the_time_a_caller_gives() {
        let write = |client: &HcClient, within: Duration| {
            let params = json!({ "on": "box", "path": "/a", "data": "" });
            client.call_within("file.write", params, within)
        };
        let out_of_time = |result: Result<Value, HcError>| {
            assert!(matches!(result, Err(HcError::Timeout(_))), "{result:?}");
        };
        // What there is no time left for is not done after all.
        for slow in ["machine.list", "/bin/sh"] {
            let core = StandIn::new(Kind::Posix);
            core.slow.lock().push(slow);
            out_of_time(write(&core.client.posix_only(), SLOW / 3));
            assert!(!core.reached_in_the_end().contains(&"file.write".to_owned()), "{slow}");
        }
        // Each is done in time, but not both.
        let core = StandIn::new(Kind::Posix);
        core.slow.lock().extend(["/bin/sh", "file.write"]);
        out_of_time(write(&core.client.posix_only(), SLOW * 3 / 2));
        // A plain connection has nothing to ask.
        write(&core.client, SLOW * 20).unwrap();
        // A program is given what is left.
        let core = StandIn::new(Kind::Posix);
        core.slow.lock().push("/bin/sh");
        let run = |client: &HcClient, argv: &[&str], within: Duration| {
            client.exec_argv(Some("box"), argv, None, &BTreeMap::new(), None, within)
        };
        run(&core.client.posix_only(), &["git"], SLOW * 20).unwrap();
        let (program, given) = core.reached.lock().last().cloned().unwrap();
        assert_eq!(program, "git");
        assert!(given.unwrap() <= (SLOW * 19).as_secs_f64(), "{given:?}");
    }

    #[test]
    fn a_script_waits_to_hear_of_windows_only_where_it_can_run() {
        let core = StandIn::new(Kind::Windows);
        core.slow.lock().push("powershell.exe");
        let script = |client: &HcClient| client.exec(Some("box"), ":", None, SLOW / 3);
        // It is known by then that it did not start, which is all there is to say.
        let refused = script(&core.client.posix_only()).unwrap_err();
        assert_eq!(refused.kind(), Some("spawn_failed"), "{refused}");
        core.reached_in_the_end();
        script(&core.client).unwrap();
        assert_eq!(core.reached().last().unwrap(), "C:/Git/bin/sh.exe");
    }

    #[test]
    fn a_machine_that_does_not_say_what_it_runs_is_left_alone_and_asked_again() {
        for (kind, why) in
            [(Kind::WindowsCutOff, windows::NO_ANSWER), (Kind::Neither, "spawn_failed")]
        {
            let core = StandIn::new(kind);
            let client = core.client.posix_only();
            for _ in 0..2 {
                let refused = attempt(&client, "python3").unwrap_err();
                assert_eq!(refused.kind(), Some(why), "{refused}");
                assert_eq!(core.reached(), ["/bin/sh", "powershell.exe"]);
            }
        }
    }

    #[test]
    fn a_shell_at_its_prompt_is_told_from_one_running_something() {
        let at_prompt = |name: &str, argv: &[&str]| {
            let argv = argv.iter().map(|arg| arg.to_string()).collect();
            Foreground { name: name.to_owned(), argv, ..Default::default() }.is_shell_at_prompt()
        };
        assert!(at_prompt("zsh", &[]));
        assert!(at_prompt("zsh", &["-zsh"]));
        assert!(at_prompt("zsh", &["/bin/zsh", "-l"]));
        assert!(at_prompt("bash", &["bash", "--login", "-i"]));
        // What an option takes is not a script.
        assert!(at_prompt("bash", &["bash", "--rcfile", "/tmp/project.bashrc", "-i"]));
        assert!(at_prompt("bash", &["/bin/bash", "--posix", "--noprofile", "-l", "-i"]));
        assert!(at_prompt("zsh", &["/bin/zsh", "-l", "-i"]));
        assert!(at_prompt("sh", &["/bin/sh", "-i"]));
        assert!(at_prompt("sh", &["/bin/sh", "--noprofile", "-l", "-i"]));
        assert!(at_prompt("sh", &["/bin/sh", "-l", "-i"]));
        assert!(at_prompt(
            "fish",
            &["/usr/bin/fish", "-l", "-i", "--init-command=set -gx PATH /a $PATH"],
        ));
        assert!(at_prompt("zsh", &["zsh", "-o", "vi"]));
        assert!(!at_prompt("bash", &["bash", "--rcfile", "/tmp/project.bashrc", "build.sh"]));
        assert!(!at_prompt("fish", &["fish", "--command=make"]));
        assert!(at_prompt("pwsh", &["pwsh", "-NoLogo"]));
        assert!(!at_prompt("pwsh", &["pwsh", "-NoLogo", "-c", "-1; Start-Sleep 600"]));
        assert!(!at_prompt("bash", &["bash", "-eo", "pipefail", "build.sh"]));
        assert!(!at_prompt("bash", &["/bin/bash", "build.sh"]));
        assert!(!at_prompt("bash", &["bash", "-e", "./build.sh"]));
        assert!(!at_prompt("sh", &["sh", "-c", "make"]));
        assert!(!at_prompt("zsh", &["/bin/zsh", "-lc", "make"]));
        assert!(!at_prompt("cargo", &["cargo"]));
    }

    #[test]
    fn sessions_are_found_by_their_sockets() {
        let state = tempfile::tempdir().unwrap();
        for (session, socket) in [("live", true), ("stopped", false), ("other", true)] {
            let dir = state.path().join(session);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("core.json"), "{}").unwrap();
            if socket {
                std::fs::write(dir.join(format!("{session}.sock")), "").unwrap();
            }
        }
        // A holder's socket is not a session's.
        std::fs::write(state.path().join("live/live.holder.1.sock"), "").unwrap();
        let names = |found: Vec<(String, PathBuf)>| -> Vec<String> {
            found.into_iter().map(|(name, _)| name).collect()
        };
        assert_eq!(names(sessions_in(None, state.path())), ["live", "other"]);

        let shared = tempfile::tempdir().unwrap();
        std::fs::write(shared.path().join("b.sock"), "").unwrap();
        std::fs::write(shared.path().join("a.sock"), "").unwrap();
        std::fs::write(shared.path().join("notes.txt"), "").unwrap();
        std::fs::write(shared.path().join("a.holder.f07a.sock"), "").unwrap();
        let found = sessions_in(Some(shared.path()), state.path());
        assert_eq!(found[0].1, shared.path().join("a.sock"));
        assert_eq!(names(found), ["a", "b"]);
    }
}
