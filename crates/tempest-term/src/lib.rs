//! Terminal sessions: a PTY, the emulator state it feeds, and a paint-ready
//! snapshot of that state. Nothing here depends on the UI toolkit.
//!
//! Output path: a reader thread per terminal parses PTY bytes into the
//! emulator behind a lock and raises one coalesced wake-up. The UI takes a
//! snapshot when it paints. A terminal nobody paints costs parsing only.

pub mod hosted;
pub mod keys;
pub mod mouse;
pub mod osc;
pub mod paint;
pub mod palette;
mod serialize;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, NamedColor, Processor, Rgb, StdSyncHandler};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use parking_lot::Mutex;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, SlavePty, native_pty_system};

/// A scratch terminal that a terminal's stream heard from herdr-core is
/// played into, piece by piece, to be written back out as text with escape
/// sequences the way tempest2 serializes its xterm: the normal screen with
/// its history, then, when a program has the alternate screen up, a switch
/// to it and its contents, then the modes that are on.
pub struct Replay {
    term: Term<alacritty_terminal::event::VoidListener>,
    processor: Processor,
    /// Whether the paint's first screen clear has been seen.
    cleared: bool,
}

impl Replay {
    /// A terminal of `size` that keeps `history` lines of scrollback.
    pub fn new(size: TermSize, history: usize) -> Self {
        let config = Config { scrolling_history: history, ..Config::default() };
        Replay {
            term: Term::new(config, &size, alacritty_terminal::event::VoidListener),
            processor: Processor::new(),
            cleared: false,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        if !self.cleared {
            self.cleared = true;
            // The paint clears the screen before it draws. In a fresh
            // terminal that pushes a blank row into the history, which the
            // terminal being read never had: drop it.
            const CLEAR: &[u8] = b"\x1b[2J";
            if let Some(at) = rest.windows(CLEAR.len()).position(|window| window == CLEAR) {
                let (head, tail) = rest.split_at(at + CLEAR.len());
                self.processor.advance(&mut self.term, head);
                self.term.grid_mut().clear_history();
                rest = tail;
            }
        }
        self.processor.advance(&mut self.term, rest);
    }

    /// The last `max_lines` lines of the normal screen and its history,
    /// then the alternate screen if it is up, then the modes.
    pub fn finish(mut self, max_lines: usize) -> String {
        // An update a program began and has not ended yet is shown, as it
        // would be once a real terminal gave up waiting for its end.
        self.processor.stop_sync(&mut self.term);
        let mode = *self.term.mode();
        let mut out = String::new();
        if mode.contains(TermMode::ALT_SCREEN) {
            let rows = self.term.screen_lines();
            let alternate = serialize::serialize_lines(&self.term, rows, true);
            self.term.swap_alt();
            out.push_str(&serialize::serialize_lines(&self.term, max_lines, true));
            out.push_str("\x1b[?1049h\x1b[H");
            out.push_str(&alternate);
        } else {
            out.push_str(&serialize::serialize_lines(&self.term, max_lines, true));
        }
        let modes = [
            (TermMode::APP_CURSOR, "\x1b[?1h"),
            (TermMode::APP_KEYPAD, "\x1b[?66h"),
            (TermMode::BRACKETED_PASTE, "\x1b[?2004h"),
            (TermMode::INSERT, "\x1b[4h"),
            (TermMode::ORIGIN, "\x1b[?6h"),
            (TermMode::FOCUS_IN_OUT, "\x1b[?1004h"),
        ];
        for (flag, sequence) in modes {
            if mode.contains(flag) {
                out.push_str(sequence);
            }
        }
        if !mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7l");
        }
        if mode.contains(TermMode::MOUSE_MOTION) {
            out.push_str("\x1b[?1003h");
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            out.push_str("\x1b[?1002h");
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            out.push_str("\x1b[?1000h");
        }
        out
    }
}

/// Play `bytes` into a [`Replay`] of `size` keeping `history` lines, and
/// write out its last `max_lines` lines.
pub fn replay(bytes: &[u8], size: TermSize, history: usize, max_lines: usize) -> String {
    let mut replay = Replay::new(size, history);
    replay.feed(bytes);
    replay.finish(max_lines)
}

/// Grid size in cells, with the cell size in pixels for programs that ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl TermSize {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self { cols: cols.max(2), rows: rows.max(1), cell_width: 8, cell_height: 16 }
    }

    fn pty_size(self) -> PtySize {
        PtySize {
            rows: self.rows,
            cols: self.cols,
            pixel_width: self.cols.saturating_mul(self.cell_width),
            pixel_height: self.rows.saturating_mul(self.cell_height),
        }
    }
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

/// What to run in a terminal.
#[derive(Clone, Debug, Default)]
pub struct SpawnOptions {
    /// Program and arguments. Empty means the user's login shell.
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub scrollback_lines: usize,
    /// Output saved from an earlier session ([`Terminal::serialize`]), shown
    /// above the new program's output.
    pub restored_scrollback: Option<String>,
}

/// Things the UI needs to hear about. Output is not among them: it arrives
/// as [`TerminalEvent::Wakeup`], at most once per snapshot taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    Wakeup,
    Title(String),
    Bell,
    /// Starting the program succeeded and its child process or remote session is running.
    Started,
    /// Starting the program failed before it could run (followed by `Exit(None)`).
    SpawnFailed(String),
    Exit(Option<u32>),
    /// The shell reported a new working directory (OSC 7).
    Cwd(String),
    /// The program asked for a desktop notification (OSC 9 or 99).
    Notification {
        title: String,
        body: Option<String>,
    },
    /// The program reported progress (OSC 9;4). `value` is a percentage.
    Progress {
        state: osc::ProgressState,
        value: u8,
    },
    /// The program put text on the clipboard (OSC 52). Reading the
    /// clipboard that way is not allowed.
    Clipboard(String),
}

struct Shared {
    backend: Box<dyn Backend>,
    events: UnboundedSender<TerminalEvent>,
    /// Set by the reader when there is unpainted output; cleared by `snapshot`.
    dirty: AtomicBool,
    size: Mutex<TermSize>,
    bytes_read: AtomicU64,
    /// When the oldest keystroke not yet reflected in a snapshot was sent.
    pending_input: Mutex<Option<Instant>>,
    output_since_input: AtomicBool,
    /// Latest agent status reported by the program via OSC 7501 (`working`,
    /// `blocked`, `idle`, etc.).
    agent_status: Mutex<Option<String>>,
}

impl Shared {
    fn write(&self, bytes: &[u8]) {
        self.backend.write(bytes);
    }

    fn try_write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.backend.try_write(bytes)
    }

    fn wake(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let _ = self.events.unbounded_send(TerminalEvent::Wakeup);
        }
    }
}

/// Receives the emulator's side effects (replies to queries, title changes).
struct Listener(Arc<Shared>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => self.0.write(text.as_bytes()),
            Event::Title(title) => {
                let _ = self.0.events.unbounded_send(TerminalEvent::Title(title));
            }
            Event::ResetTitle => {
                let _ = self.0.events.unbounded_send(TerminalEvent::Title(String::new()));
            }
            Event::ClipboardStore(_, text) => {
                let _ = self.0.events.unbounded_send(TerminalEvent::Clipboard(text));
            }
            Event::Bell => {
                let _ = self.0.events.unbounded_send(TerminalEvent::Bell);
            }
            Event::ColorRequest(index, format) => {
                let rgb = palette::default_indexed(index);
                let rgb = match index {
                    i if i == NamedColor::Foreground as usize => palette::DEFAULT_FG,
                    i if i == NamedColor::Background as usize => palette::DEFAULT_BG,
                    i if i == NamedColor::Cursor as usize => palette::DEFAULT_CURSOR,
                    _ => rgb,
                };
                let rgb = Rgb { r: (rgb >> 16) as u8, g: (rgb >> 8) as u8, b: rgb as u8 };
                self.0.write(format(rgb).as_bytes());
            }
            Event::TextAreaSizeRequest(format) => {
                let size = *self.0.size.lock();
                let reply = format(WindowSize {
                    num_lines: size.rows,
                    num_cols: size.cols,
                    cell_width: size.cell_width,
                    cell_height: size.cell_height,
                });
                self.0.write(reply.as_bytes());
            }
            _ => {}
        }
    }
}

/// A program that begins a synchronized update (`CSI ? 2026 h`) holds its
/// output back until it ends the update. If it never does, and sends nothing
/// more, nobody would release what it wrote. This waits out the parser's
/// deadline and releases it. Updates that end in the same read, which is
/// nearly all of them, never get here.
fn watch_synchronized_update(
    deadline: Instant,
    processor: &Arc<Mutex<Processor<StdSyncHandler>>>,
    term: &Arc<FairMutex<Term<Listener>>>,
    shared: &Arc<Shared>,
    watching: &Arc<AtomicBool>,
) {
    if watching.swap(true, Ordering::AcqRel) {
        return;
    }
    let (processor, term, shared, finished) =
        (processor.clone(), term.clone(), shared.clone(), watching.clone());
    let spawned = std::thread::Builder::new().name("pty-sync".into()).spawn(move || {
        let mut deadline = deadline;
        loop {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let mut processor = processor.lock();
            match processor.sync_timeout().sync_timeout() {
                // The update ended on its own.
                None => break,
                // A newer update is pending; wait for that one instead.
                Some(newer) if newer > Instant::now() => deadline = newer,
                Some(_) => {
                    processor.stop_sync(&mut *term.lock());
                    shared.wake();
                    break;
                }
            }
        }
        finished.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        watching.store(false, Ordering::Release);
    }
}

/// A running terminal. Cheap to clone; all clones refer to the same session.
#[derive(Clone)]
pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    shared: Arc<Shared>,
    /// Releases the backend when the last clone goes.
    _guard: Arc<Guard>,
    /// Known once the program has started.
    pid: Arc<OnceLock<u32>>,
}

