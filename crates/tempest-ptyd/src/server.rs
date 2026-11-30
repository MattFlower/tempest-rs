//! tempest-ptyd: holds PTYs so they can outlive the Tempest app.
//!
//! The daemon is deliberately dumb. It spawns what it is told to spawn with
//! exactly the environment it is given, relays bytes, keeps a bounded ring
//! of recent output per terminal and a journal of hook events. It relays
//! and remembers; it never interprets. All Tempest logic stays in the app.
//!
//! Threads: one accepting clients, a reader and a writer per client, a
//! reader and a waiter per terminal, one accepting hook connections, and
//! one watching for idleness. Everything they share is in [`State`] behind
//! one lock, which is never held across I/O that can block.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tempest_proto::PROTOCOL_VERSION;
use tempest_proto::frame::{self, Frame, FrameDecoder};
use tempest_proto::message::{
    DisconnectPolicy, Event, JournaledHookEvent, Message, Request, RequestEnvelope,
    TerminalDescriptor, event_value, response_value,
};
use tempest_proto::paths::{
    DaemonInfo, DaemonPaths, daemon_paths, ensure_private_dir, is_pid_alive,
};

use crate::host::{HostSink, PtyHost, SpawnParams};
use crate::mode_tracker::ModeTracker;

/// A client this far behind is dropped; it re-attaches from the ring.
const MAX_CLIENT_BACKLOG_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_IDLE_EXIT: Duration = Duration::from_secs(30);
const KILL_GRACE: Duration = Duration::from_secs(3);
/// Hook events kept per agent process, for replay to a returning app.
const MAX_HOOK_EVENTS_PER_PID: usize = 200;
/// Processes remembered as having lost early hook events.
const MAX_HOOK_HISTORY_LOST_PIDS: usize = 4096;
const MAX_HOOK_EVENTS: usize = 4_000;
const MAX_HOOK_PAYLOAD_BYTES: usize = 256 * 1024;
/// Cap on the journal's total payload size; the oldest events go first.
const MAX_HOOK_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
/// A connection that has not said hello by then is closed, so it cannot
/// keep the daemon alive.
const HELLO_DEADLINE: Duration = Duration::from_secs(10);

pub struct DaemonOptions {
    pub dir: std::path::PathBuf,
    pub build: String,
    /// How long to linger with no terminals and no client before exiting.
    pub idle_exit: Duration,
    /// Called once the daemon has released its files.
    pub on_stopped: Option<Box<dyn Fn() + Send + Sync>>,
}

struct Client {
    sender: mpsc::Sender<Vec<u8>>,
    /// Bytes queued for this client and not yet written to its socket.
    backlog: Arc<AtomicUsize>,
    stream: UnixStream,
    authed: bool,
    /// It asked for the hook journal, so it is an app that shows hook events.
    wants_hooks: bool,
}

struct TerminalRecord {
    started_at: String,
    meta: Option<Value>,
    /// Modes set by output that may already have left the ring.
    modes: ModeTracker,
    pid: u32,
}

struct JournalEntry {
    n: u64,
    pid: u64,
    payload: String,
    attended: bool,
}

#[derive(Default)]
struct State {
    host: PtyHost,
    clients: HashMap<u64, Client>,
    next_client_id: u64,
    records: HashMap<String, TerminalRecord>,
    /// Hook events in arrival order, kept while the app is away.
    hook_journal: VecDeque<JournalEntry>,
    hook_counter: u64,
    hook_journal_bytes: usize,
    /// Processes whose oldest events were dropped, oldest flag first.
    hook_history_lost: VecDeque<u64>,
    disconnect_policy: Option<DisconnectPolicy>,
    /// The client whose MCP server the front door forwards to.
    mcp_upstream: Option<(u64, u16, String)>,
    /// When the daemon last became idle (no clients, no terminals).
    idle_since: Option<Instant>,
    holds_lock: bool,
}

