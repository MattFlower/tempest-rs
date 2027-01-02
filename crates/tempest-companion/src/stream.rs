//! One live terminal on a WebSocket (docs/companion-api.md, "Live
//! terminals").
//!
//! The daemon watches a terminal as an observer, which herdr-core never
//! sizes the terminal to nor lets type, and passes its bytes on. What a
//! phone types goes in through a second attachment with no size
//! (`typing`). herdr-core's bytes are taken on its reader thread as they
//! come and kept in a bounded buffer, so a phone that reads slowly holds
//! nothing up: its buffer is dropped and it is sent the screen afresh.
//!
//! No byte of a terminal's output or of what is typed is logged.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::http::StatusCode;
use parking_lot::Mutex;
use serde_json::Value;
use tempest_hc::{AttachSink, Attachment, HcClient, HcTerminal};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::agents::{Agents, changed, core_failure, core_unavailable, not_running};
use crate::api::{EndReason, ScreenReason, StreamMessage};
use crate::auth::Granted;
use crate::hub::CoreAddress;
use crate::listen::Conn;
use crate::server::{Failure, SESSION_ENDED};
use crate::typing::Keyboard;

/// The most a phone may send in one message: what it types.
pub const MAX_TYPED: usize = 16 * 1024;
/// The most history a stream opens with.
pub const MAX_HISTORY: u32 = 1000;
/// The most output sent in one message.
const CHUNK: usize = 64 * 1024;
/// How often the switch for typing into shells is looked at, to tell a
/// phone that watches. (What is typed reads it for itself, each time.)
const LOOK_AT_SWITCH: Duration = Duration::from_millis(500);
/// How many looks at the switch between looks at the terminal itself.
const LOOK_AGAIN: u32 = 4;
/// How often a terminal's size is asked for where herdr-core does not
/// tell it.
const LOOK_AT_SIZE: Duration = Duration::from_secs(1);

/// What a stream may use, and how patient it is.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Output held for one phone before it is dropped and the screen sent
    /// afresh.
    pub buffer: usize,
    /// Streams one phone may hold, and all phones together.
    pub per_phone: usize,
    pub total: usize,
    /// How long one message may take to go out before the phone is cut off.
    pub send_within: Duration,
    /// The least time between two fresh screens for a phone that lags.
    pub resync_every: Duration,
    /// How often, and for how long, a lost terminal is looked for again.
    pub retry_every: Duration,
    pub retry_for: Duration,
    /// Whether to ask herdr-core to tell the terminal's size. Off only in
    /// tests, to follow the size as with a core that cannot.
    pub ask_for_sizes: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            buffer: 1024 * 1024,
            per_phone: 4,
            total: 16,
            send_within: Duration::from_secs(30),
            resync_every: Duration::from_secs(1),
            retry_every: Duration::from_millis(200),
            retry_for: Duration::from_secs(60),
            ask_for_sizes: true,
        }
    }
}

/// What herdr-core sent for one attachment, in order.
enum Part {
    Bytes(Vec<u8>),
    /// The terminal is this size, and a repaint follows.
    Size(u16, u16),
}

#[derive(Default)]
struct Held {
    parts: VecDeque<Part>,
    bytes: usize,
    /// Too much was waiting: it was thrown away, and nothing more is kept.
    dropped: bool,
    /// herdr-core ended the attachment, and why (null: the connection).
    closed: Option<Value>,
}

/// One attachment's output on its way to a phone.
struct Feed {
    held: Mutex<Held>,
    most: usize,
    wake: Notify,
}

/// Fills a feed on herdr-core's reader thread. It never waits.
struct FeedSink(Arc<Feed>);

impl AttachSink for FeedSink {
    fn data(&mut self, bytes: &[u8]) {
        {
            let mut held = self.0.held.lock();
            if held.dropped {
                return;
            }
            if held.bytes + bytes.len() > self.0.most {
                held.parts.clear();
                held.bytes = 0;
                held.dropped = true;
            } else {
                held.bytes += bytes.len();
                held.parts.push_back(Part::Bytes(bytes.to_vec()));
            }
        }
        self.0.wake.notify_one();
    }