/// Where a terminal's program actually runs: a PTY in this process, or a
/// session daemon.
pub trait Backend: Send + Sync + 'static {
    /// Send bytes to the program, as typed.
    fn write(&self, bytes: &[u8]);
    /// Send bytes to the program, reporting I/O errors or an exited backend.
    fn try_write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.write(bytes);
        Ok(())
    }
    fn resize(&self, size: TermSize);
    /// Nobody holds the terminal any more. A PTY in this process ends its
    /// program, since nothing else could reach it; a daemon just stops
    /// sending.
    fn release(&self);
}

struct Guard(Arc<Shared>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.backend.release();
    }
}

/// A PTY owned by this process.
struct LocalPty {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// The program's process id, which is also its process group's.
    pid: Option<u32>,
    /// Set once the program has been seen to end.
    ended: Arc<AtomicBool>,
}

/// How long a program is given to end when asked, before it is made to.
const KILL_GRACE: Duration = Duration::from_millis(1500);

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn signal_process(pid: i32, signal: i32) -> i32;
}

impl Backend for LocalPty {
    fn write(&self, bytes: &[u8]) {
        let _ = self.try_write(bytes);
    }

    fn try_write(&self, bytes: &[u8]) -> std::io::Result<()> {
        if self.ended.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "terminal process has exited",
            ));
        }
        let mut writer = self.writer.lock();
        writer.write_all(bytes)?;
        writer.flush()
    }

    fn resize(&self, size: TermSize) {
        let _ = self.master.lock().resize(size.pty_size());
    }

    fn release(&self) {
        // Ask first (a hangup, as when a terminal window closes)...
        let _ = self.killer.lock().kill();
        // ...and if the program ignores that, end it and what it started.
        // It leads its own session, so its group has its process id.
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let ended = self.ended.clone();
            std::thread::spawn(move || {
                std::thread::sleep(KILL_GRACE);
                if !ended.load(Ordering::Acquire) {
                    // SAFETY: signalling a process group. The id is only
                    // used while the program has not been seen to end, so
                    // it cannot have passed to another process.
                    unsafe {
                        const SIGKILL: i32 = 9;
                        signal_process(-(pid as i32), SIGKILL);
                    }
                }
            });
        }
    }
}

/// A program started on a PTY, whose output is not yet being read.
struct StartedPty {
    backend: LocalPty,
    pid: Option<u32>,
    reader: Box<dyn Read + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// The terminal's slave side, kept open on Tempest's behalf until the
    /// program has ended, so that its own exit is never the terminal's last
    /// close. When the last slave closes, macOS waits about 0.6 s for output
    /// nobody has read and then throws it away: a script that prints and
    /// ends at once lost everything it printed if the reader thread was
    /// slow to get going, as on a busy machine. While another slave is
    /// open, the program's exit waits for its output to be read instead.
    slave: Box<dyn SlavePty + Send>,
}

/// Open a PTY and start the program on it. Waits on the system.
fn start_local_pty(options: SpawnOptions, size: TermSize) -> std::io::Result<StartedPty> {
    let to_io = |e| std::io::Error::other(format!("{e:#}"));
    let to_io: fn(_) -> std::io::Error = to_io;
    let pair = native_pty_system().openpty(size.pty_size()).map_err(to_io)?;

    let mut command = match options.command.split_first() {
        Some((program, args)) => {
            let mut command = CommandBuilder::new(program);
            command.args(args);
            command
        }
        None => {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| {
                if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" }.into()
            });
            let mut command = CommandBuilder::new(shell);
            command.arg("-l");
            command
        }
    };
    command.env_remove("TEMPEST_BROWSER_CLI_TOKEN");
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    for (key, value) in &options.env {
        command.env(key, value);
    }
    if let Some(cwd) = &options.cwd
        && !cwd.is_dir()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Working directory does not exist: {}", cwd.display()),
        ));
    }
    let cwd = options.cwd.or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    if let Some(cwd) = cwd {
        command.cwd(cwd);
    }

    let child = pair.slave.spawn_command(command).map_err(to_io)?;
    let pid = child.process_id();
    let reader = pair.master.try_clone_reader().map_err(to_io)?;
    let backend = LocalPty {
        writer: Mutex::new(pair.master.take_writer().map_err(to_io)?),
        killer: Mutex::new(child.clone_killer()),
        master: Mutex::new(pair.master),
        pid,
        ended: Arc::new(AtomicBool::new(false)),
    };
    Ok(StartedPty { backend, pid, reader, child, slave: pair.slave })
}

impl StartedPty {
    /// Read the program's output into `feeder`, and say when it ends.
    fn watch(
        mut reader: Box<dyn Read + Send>,
        mut child: Box<dyn portable_pty::Child + Send + Sync>,
        ended: Arc<AtomicBool>,
        feeder: Feeder,
        slave: Box<dyn SlavePty + Send>,
    ) -> std::io::Result<()> {
        {
            let feeder = feeder.clone();
            std::thread::Builder::new().name("pty-reader".into()).spawn(move || {
                let mut buffer = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => feeder.feed(&buffer[..count]),
                    }
                }
            })?;
        }
        std::thread::Builder::new().name("pty-wait".into()).spawn(move || {
            let code = child.wait().ok().map(|status| status.exit_code());
            ended.store(true, Ordering::Release);
            // What it wrote has been read: the reader ends once nothing
            // else (a program it left running) has the terminal open.
            drop(slave);
            feeder.exited(code);
        })?;
        Ok(())
    }
}

struct DeferredLink {
    pty: Option<Arc<LocalPty>>,
    /// Typed before the program started, or while that was being sent.
    queued: Vec<u8>,
    /// Whether what was queued is still being sent: until it is, more
    /// input joins the queue, to keep its order.
    flushing: bool,
    size: TermSize,
    released: bool,
}

/// A local PTY that is started after its terminal is made. Nothing that
/// can block on the PTY is done while its lock is held, since the UI takes
/// the lock too.
#[derive(Clone)]
struct DeferredPty(Arc<Mutex<DeferredLink>>);

impl DeferredPty {
    fn new(size: TermSize) -> Self {
        Self(Arc::new(Mutex::new(DeferredLink {
            pty: None,
            queued: Vec::new(),
            flushing: false,
            size,
            released: false,
        })))
    }
}

impl Backend for DeferredPty {
    fn write(&self, bytes: &[u8]) {
        let _ = self.try_write(bytes);
    }

    fn try_write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let pty = {
            let mut link = self.0.lock();
            if link.released {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "terminal has been released",
                ));
            }
            match &link.pty {
                Some(pty) if !link.flushing => pty.clone(),
                _ => {
                    link.queued.extend_from_slice(bytes);
                    return Ok(());
                }
            }
        };
        pty.try_write(bytes)
    }

    fn resize(&self, size: TermSize) {
        let pty = {
            let mut link = self.0.lock();
            link.size = size;
            link.pty.clone()
        };
        if let Some(pty) = pty {
            pty.resize(size);
        }
    }

    fn release(&self) {
        let pty = {
            let mut link = self.0.lock();
            link.released = true;
            link.queued.clear();
            link.pty.take()
        };
        if let Some(pty) = pty {
            pty.release();
        }
    }
}

/// The start of a terminal made by [`Terminal::spawn_deferred`].
pub struct PendingPty {
    options: SpawnOptions,
    link: DeferredPty,
    feeder: Feeder,
    pid: Arc<OnceLock<u32>>,
}

impl PendingPty {
    /// Open the PTY and start the program. Blocks; run it off the main
    /// thread. A failure is shown in the terminal, which then ends; so
    /// does a terminal let go of before its program started.
    pub fn start(self) {
        let PendingPty { options, link, feeder, pid } = self;
        let (size, released) = {
            let link = link.0.lock();
            (link.size, link.released)
        };
        if released {
            feeder.exited(None);
            return;
        }
        let started = match start_local_pty(options, size) {
            Ok(started) => started,
            Err(error) => {
                let message = format!("Could not start: {error}");
                feeder.feed(format!("\x1b[31m{message}\x1b[0m\r\n").as_bytes());
                feeder.spawn_failed(message);
                feeder.exited(None);
                return;
            }
        };
        if let Some(started_pid) = started.pid {
            let _ = pid.set(started_pid);
        }
        let StartedPty { backend, reader, child, slave, .. } = started;
        let ended = backend.ended.clone();
        let pty = Arc::new(backend);
        // Output is drained before any input is sent, so that a program
        // that writes before it reads cannot stall the sending.
        if let Err(error) = StartedPty::watch(reader, child, ended, feeder.clone(), slave) {
            feeder.feed(format!("\x1b[31m{error}\x1b[0m\r\n").as_bytes());
            feeder.spawn_failed(error.to_string());
            pty.release();
            return;
        }
        let latest_size = {
            let mut link = link.0.lock();
            if link.released {
                None
            } else {
                link.pty = Some(pty.clone());
                link.flushing = true;
                Some(link.size)
            }
        };
        if latest_size.is_some() {
            feeder.started();
        }
        let Some(latest_size) = latest_size else {
            // Let go of while it started: it ends at once.
            pty.release();
            return;
        };
        if latest_size != size {
            pty.resize(latest_size);
        }
        loop {
            let queued = {
                let mut link = link.0.lock();
                if link.queued.is_empty() || link.released {
                    link.flushing = false;
                    break;
                }
                std::mem::take(&mut link.queued)
            };
            pty.write(&queued);
        }
    }
}