struct Shared {
    paths: DaemonPaths,
    build: String,
    token: String,
    idle_exit: Duration,
    on_stopped: Option<Box<dyn Fn() + Send + Sync>>,
    state: Mutex<State>,
    /// Stopping has begun: no new work is taken.
    stopped: AtomicBool,
    /// Stopping is complete: the files are released.
    finished: AtomicBool,
}

fn now_iso() -> String {
    humantime::format_rfc3339_millis(SystemTime::now()).to_string()
}

fn random_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Compare without revealing where two tokens first differ.
fn safe_token_equal(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (x, y)| diff | (x ^ y))
            == 0
}

/// True when something accepts connections on `socket_path`.
pub fn can_connect(socket_path: &Path) -> bool {
    socket_path.exists() && UnixStream::connect(socket_path).is_ok()
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// The daemon. Cheap to clone; every clone is the same daemon.
#[derive(Clone)]
pub struct Daemon {
    shared: Arc<Shared>,
}

/// Delivers a terminal's output and exit to the daemon.
struct Sink(Arc<Shared>);

impl HostSink for Sink {
    fn output(&self, id: &str, generation: u64, data: Vec<u8>) {
        let shared = &self.0;
        let mut state = shared.state.lock();
        let Some(seq) = state.host.record_output(id, generation, &data) else {
            return;
        };
        if let Some(record) = state.records.get_mut(id) {
            record.modes.feed(&data);
        }
        if state.clients.values().any(|client| client.authed) {
            let frame = frame::encode_output(id, seq, &data);
            shared.broadcast(&mut state, &frame);
        }
    }

    fn exit(&self, id: &str, generation: u64, code: i32) {
        let shared = &self.0;
        let mut state = shared.state.lock();
        if !state.host.record_exit(id, generation, code) {
            return;
        }
        if let Some(record) = state.records.remove(id) {
            // The agent is gone; its history can no longer affect anything.
            let pid = record.pid as u64;
            state.hook_journal.retain(|entry| entry.pid != pid);
            state.hook_journal_bytes = state
                .hook_journal
                .iter()
                .map(|entry| entry.payload.len())
                .sum();
            state.hook_history_lost.retain(|lost| *lost != pid);
        }
        let event = event_value(&Event::Exit {
            id: id.to_owned(),
            code,
        });
        shared.broadcast(&mut state, &frame::encode_json(&event));
        shared.update_idle(&mut state);
    }
}

impl Shared {
    // --- Sending ---

    /// Queue a frame for one client, dropping the client if it has fallen
    /// too far behind.
    fn send_to(self: &Arc<Self>, state: &mut State, client_id: u64, frame: Vec<u8>) {
        let Some(client) = state.clients.get(&client_id) else {
            return;
        };
        let backlog = client.backlog.fetch_add(frame.len(), Ordering::AcqRel) + frame.len();
        if client.sender.send(frame).is_err() || backlog > MAX_CLIENT_BACKLOG_BYTES {
            if backlog > MAX_CLIENT_BACKLOG_BYTES {
                eprintln!("[ptyd] dropping client that fell too far behind");
            }
            self.close_client(state, client_id);
        }
    }

    fn broadcast(self: &Arc<Self>, state: &mut State, frame: &[u8]) {
        let authed: Vec<u64> = state
            .clients
            .iter()
            .filter(|(_, client)| client.authed)
            .map(|(id, _)| *id)
            .collect();
        for client_id in authed {
            self.send_to(state, client_id, frame.to_vec());
        }
    }

    fn respond(
        self: &Arc<Self>,
        state: &mut State,
        client_id: u64,
        rid: Option<u32>,
        ok: bool,
        error: Option<String>,
        fields: Value,
    ) {
        if let Some(rid) = rid {
            let response = response_value(rid, ok, error, fields);
            self.send_to(state, client_id, frame::encode_json(&response));
        }
    }

    // --- Clients ---

    /// Forget a client and hang up on it. If it was the last authenticated
    /// one and the policy is to kill, the terminals go too.
    fn close_client(self: &Arc<Self>, state: &mut State, client_id: u64) {
        let Some(client) = state.clients.remove(&client_id) else {
            return;
        };
        let _ = client.stream.shutdown(std::net::Shutdown::Both);
        if state
            .mcp_upstream
            .as_ref()
            .is_some_and(|(owner, _, _)| *owner == client_id)
        {
            state.mcp_upstream = None;
        }
        let has_authed_client = state.clients.values().any(|other| other.authed);
        let kill =
            state.disconnect_policy.unwrap_or(DisconnectPolicy::Kill) == DisconnectPolicy::Kill;
        if client.authed && !has_authed_client && kill && !state.host.is_empty() {
            eprintln!(
                "[ptyd] last client left; stopping {} terminal(s)",
                state.host.len()
            );
            let shared = self.clone();
            std::thread::spawn(move || {
                shared.kill_all_and_wait();
            });
        }
        self.update_idle(state);
    }

    fn describe_terminals(&self, state: &State) -> Vec<TerminalDescriptor> {
        state
            .host
            .list()
            .into_iter()
            .map(|terminal| {
                let record = state.records.get(&terminal.id);
                TerminalDescriptor {
                    id: terminal.id,
                    pid: terminal.pid,
                    cols: terminal.cols,
                    rows: terminal.rows,
                    seq: terminal.seq,
                    started_at: record
                        .map(|record| record.started_at.clone())
                        .unwrap_or_default(),
                    meta: record.and_then(|record| record.meta.clone()),
                }
            })
            .collect()
    }

    // --- Requests ---

    fn handle_request(self: &Arc<Self>, client_id: u64, envelope: RequestEnvelope) {
        let rid = envelope.rid;
        let mut state = self.state.lock();
        let state = &mut *state;

        if let Request::Hello {
            token,
            on_disconnect,
            ..
        } = &envelope.request
        {
            if !safe_token_equal(token, &self.token) {
                self.respond(
                    state,
                    client_id,
                    rid,
                    false,
                    Some("unauthorized".into()),
                    Value::Null,
                );
                self.close_after_flush(state, client_id);
                return;
            }
            if let Some(client) = state.clients.get_mut(&client_id) {
                client.authed = true;
                let _ = client.stream.set_read_timeout(None);
            }
            if on_disconnect.is_some() {
                state.disconnect_policy = *on_disconnect;
            }
            let fields = json!({
                "protocol": PROTOCOL_VERSION,
                "daemon": { "pid": std::process::id(), "build": self.build },
                "terminals": self.describe_terminals(state),
            });
            self.respond(state, client_id, rid, true, None, fields);
            return;
        }

        if !state
            .clients
            .get(&client_id)
            .is_some_and(|client| client.authed)
        {
            self.respond(
                state,
                client_id,
                rid,
                false,
                Some("unauthorized".into()),
                Value::Null,
            );
            self.close_after_flush(state, client_id);
            return;
        }

        match envelope.request {
            Request::Hello { .. } => unreachable!("handled above"),

            Request::List => {
                let fields = json!({ "terminals": self.describe_terminals(state) });
                self.respond(state, client_id, rid, true, None, fields);
            }

            Request::Spawn {
                id,
                command,
                cwd,
                env,
                cols,
                rows,
                meta,
            } => {
                let params = SpawnParams {
                    id: id.clone(),
                    command,
                    cwd,
                    env,
                    cols,
                    rows,
                };
                match state.host.spawn(params, Arc::new(Sink(self.clone()))) {
                    Ok(pid) => {
                        state.records.insert(
                            id,
                            TerminalRecord {
                                started_at: now_iso(),
                                meta,
                                modes: ModeTracker::default(),
                                pid,
                            },
                        );
                        self.update_idle(state);
                        self.respond(state, client_id, rid, true, None, json!({ "pid": pid }));
                    }
                    Err(error) => {
                        self.respond(state, client_id, rid, false, Some(error), Value::Null)
                    }
                }
            }

            Request::Attach { id } => {
                let buffered = state.host.buffered_output(&id);
                let exit_code = state.host.exit_code(&id);
                if buffered.is_none() && exit_code.is_none() {
                    let error = format!("Terminal {id} is not running");
                    self.respond(state, client_id, rid, false, Some(error), Value::Null);
                    return;
                }
                let truncated = buffered.as_ref().is_some_and(|buffered| buffered.truncated);
                let alt_screen = state
                    .records
                    .get(&id)
                    .is_some_and(|record| record.modes.alt_screen());
                if let (Some(rid), Some(buffered)) = (rid, &buffered) {
                    // A ring that has dropped its beginning no longer holds the
                    // sequences that set the terminal's modes; put them back first.
                    let mut data = Vec::new();
                    if truncated && let Some(record) = state.records.get(&id) {
                        data = record.modes.preamble();
                    }
                    data.extend_from_slice(&buffered.data);
                    self.send_to(
                        state,
                        client_id,
                        frame::encode_replay(rid, buffered.seq, &data),
                    );
                }
                let live = state
                    .host
                    .list()
                    .into_iter()
                    .find(|terminal| terminal.id == id);
                let fields = json!({
                    "seq": buffered.as_ref().map_or(0, |buffered| buffered.seq),
                    "running": live.is_some(),
                    "exitCode": exit_code,
                    "truncated": truncated,
                    "altScreen": alt_screen,
                    "cols": live.as_ref().map(|terminal| terminal.cols),
                    "rows": live.as_ref().map(|terminal| terminal.rows),
                });
                self.respond(state, client_id, rid, true, None, fields);
            }

            Request::Resize { id, cols, rows } => {
                state.host.resize(&id, cols, rows);
                self.respond(state, client_id, rid, true, None, Value::Null);
            }

            Request::Kill { id } => {
                state.host.kill(&id);
                self.respond(state, client_id, rid, true, None, Value::Null);
            }

            Request::SetMeta { id, meta } => {
                let found = match state.records.get_mut(&id) {
                    Some(record) => {
                        record.meta = Some(meta);
                        true
                    }
                    None => false,
                };
                self.respond(state, client_id, rid, found, None, Value::Null);
            }

            Request::McpUpstream { port, token } => {
                // Remembered for the MCP front door, which arrives with the
                // agent work in Phase 4.
                state.mcp_upstream = Some((client_id, port, token));
                self.respond(state, client_id, rid, true, None, Value::Null);
            }

            Request::Hooks { after } => {
                let after = after.unwrap_or(0);
                if let Some(client) = state.clients.get_mut(&client_id) {
                    client.wants_hooks = true;
                }
                let events: Vec<JournaledHookEvent> = state
                    .hook_journal
                    .iter()
                    .filter(|entry| entry.n > after)
                    .map(|entry| JournaledHookEvent {
                        n: entry.n,
                        payload: entry.payload.clone(),
                        attended: Some(entry.attended),
                        history_lost: state.hook_history_lost.contains(&entry.pid).then_some(true),
                    })
                    .collect();
                let fields = json!({ "last": state.hook_counter, "events": events });
                self.respond(state, client_id, rid, true, None, fields);
            }

            Request::HooksSeen { up_to } => {
                for entry in state
                    .hook_journal
                    .iter_mut()
                    .filter(|entry| entry.n <= up_to)
                {
                    entry.attended = true;
                }
                self.respond(state, client_id, rid, true, None, Value::Null);
            }

            Request::HookNote { payload } => {
                if payload.len() <= MAX_HOOK_PAYLOAD_BYTES {
                    self.record_hook_event(state, payload);
                }
                self.respond(state, client_id, rid, true, None, Value::Null);
            }

            Request::Shutdown { kill_all } => {
                if kill_all {
                    let shared = self.clone();
                    std::thread::spawn(move || {
                        let remaining = shared.kill_all_and_wait();
                        {
                            let mut state = shared.state.lock();
                            let fields = json!({ "remaining": remaining });
                            shared.respond(&mut state, client_id, rid, true, None, fields);
                        }
                        shared.stop();
                    });
                } else {
                    let remaining = state.host.len();
                    self.respond(
                        state,
                        client_id,
                        rid,
                        true,
                        None,
                        json!({ "remaining": remaining }),
                    );
                    if remaining == 0 {
                        let shared = self.clone();
                        std::thread::spawn(move || shared.stop());
                    }
                }
            }
        }
    }

    /// Hang up on a client once what is queued for it has been written.
    fn close_after_flush(self: &Arc<Self>, state: &mut State, client_id: u64) {
        // Dropping the sender lets the writer drain its queue and then close.
        if let Some(client) = state.clients.remove(&client_id) {
            let _ = client.stream.shutdown(std::net::Shutdown::Read);
        }
        self.update_idle(state);
    }

    // --- Hooks ---

    fn note_hook_history_lost(state: &mut State, pid: u64) {
        if !state.hook_history_lost.contains(&pid) {
            state.hook_history_lost.push_back(pid);
        }
        // Bounded: forget the oldest flags rather than grow for the daemon's life.
        while state.hook_history_lost.len() > MAX_HOOK_HISTORY_LOST_PIDS {
            state.hook_history_lost.pop_front();
        }
    }

    fn record_hook_event(self: &Arc<Self>, state: &mut State, payload: String) {
        // Not JSON: nothing the app could use.
        let Ok(parsed) = serde_json::from_str::<Value>(&payload) else {
            return;
        };
        let pid = parsed.get("pid").and_then(Value::as_u64).unwrap_or(0);
        state.hook_counter += 1;
        let n = state.hook_counter;
        // Whether an app is there to show this event now. The daemon does
        // not interpret it; a returning app uses it to tell news from history.
        let attended = state.clients.values().any(|client| client.wants_hooks);
        state.hook_journal_bytes += payload.len();
        state.hook_journal.push_back(JournalEntry {
            n,
            pid,
            payload: payload.clone(),
            attended,
        });

        if state
            .hook_journal
            .iter()
            .filter(|entry| entry.pid == pid)
            .count()
            > MAX_HOOK_EVENTS_PER_PID
            && let Some(index) = state.hook_journal.iter().position(|entry| entry.pid == pid)
            && let Some(dropped) = state.hook_journal.remove(index)
        {
            state.hook_journal_bytes -= dropped.payload.len();
            Self::note_hook_history_lost(state, pid);
        }
        while state.hook_journal.len() > 1
            && (state.hook_journal.len() > MAX_HOOK_EVENTS
                || state.hook_journal_bytes > MAX_HOOK_JOURNAL_BYTES)
        {
            let dropped = state.hook_journal.pop_front().expect("more than one entry");
            state.hook_journal_bytes -= dropped.payload.len();
            // Kept even when nothing of the process is left in the journal:
            // its next event still has to say that earlier ones are missing.
            Self::note_hook_history_lost(state, dropped.pid);
        }

        let event = event_value(&Event::Hook { n, payload });
        self.broadcast(state, &frame::encode_json(&event));
    }

    // --- Lifetime ---

    fn update_idle(&self, state: &mut State) {
        let idle = state.clients.is_empty() && state.host.is_empty();
        match (idle, state.idle_since) {
            (true, None) => state.idle_since = Some(Instant::now()),
            (false, Some(_)) => state.idle_since = None,
            _ => {}
        }
    }

    /// Hang up every terminal, then SIGKILL whatever is still alive after a
    /// grace period. Each PTY child leads its own session, so signalling the
    /// negative pid reaches everything it started in that process group.
    /// Returns the number of terminals that would not die.
    fn kill_all_and_wait(&self) -> usize {
        let targets: Vec<(String, u32)> = {
            let mut state = self.state.lock();
            let targets = state
                .host
                .list()
                .into_iter()
                .map(|t| (t.id, t.pid))
                .collect();
            state.host.kill_all();
            targets
        };
        let running = || self.state.lock().host.len();
        let deadline = Instant::now() + KILL_GRACE;
        while running() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        let alive: Vec<String> = self
            .state
            .lock()
            .host
            .list()
            .into_iter()
            .map(|t| t.id)
            .collect();
        for (id, pid) in targets {
            if pid == 0 {
                continue;
            }
            // The process group outlives its leader while anything is left in
            // it, and its id cannot be reused meanwhile, so the group is always
            // safe to signal. The bare pid of a terminal that already exited is
            // not: it may belong to an unrelated process by now.
            // SAFETY: kill only sends a signal; a missing target is an error we ignore.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
                if alive.contains(&id) {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        }
        let hard_deadline = Instant::now() + Duration::from_secs(1);
        while running() > 0 && Instant::now() < hard_deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        let remaining = running();
        self.update_idle(&mut self.state.lock());
        remaining
    }

    /// Whether the lock file still names this process.
    fn owns_lock(&self) -> bool {
        read_pid(&self.paths.lock_path) == Some(std::process::id())
    }

    /// Release the socket, info file and lock. Does not touch terminals.
    fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let (holds_lock, backlogs) = {
            let mut state = self.state.lock();
            let mut backlogs = Vec::new();
            for (_, client) in state.clients.drain() {
                // Stop reading, but let what is queued (a shutdown's own
                // response, for one) be written: dropping the client drops
                // its sender, and its writer hangs up once the queue is empty.
                let _ = client.stream.shutdown(std::net::Shutdown::Read);
                backlogs.push(client.backlog.clone());
            }
            (std::mem::take(&mut state.holds_lock), backlogs)
        };
        let flushed = Instant::now() + Duration::from_secs(1);
        while backlogs
            .iter()
            .any(|backlog| backlog.load(Ordering::Acquire) > 0)
            && Instant::now() < flushed
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Wake the accept loops, which notice the stop and end.
        let _ = UnixStream::connect(&self.paths.socket_path);
        let _ = UnixStream::connect(&self.paths.hook_socket_path);
        // If another daemon took the lock over (it judged this one dead),
        // the files at these paths are now its own.
        if holds_lock && self.owns_lock() {
            for file in [
                &self.paths.socket_path,
                &self.paths.hook_socket_path,
                &self.paths.info_path,
                &self.paths.lock_path,
            ] {
                let _ = std::fs::remove_file(file);
            }
        }
        self.finished.store(true, Ordering::Release);
        if let Some(on_stopped) = &self.on_stopped {
            on_stopped();
        }
    }
}

impl Daemon {
    pub fn new(options: DaemonOptions) -> std::io::Result<Self> {
        let shared = Shared {
            paths: daemon_paths(&options.dir, &options.build),
            build: options.build,
            token: random_token()?,
            idle_exit: options.idle_exit,
            on_stopped: options.on_stopped,
            state: Mutex::new(State::default()),
            stopped: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        };
        Ok(Self {
            shared: Arc::new(shared),
        })
    }

    pub fn paths(&self) -> &DaemonPaths {
        &self.shared.paths
    }

    /// One daemon per directory and build. The lock file holds the owner's
    /// pid. A lock whose owner is dead, or alive but not answering on the
    /// socket, is stale and is taken over.
    fn acquire_lock(&self) -> std::io::Result<bool> {
        let paths = &self.shared.paths;
        let me = std::process::id();
        for _ in 0..3 {
            // Written elsewhere and linked into place, so the lock never
            // exists without its owner's pid in it.
            let mine = paths.lock_path.with_extension(format!("lock.new-{me}"));
            write_private(&mine, me.to_string().as_bytes())?;
            let linked = std::fs::hard_link(&mine, &paths.lock_path);
            let _ = std::fs::remove_file(&mine);
            match linked {
                Ok(()) => {
                    self.shared.state.lock().holds_lock = true;
                    return Ok(true);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }

            // The lock may vanish between the two calls; then look again.
            let Some(owner) = read_pid(&paths.lock_path) else {
                continue;
            };
            if is_pid_alive(owner) {
                // The owner may still be between taking the lock and listening.
                for _ in 0..10 {
                    if can_connect(&paths.socket_path) {
                        return Ok(false);
                    }
                    if !is_pid_alive(owner) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                if can_connect(&paths.socket_path) {
                    return Ok(false);
                }
            }

            // Take the stale lock over atomically. Renaming it aside succeeds
            // for exactly one contender; removing it would let a second
            // contender, who read the same dead pid, delete the lock the first
            // had just created.
            eprintln!("[ptyd] taking over stale lock held by pid {owner}");
            let aside = paths.lock_path.with_extension(format!("lock.stale-{me}"));
            if std::fs::rename(&paths.lock_path, &aside).is_err() {
                // Someone else took it over first; look again.
                continue;
            }
            if read_pid(&aside) != Some(owner) {
                // The lock changed hands between reading and renaming: what
                // we moved belongs to a live daemon. Put it back unless a new
                // one appeared.
                let _ = std::fs::hard_link(&aside, &paths.lock_path);
            }
            let _ = std::fs::remove_file(&aside);
        }
        Ok(false)
    }

    /// Take the lock, bind the sockets and publish the info file. Returns
    /// false when another live daemon already serves this build.
    pub fn start(&self) -> std::io::Result<bool> {
        let shared = &self.shared;
        let paths = &shared.paths;
        ensure_private_dir(&paths.dir)?;
        if let Some(socket_dir) = paths.socket_path.parent() {
            ensure_private_dir(socket_dir)?;
        }
        if !self.acquire_lock()? {
            return Ok(false);
        }

        let _ = std::fs::remove_file(&paths.socket_path);
        let listener = UnixListener::bind(&paths.socket_path)?;
        std::fs::set_permissions(&paths.socket_path, std::fs::Permissions::from_mode(0o600))?;
        let _ = std::fs::remove_file(&paths.hook_socket_path);
        let hook_listener = UnixListener::bind(&paths.hook_socket_path)?;
        std::fs::set_permissions(
            &paths.hook_socket_path,
            std::fs::Permissions::from_mode(0o600),
        )?;

        let info = DaemonInfo {
            pid: std::process::id(),
            protocol: PROTOCOL_VERSION,
            build: shared.build.clone(),
            token: shared.token.clone(),
            socket_path: paths.socket_path.to_string_lossy().into_owned(),
            started_at: now_iso(),
        };
        let temporary = paths
            .info_path
            .with_extension(format!("json.tmp-{}", std::process::id()));
        let mut contents = serde_json::to_vec_pretty(&info).expect("info serializes");
        contents.push(b'\n');
        write_private(&temporary, &contents)?;
        std::fs::rename(&temporary, &paths.info_path)?;

        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("ptyd-accept".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if shared.stopped.load(Ordering::Acquire) {
                            break;
                        }
                        if let Ok(stream) = stream {
                            accept_client(&shared, stream);
                        }
                    }
                })?;
        }
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("ptyd-hooks".into())
                .spawn(move || {
                    for stream in hook_listener.incoming() {
                        if shared.stopped.load(Ordering::Acquire) {
                            break;
                        }
                        if let Ok(stream) = stream {
                            accept_hook(&shared, stream);
                        }
                    }
                })?;
        }
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("ptyd-idle".into())
                .spawn(move || {
                    let tick = (shared.idle_exit / 4)
                        .clamp(Duration::from_millis(10), Duration::from_secs(1));
                    while !shared.stopped.load(Ordering::Acquire) {
                        std::thread::sleep(tick);
                        let idle_for = shared.state.lock().idle_since.map(|since| since.elapsed());
                        if idle_for.is_some_and(|idle| idle >= shared.idle_exit) {
                            eprintln!("[ptyd] idle; exiting");
                            shared.stop();
                        }
                    }
                })?;
        }

        eprintln!(
            "[ptyd] pid {} build {} listening on {}",
            std::process::id(),
            shared.build,
            paths.socket_path.display()
        );
        shared.update_idle(&mut shared.state.lock());
        Ok(true)
    }

    /// Stop every terminal and release the daemon's files. For SIGTERM.
    pub fn terminate(&self) {
        self.shared.kill_all_and_wait();
        self.shared.stop();
    }

    /// Release the socket, info file and lock. Does not touch terminals.
    pub fn stop(&self) {
        self.shared.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }
}