    fn resized(&mut self, cols: u16, rows: u16) {
        {
            let mut held = self.0.held.lock();
            if held.dropped {
                return;
            }
            held.parts.push_back(Part::Size(cols, rows));
        }
        self.0.wake.notify_one();
    }

    fn closed(&mut self, reason: Value) {
        self.0.held.lock().closed = Some(reason);
        self.0.wake.notify_one();
    }
}

/// A terminal being watched. Dropping it stops the watching.
pub struct Watching {
    feed: Arc<Feed>,
    _attachment: Attachment,
    /// The terminal as herdr-core bound it.
    terminal: HcTerminal,
    /// Whether herdr-core tells the size before each repaint.
    sizes_told: bool,
}

/// Why a terminal could not be watched.
pub enum Unwatched {
    /// Its program has ended.
    Ended(Option<i32>),
    /// There is no such terminal, or not any more.
    Gone(Failure),
    /// Perhaps later: herdr-core, or the machine, is away for now.
    NotNow(Failure),
    Never(Failure),
}

impl Unwatched {
    /// As the answer to a request to open a stream.
    pub fn failure(self) -> Failure {
        match self {
            Unwatched::Ended(_) => not_running(),
            Unwatched::Gone(failure) | Unwatched::NotNow(failure) | Unwatched::Never(failure) => {
                failure
            }
        }
    }
}

/// A place among the streams, given back when dropped.
pub struct Slot {
    streams: Arc<Streams>,
    phone: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.streams.open.lock();
        if let Some(count) = open.get_mut(&self.phone) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.phone);
            }
        }
    }
}

pub struct Streams {
    agents: Arc<Agents>,
    core: CoreAddress,
    pub limits: Limits,
    /// The connection every stream's bytes come over: one of its own, so
    /// that a flood of output is never in front of an answer the daemon
    /// waits for elsewhere.
    client: Mutex<Option<HcClient>>,
    /// How many streams each phone holds.
    open: Mutex<HashMap<String, usize>>,
}

impl Streams {
    pub fn new(agents: Arc<Agents>, core: CoreAddress, limits: Limits) -> Arc<Streams> {
        Arc::new(Streams { agents, core, limits, client: Mutex::default(), open: Mutex::default() })
    }

    fn client(&self) -> Result<HcClient, Failure> {
        let mut client = self.client.lock();
        if let Some(client) = client.as_ref().filter(|client| client.is_connected()) {
            return Ok(client.clone());
        }
        let fresh = HcClient::connect_socket(&self.core.socket).map_err(|_| core_unavailable())?;
        *client = Some(fresh.clone());
        Ok(fresh)
    }

    /// A place for one more stream of this phone's, if there is one.
    pub fn slot(self: &Arc<Self>, phone: &str) -> Result<Slot, Failure> {
        let mut open = self.open.lock();
        let all: usize = open.values().sum();
        let its = open.get(phone).copied().unwrap_or(0);
        if all >= self.limits.total || its >= self.limits.per_phone {
            return Err(Failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_busy",
                "Too many terminals are being watched; close one first".into(),
            ));
        }
        open.insert(phone.to_owned(), its + 1);
        Ok(Slot { streams: self.clone(), phone: phone.to_owned() })
    }

    /// Start watching terminal `id`, as herdr-core has it now. Blocks.
    pub fn watch(&self, id: &str, history: u32) -> Result<Watching, Unwatched> {
        let retry = |failure: Failure| match failure.1 {
            "herdr_core_unavailable" | "host_unreachable" => Unwatched::NotNow(failure),
            "agent_not_found" => Unwatched::Gone(failure),
            _ => Unwatched::Never(failure),
        };
        let asking = self.agents.client().map_err(retry)?;
        let (terminal, _) = self.agents.find_any(&asking, id).map_err(retry)?;
        if !terminal.is_live() {
            return Err(Unwatched::Ended(terminal.exit_code));
        }
        let client = self.client().map_err(retry)?;
        let feed = Arc::new(Feed {
            held: Mutex::default(),
            most: self.limits.buffer,
            wake: Notify::new(),
        });
        let sink = Box::new(FeedSink(feed.clone()));
        let address = &terminal.address;
        let attached = if self.limits.ask_for_sizes {
            client.watch(address, history, sink)
        } else {
            client
                .observe(address, history, sink)
                .map(|(attachment, bound)| (attachment, bound, false))
        };
        let (attachment, bound, sizes_told) = attached.map_err(|error| match error.kind() {
            Some("finished" | "not_found") => Unwatched::Ended(terminal.exit_code),
            // Lost, and herdr-core has yet to start it again.
            Some("unavailable") => Unwatched::NotNow(core_unavailable()),
            Some(_) if !address.contains('/') => Unwatched::Never(core_failure(error, address)),
            _ => Unwatched::NotNow(core_failure(error, address)),
        })?;
        // Another terminal under that address, in the moment between.
        if bound.created_ms != terminal.created_ms {
            return Err(Unwatched::NotNow(changed()));
        }
        Ok(Watching { feed, _attachment: attachment, terminal: bound, sizes_told })
    }

    /// The size of the terminal a stream watches, asked of herdr-core.
    fn size_of(&self, address: &str) -> Option<(u16, u16)> {
        let terminal = self.agents.client().ok()?.get(address).ok()?;
        Some((terminal.cols, terminal.rows))
    }
}