/// The `http` or `https` address that includes the character at `index`.
pub fn url_at(text: &[char], index: usize) -> Option<String> {
    url_span_at(text, index).map(|(_, address)| address)
}

/// The same, with which of the characters are the address's.
pub fn url_span_at(text: &[char], index: usize) -> Option<(std::ops::Range<usize>, String)> {
    let ends_address = |c: char| c.is_whitespace() || c == '\0' || "<>\"'`".contains(c);
    if index >= text.len() || ends_address(text[index]) {
        return None;
    }
    let start = text[..index].iter().rposition(|c| ends_address(*c)).map_or(0, |at| at + 1);
    let end =
        text[index..].iter().position(|c| ends_address(*c)).map_or(text.len(), |at| index + at);
    let word: String = text[start..end].iter().collect();
    // The address may start inside the word, as in "(https://…)".
    let at = ["https://", "http://"].iter().filter_map(|scheme| word.find(scheme)).min()?;
    let mut address = &word[at..];
    // What follows an address in prose is not part of it; a bracket is,
    // if the address opened it.
    loop {
        let last = address.chars().next_back()?;
        let closes = match last {
            ')' => Some('('),
            ']' => Some('['),
            '}' => Some('{'),
            _ => None,
        };
        let unmatched = closes
            .is_some_and(|open| address.matches(last).count() > address.matches(open).count());
        if ".,;:!?".contains(last) || unmatched {
            address = &address[..address.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    let clicked_byte: usize = text[start..index].iter().map(|c| c.len_utf8()).sum();
    let has_host = address.split_once("://").is_some_and(|(_, rest)| !rest.is_empty());
    let first = start + word[..at].chars().count();
    (has_host && clicked_byte >= at && clicked_byte < at + address.len())
        .then(|| (first..first + address.chars().count(), address.to_owned()))
}

/// Feeds a program's output into its terminal's emulator. Cheap to clone.
#[derive(Clone)]
pub struct Feeder {
    term: Arc<FairMutex<Term<Listener>>>,
    shared: Arc<Shared>,
    /// Shared with the synchronized-update watchdog, the only other thing
    /// that ever locks it.
    processor: Arc<Mutex<Processor<StdSyncHandler>>>,
    scanner: Arc<Mutex<osc::OscScanner>>,
    watching: Arc<AtomicBool>,
}

impl Feeder {
    /// Parse a chunk of output. The UI hears about it through one coalesced
    /// wake-up and reads the result when it next paints.
    pub fn feed(&self, bytes: &[u8]) {
        let mut osc_events = Vec::new();
        self.scanner.lock().feed(bytes, &mut osc_events);
        for event in osc_events {
            match event {
                osc::OscEvent::AgentStatus(status) => {
                    *self.shared.agent_status.lock() = status;
                }
                osc::OscEvent::Cwd(path) => {
                    let _ = self.shared.events.unbounded_send(TerminalEvent::Cwd(path));
                }
                osc::OscEvent::Notification { title, body } => {
                    let _ = self
                        .shared
                        .events
                        .unbounded_send(TerminalEvent::Notification { title, body });
                }
                osc::OscEvent::Progress { state, value } => {
                    let _ =
                        self.shared.events.unbounded_send(TerminalEvent::Progress { state, value });
                }
            }
        }
        let deadline = {
            let mut processor = self.processor.lock();
            let mut term = self.term.lock();
            processor.advance(&mut *term, bytes);
            // Set under `term`'s lock so a snapshot that observes these bytes
            // is guaranteed to observe `output_since_input == true`.
            self.shared.output_since_input.store(true, Ordering::Release);
            drop(term);
            processor.sync_timeout().sync_timeout()
        };
        self.shared.bytes_read.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        self.shared.wake();
        if let Some(deadline) = deadline {
            watch_synchronized_update(
                deadline,
                &self.processor,
                &self.term,
                &self.shared,
                &self.watching,
            );
        }
    }

    /// Starting the program succeeded.
    pub fn started(&self) {
        let _ = self.shared.events.unbounded_send(TerminalEvent::Started);
    }

    /// Starting the program failed before a child process could run.
    pub fn spawn_failed(&self, message: String) {
        let _ = self.shared.events.unbounded_send(TerminalEvent::SpawnFailed(message));
    }

    /// The program has ended.
    pub fn exited(&self, code: Option<u32>) {
        let _ = self.shared.events.unbounded_send(TerminalEvent::Exit(code));
    }
}

impl Terminal {
    /// A terminal whose program lives behind `backend`. Whatever produces
    /// the program's output passes it to the returned [`Feeder`]. The
    /// receiver must be drained by the UI.
    pub fn with_backend(
        size: TermSize,
        scrollback_lines: usize,
        backend: Box<dyn Backend>,
    ) -> (Terminal, Feeder, UnboundedReceiver<TerminalEvent>) {
        let (events, receiver) = unbounded();
        let shared = Arc::new(Shared {
            backend,
            events,
            dirty: AtomicBool::new(false),
            size: Mutex::new(size),
            bytes_read: AtomicU64::new(0),
            pending_input: Mutex::new(None),
            output_since_input: AtomicBool::new(false),
            agent_status: Mutex::new(None),
        });
        let config = Config {
            scrolling_history: if scrollback_lines == 0 { 10_000 } else { scrollback_lines },
            // Honour programs that turn the kitty keyboard protocol on.
            kitty_keyboard: true,
            ..Config::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, Listener(shared.clone()))));
        let feeder = Feeder {
            term: term.clone(),
            shared: shared.clone(),
            processor: Arc::new(Mutex::new(Processor::new())),
            scanner: Arc::new(Mutex::new(osc::OscScanner::default())),
            watching: Arc::new(AtomicBool::new(false)),
        };
        let guard = Arc::new(Guard(shared.clone()));
        (Terminal { term, shared, _guard: guard, pid: Arc::default() }, feeder, receiver)
    }

    /// Start a program on a new PTY in this process. The receiver must be
    /// drained by the UI. The program ends when the last clone is dropped.
    pub fn spawn(
        options: SpawnOptions,
        size: TermSize,
    ) -> std::io::Result<(Terminal, UnboundedReceiver<TerminalEvent>)> {
        let restored = options.restored_scrollback.clone();
        let scrollback_lines = options.scrollback_lines;
        let StartedPty { backend, pid, reader, child, slave } = start_local_pty(options, size)?;
        let ended = backend.ended.clone();
        let (terminal, feeder, receiver) =
            Terminal::with_backend(size, scrollback_lines, Box::new(backend));
        if let Some(pid) = pid {
            let _ = terminal.pid.set(pid);
        }
        terminal.print_restored(restored);
        StartedPty::watch(reader, child, ended, feeder, slave)?;
        Ok((terminal, receiver))
    }

    /// The same, returning the terminal at once: opening the PTY and
    /// starting the program (which wait on the system) are left to the
    /// returned [`PendingPty`], for a background thread. What is typed
    /// meanwhile is held, and a terminal dropped before then starts
    /// nothing.
    pub fn spawn_deferred(
        options: SpawnOptions,
        size: TermSize,
    ) -> (Terminal, UnboundedReceiver<TerminalEvent>, PendingPty) {
        let link = DeferredPty::new(size);
        let (terminal, feeder, receiver) =
            Terminal::with_backend(size, options.scrollback_lines, Box::new(link.clone()));
        terminal.print_restored(options.restored_scrollback.clone());
        let pending = PendingPty { options, link, feeder, pid: terminal.pid.clone() };
        (terminal, receiver, pending)
    }

    /// A terminal emulator backed by a no-op backend (no PTY, child process,
    /// or background threads). Used by UI tests that need a real terminal view
    /// without running an interactive shell.
    pub fn headless(
        restored_scrollback: Option<String>,
        size: TermSize,
    ) -> (Terminal, UnboundedReceiver<TerminalEvent>) {
        struct NoopBackend;
        impl Backend for NoopBackend {
            fn write(&self, _bytes: &[u8]) {}
            fn resize(&self, _size: TermSize) {}
            fn release(&self) {}
        }
        let (terminal, _feeder, receiver) = Terminal::with_backend(size, 0, Box::new(NoopBackend));
        terminal.print_restored(restored_scrollback);
        (terminal, receiver)
    }

    fn print_restored(&self, restored: Option<String>) {
        if let Some(saved) = restored.filter(|saved| !saved.is_empty()) {
            self.print(&saved);
            self.print("\r\n\x1b[90m--- previous session restored ---\x1b[0m\r\n\r\n");
        }
    }

    /// End the program, keeping what it printed. A terminal hosted by the
    /// session daemon is only let go of.
    pub fn kill(&self) {
        self.shared.backend.release();
    }

    /// The program's process id, once it has started.
    pub fn pid(&self) -> Option<u32> {
        self.pid.get().copied()
    }

    pub fn size(&self) -> TermSize {
        *self.shared.size.lock()
    }

    /// Total bytes the program has written so far.
    pub fn bytes_read(&self) -> u64 {
        self.shared.bytes_read.load(Ordering::Relaxed)
    }

    /// Latest agent status reported by the program via OSC 7501 (`working`,
    /// `blocked`, `idle`, etc.).
    pub fn agent_status(&self) -> Option<String> {
        self.shared.agent_status.lock().clone()
    }

    /// Send bytes to the program as if typed, and return to the live screen.
    pub fn write(&self, bytes: &[u8]) {
        let _ = self.try_write(bytes);
    }

    /// Send bytes to the program as if typed, reporting I/O errors or an exited
    /// local backend.
    pub fn try_write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.scroll(ScrollAmount::Bottom);
        {
            let mut pending = self.shared.pending_input.lock();
            if pending.is_none() {
                *pending = Some(Instant::now());
                self.shared.output_since_input.store(false, Ordering::Release);
            }
        }
        self.shared.try_write(bytes)
    }

    /// Encode and send a key press. Returns false if the key is not for the terminal.
    pub fn send_key(&self, key: keys::Key<'_>) -> bool {
        let mode = *self.term.lock().mode();
        let disambiguated = mode
            .contains(TermMode::DISAMBIGUATE_ESC_CODES)
            .then(|| keys::encode_disambiguated(key))
            .flatten();
        let encoded =
            disambiguated.or_else(|| keys::encode(key, mode.contains(TermMode::APP_CURSOR)));
        match encoded {
            Some(bytes) => {
                self.write(&bytes);
                true
            }
            None => false,
        }
    }

    /// Send pasted text, bracketed if the program asked for that.
    pub fn paste(&self, text: &str) {
        let _ = self.try_paste(text);
    }

    /// Send pasted text, bracketed if the program asked for that, reporting
    /// write errors from the backend.
    pub fn try_paste(&self, text: &str) -> std::io::Result<()> {
        if self.term.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            let cleaned = text.replace('\x1b', "");
            self.try_write(format!("\x1b[200~{cleaned}\x1b[201~").as_bytes())
        } else {
            self.try_write(text.replace("\r\n", "\r").replace('\n', "\r").as_bytes())
        }
    }

    // --- Scrollback ---

    /// Move the view through the scrollback. Returns whether it moved.
    pub fn scroll(&self, amount: ScrollAmount) -> bool {
        let mut term = self.term.lock();
        let before = term.grid().display_offset();
        term.scroll_display(match amount {
            ScrollAmount::Lines(lines) => Scroll::Delta(lines),
            ScrollAmount::PageUp => Scroll::PageUp,
            ScrollAmount::PageDown => Scroll::PageDown,
            ScrollAmount::Top => Scroll::Top,
            ScrollAmount::Bottom => Scroll::Bottom,
        });
        term.grid().display_offset() != before
    }

    // --- Selection ---

    /// A viewport cell as a point in the grid, clamped to the screen.
    fn grid_point(term: &Term<Listener>, cell: Cell) -> Point {
        let row = (cell.row as usize).min(term.screen_lines().saturating_sub(1)) as i32;
        let column = (cell.col as usize).min(term.columns().saturating_sub(1));
        Point::new(Line(row - term.grid().display_offset() as i32), Column(column))
    }

    fn side(cell: Cell) -> Side {
        if cell.right_half { Side::Right } else { Side::Left }
    }

    /// Start selecting at a cell.
    pub fn start_selection(&self, cell: Cell, kind: SelectionKind) {
        let mut term = self.term.lock();
        let point = Self::grid_point(&term, cell);
        let kind = match kind {
            SelectionKind::Cells => SelectionType::Simple,
            SelectionKind::Words => SelectionType::Semantic,
            SelectionKind::Lines => SelectionType::Lines,
        };
        term.selection = Some(Selection::new(kind, point, Self::side(cell)));
    }

    /// Extend the selection to a cell.
    pub fn update_selection(&self, cell: Cell) {
        let mut term = self.term.lock();
        let point = Self::grid_point(&term, cell);
        if let Some(selection) = &mut term.selection {
            selection.update(point, Self::side(cell));
        }
    }

    pub fn clear_selection(&self) {
        self.term.lock().selection = None;
    }

    /// Show text in the terminal as though the program had printed it. For
    /// messages from Tempest itself, such as the note that a process exited.
    pub fn print(&self, text: &str) {
        let mut processor: Processor = Processor::new();
        processor.advance(&mut *self.term.lock(), text.as_bytes());
        self.shared.wake();
    }

    /// The last `max_lines` lines as text with escape sequences, for saving
    /// and later passing as [`SpawnOptions::restored_scrollback`].
    pub fn serialize(&self, max_lines: usize) -> String {
        serialize::serialize(&self.term.lock(), max_lines)
    }

    /// The web address at a cell: the hyperlink a program attached to it
    /// (OSC 8), or an address printed there, across wrapped lines.
    pub fn link_at(&self, cell: Cell) -> Option<String> {
        self.link_span_at(cell).map(|link| link.url)
    }

    /// The same, with where on the screen the address is, for showing
    /// that it can be clicked.
    pub fn link_span_at(&self, cell: Cell) -> Option<LinkSpan> {
        let (url, cells) = self.span_at(cell, |uri| Some(uri.to_owned()), url_span_at)?;
        Some(LinkSpan { url, cells })
    }

    /// Inspect the cell (and its unwrapped logical line) with caller-supplied
    /// classifiers for OSC 8 hyperlinks and plain printed text, returning the
    /// matched target and the visible screen cell stretches `(row, start_col, end_col)`
    /// to underline.
    pub fn span_at<T>(
        &self,
        cell: Cell,
        match_osc8: impl FnOnce(&str) -> Option<T>,
        match_text: impl FnOnce(&[char], usize) -> Option<(std::ops::Range<usize>, T)>,
    ) -> Option<(T, ScreenRuns)> {
        let term = self.term.lock();
        let point = Self::grid_point(&term, cell);
        let grid = term.grid();
        let offset = grid.display_offset() as i32;
        let rows = term.screen_lines() as i32;
        // Cells of the grid as stretches of the screen's rows.
        let on_screen = |points: &[Point]| {
            let mut cells: Vec<(u16, u16, u16)> = Vec::new();
            for point in points {
                let row = point.line.0 + offset;
                if row < 0 || row >= rows {
                    continue;
                }
                let (row, column) = (row as u16, point.column.0 as u16);
                match cells.last_mut() {
                    Some((last_row, _, end)) if *last_row == row && *end == column => *end += 1,
                    _ => cells.push((row, column, column + 1)),
                }
            }
            cells
        };
        let last = Column(term.columns().saturating_sub(1));
        let wraps = |line: Line| grid[Point::new(line, last)].flags.contains(Flags::WRAPLINE);
        let (mut first, mut final_line) = (point.line, point.line);
        while first > grid.topmost_line() && wraps(first - 1) {
            first -= 1;
        }
        while final_line < grid.bottommost_line() && wraps(final_line) {
            final_line += 1;
        }
        if let Some(link) = grid[point].hyperlink() {
            let target = match_osc8(link.uri())?;
            let mut all_cells = Vec::new();
            let mut clicked_pos = 0usize;
            let mut line = first;
            while line <= final_line {
                for column in 0..term.columns() {
                    let here = Point::new(line, Column(column));
                    if here == point {
                        clicked_pos = all_cells.len();
                    }
                    let same =
                        grid[here].hyperlink().is_some_and(|other| other.uri() == link.uri());
                    all_cells.push((here, same));
                }
                line += 1;
            }
            let mut start = clicked_pos;
            while start > 0 && all_cells[start - 1].1 {
                start -= 1;
            }
            let mut end = clicked_pos;
            while end < all_cells.len() && all_cells[end].1 {
                end += 1;
            }
            let points: Vec<Point> = all_cells[start..end].iter().map(|(p, _)| *p).collect();
            return Some((target, on_screen(&points)));
        }
        // The whole of the line as the program printed it.
        let mut text = Vec::new();
        // Where each character of the text is on the grid.
        let mut places = Vec::new();
        let mut clicked = None;
        let mut line = first;
        while line <= final_line {
            for column in 0..term.columns() {
                let here = Point::new(line, Column(column));
                let shown = &grid[here];
                // The second half of a wide character has nothing of its own.
                // Nor does the gap left at a line's end when a wide character
                // would not fit and went to the next line.
                if shown.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                if shown.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    if here == point {
                        clicked = Some(text.len().saturating_sub(1));
                    }
                    continue;
                }
                if here == point {
                    clicked = Some(text.len());
                }
                text.push(shown.c);
                places.push(here);
            }
            line += 1;
        }
        let (span, target) = match_text(&text, clicked?)?;
        Some((target, on_screen(&places[span])))
    }

    /// Find the next place some text appears, or the one before; select
    /// it and bring it into view. Case is ignored. Looks on from what is
    /// selected, so that asking again moves along, and wraps at the ends.
    pub fn search(&self, text: &str, forward: bool) -> bool {
        self.search_with(text, forward, SearchOptions::default())
    }

    /// The same, looked for as the options say. A pattern that cannot be
    /// read finds nothing.
    pub fn search_with(&self, text: &str, forward: bool, options: SearchOptions) -> bool {
        use alacritty_terminal::index::{Boundary, Direction};
        use alacritty_terminal::term::search::RegexSearch;
        if text.is_empty() {
            return false;
        }
        let Ok(mut regex) = RegexSearch::new(&search_pattern(text, options)) else {
            return false;
        };
        let mut term = self.term.lock();
        let selected = term.selection.as_ref().and_then(|selection| selection.to_range(&term));
        let top = Line(-(term.grid().display_offset() as i32));
        let origin = match (selected, forward) {
            (Some(range), true) => range.end.add(&*term, Boundary::None, 1),
            (Some(range), false) => range.start.sub(&*term, Boundary::None, 1),
            (None, true) => Point::new(top, Column(0)),
            (None, false) => Point::new(
                top + term.screen_lines().saturating_sub(1) as i32,
                Column(term.columns().saturating_sub(1)),
            ),
        };
        let (direction, side) =
            if forward { (Direction::Right, Side::Left) } else { (Direction::Left, Side::Right) };
        // A word on its own is one with no letter, digit or underscore on
        // either side of it. The search engine has no way to say so, so
        // matches that are part of something longer are stepped over.
        let stands_alone = |found: &std::ops::RangeInclusive<Point>| stands_alone(&term, found);
        let mut origin = origin;
        let mut first: Option<Point> = None;
        let found = loop {
            let Some(found) = term.search_next(&mut regex, origin, direction, side, None) else {
                return false;
            };
            if !options.whole_word || stands_alone(&found) {
                break found;
            }
            // Round the whole terminal and back where we began: none.
            if first == Some(*found.start()) {
                return false;
            }
            first.get_or_insert(*found.start());
            origin = if forward {
                found.end().add(&*term, Boundary::None, 1)
            } else {
                found.start().sub(&*term, Boundary::None, 1)
            };
        };
        let mut selection = Selection::new(SelectionType::Simple, *found.start(), Side::Left);
        selection.update(*found.end(), Side::Right);
        term.selection = Some(selection);
        term.scroll_to_point(*found.start());
        true
    }

    /// Everywhere on the screen the text appears, looked for as the
    /// options say: a row, and the columns each match runs between. No
    /// more than a few hundred, which is more than can be seen.
    pub fn visible_matches(&self, text: &str, options: SearchOptions) -> Vec<(u16, u16, u16)> {
        use alacritty_terminal::index::Direction;
        use alacritty_terminal::term::search::{RegexIter, RegexSearch};
        const MOST: usize = 500;
        if text.is_empty() {
            return Vec::new();
        }
        let Ok(mut regex) = RegexSearch::new(&search_pattern(text, options)) else {
            return Vec::new();
        };
        let term = self.term.lock();
        let offset = term.grid().display_offset() as i32;
        let (rows, columns) = (term.screen_lines() as i32, term.columns());
        if rows == 0 || columns == 0 {
            return Vec::new();
        }
        let start = Point::new(Line(-offset), Column(0));
        let end = Point::new(Line(rows - 1 - offset), Column(columns - 1));
        let mut cells = Vec::new();
        for found in RegexIter::new(start, end, Direction::Right, &*term, &mut regex) {
            let (from, to) = (*found.start(), *found.end());
            if options.whole_word && !stands_alone(&term, &found) {
                continue;
            }
            // A match that wraps is a stretch of each row it is on.
            let mut line = from.line;
            while line <= to.line {
                let row = line.0 + offset;
                if (0..rows).contains(&row) {
                    let first = if line == from.line { from.column.0 } else { 0 };
                    let last = if line == to.line { to.column.0 } else { columns - 1 };
                    cells.push((row as u16, first as u16, last as u16 + 1));
                }
                line += 1;
            }
            if cells.len() >= MOST {
                break;
            }
        }
        cells
    }

    /// The selected text, if anything is selected.
    pub fn selection_text(&self) -> Option<String> {
        self.term.lock().selection_to_string().filter(|text| !text.is_empty())
    }

    // --- Mouse ---

    /// Whether the program has asked for mouse events.
    pub fn wants_mouse(&self) -> bool {
        self.term.lock().mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Report a mouse event to the program if it asked for mouse events.
    /// Returns false when it did not, so the UI can select text instead.
    pub fn report_mouse(&self, event: mouse::MouseEvent) -> bool {
        let mode = *self.term.lock().mode();
        match mouse::encode(event, mode) {
            Some(bytes) => {
                self.shared.write(&bytes);
                true
            }
            None => false,
        }
    }

    /// Scroll by wheel: to the program if it tracks the mouse, as arrow keys
    /// on the alternate screen, otherwise through the scrollback.
    pub fn wheel(&self, lines: i32, cell: Cell, mods: keys::Mods) -> bool {
        if lines == 0 {
            return false;
        }
        let mode = *self.term.lock().mode();
        let up = lines > 0;
        let times = lines.unsigned_abs() as usize;
        if mode.intersects(TermMode::MOUSE_MODE) && !mods.shift {
            let event = mouse::MouseEvent {
                kind: mouse::MouseKind::Wheel { up },
                row: cell.row,
                col: cell.col,
                mods,
            };
            if let Some(bytes) = mouse::encode(event, mode) {
                self.shared.write(&bytes.repeat(times));
            }
            return true;
        }
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) && !mods.shift {
            let key = keys::Key {
                key: if up { "up" } else { "down" },
                text: None,
                mods: keys::Mods::default(),
            };
            if let Some(bytes) = keys::encode(key, mode.contains(TermMode::APP_CURSOR)) {
                self.shared.write(&bytes.repeat(times));
            }
            return true;
        }
        self.scroll(ScrollAmount::Lines(lines))
    }

    pub fn resize(&self, size: TermSize) {
        {
            let mut current = self.shared.size.lock();
            if *current == size {
                return;
            }
            *current = size;
        }
        self.term.lock().resize(size);
        self.shared.backend.resize(size);
    }

    /// Capture what should be on screen. Clears the dirty flag, so the next
    /// output raises a new wake-up.
    pub fn snapshot(&self) -> Snapshot {
        self.shared.dirty.store(false, Ordering::Release);

        let term = self.term.lock();
        let echo = self.shared.output_since_input.load(Ordering::Acquire);
        let content = term.renderable_content();
        let cols = term.columns();
        let rows = term.screen_lines();
        let display_offset = content.display_offset as i32;
        let colors = content.colors;
        let selection = content.selection;

        let mut runs: Vec<Run> = Vec::with_capacity(rows * 4);
        let mut backgrounds: Vec<Background> = Vec::new();
        // Whether the next cell may extend the last run.
        let mut open = false;

        for indexed in content.display_iter {
            let cell = indexed.cell;
            let row = indexed.point.line.0 + display_offset;
            if row < 0 || row as usize >= rows {
                continue;
            }
            let row = row as u16;
            let col = indexed.point.column.0 as u16;
            if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                open = false;
                continue;
            }

            let mut fg = palette::resolve(cell.fg, colors);
            let mut bg = palette::resolve(cell.bg, colors);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = palette::dimmed(fg);
            }
            if selection.is_some_and(|range| range.contains(indexed.point)) {
                fg = palette::SELECTION_FG;
                bg = palette::SELECTION_BG;
            }
            let wide = cell.flags.contains(Flags::WIDE_CHAR);
            let width = if wide { 2 } else { 1 };

            if bg != palette::DEFAULT_BG {
                match backgrounds.last_mut() {
                    Some(last)
                        if last.row == row && last.col + last.cells == col && last.color == bg =>
                    {
                        last.cells += width;
                    }
                    _ => backgrounds.push(Background { row, col, cells: width, color: bg }),
                }
            }

            let blank = cell.c == ' ' || cell.c == '\0' || cell.flags.contains(Flags::HIDDEN);
            let decorated = cell.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
            if blank && !decorated {
                open = false;
                continue;
            }

            let style = Style {
                fg,
                bold: cell.flags.contains(Flags::BOLD),
                italic: cell.flags.contains(Flags::ITALIC),
                underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
                strikethrough: cell.flags.contains(Flags::STRIKEOUT),
            };
            let extend = open
                && runs.last().is_some_and(|last| {
                    last.row == row && last.col + last.cells == col && last.style == style
                });
            if !extend {
                runs.push(Run { row, col, cells: 0, text: String::new(), style });
            }
            let run = runs.last_mut().expect("a run was just ensured");
            run.text.push(if blank { ' ' } else { cell.c });
            if let Some(extra) = cell.zerowidth() {
                run.text.extend(extra);
            }
            run.cells += width;
            // A wide glyph may not advance exactly two cells in a fallback
            // font, so start a new run after it to realign.
            open = !wide;
        }

        let cursor_point = content.cursor.point;
        let cursor_row = cursor_point.line.0 + display_offset;
        let cursor = (content.cursor.shape != CursorShape::Hidden
            && display_offset == 0
            && cursor_row >= 0
            && (cursor_row as usize) < rows)
            .then(|| Cursor {
                row: cursor_row as u16,
                col: cursor_point.column.0 as u16,
                shape: match content.cursor.shape {
                    CursorShape::Beam => CursorKind::Beam,
                    CursorShape::Underline => CursorKind::Underline,
                    CursorShape::HollowBlock => CursorKind::Hollow,
                    _ => CursorKind::Block,
                },
                color: palette::resolve(
                    alacritty_terminal::vte::ansi::Color::Named(NamedColor::Cursor),
                    colors,
                ),
            });
        drop(term);

        let echo_latency = if echo {
            self.shared.pending_input.lock().take().map(|sent| sent.elapsed())
        } else {
            None
        };

        Snapshot {
            cols: cols as u16,
            rows: rows as u16,
            runs,
            backgrounds,
            cursor,
            scrolled_back: display_offset as usize,
            echo_latency,
        }
    }
}

