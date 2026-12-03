//! Bounded console message and failed-network-request ring buffer fed by the
//! unprivileged `pageWorld` console shim (`tempestConsole`) and WebKit navigation
//! failure callbacks.
//!
//! Capture pauses completely during `UserDriving` so OAuth debug logs or
//! credential-adjacent network responses never enter the buffer.

use std::collections::VecDeque;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Unprivileged `WKScriptMessageHandler` name registered in `WKContentWorld.pageWorld`.
/// Never shares a handler with privileged isolated-world actions.
pub const CONSOLE_MESSAGE_HANDLER: &str = "tempestConsole";

/// Maximum console entries retained per browser tab.
pub const MAX_CONSOLE_ENTRIES: usize = 500;
/// Maximum failed network requests retained per browser tab.
pub const MAX_FAILED_REQUESTS: usize = 200;
/// Maximum byte length of a single console message text.
pub const MAX_ENTRY_BYTES: usize = 4096;
/// Maximum byte length of a raw JSON message accepted from `tempestConsole`.
pub const MAX_CONSOLE_MESSAGE_BYTES: usize = 16 * 1024;
/// Rate limit on incoming `tempestConsole` messages per tab per second.
pub const MAX_MESSAGES_PER_SECOND: u32 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleLevel {
    Debug,
    Log,
    Info,
    Warn,
    Error,
}