/// A stream's way to type: an attachment with no size, which herdr-core
/// lets type but never sizes the terminal to. Made when first needed, and
/// again whenever the terminal's program is another.
pub struct Typist {
    streams: Arc<Streams>,
    writer: Option<Writer>,
}

struct Writer {
    address: String,
    created_ms: u64,
    pid: Option<u32>,
    attachment: Attachment,
    gone: Arc<AtomicBool>,
}

/// What a typist is sent back, which is what the watcher shows already.
struct Unread(Arc<AtomicBool>);

impl AttachSink for Unread {
    fn data(&mut self, _bytes: &[u8]) {}

    fn closed(&mut self, _reason: Value) {
        self.0.store(true, Ordering::Release);
    }
}

impl Keyboard for Typist {
    fn ready(&mut self, terminal: &HcTerminal) -> Result<bool, Failure> {
        let same = |writer: &Writer| {
            writer.address == terminal.address
                && writer.created_ms == terminal.created_ms
                && writer.pid == terminal.pid
                && !writer.gone.load(Ordering::Acquire)
        };
        if self.writer.as_ref().is_some_and(same) {
            return Ok(false);
        }
        {
            self.writer = None;
            let client = self.streams.client()?;
            let gone = Arc::new(AtomicBool::new(false));
            let address = &terminal.address;
            let (attachment, bound) = client
                .attach_checked(address, 0, 0, 0, false, Box::new(Unread(gone.clone())))
                .map_err(|error| core_failure(error, address))?;
            // What was checked is what must be typed into.
            if bound.created_ms != terminal.created_ms || bound.pid != terminal.pid {
                return Err(changed());
            }
            self.writer = Some(Writer {
                address: address.clone(),
                created_ms: terminal.created_ms,
                pid: terminal.pid,
                attachment,
                gone,
            });
        }
        Ok(true)
    }

    fn write(&mut self, terminal: &HcTerminal, bytes: &[u8]) -> Result<(), Failure> {
        // Attached before the checks were made, or the checks are stale.
        if self.ready(terminal)? {
            return Err(changed());
        }
        let writer = self.writer.as_ref().expect("ready");
        writer.attachment.write_checked(bytes).map_err(|_| core_unavailable())
    }
}

/// Why a stream stops.
enum Stop {
    /// The session, the pairing or the listener is over: say so (4401).
    Session,
    /// The phone is gone, or takes nothing.
    Gone,
    /// The terminal is over: said, then closed.
    Ended,
}

/// Where a stream's output comes from just now.
enum Source {
    Live(Box<Watching>),
    /// Being attached, on a blocking thread.
    Attaching(JoinHandle<Result<Watching, Unwatched>>),
    /// Lost; tried again at this time.
    Waiting(tokio::time::Instant),
}

