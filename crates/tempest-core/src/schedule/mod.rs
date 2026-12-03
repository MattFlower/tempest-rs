//! Scheduled Work: run coding agents on a calendar schedule via macOS launchd
//! (with Tempest closed).
//!
//! Data lives in Tempest 3's own files under the data directory (`schedules.json`
//! and `schedules/history.jsonl`), read tolerant of unknown fields and never
//! touching tempest2's `scheduled-work.json`.

pub mod calendar;
pub mod history;
pub mod locks;
pub mod platform;

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use crate::agents::PermissionMode;
use crate::config::{Paths, write_atomic};
use crate::hosts;
pub use calendar::{
    CATCH_UP_THRESHOLD_MS, CalendarInterval, CatchUpDecision, LocalClock, LocalDateTime,
    MAX_CALENDAR_INTERVALS, ScheduleCadence, SystemLocalClock, decide_catch_up,
    parse_calendar_interval, parse_hhmm, parse_weekday, parse_weekly_spec, weekday_name,
    weekday_short,
};
pub use history::{HistoryStore, MAX_HISTORY_RECORDS, RunOutcome, RunRecord, RunTrigger};
pub use locks::{ConcurrencyGateLock, ScheduleLock, SlotReservation};
pub use platform::{
    LaunchctlOps, LaunchdScheduler, NoopScheduler, ScheduledJobSpec, ScheduledJobStatus,
    SchedulerBackend, build_job_spec, channel_schedule_prefix, default_scheduler,
    hc_session_override_from_env, plist_environment,
};

/// Default cap on simultaneously active scheduled agent runs.
pub const DEFAULT_MAX_CONCURRENT_RUNS: usize = 2;

/// File schema version written to `schedules.json`.
pub const SCHEDULE_FILE_VERSION: u32 = 1;

/// Coding agents supported by Scheduled Work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduledAgent {
    Claude,
    Codex,
    Pi,
    Antigravity,
}

impl ScheduledAgent {
    pub const ALL: [ScheduledAgent; 4] = [
        ScheduledAgent::Claude,
        ScheduledAgent::Codex,
        ScheduledAgent::Pi,
        ScheduledAgent::Antigravity,
    ];

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(ScheduledAgent::Claude),
            "codex" => Some(ScheduledAgent::Codex),
            "pi" => Some(ScheduledAgent::Pi),
            "antigravity" | "agy" => Some(ScheduledAgent::Antigravity),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ScheduledAgent::Claude => "claude",
            ScheduledAgent::Codex => "codex",
            ScheduledAgent::Pi => "pi",
            ScheduledAgent::Antigravity => "antigravity",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ScheduledAgent::Claude => "Claude",
            ScheduledAgent::Codex => "Codex",
            ScheduledAgent::Pi => "Pi",
            ScheduledAgent::Antigravity => "Antigravity",
        }
    }

    /// Whether `mode` is supported by this agent CLI.
    pub fn supports_permission_mode(self, mode: PermissionMode) -> bool {
        match (self, mode) {
            (_, PermissionMode::Default) => true,
            (ScheduledAgent::Claude, PermissionMode::Plan) => true,
            (_, PermissionMode::Plan) => false,
            (ScheduledAgent::Claude | ScheduledAgent::Codex, PermissionMode::AutoEdit) => true,
            (_, PermissionMode::AutoEdit) => false,
            (
                ScheduledAgent::Claude | ScheduledAgent::Codex | ScheduledAgent::Antigravity,
                PermissionMode::Bypass,
            ) => true,
            (ScheduledAgent::Pi, PermissionMode::Bypass) => false,
        }
    }
}

impl std::fmt::Display for ScheduledAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a scheduled run executes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ScheduleTarget {
    /// Run in an existing local worktree.
    ExistingWorktree {
        #[serde(rename = "worktreePath")]
        worktree_path: String,
    },
    /// Create a fresh local worktree for each run (including its prepare script).
    NewWorktree {
        /// Pattern for the worktree name; supports `{date}`, `{time}`,
        /// `{datetime}`, `{timestamp}`, and `{name}`.
        #[serde(rename = "namePattern")]
        name_pattern: String,
        #[serde(default, rename = "baseBranch", skip_serializing_if = "Option::is_none")]
        base_branch: Option<String>,
    },
}

