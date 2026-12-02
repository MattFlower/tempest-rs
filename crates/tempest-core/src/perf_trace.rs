//! Background performance diagnostics log (`perf/backend.jsonl`).
//!
//! Ported from tempest2's `src/bun/perf-trace.ts`: when enabled (through
//! `config.json`'s `performanceLogging.enabled` or `TEMPEST_PERF_LOG=1`),
//! records slow background tasks and main-thread stalls as JSONL lines with
//! 10 MiB single-file rotation to `backend.jsonl.1`.
//!
//! All disk I/O runs on a single lazily-started background writer thread fed
//! by a bounded non-blocking queue, so callers on any thread (including the UI
//! thread) never block on the disk and memory stays bounded if writes stall.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::config::{
    DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS, DEFAULT_SLOW_TASK_THRESHOLD_MS, PerformanceLoggingConfig,
};
use crate::time;

/// Maximum log file size before rotating `backend.jsonl` → `backend.jsonl.1`.
pub const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
/// How often the main-thread stall monitor ticks while enabled.
pub const MONITOR_INTERVAL: Duration = Duration::from_millis(1000);
/// Environment variable that forces performance logging on.
pub const PERF_LOG_ENV: &str = "TEMPEST_PERF_LOG";
/// Maximum queued log entries waiting on the background writer thread.
const MAX_QUEUED_RECORDS: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RuntimeConfig {
    enabled: bool,
    slow_task_threshold_ms: u64,
    event_loop_lag_threshold_ms: u64,
}

struct ActiveTask {
    id: u64,
    name: String,
    started_at: Instant,
    details: Option<Map<String, Value>>,
}

enum WriterCommand {
    Line(String),
    Flush(mpsc::SyncSender<Result<(), String>>),
}

struct Inner {
    log_file: PathBuf,
    env_enabled: bool,
    max_log_bytes: u64,
    enabled: AtomicBool,
    config: Mutex<RuntimeConfig>,
    active_tasks: Mutex<BTreeMap<u64, ActiveTask>>,
    next_task_id: AtomicU64,
    dropped_records: AtomicU64,
    writer: Mutex<Option<mpsc::SyncSender<WriterCommand>>>,
}

/// Performance logger shared across background tasks and the UI stall monitor.
/// Clones share the same configuration, active-task map and writer thread.
#[derive(Clone)]
pub struct PerfTrace {
    inner: Arc<Inner>,
}

impl PerfTrace {
    /// Create a tracer writing to `log_file`, honoring `TEMPEST_PERF_LOG=1`.
    pub fn new(log_file: PathBuf) -> Self {
        let env_enabled = std::env::var(PERF_LOG_ENV).is_ok_and(|value| value == "1");
        Self::with_options(log_file, env_enabled, MAX_LOG_BYTES)
    }

    /// Create a tracer with explicit env-override and rotation threshold (for tests).
    pub fn with_options(log_file: PathBuf, env_enabled: bool, max_log_bytes: u64) -> Self {
        let initial = RuntimeConfig {
            enabled: env_enabled,
            slow_task_threshold_ms: DEFAULT_SLOW_TASK_THRESHOLD_MS,
            event_loop_lag_threshold_ms: DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS,
        };
        Self {
            inner: Arc::new(Inner {
                log_file,
                env_enabled,
                max_log_bytes,
                enabled: AtomicBool::new(env_enabled),
                config: Mutex::new(initial),
                active_tasks: Mutex::new(BTreeMap::new()),
                next_task_id: AtomicU64::new(1),
                dropped_records: AtomicU64::new(0),
                writer: Mutex::new(None),
            }),
        }
    }