struct Stream {
    streams: Arc<Streams>,
    agents: Arc<Agents>,
    id: String,
    socket: WebSocket,
    granted: Granted,
    conn: Conn,
    heartbeat: Duration,
    source: Source,
    /// Why the next repaint comes, until it has been said.
    reason: Option<ScreenReason>,
    /// The size the phone was last told.
    told: Option<(u16, u16)>,
    /// Since when the terminal has been out of reach.
    lost: Option<Instant>,
    /// The exit code herdr-core gave when it ended the attachment.
    exit_code: Option<i32>,
    resynced: Instant,
    /// When the phone was last sent anything.
    spoke: tokio::time::Instant,
    typist: Arc<Mutex<Typist>>,
    typing: Option<JoinHandle<Result<(), Failure>>>,
    hinting: Option<JoinHandle<Option<&'static str>>>,
    /// What the phone was last told about typing.
    hint: Option<Option<&'static str>>,
    shells: bool,
    _slot: Slot,
}

/// Wait for a task that may not be there.
async fn done<T>(task: &mut Option<JoinHandle<T>>) -> Option<T> {
    match task {
        Some(handle) => {
            let result = handle.await.ok();
            *task = None;
            result
        }
        None => std::future::pending().await,
    }
}

/// Serve one terminal to one phone until either is done. `first` is the
/// terminal, watched already, and `hint` what typing into it would get.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    streams: Arc<Streams>,
    agents: Arc<Agents>,
    id: String,
    socket: WebSocket,
    granted: Granted,
    conn: Conn,
    heartbeat: Duration,
    first: Watching,
    hint: Option<&'static str>,
    slot: Slot,
) {
    let typist = Arc::new(Mutex::new(Typist { streams: streams.clone(), writer: None }));
    let shells = agents.shell_input();
    let mut stream = Stream {
        streams,
        agents,
        id,
        socket,
        granted,
        conn,
        heartbeat,
        source: Source::Live(Box::new(first)),
        reason: Some(ScreenReason::Open),
        told: None,
        lost: None,
        exit_code: None,
        resynced: Instant::now(),
        spoke: tokio::time::Instant::now(),
        typist,
        typing: None,
        hinting: None,
        hint: None,
        shells,
        _slot: slot,
    };
    let stop = stream.run(hint).await;
    // Typing still in hand is let finish; its attachment goes with it.
    let Stream { mut socket, .. } = stream;
    let frame = match stop {
        Stop::Gone => return,
        Stop::Session => CloseFrame { code: SESSION_ENDED, reason: "session ended".into() },
        Stop::Ended => CloseFrame { code: 1000, reason: "terminal ended".into() },
    };
    let closing = socket.send(Message::Close(Some(frame)));
    let _ = tokio::time::timeout(Duration::from_secs(5), closing).await;
}

/// How often a phone is asked whether it is still there. One that answers
/// has the terminal on its screen: an app in the background does not.
const PING_EVERY: Duration = Duration::from_secs(5);
/// For how long after an answer that is taken to be so.
const LOOKING_FOR: Duration = Duration::from_secs(15);

impl Stream {
    /// Whether the session this was opened under is over.
    fn over(&self) -> bool {
        Instant::now() >= self.granted.expires
            || !matches!(self.granted.ended.has_changed(), Ok(false))
            || !matches!(self.conn.closed.has_changed(), Ok(false))
    }

    async fn push(&mut self, message: Message) -> Result<(), Stop> {
        if self.over() {
            return Err(Stop::Session);
        }
        let (mut ended, mut closed) = (self.granted.ended.clone(), self.conn.closed.clone());
        let expires = tokio::time::Instant::from(self.granted.expires);
        let within = self.streams.limits.send_within;
        let sending = self.socket.send(message);
        tokio::select! {
            biased;
            // A phone that takes nothing does not keep its session's end
            // from being seen.
            _ = tokio::time::sleep_until(expires) => Err(Stop::Session),
            _ = ended.changed() => Err(Stop::Session),
            _ = closed.changed() => Err(Stop::Session),
            sent = tokio::time::timeout(within, sending) => match sent {
                Ok(Ok(())) => {
                    self.spoke = tokio::time::Instant::now();
                    Ok(())
                }
                // Gone, or too slow to be worth holding a place for.
                _ => Err(Stop::Gone),
            },
        }
    }

