//! Process console log capture and bounded in-memory ring buffer.
//!
//! Captures process `stderr` and `stdout` via OS pipes multiplexed on a single
//! background thread while teeing every byte back to the original descriptors
//! so terminal runs keep printing as before, and production `.app` bundles
//! (whose stdio goes to `/dev/null`) retain recent console output for
//! inspection in the Console Log window.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::time::{iso8601, now_ms};

/// Default maximum number of lines kept in memory.
pub const DEFAULT_MAX_ENTRIES: usize = 5_000;
/// Default maximum total message bytes kept in memory (2 MiB).
pub const DEFAULT_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Maximum visible byte length accumulated for a single line before truncating.
pub const MAX_LINE_BYTES: usize = 16 * 1024;
const TRUNCATED_SUFFIX: &str = " … [truncated]";

/// Which standard stream a captured console entry came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConsoleStream {
    Stderr,
    Stdout,
}

impl ConsoleStream {
    pub const fn label(self) -> &'static str {
        match self {
            ConsoleStream::Stderr => "stderr",
            ConsoleStream::Stdout => "stdout",
        }
    }
}

/// Which streams are shown by the Console Log viewer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamFilter {
    #[default]
    All,
    StderrOnly,
    StdoutOnly,
}

impl StreamFilter {
    pub fn matches(self, stream: ConsoleStream) -> bool {
        match self {
            StreamFilter::All => true,
            StreamFilter::StderrOnly => stream == ConsoleStream::Stderr,
            StreamFilter::StdoutOnly => stream == ConsoleStream::Stdout,
        }
    }
}

/// Filter criteria for searching captured console entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsoleFilter {
    pub stream: StreamFilter,
    pub query: String,
}

/// One captured line from the process console.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleEntry {
    pub id: u64,
    pub timestamp_ms: u64,
    pub stream: ConsoleStream,
    pub message: String,
}

/// Point-in-time snapshot of the console log buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsoleSnapshot {
    pub revision: u64,
    pub entries: Vec<ConsoleEntry>,
    pub dropped_entries: u64,
    pub stderr_count: usize,
    pub stdout_count: usize,
}

type ListenerCallback = Arc<dyn Fn() + Send + Sync>;
type ClearHook = Arc<dyn Fn() + Send + Sync>;

struct State {
    entries: VecDeque<ConsoleEntry>,
    total_bytes: usize,
    dropped_entries: u64,
    stderr_count: usize,
    stdout_count: usize,
    next_id: u64,
}

struct Inner {
    max_entries: usize,
    max_bytes: usize,
    revision: AtomicU64,
    clear_epoch: AtomicU64,
    next_listener_id: AtomicU64,
    state: Mutex<State>,
    listeners: Mutex<Vec<(u64, ListenerCallback)>>,
    clear_hooks: Mutex<Vec<ClearHook>>,
}

/// Thread-safe, bounded ring buffer of captured console output.
/// Clones share the same underlying buffer and listener set.
#[derive(Clone)]
pub struct ConsoleLog {
    inner: Arc<Inner>,
}

/// RAII handle that unregisters a [`ConsoleLog`] listener when dropped.
pub struct ConsoleSubscription {
    id: u64,
    inner: Arc<Inner>,
}

impl Drop for ConsoleSubscription {
    fn drop(&mut self) {
        if let Ok(mut listeners) = self.inner.listeners.lock() {
            listeners.retain(|(id, _)| *id != self.id);
        }
    }
}