/// Serve one client: a writer thread drains its queue to the socket, and
/// this spawns a reader thread that decodes and handles its frames.
fn accept_client(shared: &Arc<Shared>, stream: UnixStream) {
    let (Ok(read_half), Ok(mut write_half)) = (stream.try_clone(), stream.try_clone()) else {
        return;
    };
    // Until it says hello, a connection gets a deadline.
    let _ = read_half.set_read_timeout(Some(HELLO_DEADLINE));
    let (sender, queue) = mpsc::channel::<Vec<u8>>();
    let backlog = Arc::new(AtomicUsize::new(0));
    let client_id = {
        let mut state = shared.state.lock();
        state.next_client_id += 1;
        let client_id = state.next_client_id;
        let client = Client {
            sender,
            backlog: backlog.clone(),
            stream,
            authed: false,
            wants_hooks: false,
        };
        state.clients.insert(client_id, client);
        shared.update_idle(&mut state);
        client_id
    };

    std::thread::spawn(move || {
        // Ends when the client is forgotten (its sender dropped) or the
        // socket fails; either way, hang up.
        for frame in queue {
            if write_half.write_all(&frame).is_err() {
                break;
            }
            backlog.fetch_sub(frame.len(), Ordering::AcqRel);
        }
        let _ = write_half.shutdown(std::net::Shutdown::Both);
    });

    let shared = shared.clone();
    std::thread::spawn(move || {
        let mut read_half = read_half;
        let mut decoder = FrameDecoder::default();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let count = match read_half.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            let frames = match decoder.push(&buffer[..count]) {
                Ok(frames) => frames,
                Err(error) => {
                    eprintln!("[ptyd] malformed stream from client: {error}");
                    break;
                }
            };
            for frame in frames {
                match frame {
                    Frame::Input { id, data } => {
                        let mut state = shared.state.lock();
                        if state
                            .clients
                            .get(&client_id)
                            .is_some_and(|client| client.authed)
                        {
                            state.host.write(&id, &data);
                        }
                    }
                    Frame::Json(value) => match Message::from_value(value.clone()) {
                        Some(Message::Request(envelope)) => {
                            shared.handle_request(client_id, envelope)
                        }
                        // An op this version does not know is refused, not ignored,
                        // so a newer client learns it is talking to an older daemon.
                        None if value.get("t").and_then(Value::as_str) == Some("req") => {
                            let rid = value
                                .get("rid")
                                .and_then(Value::as_u64)
                                .map(|rid| rid as u32);
                            let op = value.get("op").and_then(Value::as_str).unwrap_or("?");
                            let error = format!("unknown op {op}");
                            let mut state = shared.state.lock();
                            shared.respond(
                                &mut state,
                                client_id,
                                rid,
                                false,
                                Some(error),
                                Value::Null,
                            );
                        }
                        _ => {}
                    },
                    Frame::Output { .. } | Frame::Replay { .. } => {}
                }
            }
        }
        let mut state = shared.state.lock();
        shared.close_client(&mut state, client_id);
    });
}

/// Agents' hook commands connect, send one JSON object and disconnect.
/// Accepting at once, whether or not an app is connected, is what keeps a
/// hook from stalling its agent while Tempest is closed.
fn accept_hook(shared: &Arc<Shared>, mut stream: UnixStream) {
    let shared = shared.clone();
    std::thread::spawn(move || {
        let _ = stream.set_read_timeout(Some(HELLO_DEADLINE));
        let mut payload = Vec::new();
        let mut buffer = [0u8; 16 * 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    payload.extend_from_slice(&buffer[..count]);
                    if payload.len() > MAX_HOOK_PAYLOAD_BYTES {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        if payload.is_empty() {
            return;
        }
        let payload = String::from_utf8_lossy(&payload).into_owned();
        let mut state = shared.state.lock();
        shared.record_hook_event(&mut state, payload);
    });
}