/// A cell of the visible screen, as the pointer sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    pub row: u16,
    pub col: u16,
    /// The pointer is over the right half of the cell.
    pub right_half: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAmount {
    /// Positive scrolls back into history.
    Lines(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

/// What a selection grows by: single click, double click, triple click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    Cells,
    Words,
    Lines,
}

/// How a run of text is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    /// 0xRRGGBB.
    pub fg: u32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

/// Consecutive cells in one row that share a style.
#[derive(Clone, Debug)]
pub struct Run {
    pub row: u16,
    pub col: u16,
    pub cells: u16,
    pub text: String,
    pub style: Style,
}

/// Consecutive cells in one row with the same non-default background.
#[derive(Clone, Copy, Debug)]
pub struct Background {
    pub row: u16,
    pub col: u16,
    pub cells: u16,
    pub color: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
    pub color: u32,
    /// The shape the program asked for (DECSCUSR).
    pub shape: CursorKind,
}

/// Screen cell stretches `(row, start_col, end_col)` covering a span of text.
pub type ScreenRuns = Vec<(u16, u16, u16)>;

/// A web address on the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkSpan {
    pub url: String,
    /// Where it is: a row, and the columns from the first up to, not
    /// including, the second. More than one where it wraps.
    pub cells: ScreenRuns,
}