/// One persisted scheduled task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub id: String,
    pub name: String,
    pub repo_path: String,
    pub target: ScheduleTarget,
    pub agent: ScheduledAgent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    pub prompt: String,
    pub cadence: ScheduleCadence,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
    /// When this schedule was most recently enabled (ISO 8601 UTC), used so
    /// wake catch-up never fires for slots that occurred before enabling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_at: Option<String>,
    /// Unknown fields from future versions are preserved across load/save.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Schedule {
    /// Next scheduled fire time in UTC epoch milliseconds, or `None` if paused.
    pub fn next_run_ms(&self, after_ms: u64) -> Option<u64> {
        if !self.enabled {
            return None;
        }
        self.cadence.next_run_ms(after_ms)
    }

    pub fn enabled_at_ms(&self) -> Option<u64> {
        self.enabled_at
            .as_deref()
            .or(Some(self.created_at.as_str()))
            .and_then(crate::time::parse_iso8601)
            .and_then(|ms| u64::try_from(ms).ok())
    }
}

/// Generate a safe, launchd-compatible schedule ID (lowercase hex UUID).
pub fn new_schedule_id() -> String {
    format!("s-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// Validate a schedule ID so it is safe in filenames, lockfiles and launchd labels.
pub fn validate_schedule_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 64 {
        return Err("Schedule id must be 1..=64 characters.".into());
    }
    if id.starts_with('-')
        || !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!(
            "Schedule id '{id}' may only contain lowercase letters, digits, and '-' (not leading)."
        ));
    }
    Ok(())
}

/// Validate every field of a schedule before saving or registering with launchd.
pub fn validate_schedule(schedule: &Schedule) -> Result<(), String> {
    validate_schedule_id(&schedule.id)?;
    if schedule.name.trim().is_empty() {
        return Err("Schedule name cannot be empty.".into());
    }
    if schedule.prompt.trim().is_empty() {
        return Err("Schedule prompt cannot be empty.".into());
    }
    if schedule.repo_path.trim().is_empty() {
        return Err("Repository path is required.".into());
    }
    if hosts::is_host_path(&schedule.repo_path) {
        return Err(
            "Scheduled Work does not support SSH hosts; choose a local repository instead.".into(),
        );
    }
    match &schedule.target {
        ScheduleTarget::ExistingWorktree { worktree_path } => {
            if worktree_path.trim().is_empty() {
                return Err("Worktree path cannot be empty.".into());
            }
            if hosts::is_host_path(worktree_path) {
                return Err(
                    "Scheduled Work does not support SSH host worktrees; choose a local worktree instead.".into(),
                );
            }
        }
        ScheduleTarget::NewWorktree { name_pattern, base_branch } => {
            let trimmed = name_pattern.trim();
            if trimmed.is_empty() {
                return Err("New worktree name pattern cannot be empty.".into());
            }
            if trimmed.contains(['/', '\\', '\0']) || trimmed.contains("..") {
                return Err(format!(
                    "Invalid worktree name pattern '{trimmed}': must not contain path separators or '..'."
                ));
            }
            if let Some(branch) = base_branch.as_deref()
                && branch.trim().starts_with('-')
            {
                return Err(format!("Invalid base branch '{branch}': must not start with '-'."));
            }
        }
    }
    if !schedule.agent.supports_permission_mode(schedule.permission_mode) {
        return Err(format!(
            "Permission mode '{}' is not supported for {}.",
            schedule.permission_mode.as_str(),
            schedule.agent.label()
        ));
    }
    schedule.cadence.validate()?;
    Ok(())
}

/// Top-level `schedules.json` document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_max_concurrent_runs")]
    pub max_concurrent_runs: usize,
    #[serde(default)]
    pub schedules: Vec<Schedule>,
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