    pub fn log_path(&self) -> &Path {
        &self.inner.log_file
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Relaxed)
    }

    /// Records dropped because the bounded writer queue was full or unavailable.
    pub fn dropped_records(&self) -> u64 {
        self.inner.dropped_records.load(Ordering::Relaxed)
    }

    /// Apply new settings from `config.json`. Writes a `perfLoggingConfigured`
    /// entry whenever logging is enabled and any setting changed.
    pub fn configure(&self, config: Option<&PerformanceLoggingConfig>) {
        let resolved = PerformanceLoggingConfig::resolve(config);
        let next = RuntimeConfig {
            enabled: resolved.enabled || self.inner.env_enabled,
            slow_task_threshold_ms: resolved.slow_task_threshold_ms,
            event_loop_lag_threshold_ms: resolved.event_loop_lag_threshold_ms,
        };
        let changed = {
            let mut current = self.inner.config.lock().unwrap();
            let changed = *current != next;
            *current = next;
            changed
        };
        self.inner.enabled.store(next.enabled, Ordering::Relaxed);
        if next.enabled {
            if changed {
                let mut payload = Map::new();
                payload.insert("type".into(), json!("perfLoggingConfigured"));
                payload.insert("slowTaskThresholdMs".into(), json!(next.slow_task_threshold_ms));
                payload.insert(
                    "eventLoopLagThresholdMs".into(),
                    json!(next.event_loop_lag_threshold_ms),
                );
                payload.insert(
                    "logFile".into(),
                    json!(self.inner.log_file.to_string_lossy().into_owned()),
                );
                self.enqueue(payload);
            }
        } else {
            self.inner.active_tasks.lock().unwrap().clear();
        }
    }

    /// Record a main-thread stall sample if enabled and `lag_ms` meets the threshold.
    pub fn record_event_loop_lag(&self, lag_ms: u64) {
        if !self.is_enabled() {
            return;
        }
        let threshold = self.inner.config.lock().unwrap().event_loop_lag_threshold_ms;
        if lag_ms < threshold {
            return;
        }
        let now = Instant::now();
        let active_tasks: Vec<Value> = {
            let tasks = self.inner.active_tasks.lock().unwrap();
            tasks
                .values()
                .map(|task| {
                    let mut entry = Map::new();
                    entry.insert("id".into(), json!(task.id));
                    entry.insert("name".into(), json!(task.name));
                    entry.insert(
                        "runningMs".into(),
                        json!(now.saturating_duration_since(task.started_at).as_millis() as u64),
                    );
                    if let Some(details) = &task.details {
                        entry.insert("details".into(), Value::Object(details.clone()));
                    }
                    Value::Object(entry)
                })
                .collect()
        };
        let mut payload = Map::new();
        payload.insert("type".into(), json!("eventLoopLag"));
        payload.insert("lagMs".into(), json!(lag_ms));
        payload.insert("activeTasks".into(), Value::Array(active_tasks));
        self.enqueue(payload);
    }

    /// Measure a synchronous background operation, logging it if it exceeds
    /// `slowTaskThresholdMs`.
    pub fn measure_sync<T>(
        &self,
        name: &str,
        details: Option<&[(&str, Value)]>,
        work: impl FnOnce() -> T,
    ) -> T {
        if !self.is_enabled() {
            return work();
        }
        let (id, started_at, rss_start, safe_details) = self.begin_task(name, details);
        let result = work();
        self.finish_task(id, name, started_at, rss_start, safe_details, None);
        result
    }

    /// Measure a fallible synchronous background operation, logging it if it
    /// fails or exceeds `slowTaskThresholdMs`.
    pub fn measure_result<T, E: std::fmt::Display>(
        &self,
        name: &str,
        details: Option<&[(&str, Value)]>,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if !self.is_enabled() {
            return work();
        }
        let (id, started_at, rss_start, safe_details) = self.begin_task(name, details);
        match work() {
            Ok(value) => {
                self.finish_task(id, name, started_at, rss_start, safe_details, None);
                Ok(value)
            }
            Err(error) => {
                self.finish_task(
                    id,
                    name,
                    started_at,
                    rss_start,
                    safe_details,
                    Some(error.to_string()),
                );
                Err(error)
            }
        }
    }

    /// Wait until every line enqueued so far has been processed by the writer
    /// thread. Returns the most recent write error since the last flush, if any.
    pub fn flush(&self) -> Result<(), String> {
        let sender = self.inner.writer.lock().unwrap().clone();
        let Some(sender) = sender else {
            return Ok(());
        };
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        sender
            .send(WriterCommand::Flush(done_tx))
            .map_err(|_| "perf-trace writer stopped".to_owned())?;
        done_rx.recv().map_err(|_| "perf-trace writer stopped".to_owned())?
    }

    fn begin_task(
        &self,
        name: &str,
        details: Option<&[(&str, Value)]>,
    ) -> (u64, Instant, Option<u64>, Option<Map<String, Value>>) {
        let id = self.inner.next_task_id.fetch_add(1, Ordering::Relaxed);
        let started_at = Instant::now();
        let rss_start = current_rss_bytes();
        let safe_details = details.and_then(sanitize_details);
        self.inner.active_tasks.lock().unwrap().insert(
            id,
            ActiveTask { id, name: name.to_owned(), started_at, details: safe_details.clone() },
        );
        (id, started_at, rss_start, safe_details)
    }

    fn finish_task(
        &self,
        id: u64,
        name: &str,
        started_at: Instant,
        rss_start: Option<u64>,
        details: Option<Map<String, Value>>,
        error: Option<String>,
    ) {
        self.inner.active_tasks.lock().unwrap().remove(&id);
        let duration_ms = started_at.elapsed().as_millis() as u64;
        let threshold = self.inner.config.lock().unwrap().slow_task_threshold_ms;
        if error.is_none() && duration_ms < threshold {
            return;
        }
        let rss_end = current_rss_bytes();
        let mut payload = Map::new();
        payload.insert("type".into(), json!("task"));
        payload.insert("name".into(), json!(name));
        payload.insert("durationMs".into(), json!(duration_ms));
        if let Some(details) = details {
            payload.insert("details".into(), Value::Object(details));
        }
        if let Some(error) = error {
            payload.insert("error".into(), json!(error));
        }
        if let (Some(start), Some(end)) = (rss_start, rss_end) {
            let delta = (end as i128) - (start as i128);
            if let Ok(delta) = i64::try_from(delta) {
                payload.insert("rssDeltaBytes".into(), json!(delta));
            }
        }
        self.enqueue(payload);
    }

    fn enqueue(&self, mut payload: Map<String, Value>) {
        if !self.is_enabled() {
            return;
        }
        let mut record = Map::new();
        record.insert("ts".into(), json!(time::iso8601(time::now_ms())));
        record.insert("pid".into(), json!(std::process::id()));
        record.append(&mut payload);
        let Ok(mut line) = serde_json::to_string(&Value::Object(record)) else {
            return;
        };
        line.push('\n');
        let sender = {
            let mut slot = self.inner.writer.lock().unwrap();
            if slot.is_none() {
                match spawn_writer(self.inner.log_file.clone(), self.inner.max_log_bytes) {
                    Ok(tx) => *slot = Some(tx),
                    Err(error) => {
                        self.inner.dropped_records.fetch_add(1, Ordering::Relaxed);
                        eprintln!("[perf-trace] could not start writer thread: {error}");
                        return;
                    }
                }
            }
            slot.clone()
        };
        let Some(sender) = sender else {
            return;
        };
        if let Err(error) = sender.try_send(WriterCommand::Line(line)) {
            self.inner.dropped_records.fetch_add(1, Ordering::Relaxed);
            if matches!(error, mpsc::TrySendError::Disconnected(_)) {
                *self.inner.writer.lock().unwrap() = None;
            }
        }
    }
}