impl Default for ConsoleLog {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleLog {
    /// Process-wide console log shared by stdio capture and the Console Log window.
    pub fn global() -> &'static ConsoleLog {
        static GLOBAL: OnceLock<ConsoleLog> = OnceLock::new();
        GLOBAL.get_or_init(ConsoleLog::new)
    }

    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_ENTRIES, DEFAULT_MAX_BYTES)
    }

    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                max_entries: max_entries.max(1),
                max_bytes: max_bytes.max(1),
                revision: AtomicU64::new(0),
                clear_epoch: AtomicU64::new(0),
                next_listener_id: AtomicU64::new(1),
                state: Mutex::new(State {
                    entries: VecDeque::new(),
                    total_bytes: 0,
                    dropped_entries: 0,
                    stderr_count: 0,
                    stdout_count: 0,
                    next_id: 1,
                }),
                listeners: Mutex::new(Vec::new()),
                clear_hooks: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Monotonically increasing revision bumped on every push or clear.
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::Acquire)
    }

    /// Monotonically increasing counter bumped on every [`Self::clear`].
    pub(crate) fn clear_epoch(&self) -> u64 {
        self.inner.clear_epoch.load(Ordering::Acquire)
    }

    /// Register a callback invoked (outside internal locks) whenever entries
    /// are added or cleared. Unregisters automatically when the returned
    /// [`ConsoleSubscription`] is dropped.
    pub fn subscribe(&self, callback: impl Fn() + Send + Sync + 'static) -> ConsoleSubscription {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::Relaxed);
        let cb: ListenerCallback = Arc::new(callback);
        if let Ok(mut listeners) = self.inner.listeners.lock() {
            listeners.push((id, cb));
        }
        ConsoleSubscription { id, inner: self.inner.clone() }
    }

    #[cfg(unix)]
    fn register_clear_hook(&self, hook: ClearHook) {
        if let Ok(mut hooks) = self.inner.clear_hooks.lock() {
            hooks.push(hook);
        }
    }

    /// Record text (splitting on CR/LF and sanitizing ANSI/control codes)
    /// using the current wall-clock time.
    pub fn push(&self, stream: ConsoleStream, text: impl AsRef<str>) {
        self.push_at(stream, now_ms(), text.as_ref());
    }

    /// Record text with an explicit timestamp (useful in deterministic tests).
    pub fn push_at(&self, stream: ConsoleStream, timestamp_ms: u64, text: &str) {
        let mut framer = LineFramer::new();
        let mut lines = Vec::new();
        framer.feed_into(text.as_bytes(), &mut lines);
        framer.finish_into(&mut lines);
        if lines.is_empty() {
            return;
        }
        self.push_sanitized_lines(stream, timestamp_ms, lines, None);
    }

    fn push_sanitized_lines(
        &self,
        stream: ConsoleStream,
        timestamp_ms: u64,
        lines: Vec<String>,
        expected_clear_epoch: Option<u64>,
    ) {
        {
            let Ok(mut state) = self.inner.state.lock() else {
                return;
            };
            if let Some(expected) = expected_clear_epoch
                && self.inner.clear_epoch.load(Ordering::Acquire) != expected
            {
                return;
            }
            for raw_message in lines {
                let message = cap_to_utf8_bytes(raw_message, self.inner.max_bytes);
                let id = state.next_id;
                state.next_id = state.next_id.saturating_add(1);
                let len = message.len();
                state.entries.push_back(ConsoleEntry { id, timestamp_ms, stream, message });
                state.total_bytes = state.total_bytes.saturating_add(len);
                match stream {
                    ConsoleStream::Stderr => state.stderr_count += 1,
                    ConsoleStream::Stdout => state.stdout_count += 1,
                }
                while state.entries.len() > self.inner.max_entries
                    || state.total_bytes > self.inner.max_bytes
                {
                    if let Some(evicted) = state.entries.pop_front() {
                        state.total_bytes = state.total_bytes.saturating_sub(evicted.message.len());
                        match evicted.stream {
                            ConsoleStream::Stderr => {
                                state.stderr_count = state.stderr_count.saturating_sub(1);
                            }
                            ConsoleStream::Stdout => {
                                state.stdout_count = state.stdout_count.saturating_sub(1);
                            }
                        }
                        state.dropped_entries = state.dropped_entries.saturating_add(1);
                    } else {
                        break;
                    }
                }
            }
            self.inner.revision.fetch_add(1, Ordering::Release);
        }
        self.notify_listeners();
    }

    /// Clear all captured entries, reset the dropped counter, and synchronously
    /// drain any attached pipe capture before returning so pre-clear bytes are
    /// discarded while diagnostics written after `clear()` returns are kept.
    pub fn clear(&self) {
        let hooks: Vec<ClearHook> =
            self.inner.clear_hooks.lock().map(|hooks| hooks.clone()).unwrap_or_default();
        for hook in hooks {
            hook();
        }
        let changed = {
            let Ok(mut state) = self.inner.state.lock() else {
                return;
            };
            self.inner.clear_epoch.fetch_add(1, Ordering::AcqRel);
            let had_any = !state.entries.is_empty() || state.dropped_entries > 0;
            state.entries.clear();
            state.total_bytes = 0;
            state.dropped_entries = 0;
            state.stderr_count = 0;
            state.stdout_count = 0;
            if had_any {
                self.inner.revision.fetch_add(1, Ordering::Release);
            }
            had_any
        };
        if changed {
            self.notify_listeners();
        }
    }

    /// Take a consistent snapshot of all currently buffered entries.
    pub fn snapshot(&self) -> ConsoleSnapshot {
        let Ok(state) = self.inner.state.lock() else {
            return ConsoleSnapshot::default();
        };
        let revision = self.inner.revision.load(Ordering::Acquire);
        ConsoleSnapshot {
            revision,
            entries: state.entries.iter().cloned().collect(),
            dropped_entries: state.dropped_entries,
            stderr_count: state.stderr_count,
            stdout_count: state.stdout_count,
        }
    }

    pub fn len(&self) -> usize {
        self.inner.state.lock().map(|s| s.entries.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn notify_listeners(&self) {
        let callbacks: Vec<ListenerCallback> = self
            .inner
            .listeners
            .lock()
            .map(|listeners| listeners.iter().map(|(_, cb)| cb.clone()).collect())
            .unwrap_or_default();
        for cb in callbacks {
            cb();
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EscapeState {
    #[default]
    Normal,
    Esc,
    /// ECMA-48 nF escape intermediate bytes (`0x20..=0x2f`) awaiting final byte (`0x30..=0x7e`).
    EscIntermediate,
    Csi,
    /// OSC (`]`) or DCS/SOS/PM/APC (`P`, `X`, `^`, `_`), spanning across newlines
    /// until terminated by ST (`ESC \`), BEL (for OSC), or CAN/SUB (`0x18`/`0x1a`).
    StringSeq {
        allow_bel: bool,
        esc_seen: bool,
    },
}

fn cap_to_utf8_bytes(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Incremental streaming sanitizer and CR/LF line framer.
///
/// Strips ANSI escape sequences (CSI, OSC, DCS/SOS/PM/APC, 2-byte escapes)
/// across arbitrary chunk and newline boundaries *before* enforcing
/// [`MAX_LINE_BYTES`] on visible text, splits on both `\r` and `\n`, and
/// appends the truncation notice after sanitization so control sequences can
/// never erase the notice or leak multiline payloads.
#[derive(Default)]
pub struct LineFramer {
    esc: EscapeState,
    utf8_pending: [u8; 4],
    utf8_len: usize,
    line: String,
    truncated: bool,
    saw_cr: bool,
    last_clear_epoch: u64,
}

impl LineFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Discard any partial line and escape state (used on `ConsoleLog::clear`).
    pub fn reset(&mut self) {
        self.esc = EscapeState::Normal;
        self.utf8_len = 0;
        self.line.clear();
        self.truncated = false;
        self.saw_cr = false;
    }

    /// Feed a raw byte chunk from a pipe and push every complete CR/LF-delimited
    /// line into `log`.
    pub fn feed(&mut self, bytes: &[u8], stream: ConsoleStream, log: &ConsoleLog) {
        let epoch = log.clear_epoch();
        if epoch != self.last_clear_epoch {
            self.reset();
            self.last_clear_epoch = epoch;
        }
        let mut lines = Vec::new();
        self.feed_into(bytes, &mut lines);
        if !lines.is_empty() {
            log.push_sanitized_lines(stream, now_ms(), lines, Some(epoch));
        }
    }

    /// Flush any remaining partial line at EOF.
    pub fn finish(&mut self, stream: ConsoleStream, log: &ConsoleLog) {
        let epoch = log.clear_epoch();
        if epoch != self.last_clear_epoch {
            self.reset();
            self.last_clear_epoch = epoch;
            return;
        }
        let mut lines = Vec::new();
        self.finish_into(&mut lines);
        if !lines.is_empty() {
            log.push_sanitized_lines(stream, now_ms(), lines, Some(epoch));
        }
    }

    fn feed_into(&mut self, bytes: &[u8], out: &mut Vec<String>) {
        for &b in bytes {
            self.feed_byte(b, out);
        }
    }

    fn finish_into(&mut self, out: &mut Vec<String>) {
        if self.utf8_len > 0 {
            self.utf8_len = 0;
            self.push_visible_str("\u{FFFD}");
        }
        self.flush_line(out);
        self.esc = EscapeState::Normal;
        self.saw_cr = false;
    }

    fn feed_byte(&mut self, byte: u8, out: &mut Vec<String>) {
        // Re-loop at most once when an escape sequence aborts on a byte that
        // should be processed normally.
        loop {
            match self.esc {
                EscapeState::Normal => {
                    if byte < 0x80 {
                        self.flush_incomplete_utf8();
                        match byte {
                            0x1b => {
                                self.saw_cr = false;
                                self.esc = EscapeState::Esc;
                            }
                            b'\r' => {
                                self.flush_line(out);
                                self.saw_cr = true;
                            }
                            b'\n' => {
                                if self.saw_cr {
                                    self.saw_cr = false;
                                } else {
                                    self.flush_line(out);
                                }
                            }
                            b'\t' => {
                                self.saw_cr = false;
                                self.push_visible_byte(b'\t');
                            }
                            0x20..=0x7e => {
                                self.saw_cr = false;
                                self.push_visible_byte(byte);
                            }
                            _ => {
                                // Drop other C0 control bytes and DEL.
                                self.saw_cr = false;
                            }
                        }
                    } else {
                        self.saw_cr = false;
                        self.push_utf8_byte(byte);
                    }
                    return;
                }
                EscapeState::Esc => {
                    match byte {
                        b'[' => self.esc = EscapeState::Csi,
                        b']' => {
                            self.esc = EscapeState::StringSeq { allow_bel: true, esc_seen: false };
                        }
                        b'P' | b'X' | b'^' | b'_' => {
                            self.esc = EscapeState::StringSeq { allow_bel: false, esc_seen: false };
                        }
                        0x20..=0x2f => self.esc = EscapeState::EscIntermediate,
                        0x30..=0x7e => self.esc = EscapeState::Normal,
                        _ => {
                            // Truncated/invalid ESC followed by control or UTF-8: reprocess byte.
                            self.esc = EscapeState::Normal;
                            continue;
                        }
                    }
                    return;
                }
                EscapeState::EscIntermediate => {
                    if (0x20..=0x2f).contains(&byte) {
                        return;
                    }
                    self.esc = EscapeState::Normal;
                    if (0x30..=0x7e).contains(&byte) {
                        return;
                    }
                    continue;
                }
                EscapeState::Csi => {
                    if byte == 0x18 || byte == 0x1a {
                        // CAN / SUB cancels an in-progress CSI sequence.
                        self.esc = EscapeState::Normal;
                        return;
                    }
                    if (0x40..=0x7e).contains(&byte) {
                        self.esc = EscapeState::Normal;
                        return;
                    }
                    if (0x20..=0x3f).contains(&byte) {
                        return;
                    }
                    // Invalid CSI terminator: leave sequence and reprocess byte.
                    self.esc = EscapeState::Normal;
                    continue;
                }
                EscapeState::StringSeq { allow_bel, esc_seen } => {
                    if byte == 0x18 || byte == 0x1a {
                        // CAN / SUB cancels an in-progress control string (ECMA-48).
                        self.esc = EscapeState::Normal;
                    } else if esc_seen {
                        if byte == b'\\' {
                            self.esc = EscapeState::Normal;
                        } else if byte == 0x1b {
                            self.esc = EscapeState::StringSeq { allow_bel, esc_seen: true };
                        } else {
                            self.esc = EscapeState::StringSeq { allow_bel, esc_seen: false };
                        }
                    } else if allow_bel && byte == 0x07 {
                        self.esc = EscapeState::Normal;
                    } else if byte == 0x1b {
                        self.esc = EscapeState::StringSeq { allow_bel, esc_seen: true };
                    }
                    return;
                }
            }
        }
    }

    fn flush_incomplete_utf8(&mut self) {
        if self.utf8_len > 0 {
            self.utf8_len = 0;
            self.push_visible_str("\u{FFFD}");
        }
    }

    fn push_utf8_byte(&mut self, byte: u8) {
        self.utf8_pending[self.utf8_len] = byte;
        self.utf8_len += 1;
        loop {
            match std::str::from_utf8(&self.utf8_pending[..self.utf8_len]) {
                Ok(valid) => {
                    let s = valid.to_owned();
                    self.utf8_len = 0;
                    for ch in s.chars() {
                        // Drop Unicode control characters (including C1 controls).
                        if !ch.is_control() {
                            let mut buf = [0u8; 4];
                            self.push_visible_str(ch.encode_utf8(&mut buf));
                        }
                    }
                    return;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let s = std::str::from_utf8(&self.utf8_pending[..valid_up_to])
                            .unwrap_or_default()
                            .to_owned();
                        for ch in s.chars() {
                            if !ch.is_control() {
                                let mut buf = [0u8; 4];
                                self.push_visible_str(ch.encode_utf8(&mut buf));
                            }
                        }
                        self.utf8_pending.copy_within(valid_up_to..self.utf8_len, 0);
                        self.utf8_len -= valid_up_to;
                        continue;
                    }
                    match err.error_len() {
                        None => return, // Valid incomplete UTF-8 prefix; wait for more bytes.
                        Some(bad_len) => {
                            self.push_visible_str("\u{FFFD}");
                            self.utf8_pending.copy_within(bad_len..self.utf8_len, 0);
                            self.utf8_len -= bad_len;
                            if self.utf8_len == 0 {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    fn push_visible_byte(&mut self, byte: u8) {
        if self.truncated {
            return;
        }
        if self.line.len() < MAX_LINE_BYTES {
            self.line.push(byte as char);
        } else {
            self.truncated = true;
        }
    }

    fn push_visible_str(&mut self, text: &str) {
        if self.truncated {
            return;
        }
        if self.line.len() + text.len() <= MAX_LINE_BYTES {
            self.line.push_str(text);
        } else {
            self.truncated = true;
        }
    }

    fn flush_line(&mut self, out: &mut Vec<String>) {
        if self.line.is_empty() && !self.truncated {
            return;
        }
        let mut emitted = std::mem::take(&mut self.line);
        if self.truncated {
            emitted.push_str(TRUNCATED_SUFFIX);
            self.truncated = false;
        }
        if !emitted.is_empty() {
            out.push(emitted);
        }
    }
}

/// Fold text for Unicode case-insensitive comparison (converting e.g. `ß` and
/// `SS` both to `ss`, and `ς` and `σ` both to `σ`).
fn fold_case(text: &str) -> String {
    text.to_uppercase().to_lowercase()
}

/// Filter entries by stream and Unicode case-insensitive substring query
/// against entry messages.
pub fn filter_entries<'a>(
    entries: &'a [ConsoleEntry],
    filter: &ConsoleFilter,
) -> Vec<&'a ConsoleEntry> {
    let query = fold_case(filter.query.trim());
    entries
        .iter()
        .filter(|entry| filter.stream.matches(entry.stream))
        .filter(|entry| query.is_empty() || fold_case(&entry.message).contains(&query))
        .collect()
}

/// Format a timestamp as local wall-clock `HH:MM:SS.mmm` for compact display
/// in the Console Log window (falling back to UTC if local conversion fails).
pub fn format_local_clock(timestamp_ms: u64) -> String {
    let millis = timestamp_ms % 1000;
    let seconds = (timestamp_ms / 1000) as i64;
    #[cfg(unix)]
    {
        let time: libc::time_t = seconds;
        // SAFETY: `localtime_r` writes only into `parts`, which is stack-owned.
        let mut parts: libc::tm = unsafe { std::mem::zeroed() };
        if !unsafe { libc::localtime_r(&time, &mut parts) }.is_null() {
            return format!(
                "{:02}:{:02}:{:02}.{:03}",
                parts.tm_hour, parts.tm_min, parts.tm_sec, millis
            );
        }
    }
    let total_secs = seconds.rem_euclid(86_400);
    let hour = total_secs / 3600;
    let minute = (total_secs / 60) % 60;
    let second = total_secs % 60;
    format!("{hour:02}:{minute:02}:{second:02}.{millis:03}")
}

/// Format one entry as plain text suitable for copying into a bug report.
pub fn format_entry_plain(entry: &ConsoleEntry) -> String {
    format!("{} [{}] {}", iso8601(entry.timestamp_ms), entry.stream.label(), entry.message)
}

/// Format multiple entries as newline-separated plain text.
pub fn format_entries_plain(entries: &[&ConsoleEntry]) -> String {
    entries.iter().map(|entry| format_entry_plain(entry)).collect::<Vec<_>>().join("\n")
}

/// Install process-wide capture of `stderr` and `stdout` into [`ConsoleLog::global()`],
/// teeing every byte back to the original file descriptors so terminal runs keep
/// printing normally.
///
/// Also installs a panic-hook wrapper and `atexit` drain so panic messages and
/// final diagnostics are flushed to the original terminal/file before process exit.
///
/// Safe to call once near the start of `main()` before spawning background work;
/// subsequent calls are no-ops.
pub fn install_stdio_capture() -> io::Result<()> {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        let log = ConsoleLog::global().clone();
        if let Err(err) = unix_capture::install_global(log) {
            INSTALLED.store(false, Ordering::Release);
            return Err(err);
        }
        // Wrap the existing panic hook so panic output written to stderr is
        // synchronously drained to the original terminal descriptor before exit.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            prev_hook(info);
            let _ = io::stderr().flush();
            flush_stdio_capture();
        }));
        // Drain any remaining buffered diagnostics on normal exit or `process::exit`.
        // SAFETY: `atexit_shutdown` is a plain `extern "C" fn()`.
        unsafe {
            libc::atexit(unix_capture::atexit_shutdown);
        }
    }
    Ok(())
}

/// Synchronously drain any bytes currently queued in the stdio capture pipes so
/// both [`ConsoleLog::global()`] and the original terminal/file descriptors
/// receive them before continuing. Bounded in duration so it can never hang.
pub fn flush_stdio_capture() {
    #[cfg(unix)]
    {
        use std::io::Write;
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        unix_capture::flush_global();
    }
}

/// Restore the original `stderr`/`stdout` descriptors and drain all remaining
/// bytes from the capture pipes before process exit.
pub fn shutdown_stdio_capture() {
    #[cfg(unix)]
    {
        use std::io::Write;
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        unix_capture::shutdown_global();
    }
}

#[cfg(unix)]
mod unix_capture {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use super::{ConsoleLog, ConsoleStream, LineFramer};

    const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: valid open file descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn set_nonblock(fd: RawFd) -> io::Result<()> {
        // SAFETY: valid open file descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Duplicate `fd` to a descriptor >= 3 with `FD_CLOEXEC`, returning `None`
    /// if `fd` is not currently open (`EBADF`).
    fn dup_if_open_above_stdio(fd: RawFd) -> Option<OwnedFd> {
        // SAFETY: `F_DUPFD_CLOEXEC` safely returns EBADF if `fd` is closed.
        let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if duped >= 0 {
            // SAFETY: `duped` is a newly created descriptor.
            Some(unsafe { OwnedFd::from_raw_fd(duped) })
        } else {
            None
        }
    }

    /// Ensure an owned descriptor is >= 3 (and `FD_CLOEXEC`), so creating pipes
    /// when stdin/stdout/stderr started closed can never collide with fd 0, 1, or 2.
    pub(super) fn ensure_above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
        if fd.as_raw_fd() >= 3 {
            set_cloexec(fd.as_raw_fd())?;
            return Ok(fd);
        }
        // SAFETY: `fd` is open; `F_DUPFD_CLOEXEC` duplicates it to >= 3.
        let relocated = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if relocated < 0 {
            return Err(io::Error::last_os_error());
        }
        drop(fd);
        // SAFETY: `relocated` is a freshly duplicated descriptor >= 3.
        Ok(unsafe { OwnedFd::from_raw_fd(relocated) })
    }

    pub(super) fn make_pipe_above_stdio() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe(2)` succeeded and returned two newly opened fds.
        let r = ensure_above_stdio(unsafe { OwnedFd::from_raw_fd(fds[0]) })?;
        let w = ensure_above_stdio(unsafe { OwnedFd::from_raw_fd(fds[1]) })?;
        Ok((r, w))
    }

    fn dup2_retry(src: RawFd, dst: RawFd) -> io::Result<()> {
        loop {
            // SAFETY: `src` is an open fd and `dst` is a standard fd (1 or 2).
            let res = unsafe { libc::dup2(src, dst) };
            if res >= 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn write_all_fd(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
        let mut waited_would_block = false;
        while !buf.is_empty() {
            // SAFETY: `fd` is owned exclusively by this reader thread and `buf` is valid.
            let written = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
            if written > 0 {
                buf = &buf[written as usize..];
                waited_would_block = false;
                continue;
            }
            if written == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock && !waited_would_block {
                // Brief wait for a nonblocking downstream pipe to drain before
                // giving up on this chunk (without closing `tee_fd`).
                let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                let ready = unsafe { libc::poll(&mut pfd, 1, 10) };
                waited_would_block = true;
                if ready > 0 && (pfd.revents & libc::POLLOUT) != 0 {
                    continue;
                }
            }
            return Err(err);
        }
        Ok(())
    }

    struct ControlQueue {
        clear_requested: u64,
        clear_completed: u64,
        flush_requested: u64,
        flush_completed: u64,
        shutdown_requested: bool,
        shutdown_completed: bool,
    }

    pub(super) struct MultiplexControl {
        ctrl_write: OwnedFd,
        queue: Mutex<ControlQueue>,
        cvar: Condvar,
    }

    impl MultiplexControl {
        fn wake(&self) {
            let byte = *b"W";
            // Non-blocking best-effort wakeup; EAGAIN just means a wakeup is already queued.
            // SAFETY: `ctrl_write` is a valid non-blocking pipe write end.
            let _ = unsafe { libc::write(self.ctrl_write.as_raw_fd(), byte.as_ptr().cast(), 1) };
        }

        pub(super) fn clear_sync(&self) {
            let Ok(mut q) = self.queue.lock() else {
                return;
            };
            if q.shutdown_completed {
                return;
            }
            q.clear_requested = q.clear_requested.saturating_add(1);
            let target = q.clear_requested;
            self.wake();
            let deadline = Instant::now() + DRAIN_TIMEOUT;
            while q.clear_completed < target && !q.shutdown_completed {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.cvar.wait_timeout(q, remaining) {
                    Ok((guard, _)) => q = guard,
                    Err(_) => break,
                }
            }
        }

        pub(super) fn flush(&self) {
            let Ok(mut q) = self.queue.lock() else {
                return;
            };
            if q.shutdown_completed {
                return;
            }
            q.flush_requested = q.flush_requested.saturating_add(1);
            let target = q.flush_requested;
            self.wake();
            let deadline = Instant::now() + DRAIN_TIMEOUT;
            while q.flush_completed < target && !q.shutdown_completed {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.cvar.wait_timeout(q, remaining) {
                    Ok((guard, _)) => q = guard,
                    Err(_) => break,
                }
            }
        }

        pub(super) fn shutdown(&self) {
            let Ok(mut q) = self.queue.lock() else {
                return;
            };
            if q.shutdown_completed {
                return;
            }
            q.shutdown_requested = true;
            self.wake();
            let deadline = Instant::now() + DRAIN_TIMEOUT;
            while !q.shutdown_completed {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.cvar.wait_timeout(q, remaining) {
                    Ok((guard, _)) => q = guard,
                    Err(_) => break,
                }
            }
        }
    }

    struct StreamPipe {
        read_fd: Option<OwnedFd>,
        tee_fd: Option<OwnedFd>,
        stream: ConsoleStream,
        framer: LineFramer,
    }

    impl StreamPipe {
        /// Drain all currently available bytes from `read_fd` without blocking.
        /// When `discard` is true, bytes are still teed to `tee_fd` (so terminal
        /// output is preserved) but dropped instead of recorded into `log`.
        fn drain_nonblocking(&mut self, log: &ConsoleLog, discard: bool) {
            let mut buf = [0u8; 4096];
            loop {
                let Some(raw_fd) = self.read_fd.as_ref().map(AsRawFd::as_raw_fd) else {
                    return;
                };
                // SAFETY: `raw_fd` is owned exclusively by this thread and `buf` is valid.
                let n = unsafe { libc::read(raw_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let chunk = &buf[..n as usize];
                    if !discard {
                        self.framer.feed(chunk, self.stream, log);
                    }
                    if let Some(orig) = self.tee_fd.as_ref()
                        && let Err(err) = write_all_fd(orig.as_raw_fd(), chunk)
                        && err.kind() != io::ErrorKind::WouldBlock
                    {
                        // Only drop the tee descriptor on permanent errors (EPIPE/EBADF/EIO);
                        // transient nonblocking backpressure keeps the tee intact.
                        self.tee_fd = None;
                    }
                } else if n == 0 {
                    // Pipe reached EOF.
                    if !discard {
                        self.framer.finish(self.stream, log);
                    } else {
                        self.framer.reset();
                    }
                    self.read_fd = None;
                    return;
                } else {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.kind() == io::ErrorKind::WouldBlock {
                        return;
                    }
                    if !discard {
                        self.framer.finish(self.stream, log);
                    } else {
                        self.framer.reset();
                    }
                    self.read_fd = None;
                    return;
                }
            }
        }
    }

    pub(super) struct MultiplexHandle {
        pub(super) control: Arc<MultiplexControl>,
        restore_stderr: Mutex<Option<Option<OwnedFd>>>,
        restore_stdout: Mutex<Option<Option<OwnedFd>>>,
        #[cfg(test)]
        pub(super) thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MultiplexHandle {
        fn restore_standard_fds(&self) {
            if let Ok(mut slot) = self.restore_stderr.lock()
                && let Some(orig) = slot.take()
            {
                match orig {
                    Some(fd) => {
                        let _ = dup2_retry(fd.as_raw_fd(), libc::STDERR_FILENO);
                    }
                    None => {
                        // Descriptor 2 was originally closed; restore that state.
                        let _ = unsafe { libc::close(libc::STDERR_FILENO) };
                    }
                }
            }
            if let Ok(mut slot) = self.restore_stdout.lock()
                && let Some(orig) = slot.take()
            {
                match orig {
                    Some(fd) => {
                        let _ = dup2_retry(fd.as_raw_fd(), libc::STDOUT_FILENO);
                    }
                    None => {
                        let _ = unsafe { libc::close(libc::STDOUT_FILENO) };
                    }
                }
            }
        }

        pub(super) fn shutdown(&self) {
            self.restore_standard_fds();
            self.control.shutdown();
        }
    }

    pub(super) struct MultiplexConfig {
        pub(super) stdout_read: Option<OwnedFd>,
        pub(super) stdout_tee: Option<OwnedFd>,
        pub(super) stderr_read: Option<OwnedFd>,
        pub(super) stderr_tee: Option<OwnedFd>,
        pub(super) restore_stderr: Option<Option<OwnedFd>>,
        pub(super) restore_stdout: Option<Option<OwnedFd>>,
    }

    /// Spawn a single `poll(2)` multiplexer thread servicing both `stdout` and
    /// `stderr` capture pipes plus a control wakeup pipe for synchronous flush,
    /// clear, and shutdown draining.
    pub(super) fn spawn_multiplexer(
        cfg: MultiplexConfig,
        log: ConsoleLog,
        thread_name: &str,
    ) -> io::Result<MultiplexHandle> {
        let MultiplexConfig {
            stdout_read,
            stdout_tee,
            stderr_read,
            stderr_tee,
            restore_stderr,
            restore_stdout,
        } = cfg;
        let (ctrl_read, ctrl_write) = make_pipe_above_stdio()?;
        set_nonblock(ctrl_read.as_raw_fd())?;
        set_nonblock(ctrl_write.as_raw_fd())?;
        if let Some(fd) = stdout_read.as_ref() {
            set_nonblock(fd.as_raw_fd())?;
        }
        if let Some(fd) = stderr_read.as_ref() {
            set_nonblock(fd.as_raw_fd())?;
        }

        let control = Arc::new(MultiplexControl {
            ctrl_write,
            queue: Mutex::new(ControlQueue {
                clear_requested: 0,
                clear_completed: 0,
                flush_requested: 0,
                flush_completed: 0,
                shutdown_requested: false,
                shutdown_completed: false,
            }),
            cvar: Condvar::new(),
        });

        let clear_ctl = control.clone();
        log.register_clear_hook(Arc::new(move || clear_ctl.clear_sync()));

        let ctl_thread = control.clone();
        #[cfg_attr(not(test), allow(unused_variables))]
        let thread = std::thread::Builder::new().name(thread_name.to_owned()).spawn(move || {
            let mut stdout_pipe = StreamPipe {
                read_fd: stdout_read,
                tee_fd: stdout_tee,
                stream: ConsoleStream::Stdout,
                framer: LineFramer::new(),
            };
            let mut stderr_pipe = StreamPipe {
                read_fd: stderr_read,
                tee_fd: stderr_tee,
                stream: ConsoleStream::Stderr,
                framer: LineFramer::new(),
            };

            let drain_ctrl_bytes = |ctrl_fd: RawFd| {
                let mut scratch = [0u8; 64];
                loop {
                    let n =
                        unsafe { libc::read(ctrl_fd, scratch.as_mut_ptr().cast(), scratch.len()) };
                    if n <= 0 {
                        break;
                    }
                }
            };

            loop {
                let mut pfds = [
                    libc::pollfd { fd: ctrl_read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    libc::pollfd {
                        fd: stdout_pipe.read_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: stderr_pipe.read_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];

                // Exit cleanly once both stdio pipes have hit EOF and no shutdown wait is active.
                if pfds[1].fd < 0 && pfds[2].fd < 0 {
                    break;
                }

                // SAFETY: `pfds` is a valid array of 3 `pollfd` structs.
                let ready =
                    unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                if ready < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }

                // Always inspect control commands FIRST so a Clear discards
                // pre-clear bytes sitting in the pipes instead of publishing them.
                if pfds[0].revents != 0 {
                    drain_ctrl_bytes(ctrl_read.as_raw_fd());
                }

                let (clear_target, flush_target, do_shutdown) = {
                    let Ok(q) = ctl_thread.queue.lock() else {
                        break;
                    };
                    let clear =
                        if q.clear_requested > q.clear_completed { q.clear_requested } else { 0 };
                    (clear, q.flush_requested, q.shutdown_requested)
                };

                if clear_target > 0 {
                    stdout_pipe.drain_nonblocking(&log, true);
                    stderr_pipe.drain_nonblocking(&log, true);
                    stdout_pipe.framer.reset();
                    stderr_pipe.framer.reset();
                    if let Ok(mut q) = ctl_thread.queue.lock()
                        && q.clear_completed < clear_target
                    {
                        q.clear_completed = clear_target;
                        ctl_thread.cvar.notify_all();
                    }
                } else {
                    // Service readable stdout/stderr pipes in deterministic order
                    // on this single thread (no cross-thread racing).
                    if pfds[1].revents != 0 || do_shutdown || flush_target > 0 {
                        stdout_pipe.drain_nonblocking(&log, false);
                    }
                    if pfds[2].revents != 0 || do_shutdown || flush_target > 0 {
                        stderr_pipe.drain_nonblocking(&log, false);
                    }
                }

                if do_shutdown {
                    stdout_pipe.framer.finish(ConsoleStream::Stdout, &log);
                    stderr_pipe.framer.finish(ConsoleStream::Stderr, &log);
                    if let Ok(mut q) = ctl_thread.queue.lock() {
                        q.clear_completed = q.clear_requested;
                        q.flush_completed = q.flush_requested;
                        q.shutdown_completed = true;
                        ctl_thread.cvar.notify_all();
                    }
                    break;
                }

                if flush_target > 0
                    && let Ok(mut q) = ctl_thread.queue.lock()
                    && q.flush_completed < flush_target
                {
                    q.flush_completed = flush_target;
                    ctl_thread.cvar.notify_all();
                }
            }

            if let Ok(mut q) = ctl_thread.queue.lock() {
                q.clear_completed = q.clear_requested;
                q.flush_completed = q.flush_requested;
                q.shutdown_completed = true;
                ctl_thread.cvar.notify_all();
            }
        })?;

        Ok(MultiplexHandle {
            control,
            restore_stderr: Mutex::new(restore_stderr),
            restore_stdout: Mutex::new(restore_stdout),
            #[cfg(test)]
            thread: Some(thread),
        })
    }

    static GLOBAL_CAPTURE: OnceLock<MultiplexHandle> = OnceLock::new();

    pub(super) fn install_global(log: ConsoleLog) -> io::Result<()> {
        // 1. Duplicate original stderr/stdout ABOVE fd 2 BEFORE creating any
        //    pipes, so a closed fd 1 or fd 2 can never be confused with a new pipe.
        let orig_stderr_tee = dup_if_open_above_stdio(libc::STDERR_FILENO);
        let orig_stderr_restore = dup_if_open_above_stdio(libc::STDERR_FILENO);
        let orig_stdout_tee = dup_if_open_above_stdio(libc::STDOUT_FILENO);
        let orig_stdout_restore = dup_if_open_above_stdio(libc::STDOUT_FILENO);

        // 2. Create both pipes with all descriptors guaranteed >= 3 and CLOEXEC.
        let (stderr_read, stderr_write) = make_pipe_above_stdio()?;
        let (stdout_read, stdout_write) = make_pipe_above_stdio()?;

        // 3. Start the single multiplexer thread BEFORE redirecting fd 1 / fd 2.
        let handle = spawn_multiplexer(
            MultiplexConfig {
                stdout_read: Some(stdout_read),
                stdout_tee: orig_stdout_tee,
                stderr_read: Some(stderr_read),
                stderr_tee: orig_stderr_tee,
                restore_stderr: Some(orig_stderr_restore),
                restore_stdout: Some(orig_stdout_restore),
            },
            log,
            "tempest-stdio-log",
        )?;

        // 4. Redirect fd 2 and fd 1 to the pipe write ends and drop temporary fds.
        dup2_retry(stderr_write.as_raw_fd(), libc::STDERR_FILENO)?;
        dup2_retry(stdout_write.as_raw_fd(), libc::STDOUT_FILENO)?;
        drop(stderr_write);
        drop(stdout_write);

        let _ = GLOBAL_CAPTURE.set(handle);
        Ok(())
    }

    pub(super) fn flush_global() {
        if let Some(handle) = GLOBAL_CAPTURE.get() {
            handle.control.flush();
        }
    }

    pub(super) fn shutdown_global() {
        if let Some(handle) = GLOBAL_CAPTURE.get() {
            handle.shutdown();
        }
    }

    pub(super) extern "C" fn atexit_shutdown() {
        shutdown_global();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pushes_sanitizes_counts_and_clears() {
        let log = ConsoleLog::new();
        assert_eq!(log.revision(), 0);
        assert!(log.is_empty());

        log.push_at(ConsoleStream::Stderr, 1_000, "\x1b[31mtempest: failed\x1b[0m\r\nsecond line");
        log.push_at(ConsoleStream::Stdout, 2_000, "hello stdout");

        let snap = log.snapshot();
        assert_eq!(snap.revision, 2);
        assert_eq!(snap.stderr_count, 2);
        assert_eq!(snap.stdout_count, 1);
        assert_eq!(snap.dropped_entries, 0);
        assert_eq!(snap.entries.len(), 3);
        assert_eq!(snap.entries[0].message, "tempest: failed");
        assert_eq!(snap.entries[0].stream, ConsoleStream::Stderr);
        assert_eq!(snap.entries[1].message, "second line");
        assert_eq!(snap.entries[2].message, "hello stdout");
        assert_eq!(snap.entries[2].stream, ConsoleStream::Stdout);

        log.clear();
        let after = log.snapshot();
        assert_eq!(after.revision, 3);
        assert!(after.entries.is_empty());
        assert_eq!(after.stderr_count, 0);
        assert_eq!(after.stdout_count, 0);
        // Clearing an already-empty buffer is a no-op on revision.
        log.clear();
        assert_eq!(log.revision(), 3);
    }

    #[test]
    fn evicts_oldest_entries_by_count_and_byte_cap() {
        let by_count = ConsoleLog::with_limits(3, 1024);
        for i in 1..=5 {
            by_count.push_at(ConsoleStream::Stderr, i * 10, &format!("err-{i}"));
        }
        let snap = by_count.snapshot();
        assert_eq!(snap.entries.len(), 3);
        assert_eq!(snap.dropped_entries, 2);
        assert_eq!(snap.stderr_count, 3);
        assert_eq!(
            snap.entries.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(),
            vec!["err-3", "err-4", "err-5"]
        );

        let by_bytes = ConsoleLog::with_limits(100, 12);
        by_bytes.push_at(ConsoleStream::Stdout, 1, "aaaaaa"); // 6 bytes
        by_bytes.push_at(ConsoleStream::Stderr, 2, "bbbbbb"); // 12 bytes
        by_bytes.push_at(ConsoleStream::Stderr, 3, "cccccc"); // 18 -> evicts first -> 12
        let snap = by_bytes.snapshot();
        assert_eq!(snap.entries.len(), 2);
        assert_eq!(snap.dropped_entries, 1);
        assert_eq!(snap.stdout_count, 0);
        assert_eq!(snap.stderr_count, 2);
        assert_eq!(snap.entries[0].message, "bbbbbb");
        assert_eq!(snap.entries[1].message, "cccccc");

        // Oversized single entry is strictly capped to the configured byte budget.
        let tiny = ConsoleLog::with_limits(100, 12);
        tiny.push_at(ConsoleStream::Stderr, 1, "abcdefghijklm");
        let snap = tiny.snapshot();
        assert_eq!(snap.entries.len(), 1);
        assert!(snap.entries[0].message.len() <= 12);
        assert_eq!(snap.entries[0].message, "abcdefghijkl");
    }

    #[test]
    fn line_framer_handles_split_chunks_utf8_and_oversized_lines() {
        let log = ConsoleLog::new();
        let mut framer = LineFramer::new();

        // Split a multibyte emoji and CRLF across two chunks.
        let line = "tempest: 🎉 ok\r\npartial";
        let bytes = line.as_bytes();
        framer.feed(&bytes[..11], ConsoleStream::Stderr, &log);
        assert!(log.is_empty());
        framer.feed(&bytes[11..], ConsoleStream::Stderr, &log);
        assert_eq!(log.len(), 1);
        assert_eq!(log.snapshot().entries[0].message, "tempest: 🎉 ok");

        framer.finish(ConsoleStream::Stderr, &log);
        assert_eq!(log.len(), 2);
        assert_eq!(log.snapshot().entries[1].message, "partial");

        // Oversized line without newline is capped safely.
        let huge = format!("{}\n", "x".repeat(MAX_LINE_BYTES + 500));
        framer.feed(huge.as_bytes(), ConsoleStream::Stdout, &log);
        let snap = log.snapshot();
        let last = snap.entries.last().unwrap();
        assert!(last.message.ends_with(TRUNCATED_SUFFIX));
        assert!(last.message.len() <= MAX_LINE_BYTES + TRUNCATED_SUFFIX.len());
    }

    #[test]
    fn cr_progress_updates_do_not_consume_budget_for_final_error() {
        let log = ConsoleLog::new();
        let mut framer = LineFramer::new();
        let mut payload = String::new();
        for i in 0..1_400 {
            payload.push_str(&format!("progress {i}%\r"));
        }
        payload.push_str("fatal: disk full\n");
        framer.feed(payload.as_bytes(), ConsoleStream::Stderr, &log);
        let snap = log.snapshot();
        assert_eq!(snap.entries.last().unwrap().message, "fatal: disk full");
    }

    #[test]
    fn multiline_dcs_payload_is_stripped_across_newlines() {
        let log = ConsoleLog::new();
        let mut framer = LineFramer::new();
        framer.feed(
            b"before\x1bPheader\nprivate-payload\x1b\\after\n",
            ConsoleStream::Stderr,
            &log,
        );
        let snap = log.snapshot();
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].message, "beforeafter");
    }

    #[test]
    fn multibyte_esc_designation_and_can_cancel_control_strings() {
        let log = ConsoleLog::new();
        let mut framer = LineFramer::new();
        // ESC % G designates UTF-8 and must not leak 'G'.
        framer.feed(b"before\x1b%Gafter\n", ConsoleStream::Stderr, &log);
        // CAN (0x18) cancels an active DCS string so subsequent errors are kept.
        framer.feed(b"\x1bPdiscard\x18fatal: disk full\n", ConsoleStream::Stderr, &log);
        let snap = log.snapshot();
        assert_eq!(
            snap.entries.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(),
            vec!["beforeafter", "fatal: disk full"]
        );
    }

    #[test]
    fn oversized_osc_does_not_drop_trailing_error_or_truncation_notice() {
        let log = ConsoleLog::new();
        let mut framer = LineFramer::new();
        // 17 KiB OSC sequence followed by visible diagnostic: visible text stays intact.
        let mut osc_line = String::from("start\x1b]0;");
        osc_line.push_str(&"x".repeat(17_000));
        osc_line.push_str("\x07 final error\n");
        framer.feed(osc_line.as_bytes(), ConsoleStream::Stdout, &log);
        let snap = log.snapshot();
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].message, "start final error");

        // Visible text exceeding MAX_LINE_BYTES followed by an escape still shows TRUNCATED_SUFFIX.
        let mut huge_visible = "a".repeat(MAX_LINE_BYTES + 100);
        huge_visible.push_str("\x1b]0;title\x07\n");
        framer.feed(huge_visible.as_bytes(), ConsoleStream::Stdout, &log);
        let snap = log.snapshot();
        assert!(snap.entries.last().unwrap().message.ends_with(TRUNCATED_SUFFIX));
    }

    #[test]
    fn clear_discards_buffered_partial_line_in_framer() {
        let log = ConsoleLog::new();
        let mut framer = LineFramer::new();
        framer.feed(b"ready\nold diagnostic", ConsoleStream::Stderr, &log);
        assert_eq!(log.snapshot().entries.len(), 1);

        log.clear();
        framer.feed(b"\nnew diagnostic\n", ConsoleStream::Stderr, &log);
        let snap = log.snapshot();
        assert_eq!(
            snap.entries.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(),
            vec!["new diagnostic"]
        );
    }

    #[test]
    fn filtering_and_plain_formatting() {
        let log = ConsoleLog::new();
        log.push_at(ConsoleStream::Stderr, 1_796_068_009_565, "tempest: browser.sock unavailable");
        log.push_at(ConsoleStream::Stdout, 1_796_068_010_000, "ready");
        log.push_at(ConsoleStream::Stderr, 1_796_068_011_000, "[pr-monitor] poll failed");

        let snap = log.snapshot();
        let only_err = filter_entries(
            &snap.entries,
            &ConsoleFilter { stream: StreamFilter::StderrOnly, query: String::new() },
        );
        assert_eq!(only_err.len(), 2);

        let matched = filter_entries(
            &snap.entries,
            &ConsoleFilter { stream: StreamFilter::All, query: "BROWSER.SOCK".into() },
        );
        assert_eq!(matched.len(), 1);
        assert_eq!(
            format_entry_plain(matched[0]),
            "2026-11-30T19:46:49.565Z [stderr] tempest: browser.sock unavailable"
        );
        // Searching "err" matches message text only, not the stream label "stderr".
        let err_query = filter_entries(
            &snap.entries,
            &ConsoleFilter { stream: StreamFilter::All, query: "err".into() },
        );
        assert!(err_query.is_empty(), "stream label should not match message query");

        // Unicode case folding matches "STRASSE" against "Straße".
        log.push_at(ConsoleStream::Stdout, 1_796_068_012_000, "Straße unavailable");
        let snap2 = log.snapshot();
        let unicode_match = filter_entries(
            &snap2.entries,
            &ConsoleFilter { stream: StreamFilter::All, query: "STRASSE".into() },
        );
        assert_eq!(unicode_match.len(), 1);
        assert_eq!(unicode_match[0].message, "Straße unavailable");
        assert_eq!(format_local_clock(0).len(), 12); // HH:MM:SS.mmm
    }

    #[test]
    fn listeners_fire_outside_lock_and_unsubscribe_on_drop() {
        let log = ConsoleLog::new();
        let calls = Arc::new(AtomicU64::new(0));
        let calls_ref = calls.clone();
        let log_ref = log.clone();
        let sub = log.subscribe(move || {
            // Taking a snapshot inside the callback verifies no lock is held.
            let _ = log_ref.snapshot();
            calls_ref.fetch_add(1, Ordering::Relaxed);
        });

        log.push(ConsoleStream::Stderr, "one");
        log.clear();
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        drop(sub);
        log.push(ConsoleStream::Stderr, "two");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[cfg(unix)]
    #[test]
    fn unix_multiplexer_captures_flushes_tees_clears_and_survives_broken_tee() {
        use std::io::{Read, Write};

        let log = ConsoleLog::new();
        let (out_r, out_w) = unix_capture::make_pipe_above_stdio().unwrap();
        let (err_r, err_w) = unix_capture::make_pipe_above_stdio().unwrap();
        let (tee_r, tee_w) = unix_capture::make_pipe_above_stdio().unwrap();

        let mut handle = unix_capture::spawn_multiplexer(
            unix_capture::MultiplexConfig {
                stdout_read: Some(out_r),
                stdout_tee: None,
                stderr_read: Some(err_r),
                stderr_tee: Some(tee_w),
                restore_stderr: None,
                restore_stdout: None,
            },
            log.clone(),
            "test-console-mux",
        )
        .unwrap();

        let mut out_writer = std::fs::File::from(out_w);
        let mut err_writer = std::fs::File::from(err_w);
        let mut tee_reader = std::fs::File::from(tee_r);

        // Flush synchronously drains written bytes to both tee and ConsoleLog.
        err_writer.write_all(b"first error\n").unwrap();
        err_writer.flush().unwrap();
        handle.control.flush();

        let mut tee_buf = [0u8; 64];
        let n = tee_reader.read(&mut tee_buf).unwrap();
        assert_eq!(&tee_buf[..n], b"first error\n");
        assert_eq!(log.snapshot().entries.len(), 1);

        // Clear synchronously drains and discards partial pre-clear text in the
        // pipe framer; writes immediately after clear() returns are retained.
        err_writer.write_all(b"stale partial").unwrap();
        err_writer.flush().unwrap();
        handle.control.flush();
        log.clear();

        // Close the tee reader so subsequent writes hit EPIPE; capture must continue.
        drop(tee_reader);
        err_writer.write_all(b"\nsecond error after epipe\n").unwrap();
        out_writer.write_all(b"stdout status\n").unwrap();
        err_writer.flush().unwrap();
        out_writer.flush().unwrap();
        handle.control.flush();

        let snap = log.snapshot();
        let msgs: Vec<&str> = snap.entries.iter().map(|e| e.message.as_str()).collect();
        assert!(msgs.contains(&"second error after epipe"), "got: {msgs:?}");
        assert!(msgs.contains(&"stdout status"), "got: {msgs:?}");
        assert!(!msgs.iter().any(|m| m.contains("stale partial")), "got: {msgs:?}");

        // Shutdown drains remaining partial line cleanly.
        err_writer.write_all(b"final panic line").unwrap();
        err_writer.flush().unwrap();
        handle.shutdown();
        handle.thread.take().unwrap().join().unwrap();

        let final_snap = log.snapshot();
        assert_eq!(final_snap.entries.last().unwrap().message, "final panic line");
    }
}