fn default_version() -> u32 {
    SCHEDULE_FILE_VERSION
}

fn default_max_concurrent_runs() -> usize {
    DEFAULT_MAX_CONCURRENT_RUNS
}

impl Default for ScheduleFile {
    fn default() -> Self {
        Self {
            version: SCHEDULE_FILE_VERSION,
            max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            schedules: Vec::new(),
            unknown: Map::new(),
        }
    }
}

impl ScheduleFile {
    /// Effective concurrency cap (always at least 1).
    pub fn effective_max_concurrent_runs(&self) -> usize {
        self.max_concurrent_runs.max(1)
    }

    /// Find a schedule by exact ID, or by case-insensitive exact name when unambiguous.
    pub fn find(&self, id_or_name: &str) -> Result<&Schedule, String> {
        let query = id_or_name.trim();
        if query.is_empty() {
            return Err("Schedule id or name is required.".into());
        }
        if let Some(exact) = self.schedules.iter().find(|s| s.id == query) {
            return Ok(exact);
        }
        let matches: Vec<&Schedule> =
            self.schedules.iter().filter(|s| s.name.eq_ignore_ascii_case(query)).collect();
        match matches.as_slice() {
            [only] => Ok(only),
            [] => Err(format!("Schedule not found: '{query}'")),
            _ => Err(format!(
                "Multiple schedules are named '{query}'; specify the schedule id instead."
            )),
        }
    }

    /// Mutable lookup by exact ID or unambiguous name.
    pub fn find_mut(&mut self, id_or_name: &str) -> Result<&mut Schedule, String> {
        let id = self.find(id_or_name)?.id.clone();
        self.schedules
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("Schedule not found: '{id_or_name}'"))
    }
}

/// Persistent store for `schedules.json`, locked across processes on mutations.
#[derive(Clone, Debug)]
pub struct ScheduleStore {
    paths: Paths,
}

/// One element of `schedules.json`'s `"schedules"` array during mutation:
/// either a schedule this build understands or an opaque JSON entry from a
/// newer version preserved verbatim on write.
enum RawScheduleEntry {
    Known(Box<Schedule>),
    Opaque(Value),
}

impl ScheduleStore {
    pub fn of(paths: &Paths) -> Self {
        Self { paths: paths.clone() }
    }

    pub fn path(&self) -> PathBuf {
        self.paths.schedules_file()
    }

    /// Read `schedules.json` leniently for display: missing file yields an empty
    /// default, unknown keys are preserved, and individual unreadable schedule
    /// entries are skipped rather than discarding the rest of the file.
    pub fn load(&self) -> ScheduleFile {
        let Ok(bytes) = std::fs::read(self.path()) else {
            return ScheduleFile::default();
        };
        let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(&bytes) else {
            return ScheduleFile::default();
        };
        let version = obj
            .remove("version")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(SCHEDULE_FILE_VERSION);
        let max_concurrent_runs = obj
            .remove("maxConcurrentRuns")
            .and_then(|v| v.as_u64())
            .and_then(|v| usize::try_from(v).ok())
            .filter(|n| *n >= 1)
            .unwrap_or(DEFAULT_MAX_CONCURRENT_RUNS);
        let schedules = match obj.remove("schedules") {
            Some(Value::Array(items)) => items
                .into_iter()
                .filter_map(|item| serde_json::from_value::<Schedule>(item).ok())
                .collect(),
            _ => Vec::new(),
        };
        ScheduleFile { version, max_concurrent_runs, schedules, unknown: obj }
    }