fn spawn_writer(
    log_file: PathBuf,
    max_log_bytes: u64,
) -> std::io::Result<mpsc::SyncSender<WriterCommand>> {
    let (sender, receiver) = mpsc::sync_channel::<WriterCommand>(MAX_QUEUED_RECORDS);
    std::thread::Builder::new().name("perf-trace".into()).spawn(move || {
        let mut last_error: Option<String> = None;
        for command in receiver {
            match command {
                WriterCommand::Line(line) => {
                    if let Err(error) = append_with_rotation(&log_file, &line, max_log_bytes) {
                        eprintln!("[perf-trace] write failed: {error}");
                        last_error = Some(error.to_string());
                    }
                }
                WriterCommand::Flush(done) => {
                    let result = match last_error.take() {
                        Some(error) => Err(error),
                        None => Ok(()),
                    };
                    let _ = done.send(result);
                }
            }
        }
    })?;
    Ok(sender)
}

fn append_with_rotation(log_file: &Path, line: &str, max_log_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = log_file.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(log_file)
        && meta.len().saturating_add(line.len() as u64) >= max_log_bytes
    {
        let mut rotated = log_file.as_os_str().to_owned();
        rotated.push(".1");
        let _ = fs::rename(log_file, rotated);
    }
    let mut file = OpenOptions::new().create(true).append(true).open(log_file)?;
    file.write_all(line.as_bytes())
}

#[cfg(target_os = "macos")]
fn current_rss_bytes() -> Option<u64> {
    const MACH_TASK_BASIC_INFO: u32 = 20;
    #[repr(C)]
    #[derive(Default)]
    struct TimeValue {
        seconds: i32,
        microseconds: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct MachTaskBasicInfo {
        virtual_size: u64,
        resident_size: u64,
        resident_size_max: u64,
        user_time: TimeValue,
        system_time: TimeValue,
        policy: i32,
        suspend_count: i32,
    }
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_info(
            target_task: u32,
            flavor: u32,
            task_info_out: *mut MachTaskBasicInfo,
            task_info_out_cnt: *mut u32,
        ) -> i32;
    }
    let mut info = MachTaskBasicInfo::default();
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<u32>()) as u32;
    // SAFETY: `info` is a C-layout buffer of `count` 32-bit words matching `mach_task_basic_info`.
    let kr = unsafe { task_info(mach_task_self_, MACH_TASK_BASIC_INFO, &mut info, &mut count) };
    (kr == 0).then_some(info.resident_size)
}

#[cfg(not(target_os = "macos"))]
fn current_rss_bytes() -> Option<u64> {
    None
}