    /// Not a word to the phone's user, so the next heartbeat comes when it
    /// would have.
    async fn ping(&mut self) -> Result<(), Stop> {
        let spoke = self.spoke;
        self.push(Message::Ping(Default::default())).await?;
        self.spoke = spoke;
        Ok(())
    }

    async fn say(&mut self, message: StreamMessage) -> Result<(), Stop> {
        let text = serde_json::to_string(&message).map_err(|_| Stop::Gone)?;
        self.push(Message::Text(text.into())).await
    }

    /// Tell the phone what typing would get, if that is news.
    async fn say_hint(&mut self, refused: Option<&'static str>) -> Result<(), Stop> {
        if self.hint == Some(refused) {
            return Ok(());
        }
        self.hint = Some(refused);
        self.say(StreamMessage::Input { refused: refused.map(str::to_owned) }).await
    }

    /// Work out again what typing would get, off this thread.
    fn look_at_typing(&mut self) {
        let (agents, id) = (self.agents.clone(), self.id.clone());
        self.hinting = Some(tokio::task::spawn_blocking(move || agents.would_refuse(&id)));
    }

    fn attach(&mut self, history: u32) {
        let (streams, id) = (self.streams.clone(), self.id.clone());
        self.source =
            Source::Attaching(tokio::task::spawn_blocking(move || streams.watch(&id, history)));
    }

    /// Say that a repaint of a `columns` by `rows` screen follows.
    async fn announce(&mut self, columns: u16, rows: u16) -> Result<(), Stop> {
        let reason = self.reason.take().unwrap_or(ScreenReason::Resized);
        self.told = Some((columns, rows));
        self.say(StreamMessage::Screen { columns, rows, reason }).await
    }