/// Whether a match is a word on its own: no letter, digit or underscore
/// just before it or just after. A line that wraps runs on into the
/// next, so the character before the first column is the last of the
/// row above, and the second halves of wide characters are passed over.
fn stands_alone(term: &Term<Listener>, found: &std::ops::RangeInclusive<Point>) -> bool {
    let grid = term.grid();
    let last = Column(term.columns().saturating_sub(1));
    let wraps = |line: Line| grid[Point::new(line, last)].flags.contains(Flags::WRAPLINE);
    let spacer = |point: Point| {
        grid[point].flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
    };
    let before = |mut point: Point| loop {
        if point.column.0 > 0 {
            point.column.0 -= 1;
        } else if point.line > grid.topmost_line() && wraps(point.line - 1) {
            point = Point::new(point.line - 1, last);
        } else {
            return None;
        }
        if !spacer(point) {
            return Some(grid[point].c);
        }
    };
    let after = |mut point: Point| loop {
        if point.column < last {
            point.column.0 += 1;
        } else if point.line < grid.bottommost_line() && wraps(point.line) {
            point = Point::new(point.line + 1, Column(0));
        } else {
            return None;
        }
        if !spacer(point) {
            return Some(grid[point].c);
        }
    };
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    !is_word(before(*found.start())) && !is_word(after(*found.end()))
}