/// Keep only scalar details and replace `*Path` keys with the file/folder basename,
/// matching tempest2's `sanitizeDetails`.
fn sanitize_details(details: &[(&str, Value)]) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    for (key, value) in details {
        if let Value::String(path) = value
            && key.to_ascii_lowercase().ends_with("path")
        {
            let renamed =
                key.strip_suffix("Path").map_or_else(|| (*key).to_owned(), |p| format!("{p}Name"));
            let name =
                Path::new(path).file_name().map_or(path.as_str(), |n| n.to_str().unwrap_or(path));
            out.insert(renamed, Value::String(name.to_owned()));
        } else if matches!(
            value,
            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
        ) {
            out.insert((*key).to_owned(), value.clone());
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid JSONL line"))
            .collect()
    }

    #[test]
    fn configure_slow_tasks_errors_and_lag_write_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("perf/backend.jsonl");
        let trace = PerfTrace::with_options(log_file.clone(), false, MAX_LOG_BYTES);

        // Disabled by default: nothing is written.
        trace.measure_sync("ignored", None, || ());
        trace.record_event_loop_lag(5000);
        trace.flush().unwrap();
        assert!(!log_file.exists());

        // Enabling logs perfLoggingConfigured.
        trace.configure(Some(&PerformanceLoggingConfig {
            enabled: Some(true),
            slow_task_threshold_ms: Some(0),
            event_loop_lag_threshold_ms: Some(150),
        }));

        // Slow task logs with sanitized *Path details; nested objects are omitted.
        let value = trace.measure_sync(
            "sidebar.refresh",
            Some(&[
                ("workspacePath", json!("/Users/dev/secret/my-repo")),
                ("count", json!(3)),
                ("nested", json!({ "ignored": true })),
            ]),
            || 42,
        );
        assert_eq!(value, 42);

        // Errors are logged even when threshold is high.
        trace.configure(Some(&PerformanceLoggingConfig {
            enabled: Some(true),
            slow_task_threshold_ms: Some(60_000),
            event_loop_lag_threshold_ms: Some(150),
        }));
        let err: Result<(), &str> = trace.measure_result("config.save", None, || Err("disk full"));
        assert!(err.is_err());

        // Event-loop lag below threshold is ignored; at/above threshold is logged.
        trace.record_event_loop_lag(149);
        trace.record_event_loop_lag(250);
        trace.flush().unwrap();
        assert_eq!(trace.dropped_records(), 0);

        let lines = read_lines(&log_file);
        assert_eq!(lines.len(), 5, "{lines:#?}");
        assert_eq!(lines[0]["type"], "perfLoggingConfigured");
        assert_eq!(lines[0]["slowTaskThresholdMs"], 0);
        assert_eq!(lines[0]["eventLoopLagThresholdMs"], 150);

        assert_eq!(lines[1]["type"], "task");
        assert_eq!(lines[1]["name"], "sidebar.refresh");
        assert_eq!(lines[1]["details"], json!({ "workspaceName": "my-repo", "count": 3 }));
        #[cfg(target_os = "macos")]
        assert!(lines[1]["rssDeltaBytes"].is_i64(), "{:?}", lines[1]);

        assert_eq!(lines[2]["type"], "perfLoggingConfigured");
        assert_eq!(lines[2]["slowTaskThresholdMs"], 60_000);

        assert_eq!(lines[3]["type"], "task");
        assert_eq!(lines[3]["name"], "config.save");
        assert_eq!(lines[3]["error"], "disk full");

        assert_eq!(lines[4]["type"], "eventLoopLag");
        assert_eq!(lines[4]["lagMs"], 250);
        assert_eq!(lines[4]["activeTasks"], json!([]));
    }

    #[test]
    fn rotates_when_exceeding_max_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("perf/backend.jsonl");
        let rotated = dir.path().join("perf/backend.jsonl.1");
        let trace = PerfTrace::with_options(log_file.clone(), true, 120);

        trace.measure_sync("first.task", None, || ());
        trace.configure(Some(&PerformanceLoggingConfig {
            enabled: Some(true),
            slow_task_threshold_ms: Some(0),
            event_loop_lag_threshold_ms: Some(200),
        }));
        trace.measure_sync("second.task", None, || ());
        trace.flush().unwrap();

        assert!(log_file.exists());
        assert!(rotated.exists(), "log should rotate to backend.jsonl.1");
    }

    #[test]
    fn flush_reports_write_failures() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the parent directory would be makes create_dir_all fail.
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "x").unwrap();
        let trace = PerfTrace::with_options(blocker.join("backend.jsonl"), false, MAX_LOG_BYTES);
        trace.configure(Some(&PerformanceLoggingConfig {
            enabled: Some(true),
            slow_task_threshold_ms: Some(0),
            event_loop_lag_threshold_ms: Some(200),
        }));
        assert!(trace.flush().is_err());
    }
}