    /// Strict loader for the write path: distinguishes a missing file (empty
    /// default) from an unreadable or malformed document (returns `Err` so a
    /// write never overwrites a recoverable file), and preserves unreadable
    /// schedule entries from newer versions as opaque JSON so mutating another
    /// schedule never deletes them.
    fn load_for_mutation(&self) -> Result<(ScheduleFile, Vec<RawScheduleEntry>), String> {
        let path = self.path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((ScheduleFile::default(), Vec::new()));
            }
            Err(err) => {
                return Err(format!("Could not read {}: {err}", path.display()));
            }
        };
        let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
            format!("{} contains malformed JSON ({err}); refusing to overwrite it.", path.display())
        })?;
        let Value::Object(mut obj) = value else {
            return Err(format!(
                "{} must contain a JSON object; refusing to overwrite it.",
                path.display()
            ));
        };
        let version = obj
            .remove("version")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(SCHEDULE_FILE_VERSION);
        let max_concurrent_runs = obj
            .remove("maxConcurrentRuns")
            .and_then(|v| v.as_u64())
            .and_then(|v| usize::try_from(v).ok())
            .filter(|n| *n >= 1)
            .unwrap_or(DEFAULT_MAX_CONCURRENT_RUNS);
        let raw_items = match obj.remove("schedules") {
            None => Vec::new(),
            Some(Value::Array(items)) => items,
            Some(_) => {
                return Err(format!(
                    "{} has a non-array 'schedules' field; refusing to overwrite it.",
                    path.display()
                ));
            }
        };
        let mut entries = Vec::with_capacity(raw_items.len());
        let mut known = Vec::new();
        for item in raw_items {
            match serde_json::from_value::<Schedule>(item.clone()) {
                Ok(schedule) => {
                    known.push(schedule.clone());
                    entries.push(RawScheduleEntry::Known(Box::new(schedule)));
                }
                Err(_) => entries.push(RawScheduleEntry::Opaque(item)),
            }
        }
        Ok((ScheduleFile { version, max_concurrent_runs, schedules: known, unknown: obj }, entries))
    }

    /// Write `schedules.json` atomically.
    pub fn save(&self, file: &ScheduleFile) -> std::io::Result<()> {
        let mut text = serde_json::to_string_pretty(file).map_err(std::io::Error::other)?;
        text.push('\n');
        write_atomic(&self.path(), text.as_bytes())
    }

    fn save_preserving_opaque(
        &self,
        file: &ScheduleFile,
        original_entries: Vec<RawScheduleEntry>,
    ) -> std::io::Result<()> {
        let mut remaining: std::collections::HashMap<String, Schedule> =
            file.schedules.iter().cloned().map(|s| (s.id.clone(), s)).collect();
        let mut serialized_items =
            Vec::with_capacity(file.schedules.len() + original_entries.len());

        for entry in original_entries {
            match entry {
                RawScheduleEntry::Known(old) => {
                    if let Some(updated) = remaining.remove(&old.id) {
                        serialized_items
                            .push(serde_json::to_value(updated).map_err(std::io::Error::other)?);
                    }
                }
                RawScheduleEntry::Opaque(raw) => serialized_items.push(raw),
            }
        }
        for s in &file.schedules {
            if let Some(added) = remaining.remove(&s.id) {
                serialized_items.push(serde_json::to_value(added).map_err(std::io::Error::other)?);
            }
        }

        let mut doc = Map::new();
        doc.insert("version".into(), Value::from(file.version));
        doc.insert("maxConcurrentRuns".into(), Value::from(file.max_concurrent_runs));
        doc.insert("schedules".into(), Value::Array(serialized_items));
        for (k, v) in &file.unknown {
            doc.insert(k.clone(), v.clone());
        }
        let mut text =
            serde_json::to_string_pretty(&Value::Object(doc)).map_err(std::io::Error::other)?;
        text.push('\n');
        write_atomic(&self.path(), text.as_bytes())
    }

    /// Lock `schedules/locks/store.lock`, load strictly (preserving opaque
    /// entries from newer versions and refusing malformed JSON), apply `f`,
    /// and save atomically if `f` succeeds.
    ///
    /// `on_save_error` is invoked if writing `schedules.json` fails AFTER `f`
    /// succeeded, allowing callers to roll back external side effects (such as
    /// launchd changes) before releasing the store lock.
    pub fn transact<T, E>(
        &self,
        f: impl FnOnce(&mut ScheduleFile) -> Result<T, E>,
        map_store_err: impl Fn(String) -> E,
        on_save_error: impl FnOnce(&T),
    ) -> Result<T, E> {
        let lock_path = self.paths.schedule_locks_dir().join("store.lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| map_store_err(format!("Could not create lock dir: {e}")))?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let lock_file = opts
            .open(&lock_path)
            .map_err(|e| map_store_err(format!("Could not open store lock: {e}")))?;
        lock_file
            .lock()
            .map_err(|e| map_store_err(format!("Could not lock schedule store: {e}")))?;

        let (mut file, entries) = self.load_for_mutation().map_err(&map_store_err)?;
        let result = f(&mut file)?;
        if let Err(err) = self.save_preserving_opaque(&file, entries) {
            on_save_error(&result);
            drop(lock_file);
            return Err(map_store_err(format!("Could not save schedules.json: {err}")));
        }
        drop(lock_file);
        Ok(result)
    }

    /// Convenience wrapper around [`Self::transact`] for string errors.
    pub fn mutate<T>(
        &self,
        f: impl FnOnce(&mut ScheduleFile) -> Result<T, String>,
    ) -> Result<T, String> {
        self.transact(f, |msg| msg, |_| {})
    }
}