impl ConsoleLevel {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Some(Self::Debug),
            "log" => Some(Self::Log),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Log => "log",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Filter applied by `browser_console --level`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleFilter {
    #[default]
    All,
    Error,
    Warn,
    Log,
}

impl ConsoleFilter {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "error" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "log" | "info" => Some(Self::Log),
            _ => None,
        }
    }

    pub fn matches(self, level: ConsoleLevel) -> bool {
        match self {
            Self::All => true,
            Self::Error => level == ConsoleLevel::Error,
            Self::Warn => matches!(level, ConsoleLevel::Error | ConsoleLevel::Warn),
            Self::Log => matches!(
                level,
                ConsoleLevel::Error | ConsoleLevel::Warn | ConsoleLevel::Log | ConsoleLevel::Info
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub level: ConsoleLevel,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedRequest {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub method: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Raw JSON message posted by `console_shim.js` to `tempestConsole`.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ShimMessage {
    Console {
        level: String,
        text: String,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        column: Option<u32>,
    },
    FailedRequest {
        #[serde(default)]
        method: String,
        #[serde(default)]
        url: String,
        #[serde(default)]
        status: Option<u16>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
}

/// Per-tab ring buffer for console messages and failed requests.
#[derive(Debug)]
pub struct ConsoleBuffer {
    next_seq: u64,
    entries: VecDeque<ConsoleEntry>,
    failed_requests: VecDeque<FailedRequest>,
    last_read_seq: u64,
    paused: bool,
    window_start: Instant,
    window_count: u32,
    dropped_rate_limited: u64,
}

impl Default for ConsoleBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleBuffer {
    pub fn new() -> Self {
        Self {
            next_seq: 0,
            entries: VecDeque::new(),
            failed_requests: VecDeque::new(),
            last_read_seq: 0,
            paused: false,
            window_start: Instant::now(),
            window_count: 0,
            dropped_rate_limited: 0,
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn dropped_rate_limited(&self) -> u64 {
        self.dropped_rate_limited
    }

    fn allow_page_message(&mut self, now: Instant) -> bool {
        if self.paused {
            return false;
        }
        if now.duration_since(self.window_start).as_secs() >= 1 {
            self.window_start = now;
            self.window_count = 0;
        }
        if self.window_count >= MAX_MESSAGES_PER_SECOND {
            self.dropped_rate_limited += 1;
            return false;
        }
        self.window_count += 1;
        true
    }

    /// Parse and record an unprivileged message from `tempestConsole`.
    pub fn ingest_json(&mut self, raw: &str) -> bool {
        self.ingest_json_at(raw, Instant::now(), now_ms())
    }

    pub fn ingest_json_at(&mut self, raw: &str, now: Instant, timestamp_ms: u64) -> bool {
        if raw.len() > MAX_CONSOLE_MESSAGE_BYTES || !self.allow_page_message(now) {
            return false;
        }
        let Ok(msg) = serde_json::from_str::<ShimMessage>(raw) else {
            return false;
        };
        match msg {
            ShimMessage::Console { level, text, source, line, column } => {
                let level = ConsoleLevel::parse(&level).unwrap_or(ConsoleLevel::Log);
                self.push_entry_inner(level, text, source, line, column, timestamp_ms);
                true
            }
            ShimMessage::FailedRequest { method, url, status, error, duration_ms } => {
                self.push_failed_request_inner(
                    method,
                    url,
                    status,
                    error,
                    duration_ms,
                    timestamp_ms,
                );
                true
            }
        }
    }

    /// Record a native/system console event (e.g., navigation failure or auto-dismissed JS dialog).
    /// Still suppressed while `paused` (`UserDriving`).
    pub fn push_system_entry(&mut self, level: ConsoleLevel, text: impl Into<String>) {
        if self.paused {
            return;
        }
        self.push_entry_inner(level, text.into(), None, None, None, now_ms());
    }

    fn push_entry_inner(
        &mut self,
        level: ConsoleLevel,
        text: String,
        source: Option<String>,
        line: Option<u32>,
        column: Option<u32>,
        timestamp_ms: u64,
    ) {
        self.next_seq += 1;
        let entry = ConsoleEntry {
            seq: self.next_seq,
            timestamp_ms,
            level,
            text: truncate_utf8(&text, MAX_ENTRY_BYTES),
            source: source.map(|s| truncate_utf8(&s, 512)).filter(|s| !s.is_empty()),
            line,
            column,
        };
        if self.entries.len() >= MAX_CONSOLE_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    fn push_failed_request_inner(
        &mut self,
        method: String,
        url: String,
        status: Option<u16>,
        error: Option<String>,
        duration_ms: Option<u64>,
        timestamp_ms: u64,
    ) {
        self.next_seq += 1;
        let method = method.trim().to_ascii_uppercase();
        let method = if method.is_empty() { "GET".to_owned() } else { truncate_utf8(&method, 16) };
        let req = FailedRequest {
            seq: self.next_seq,
            timestamp_ms,
            method,
            url: truncate_utf8(&url, 1024),
            status,
            error: error.map(|e| truncate_utf8(&e, 512)).filter(|e| !e.is_empty()),
            duration_ms,
        };
        if self.failed_requests.len() >= MAX_FAILED_REQUESTS {
            self.failed_requests.pop_front();
        }
        self.failed_requests.push_back(req);
    }

    /// Number of error-level console entries since the last read.
    pub fn unread_error_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.seq > self.last_read_seq && e.level == ConsoleLevel::Error)
            .count()
    }

    /// Number of failed network requests since the last read.
    pub fn unread_failed_request_count(&self) -> usize {
        self.failed_requests.iter().filter(|r| r.seq > self.last_read_seq).count()
    }

    /// Read entries matching `filter` with `seq > since` (if given), and failed
    /// requests with `seq > since`. Optionally clears buffers afterwards.
    pub fn query(
        &mut self,
        filter: ConsoleFilter,
        since: Option<u64>,
        clear: bool,
    ) -> (Vec<ConsoleEntry>, Vec<FailedRequest>, u64) {
        let min_seq = since.unwrap_or(0);
        let entries: Vec<ConsoleEntry> = self
            .entries
            .iter()
            .filter(|e| e.seq > min_seq && filter.matches(e.level))
            .cloned()
            .collect();
        let failed: Vec<FailedRequest> =
            self.failed_requests.iter().filter(|r| r.seq > min_seq).cloned().collect();
        let last_seq = self.next_seq;
        self.last_read_seq = last_seq;
        if clear {
            self.entries.clear();
            self.failed_requests.clear();
            self.dropped_rate_limited = 0;
        }
        (entries, failed, last_seq)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.failed_requests.clear();
        self.dropped_rate_limited = 0;
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_owned();
    out.push('…');
    out
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ring_buffer_caps_and_filters_entries() {
        let mut buf = ConsoleBuffer::new();
        let t0 = Instant::now();
        for i in 0..600u32 {
            // Advance clock every 50 messages to avoid rate limit.
            let t = t0 + Duration::from_secs(u64::from(i / 50));
            let level = if i % 2 == 0 { "log" } else { "error" };
            let raw = format!(r#"{{"kind":"console","level":"{level}","text":"msg {i}"}}"#);
            assert!(buf.ingest_json_at(&raw, t, u64::from(i)));
        }
        let (all, failed, last_seq) = buf.query(ConsoleFilter::All, None, false);
        assert_eq!(all.len(), MAX_CONSOLE_ENTRIES);
        assert!(failed.is_empty());
        assert_eq!(last_seq, 600);
        assert_eq!(all.first().unwrap().text, "msg 100");
        assert_eq!(all.last().unwrap().text, "msg 599");

        let (errors, _, _) = buf.query(ConsoleFilter::Error, Some(595), false);
        assert_eq!(errors.len(), 3); // i=595,597,599 (1-based seqs 596, 598, 600)
        assert!(errors.iter().all(|e| e.level == ConsoleLevel::Error));
    }

    #[test]
    fn paused_buffer_drops_messages_during_user_driving() {
        let mut buf = ConsoleBuffer::new();
        buf.set_paused(true);
        assert!(!buf.ingest_json(r#"{"kind":"console","level":"error","text":"secret token"}"#));
        buf.push_system_entry(ConsoleLevel::Warn, "secret");
        let (entries, failed, _) = buf.query(ConsoleFilter::All, None, false);
        assert!(entries.is_empty());
        assert!(failed.is_empty());

        buf.set_paused(false);
        assert!(buf.ingest_json(
            r#"{"kind":"failedRequest","method":"post","url":"http://localhost:3000/api","status":500,"durationMs":42}"#
        ));
        assert_eq!(buf.unread_failed_request_count(), 1);
        let (_, failed, _) = buf.query(ConsoleFilter::All, None, true);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].method, "POST");
        assert_eq!(failed[0].status, Some(500));
        assert_eq!(buf.unread_failed_request_count(), 0);
    }

    #[test]
    fn rate_limits_floods_and_truncates_oversized_entries() {
        let mut buf = ConsoleBuffer::new();
        let t0 = Instant::now();
        for i in 0..120u32 {
            let raw = format!(r#"{{"kind":"console","level":"log","text":"flood {i}"}}"#);
            let accepted = buf.ingest_json_at(&raw, t0, u64::from(i));
            assert_eq!(accepted, i < MAX_MESSAGES_PER_SECOND);
        }
        assert_eq!(buf.dropped_rate_limited(), 20);

        let big = "x".repeat(MAX_ENTRY_BYTES + 200);
        let raw = format!(r#"{{"kind":"console","level":"warn","text":"{big}"}}"#);
        assert!(buf.ingest_json_at(&raw, t0 + Duration::from_secs(2), 999));
        let (entries, _, _) = buf.query(ConsoleFilter::Warn, None, false);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].text.len() <= MAX_ENTRY_BYTES + 4);
        assert!(entries[0].text.ends_with('…'));
    }
}