    /// Send on what herdr-core has sent, and deal with its being dropped
    /// or ended.
    async fn drain(&mut self) -> Result<(), Stop> {
        let Source::Live(watching) = &self.source else {
            return Ok(());
        };
        let (parts, dropped, closed) = {
            let mut held = watching.feed.held.lock();
            held.bytes = 0;
            (std::mem::take(&mut held.parts), held.dropped, held.closed.take())
        };
        let size = (watching.terminal.cols, watching.terminal.rows);
        for part in parts {
            match part {
                // The size it was already told, with nothing new to say
                // of it (herdr-core's first word after an attach).
                Part::Size(columns, rows)
                    if self.reason.is_none() && self.told == Some((columns, rows)) => {}
                Part::Size(columns, rows) => self.announce(columns, rows).await?,
                Part::Bytes(bytes) => {
                    // A core that does not tell the size: it is the one
                    // the terminal had when it was attached.
                    if self.reason.is_some() {
                        self.announce(size.0, size.1).await?;
                    }
                    for chunk in bytes.chunks(CHUNK) {
                        self.push(Message::Binary(chunk.to_vec().into())).await?;
                    }
                }
            }
        }
        if let Some(reason) = closed {
            // Over, or lost: finding the terminal again tells which.
            self.exit_code = reason["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok());
            self.lost.get_or_insert_with(Instant::now);
            self.reason = Some(ScreenReason::Reattached);
            self.attach(0);
        } else if dropped {
            // The phone has caught up with nothing: show it the screen
            // as it is, but not more often than it can be worth.
            let since = self.resynced.elapsed();
            let wait = self.streams.limits.resync_every.saturating_sub(since);
            self.reason = Some(ScreenReason::Lagged);
            self.source = Source::Waiting(tokio::time::Instant::now() + wait);
        }
        Ok(())
    }

    /// What came of attaching.
    async fn attached(&mut self, result: Option<Result<Watching, Unwatched>>) -> Result<(), Stop> {
        let limits = &self.streams.limits;
        let again = tokio::time::Instant::now() + limits.retry_every;
        match result {
            Some(Ok(watching)) => {
                self.resynced = Instant::now();
                if self.lost.take().is_some() {
                    // It may be another program now.
                    self.look_at_typing();
                }
                // What arrived while it was being attached.
                watching.feed.wake.notify_one();
                self.source = Source::Live(Box::new(watching));
                Ok(())
            }
            Some(Err(ended @ (Unwatched::Ended(_) | Unwatched::Gone(_)))) => {
                let code = match ended {
                    Unwatched::Ended(code) => code,
                    _ => None,
                };
                let exit_code = code.or(self.exit_code);
                self.say(StreamMessage::Ended { reason: EndReason::Exited, exit_code }).await?;
                Err(Stop::Ended)
            }
            Some(Err(Unwatched::NotNow(_))) | None
                if self.lost.get_or_insert_with(Instant::now).elapsed() < limits.retry_for =>
            {
                self.source = Source::Waiting(again);
                Ok(())
            }
            _ => {
                let ended =
                    StreamMessage::Ended { reason: EndReason::Unavailable, exit_code: None };
                self.say(ended).await?;
                Err(Stop::Ended)
            }
        }
    }

    /// Something the phone typed: judged and typed off this thread, one
    /// at a time.
    /// When the terminal on the phone's screen was made, if one is: one
    /// that is attached, and whose `screen` the phone has been sent.
    fn shown(&self) -> Option<u64> {
        match &self.source {
            Source::Live(watching) if self.reason.is_none() => Some(watching.terminal.created_ms),
            _ => None,
        }
    }

    fn type_this(&mut self, bytes: Vec<u8>, shown: u64) {
        let (agents, id, typist) = (self.agents.clone(), self.id.clone(), self.typist.clone());
        let (expires, ended, closed) =
            (self.granted.expires, self.granted.ended.clone(), self.conn.closed.clone());
        self.typing = Some(tokio::task::spawn_blocking(move || {
            let live = || {
                Instant::now() < expires
                    && matches!(ended.has_changed(), Ok(false))
                    && matches!(closed.has_changed(), Ok(false))
            };
            agents.type_bytes(&id, shown, &bytes, &mut *typist.lock(), &live)
        }));
    }

    async fn typed(&mut self, result: Option<Result<(), Failure>>) -> Result<(), Stop> {
        match result {
            // Typed; which says little of what the next thing would get
            // (Backspace is typed in `!` mode too).
            Some(Ok(())) => {
                if self.hint != Some(None) && self.hinting.is_none() {
                    self.look_at_typing();
                }
                Ok(())
            }
            Some(Err(Failure(_, "unauthorized", _))) => Err(Stop::Session),
            Some(Err(Failure(_, kind, message))) => {
                self.say(StreamMessage::Refused { kind: kind.into(), message }).await?;
                // One key refused is not the terminal refusing: look.
                if self.hinting.is_none() {
                    self.look_at_typing();
                }
                Ok(())
            }
            None => {
                let message = "Something went wrong in the daemon".to_owned();
                self.say(StreamMessage::Refused { kind: "internal".into(), message }).await
            }
        }
    }

    async fn run(&mut self, hint: Option<&'static str>) -> Stop {
        if let Err(stop) = self.first(hint).await {
            return stop;
        }
        self.follow().await.err().unwrap_or(Stop::Gone)
    }

    /// The first frames: the size, what typing would get, the screen.
    async fn first(&mut self, hint: Option<&'static str>) -> Result<(), Stop> {
        if let Source::Live(watching) = &self.source {
            // The size comes first, from herdr-core or from the terminal
            // as it was bound; then whether typing is on offer.
            let told = watching.feed.held.lock().parts.front().and_then(|part| match part {
                Part::Size(columns, rows) => Some((*columns, *rows)),
                Part::Bytes(_) => None,
            });
            let bound = (watching.terminal.cols, watching.terminal.rows);
            let (columns, rows) = told.unwrap_or(bound);
            if told.is_some() {
                watching.feed.held.lock().parts.pop_front();
            }
            self.announce(columns, rows).await?;
        }
        self.say_hint(hint).await
    }

    async fn follow(&mut self) -> Result<(), Stop> {
        let session_over = tokio::time::sleep_until(self.granted.expires.into());
        tokio::pin!(session_over);
        let mut switch = tokio::time::interval(LOOK_AT_SWITCH);
        let mut sizes = tokio::time::interval(LOOK_AT_SIZE);
        let mut pings = tokio::time::interval(PING_EVERY);
        self.agents.looked_at(&self.id, LOOKING_FOR);
        let mut sizing: Option<JoinHandle<Option<(u16, u16)>>> = None;
        let mut looked = 0;
        loop {
            let quiet = tokio::time::sleep_until(self.spoke + self.heartbeat);
            let (feed, polled, wait, attaching) = match &mut self.source {
                Source::Live(watching) => {
                    (Some(watching.feed.clone()), !watching.sizes_told, None, None)
                }
                Source::Attaching(handle) => (None, false, None, Some(handle)),
                Source::Waiting(until) => (None, false, Some(*until), None),
            };
            tokio::select! {
                biased;
                // Out of time, the phone was removed, or its network was
                // turned off.
                _ = &mut session_over => return Err(Stop::Session),
                _ = self.granted.ended.changed() => return Err(Stop::Session),
                _ = self.conn.closed.changed() => return Err(Stop::Session),
                result = done(&mut self.typing) => self.typed(result).await?,
                incoming = self.socket.recv(), if self.typing.is_none() => match incoming {
                    Some(Ok(Message::Binary(bytes))) => match self.shown() {
                        Some(shown) => self.type_this(bytes.to_vec(), shown),
                        // Nothing is typed into what the phone has not
                        // been shown: the terminal is being found again.
                        None => {
                            let Failure(_, kind, _) = core_unavailable();
                            let message = "The terminal is being attached again; nothing was typed".to_owned();
                            self.say(StreamMessage::Refused { kind: kind.into(), message }).await?;
                        }
                    },
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Err(Stop::Gone),
                    Some(Ok(Message::Pong(_))) => self.agents.looked_at(&self.id, LOOKING_FOR),
                    // Nothing is asked of the phone in text yet.
                    Some(Ok(_)) => {}
                },
                result = done(&mut self.hinting) => {
                    if let Some(refused) = result {
                        self.say_hint(refused).await?;
                    }
                }
                result = async { attaching.expect("attaching").await.ok() }, if attaching.is_some() => {
                    self.source = Source::Waiting(tokio::time::Instant::now());
                    self.attached(result).await?;
                }
                _ = tokio::time::sleep_until(wait.unwrap_or_else(tokio::time::Instant::now)), if wait.is_some() => {
                    self.attach(0);
                }
                _ = switch.tick() => {
                    // At once when the switch changes, and every couple
                    // of seconds for what the terminal itself became.
                    let shells = self.agents.shell_input();
                    looked += 1;
                    if (shells != self.shells || looked >= LOOK_AGAIN) && self.hinting.is_none() {
                        self.shells = shells;
                        looked = 0;
                        self.look_at_typing();
                    }
                }
                _ = sizes.tick(), if polled && sizing.is_none() => {
                    if let Source::Live(watching) = &self.source {
                        let (streams, address) = (self.streams.clone(), watching.terminal.address.clone());
                        sizing = Some(tokio::task::spawn_blocking(move || streams.size_of(&address)));
                    }
                }
                _ = pings.tick() => self.ping().await?,
                size = done(&mut sizing) => {
                    // Another size, and nothing said so: attach again for
                    // a repaint at it.
                    if let Some(Some(size)) = size
                        && self.told.is_some_and(|told| told != size)
                        && matches!(self.source, Source::Live(_))
                    {
                        self.reason = Some(ScreenReason::Resized);
                        self.attach(0);
                    }
                }
                // After the timers, which output without end must not
                // keep from their turn.
                _ = async { feed.as_ref().expect("live").wake.notified().await }, if feed.is_some() => {
                    self.drain().await?;
                }
                _ = quiet => self.say(StreamMessage::Heartbeat {}).await?,
            }
        }
    }
}