/// How text is looked for in a terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    /// `A` and `a` differ.
    pub case_sensitive: bool,
    /// Only where it is not part of a longer word.
    pub whole_word: bool,
    /// The text is a regular expression, not itself.
    pub regex: bool,
}

/// The regular expression that finds some text as the options say.
fn search_pattern(text: &str, options: SearchOptions) -> String {
    let mut body = String::new();
    if options.regex {
        body.push_str(text);
    } else {
        for c in text.chars() {
            // Only ASCII punctuation means anything in a pattern; a backslash
            // before any other symbol would itself be a mistake.
            if c.is_ascii_punctuation() && c != '_' {
                body.push('\\');
            }
            body.push(c);
        }
    }
    // Said either way: left unsaid, the engine ignores case for a search
    // that is all in lower case.
    let case = if options.case_sensitive { "(?-i)" } else { "(?i)" };
    format!("{case}{body}")
}

/// How a cursor is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Block,
    /// A thin bar at the cell's left.
    Beam,
    Underline,
    /// A block's outline.
    Hollow,
}

/// Everything needed to paint one frame of a terminal.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub cols: u16,
    pub rows: u16,
    pub runs: Vec<Run>,
    pub backgrounds: Vec<Background>,
    pub cursor: Option<Cursor>,
    /// How many lines the view is scrolled back from the live screen.
    pub scrolled_back: usize,
    /// Time from the oldest unreflected keystroke to this snapshot, when this
    /// is the first snapshot to include output produced after it.
    pub echo_latency: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    /// What herdr-core sends first on a watch-only stream: cursor moves and
    /// mode resets around the screen, colours as indexed ones. The replay
    /// keeps the colours, as the named ones they show as, drops the rest,
    /// and counts lines from the bottom.
    #[test]
    fn replay_keeps_colours_and_takes_the_last_lines() {
        let paint = "\x1b[?2026l\x1b[H\x1b[2J\x1b[38;5;1mred 1\x1b[0m plain\r\n\
                     \x1b[1;32mbold 2\x1b[0m\r\nthree\x1b[3;1H\x1b[0m";
        let text = replay(paint.as_bytes(), TermSize::new(20, 5), 100, 100);
        assert_eq!(text, "\x1b[0;31mred 1\x1b[0m plain\r\n\x1b[0;1;32mbold 2\x1b[0m\r\nthree");
        let last = replay(paint.as_bytes(), TermSize::new(20, 5), 100, 1);
        assert_eq!(last, "three");
    }

    /// Blank lines the terminal really had above its output stay; only the
    /// row the paint's own clear pushes into the history goes.
    #[test]
    fn replay_keeps_blank_history_but_not_the_clear() {
        let paint = "\x1b[H\x1b[2J\r\n\r\nA\r\nB\r\nC";
        assert_eq!(replay(paint.as_bytes(), TermSize::new(10, 3), 100, 10), "\r\n\r\nA\r\nB\r\nC");
    }

    /// A program on the alternate screen: the normal screen first, then the
    /// switch, as xterm's serializer writes it; and the modes that are on.
    #[test]
    fn replay_writes_the_alternate_screen_after_the_normal_one() {
        let paint = "\x1b[H\x1b[2Jshell\r\n\x1b[?1049h\x1b[H\x1b[2Jmenu\x1b[?2004h";
        assert_eq!(
            replay(paint.as_bytes(), TermSize::new(10, 3), 100, 10),
            "shell\x1b[?1049h\x1b[Hmenu\x1b[?2004h"
        );
    }

    /// An update begun and not ended is shown rather than lost.
    #[test]
    fn replay_shows_an_unfinished_synchronized_update() {
        let paint = "\x1b[H\x1b[2Jbefore\x1b[?2026h\r\nduring";
        assert_eq!(replay(paint.as_bytes(), TermSize::new(10, 3), 100, 10), "before\r\nduring");
    }

    /// A program that prints and ends at once keeps what it printed for a
    /// reader that is slow to start: macOS throws unread output away about
    /// 0.6 s after the terminal's last slave closes, and that used to be the
    /// program's own exit.
    #[test]
    fn output_of_a_program_that_ends_at_once_waits_for_a_slow_reader() {
        let options = SpawnOptions {
            command: vec!["/bin/zsh".into(), "-fc".into(), "echo printed-before-exit".into()],
            ..Default::default()
        };
        let StartedPty { backend, mut reader, mut child, slave, .. } =
            start_local_pty(options, TermSize::new(80, 24)).unwrap();
        // As `StartedPty::watch` does: the slave goes once the program has.
        let waiter = std::thread::spawn(move || {
            let _ = child.wait();
            drop(slave);
        });
        std::thread::sleep(Duration::from_millis(1500));
        let mut output = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => output.extend_from_slice(&buffer[..count]),
            }
        }
        waiter.join().unwrap();
        drop(backend);
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("printed-before-exit"), "got {output:?}");
    }

    #[test]
    fn an_address_is_found_under_a_character() {
        let at = |text: &str, index: usize| url_at(&text.chars().collect::<Vec<_>>(), index);
        let text = "see https://example.com/a?b=1, or (http://x.org/p_(1)). é";
        assert_eq!(at(text, 4).as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(at(text, 28).as_deref(), Some("https://example.com/a?b=1"));
        // The comma after it, and the words around it, are not the address.
        assert_eq!(at(text, 29), None);
        assert_eq!(at(text, 0), None);
        assert_eq!(at(text, 3), None);
        // Brackets the address opened stay; the ones around it do not.
        assert_eq!(at(text, 40).as_deref(), Some("http://x.org/p_(1)"));
        assert_eq!(at(text, 34), None);
        assert_eq!(at("https://", 2), None);
        assert_eq!(at("ftp://example.com", 2), None);
        assert_eq!(at("", 0), None);
    }

    #[test]
    fn a_search_is_made_as_its_options_say() {
        let plain = SearchOptions::default();
        assert_eq!(search_pattern("a.b", plain), "(?i)a\\.b");
        let exact = SearchOptions { case_sensitive: true, ..plain };
        assert_eq!(search_pattern("a.b", exact), "(?-i)a\\.b");
        let pattern = SearchOptions { regex: true, ..plain };
        assert_eq!(search_pattern("a.b|c", pattern), "(?i)a.b|c");
    }

    #[test]
    fn a_search_keeps_to_case_and_to_whole_words_when_asked() {
        let (terminal, _events) = Terminal::spawn(
            SpawnOptions {
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'Cat concat cat_x\\nthe cat sat\\nend'; sleep 2".into(),
                ],
                ..Default::default()
            },
            TermSize::new(40, 6),
        )
        .unwrap();
        wait_for(&terminal, "end");
        let plain = SearchOptions::default();
        // In lower case and case-sensitive: `Cat` is not it.
        let exact = SearchOptions { case_sensitive: true, ..plain };
        assert!(terminal.search_with("cat", true, exact));
        assert_eq!(terminal.selection_text().as_deref(), Some("cat"));
        // As a whole word, neither `concat` nor `cat_x`: `Cat`, then the
        // one in the second line, and round again.
        terminal.clear_selection();
        let word = SearchOptions { whole_word: true, ..plain };
        assert!(terminal.search_with("cat", true, word));
        assert_eq!(terminal.selection_text().as_deref(), Some("Cat"));
        assert!(terminal.search_with("cat", true, word));
        assert_eq!(terminal.selection_text().as_deref(), Some("cat"));
        assert!(terminal.search_with("cat", true, word));
        assert_eq!(terminal.selection_text().as_deref(), Some("Cat"));
        // Nothing that stands alone: no match, and no endless looking.
        assert!(!terminal.search_with("conca", true, word));
        // Every place on the screen, for marking: all three, or the two
        // that stand alone.
        assert_eq!(
            terminal.visible_matches("cat", plain),
            [(0, 0, 3), (0, 7, 10), (0, 11, 14), (1, 4, 7)]
        );
        assert_eq!(terminal.visible_matches("cat", word), [(0, 0, 3), (1, 4, 7)]);
        assert!(terminal.visible_matches("", plain).is_empty());
        // A pattern, when asked for as one.
        let pattern = SearchOptions { regex: true, ..plain };
        assert!(terminal.search_with("s[ae]t", true, pattern));
        assert_eq!(terminal.selection_text().as_deref(), Some("sat"));
    }

    #[test]
    fn text_is_found_forwards_and_backwards() {
        let (terminal, _events) = Terminal::spawn(
            SpawnOptions {
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'one Error (a.b)\\ntwo\\nthree error\\nend'; sleep 2".into(),
                ],
                ..Default::default()
            },
            TermSize::new(40, 6),
        )
        .unwrap();
        wait_for(&terminal, "end");
        assert!(terminal.search("error", true));
        assert_eq!(terminal.selection_text().as_deref(), Some("Error"));
        assert!(terminal.search("error", true));
        assert_eq!(terminal.selection_text().as_deref(), Some("error"));
        // Asking again wraps to the first, and backwards goes back.
        assert!(terminal.search("error", true));
        assert_eq!(terminal.selection_text().as_deref(), Some("Error"));
        assert!(terminal.search("error", false));
        assert_eq!(terminal.selection_text().as_deref(), Some("error"));
        // What is asked for is text, not a pattern.
        assert!(terminal.search("(a.b)", true));
        assert_eq!(terminal.selection_text().as_deref(), Some("(a.b)"));
        assert!(!terminal.search("a.c|two", true));
        assert!(!terminal.search("", true));
        // A symbol outside ASCII is looked for as itself.
        terminal.print("\r\nsnow ☃ man");
        assert!(terminal.search("☃", true));
        assert_eq!(terminal.selection_text().as_deref(), Some("☃"));
    }

    #[test]
    fn a_printed_address_is_found_across_a_wrap() {
        let (terminal, _events) = Terminal::spawn(
            SpawnOptions {
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'go https://example.com/abcdefghij ok'; sleep 2".into(),
                ],
                ..Default::default()
            },
            TermSize::new(20, 5),
        )
        .unwrap();
        wait_for(&terminal, "ok");
        let cell = |row, col| Cell { row, col, right_half: false };
        let address = Some("https://example.com/abcdefghij".to_owned());
        assert_eq!(terminal.link_at(cell(0, 5)), address);
        assert_eq!(terminal.link_at(cell(1, 3)), address);
        // Where it is: the rest of the first row, and the start of the next.
        let span = terminal.link_span_at(cell(1, 3)).unwrap();
        assert_eq!(span.cells, [(0, 3, 20), (1, 0, 13)]);
        assert_eq!(terminal.link_at(cell(0, 0)), None);
        assert_eq!(terminal.link_at(cell(3, 0)), None);
    }

    fn wait_for(terminal: &Terminal, needle: &str) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = terminal.snapshot();
            if snapshot.runs.iter().any(|run| run.text.contains(needle)) {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "never saw {needle:?}: {:?}", snapshot.runs);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn output_reaches_the_snapshot_with_colour() {
        let options = SpawnOptions {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033[31mred\\033[0m plain'; sleep 5".into(),
            ],
            ..Default::default()
        };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let snapshot = wait_for(&terminal, "plain");
        let red = snapshot.runs.iter().find(|run| run.text == "red").expect("a red run");
        assert_eq!(red.style.fg, palette::default_indexed(1));
        assert_eq!((red.row, red.col, red.cells), (0, 0, 3));
    }

    #[test]
    fn input_is_echoed_and_latency_is_reported_once() {
        let options = SpawnOptions { command: vec!["/bin/cat".into()], ..Default::default() };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        terminal.write(b"hello");
        let deadline = Instant::now() + Duration::from_secs(5);
        // The echo may come in more than one piece; the time is reported
        // with whichever snapshot first sees any of it.
        let mut latency = None;
        loop {
            let snapshot = terminal.snapshot();
            latency = latency.or(snapshot.echo_latency);
            if snapshot.runs.iter().any(|run| run.text.contains("hello")) {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(latency.is_some());
        assert!(terminal.snapshot().echo_latency.is_none());
    }

    #[test]
    fn exit_is_reported_and_wakeups_are_coalesced() {
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), "yes | head -n 20000; exit 3".into()],
            ..Default::default()
        };
        let (terminal, events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let events: Vec<_> = futures::executor::block_on(
            events
                .take_while(|e| futures::future::ready(!matches!(e, TerminalEvent::Exit(_))))
                .collect(),
        );
        // Nothing snapshots while the output streams, so one wake-up covers it all.
        assert_eq!(events.iter().filter(|e| **e == TerminalEvent::Wakeup).count(), 1);
        // `pty-wait` reports Exit independently of `pty-reader` finishing its
        // final chunk, so allow the reader thread to finish draining.
        let deadline = Instant::now() + Duration::from_secs(5);
        while terminal.bytes_read() < 40_000 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(terminal.bytes_read() >= 40_000, "bytes_read={}", terminal.bytes_read());
    }

    #[test]
    fn a_program_can_put_text_on_the_clipboard() {
        // OSC 52: "hello" in base64.
        // (It stays a moment, so that what it wrote is read before it is gone.)
        let script = r"printf '\033]52;c;aGVsbG8=\007'; sleep 0.5";
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            ..Default::default()
        };
        let (_terminal, events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let events: Vec<_> = futures::executor::block_on(
            events
                .take_while(|e| futures::future::ready(!matches!(e, TerminalEvent::Exit(_))))
                .collect(),
        );
        assert!(events.contains(&TerminalEvent::Clipboard("hello".into())), "{events:?}");
    }

    fn numbered_lines(extra: &str) -> SpawnOptions {
        let script = format!("for i in $(seq 1 30); do echo line-$i{extra}; done; sleep 5");
        SpawnOptions { command: vec!["/bin/sh".into(), "-c".into(), script], ..Default::default() }
    }

    #[test]
    fn the_cursor_takes_the_shape_asked_for() {
        // DECSCUSR 6: a steady bar.
        let script = r"printf 'plain\n'; sleep 0.3; printf '\033[6 qbar\n'; sleep 5";
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            ..Default::default()
        };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let before = wait_for(&terminal, "plain");
        assert_eq!(before.cursor.map(|cursor| cursor.shape), Some(CursorKind::Block));
        let after = wait_for(&terminal, "bar");
        assert_eq!(after.cursor.map(|cursor| cursor.shape), Some(CursorKind::Beam));
    }

    #[test]
    fn scrollback_and_selection() {
        let (terminal, _events) =
            Terminal::spawn(numbered_lines(" word"), TermSize::new(40, 5)).unwrap();
        // All of the last line, and the line ending after it.
        wait_for(&terminal, "line-30");
        std::thread::sleep(Duration::from_millis(150));
        let live = terminal.snapshot();
        assert_eq!(live.scrolled_back, 0);
        assert!(live.cursor.is_some());

        assert!(terminal.scroll(ScrollAmount::Lines(3)));
        let back = terminal.snapshot();
        assert_eq!(back.scrolled_back, 3);
        assert!(back.cursor.is_none(), "no cursor while reading history");
        assert!(back.runs.iter().any(|run| run.text.contains("line-24")));
        assert!(terminal.scroll(ScrollAmount::Top));
        assert!(terminal.snapshot().runs.iter().any(|run| run.text == "line-1"));
        assert!(!terminal.scroll(ScrollAmount::Top), "already there");

        // Select a word on the first visible row.
        terminal.start_selection(Cell { row: 0, col: 1, right_half: false }, SelectionKind::Words);
        assert_eq!(terminal.selection_text().as_deref(), Some("line-1"));
        let selected: u16 = terminal
            .snapshot()
            .backgrounds
            .iter()
            .filter(|background| background.color == palette::SELECTION_BG)
            .map(|background| background.cells)
            .sum();
        assert_eq!(selected, 6);

        // Drag from the middle of one row into the next.
        terminal.start_selection(Cell { row: 0, col: 5, right_half: false }, SelectionKind::Cells);
        terminal.update_selection(Cell { row: 1, col: 5, right_half: true });
        assert_eq!(terminal.selection_text().as_deref(), Some("1 word\nline-2"));

        terminal.start_selection(Cell { row: 2, col: 0, right_half: false }, SelectionKind::Lines);
        assert_eq!(terminal.selection_text().as_deref(), Some("line-3 word\n"));
        terminal.clear_selection();
        assert_eq!(terminal.selection_text(), None);

        // Typing returns to the live screen.
        terminal.write(b"x");
        assert_eq!(terminal.snapshot().scrolled_back, 0);
    }

    #[test]
    fn the_wheel_scrolls_history_unless_the_program_wants_it() {
        let (terminal, _events) =
            Terminal::spawn(numbered_lines(""), TermSize::new(40, 5)).unwrap();
        wait_for(&terminal, "line-30");
        assert!(terminal.wheel(2, Cell::default(), keys::Mods::default()));
        assert_eq!(terminal.snapshot().scrolled_back, 2);
        assert!(terminal.wheel(-2, Cell::default(), keys::Mods::default()));
        assert_eq!(terminal.snapshot().scrolled_back, 0);
        assert!(!terminal.wheel(0, Cell::default(), keys::Mods::default()));

        // No mouse mode: clicks are not reported, so the UI selects text.
        let click = mouse::MouseEvent {
            kind: mouse::MouseKind::Press(mouse::Button::Left),
            row: 0,
            col: 0,
            mods: keys::Mods::default(),
        };
        assert!(!terminal.report_mouse(click));
    }

    #[test]
    fn contents_survive_serializing_and_restoring() {
        let script = "printf 'plain \\033[1;31mbold red\\033[0m \\033[48;5;22mon green\\033[0m\\n'; \
                      printf '\\033[38;2;1;2;3mtruecolor\\033[0m\\n'; \
                      printf '%s\\n' 0123456789012345678901234567890123456789abc; \
                      for i in 1 2 3 4 5 6; do echo row-$i; done; sleep 5";
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            ..Default::default()
        };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        wait_for(&terminal, "row-6");

        let saved = terminal.serialize(200);
        assert!(saved.starts_with("plain \x1b[0;1;31mbold"), "{saved:?}");
        assert!(saved.contains("\x1b[0;48;5;22mon"), "{saved:?}");
        assert!(saved.contains("\x1b[0;38;2;1;2;3mtruecolor\x1b[0m\r\n"), "{saved:?}");
        // A line that wrapped at 40 columns is saved as one line.
        assert!(saved.contains("0123456789012345678901234567890123456789abc\r\n"), "{saved:?}");
        assert!(saved.ends_with("row-6"), "{saved:?}");
        assert_eq!(terminal.serialize(2), "row-5\r\nrow-6");

        // Replay it into a new terminal: same text and colours, then a marker.
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), "echo fresh; sleep 5".into()],
            restored_scrollback: Some(saved.clone()),
            ..Default::default()
        };
        let (restored, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        wait_for(&restored, "fresh");
        let replayed = restored.serialize(200);
        assert!(replayed.starts_with(&saved), "{replayed:?}");
        assert!(replayed.contains("--- previous session restored ---"));
        assert!(replayed.ends_with("fresh"));
        restored.scroll(ScrollAmount::Top);
        let top = restored.snapshot();
        let bold_red = top.runs.iter().find(|run| run.text == "bold").expect("the bold run");
        assert!(bold_red.style.bold);
        assert_eq!(bold_red.style.fg, palette::default_indexed(1));
    }

    #[test]
    fn an_empty_terminal_serializes_to_nothing() {
        let options =
            SpawnOptions { command: vec!["/bin/sleep".into(), "5".into()], ..Default::default() };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        assert_eq!(terminal.serialize(200), "");
    }

    #[test]
    fn an_unfinished_synchronized_update_is_released() {
        // Begin a synchronized update, print, and never end it.
        let options = SpawnOptions {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033[?2026hheld-back'; sleep 5".into(),
            ],
            ..Default::default()
        };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let started = Instant::now();
        wait_for(&terminal, "held-back");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn shift_enter_is_distinct_once_a_program_asks() {
        // `cat -v` shows the bytes it receives; the escape turns the protocol on.
        let options = SpawnOptions {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033[>1u'; stty -echo; cat -v".into(),
            ],
            ..Default::default()
        };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let shift = keys::Mods { shift: true, ..Default::default() };
        // Wait for the mode to take effect, then press Shift+Enter and Enter.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !terminal.term.lock().mode().contains(TermMode::DISAMBIGUATE_ESC_CODES) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        terminal.send_key(keys::Key { key: "enter", text: None, mods: shift });
        terminal.send_key(keys::Key { key: "enter", text: None, mods: Default::default() });
        wait_for(&terminal, "^[[13;2u");
    }

    #[test]
    fn dropping_the_last_handle_ends_the_program() {
        let options = SpawnOptions { command: vec!["/bin/cat".into()], ..Default::default() };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        let pid = terminal.pid().unwrap() as i32;
        let alive = || unsafe { libc_kill(pid, 0) } == 0;
        assert!(alive());
        let clone = terminal.clone();
        drop(terminal);
        std::thread::sleep(Duration::from_millis(100));
        assert!(alive(), "a clone still holds it");
        drop(clone);
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() {
            assert!(Instant::now() < deadline, "the program outlived its terminal");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, signal: i32) -> i32;
    }

    #[test]
    fn a_deferred_terminal_starts_when_asked_and_keeps_what_was_typed() {
        let options = SpawnOptions {
            command: vec!["/bin/cat".into()],
            restored_scrollback: Some("before".into()),
            ..Default::default()
        };
        let (terminal, _events, pending) = Terminal::spawn_deferred(options, TermSize::new(40, 5));
        // Nothing is running yet, but what was there before shows.
        assert_eq!(terminal.pid(), None);
        wait_for(&terminal, "before");
        terminal.write(b"typed early\n");
        terminal.resize(TermSize::new(50, 6));
        std::thread::spawn(move || pending.start()).join().unwrap();
        assert!(terminal.pid().is_some());
        wait_for(&terminal, "early");
    }

    #[test]
    fn a_large_paste_before_the_start_does_not_stall_it() {
        // `cat` writes back all it reads: unless its output is drained
        // while the paste is sent, both sides wait on each other.
        let options = SpawnOptions { command: vec!["/bin/cat".into()], ..Default::default() };
        let (terminal, _events, pending) = Terminal::spawn_deferred(options, TermSize::new(40, 5));
        let line = format!("{}\n", "p".repeat(99));
        terminal.write(line.repeat(4000).as_bytes());
        terminal.write(b"last-line\n");
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            pending.start();
            let _ = done.send(());
        });
        finished.recv_timeout(Duration::from_secs(20)).expect("the start never finished");
        wait_for(&terminal, "last-line");
    }

    #[test]
    fn a_deferred_terminal_dropped_before_its_start_starts_nothing() {
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), "echo started".into()],
            ..Default::default()
        };
        let (terminal, mut events, pending) =
            Terminal::spawn_deferred(options, TermSize::new(40, 5));
        let pid = pending.pid.clone();
        drop(terminal);
        pending.start();
        assert_eq!(pid.get(), None);
        // It is reported ended, so nothing waits on it.
        let mut exited = false;
        while let Ok(event) = events.try_recv() {
            exited |= matches!(event, TerminalEvent::Exit(None));
        }
        assert!(exited);
    }

    #[test]
    fn a_deferred_terminal_that_cannot_start_says_so() {
        let options =
            SpawnOptions { command: vec!["/nonexistent/program".into()], ..Default::default() };
        let (terminal, mut events, pending) =
            Terminal::spawn_deferred(options, TermSize::new(60, 5));
        pending.start();
        wait_for(&terminal, "Could");
        let mut saw_spawn_failed = false;
        let mut saw_exit = false;
        while let Ok(event) = events.try_recv() {
            saw_spawn_failed |= matches!(event, TerminalEvent::SpawnFailed(_));
            saw_exit |= matches!(event, TerminalEvent::Exit(None));
        }
        assert!(saw_spawn_failed && saw_exit);
    }

    #[test]
    fn a_missing_explicit_cwd_refuses_to_fall_back_to_home() {
        let missing = PathBuf::from("/nonexistent-tempest-cwd-that-must-not-run-in-home");
        let options = SpawnOptions {
            command: vec!["/bin/sh".into(), "-c".into(), "pwd".into()],
            cwd: Some(missing),
            ..Default::default()
        };
        let (terminal, mut events, pending) =
            Terminal::spawn_deferred(options, TermSize::new(80, 5));
        pending.start();
        wait_for(&terminal, "Working");
        let mut spawn_error = None;
        while let Ok(event) = events.try_recv() {
            if let TerminalEvent::SpawnFailed(message) = event {
                spawn_error = Some(message);
            }
        }
        assert!(
            spawn_error
                .as_deref()
                .is_some_and(|msg| msg.contains("Working directory does not exist")),
            "{spawn_error:?}"
        );
    }

    #[test]
    fn a_program_that_ignores_a_hangup_is_ended_anyway() {
        let options = SpawnOptions {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "trap '' HUP; echo ready; sleep 60".into(),
            ],
            ..Default::default()
        };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        wait_for(&terminal, "ready");
        let pid = terminal.pid().unwrap() as i32;
        terminal.kill();
        let deadline = Instant::now() + KILL_GRACE + Duration::from_secs(5);
        // Signal 0 only asks whether the process is there.
        while unsafe { libc_kill(pid, 0) } == 0 {
            assert!(Instant::now() < deadline, "the program outlived being ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn resize_changes_the_grid() {
        let options = SpawnOptions { command: vec!["/bin/cat".into()], ..Default::default() };
        let (terminal, _events) = Terminal::spawn(options, TermSize::new(40, 5)).unwrap();
        terminal.resize(TermSize::new(100, 30));
        let snapshot = terminal.snapshot();
        assert_eq!((snapshot.cols, snapshot.rows), (100, 30));
    }
}