/// Expand a `NewWorktree` name pattern into a clean, collision-free worktree name.
///
/// Supported tokens:
/// - `{date}` -> `YYYY-MM-DD`
/// - `{time}` -> `HHMM`
/// - `{datetime}` -> `YYYYMMDD-HHMM`
/// - `{timestamp}` -> Unix epoch seconds
/// - `{name}` -> slugified schedule name
///
/// If the pattern contains no time token, `-{datetime}` is appended so repeated
/// runs get distinct names. If the resulting name is already in `existing_names`,
/// `-2`, `-3`, ... is appended until unused.
pub fn expand_worktree_pattern(
    pattern: &str,
    schedule_name: &str,
    now_local: LocalDateTime,
    now_epoch_secs: u64,
    existing_names: &HashSet<String>,
) -> String {
    let date = format!("{:04}-{:02}-{:02}", now_local.year, now_local.month, now_local.day);
    let time = format!("{:02}{:02}", now_local.hour, now_local.minute);
    let datetime = format!(
        "{:04}{:02}{:02}-{:02}{:02}",
        now_local.year, now_local.month, now_local.day, now_local.hour, now_local.minute
    );
    let timestamp = now_epoch_secs.to_string();
    let slug = slugify(schedule_name);

    let has_time_token = pattern.contains("{date}")
        || pattern.contains("{time}")
        || pattern.contains("{datetime}")
        || pattern.contains("{timestamp}");

    let mut expanded = pattern
        .trim()
        .replace("{date}", &date)
        .replace("{time}", &time)
        .replace("{datetime}", &datetime)
        .replace("{timestamp}", &timestamp)
        .replace("{name}", &slug);

    if !has_time_token {
        expanded.push('-');
        expanded.push_str(&datetime);
    }

    let base = sanitize_worktree_name(&expanded);
    let base = if base.is_empty() { format!("scheduled-{datetime}") } else { base };

    if !existing_names.contains(&base) {
        return base;
    }
    for n in 2..=10_000 {
        let candidate = format!("{base}-{n}");
        if !existing_names.contains(&candidate) {
            return candidate;
        }
    }
    format!("{base}-{now_epoch_secs}")
}

fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() { "task".into() } else { out }
}

fn sanitize_worktree_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['-', '.']);
    trimmed.replace("..", "-")
}

/// Resolve the `tempest` CLI binary to embed in a LaunchAgent plist.
/// Prefers a `tempest` sibling next to the current executable (works for both
/// `tempest` itself and `Tempest.app/Contents/MacOS/tempest-app`), falling back
/// to `PATH`.
pub fn resolve_tempest_binary() -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().and_then(|n| n.to_str()) == Some("tempest") && exe.is_file() {
            return Ok(exe);
        }
        if let Some(sibling) = exe.parent().map(|dir| dir.join("tempest"))
            && sibling.is_file()
        {
            return Ok(sibling);
        }
    }
    crate::config::PathResolver::default()
        .resolve("tempest", None)
        .map_err(|_| {
            "Could not find the `tempest` CLI binary (install Tempest or build the workspace with `cargo build`).".into()
        })
}

/// Determine whether a scheduled agent terminal should count as actively running
/// for overlap protection and the concurrency cap.
///
/// A live terminal whose hooks reported `idle` or `done` has finished its turn
/// and is sitting open for review, so it no longer blocks new runs. A live
/// terminal that is `working`, `blocked` (waiting for approval), or has not yet
/// reported a status (`None`, e.g. starting up or hookless Pi) counts as active.
pub fn terminal_counts_as_active(is_live: bool, reported_state: Option<&str>) -> bool {
    if !is_live {
        return false;
    }
    !matches!(reported_state, Some("idle" | "done" | "error"))
}

/// Check whether `active_count` has reached `max_concurrent_runs`.
pub fn concurrency_cap_reached(active_count: usize, max_concurrent_runs: usize) -> bool {
    active_count >= max_concurrent_runs.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_schedule() -> Schedule {
        Schedule {
            id: "s-123456789abc".into(),
            name: "Morning Audit".into(),
            repo_path: "/tmp/my-repo".into(),
            target: ScheduleTarget::ExistingWorktree { worktree_path: "/tmp/my-repo".into() },
            agent: ScheduledAgent::Claude,
            model: Some("claude-sonnet-4-6".into()),
            effort: Some("medium".into()),
            permission_mode: PermissionMode::Default,
            prompt: "Check for regressions".into(),
            cadence: ScheduleCadence::Weekdays { hour: 9, minute: 0 },
            enabled: true,
            created_at: "2026-12-03T10:00:00.000Z".into(),
            updated_at: "2026-12-03T10:00:00.000Z".into(),
            enabled_at: Some("2026-12-03T10:00:00.000Z".into()),
            unknown: Map::new(),
        }
    }

    #[test]
    fn store_round_trips_and_preserves_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = ScheduleStore::of(&paths);

        // Write JSON containing unknown top-level and per-schedule fields plus one broken entry.
        let raw = serde_json::json!({
            "version": 1,
            "maxConcurrentRuns": 3,
            "futureTopLevel": "keep-me",
            "schedules": [
                {
                    "id": "s-aaa111",
                    "name": "Morning Audit",
                    "repoPath": "/tmp/repo",
                    "target": { "type": "existingWorktree", "worktreePath": "/tmp/repo" },
                    "agent": "claude",
                    "permissionMode": "default",
                    "prompt": "Check CI",
                    "cadence": { "type": "daily", "hour": 8, "minute": 30 },
                    "enabled": true,
                    "createdAt": "2026-12-03T00:00:00.000Z",
                    "updatedAt": "2026-12-03T00:00:00.000Z",
                    "futureScheduleField": { "nested": true }
                },
                {
                    "corrupt": true
                }
            ]
        });
        std::fs::write(store.path(), serde_json::to_string_pretty(&raw).unwrap()).unwrap();

        let loaded = store.load();
        assert_eq!(loaded.max_concurrent_runs, 3);
        assert_eq!(loaded.unknown.get("futureTopLevel"), Some(&Value::from("keep-me")));
        assert_eq!(loaded.schedules.len(), 1);
        assert_eq!(
            loaded.schedules[0].unknown.get("futureScheduleField"),
            Some(&serde_json::json!({ "nested": true }))
        );

        // Save back via mutate and confirm unknown fields survived.
        store
            .mutate(|file| {
                file.schedules[0].enabled = false;
                Ok(())
            })
            .unwrap();
        let reloaded = store.load();
        assert!(!reloaded.schedules[0].enabled);
        assert_eq!(reloaded.unknown.get("futureTopLevel"), Some(&Value::from("keep-me")));
        assert_eq!(
            reloaded.schedules[0].unknown.get("futureScheduleField"),
            Some(&serde_json::json!({ "nested": true }))
        );
        // The opaque/newer-version schedule entry was preserved verbatim on disk!
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(on_disk["schedules"].as_array().unwrap().len(), 2);
        assert_eq!(on_disk["schedules"][1], serde_json::json!({ "corrupt": true }));

        // Malformed JSON refuses mutation and never overwrites the file.
        std::fs::write(store.path(), "{not valid json").unwrap();
        let err = store.mutate(|_| Ok(())).unwrap_err();
        assert!(err.contains("malformed"), "{err}");
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{not valid json");
    }

    #[test]
    fn validation_refuses_ssh_hosts_and_invalid_permission_modes() {
        let mut s = sample_schedule();
        assert!(validate_schedule(&s).is_ok());

        // SSH host repo rejected.
        s.repo_path = "ssh://devbox/home/user/repo".into();
        let err = validate_schedule(&s).unwrap_err();
        assert!(err.contains("SSH"), "{err}");

        // SSH host worktree rejected.
        s.repo_path = "/tmp/my-repo".into();
        s.target = ScheduleTarget::ExistingWorktree {
            worktree_path: "ssh://devbox/home/user/repo".into(),
        };
        let err = validate_schedule(&s).unwrap_err();
        assert!(err.contains("SSH"), "{err}");

        // Plan mode rejected on Codex.
        s.target = ScheduleTarget::ExistingWorktree { worktree_path: "/tmp/my-repo".into() };
        s.agent = ScheduledAgent::Codex;
        s.permission_mode = PermissionMode::Plan;
        assert!(validate_schedule(&s).is_err());

        // AutoEdit accepted on Codex, rejected on Antigravity.
        s.permission_mode = PermissionMode::AutoEdit;
        assert!(validate_schedule(&s).is_ok());
        s.agent = ScheduledAgent::Antigravity;
        assert!(validate_schedule(&s).is_err());

        // Bypass accepted on Antigravity, rejected on Pi.
        s.permission_mode = PermissionMode::Bypass;
        assert!(validate_schedule(&s).is_ok());
        s.agent = ScheduledAgent::Pi;
        assert!(validate_schedule(&s).is_err());

        // Path traversal in NewWorktree pattern rejected.
        s.permission_mode = PermissionMode::Default;
        s.target =
            ScheduleTarget::NewWorktree { name_pattern: "../escape".into(), base_branch: None };
        assert!(validate_schedule(&s).is_err());
    }

    #[test]
    fn worktree_pattern_expands_tokens_and_avoids_collisions() {
        let dt = LocalDateTime::new(2026, 12, 3, 9, 5);
        let mut existing = HashSet::new();
        assert_eq!(
            expand_worktree_pattern(
                "audit-{date}-{time}",
                "Morning Audit",
                dt,
                1_796_300_000,
                &existing
            ),
            "audit-2026-12-03-0905"
        );
        // No time token -> datetime appended automatically.
        assert_eq!(
            expand_worktree_pattern("{name}", "Morning Audit!", dt, 1_796_300_000, &existing),
            "morning-audit-20261203-0905"
        );
        // Collision -> -2 suffix.
        existing.insert("audit-2026-12-03".into());
        assert_eq!(
            expand_worktree_pattern("audit-{date}", "Morning Audit", dt, 1_796_300_000, &existing),
            "audit-2026-12-03-2"
        );
    }

    #[test]
    fn concurrency_cap_and_active_terminal_checks() {
        assert!(terminal_counts_as_active(true, Some("working")));
        assert!(terminal_counts_as_active(true, Some("blocked")));
        assert!(terminal_counts_as_active(true, None));
        assert!(!terminal_counts_as_active(true, Some("idle")));
        assert!(!terminal_counts_as_active(true, Some("done")));
        assert!(!terminal_counts_as_active(false, Some("working")));

        assert!(!concurrency_cap_reached(0, 2));
        assert!(!concurrency_cap_reached(1, 2));
        assert!(concurrency_cap_reached(2, 2));
        assert!(concurrency_cap_reached(3, 2));
    }
}
