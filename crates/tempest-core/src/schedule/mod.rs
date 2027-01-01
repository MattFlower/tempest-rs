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
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use crate::agents::PermissionMode;
use crate::config::Paths;
use crate::hosts;
pub use calendar::{
    CATCH_UP_THRESHOLD_MS, CalendarInterval, CatchUpDecision, LocalClock, LocalDateTime,
    MAX_CALENDAR_INTERVALS, ScheduleCadence, SystemLocalClock, decide_catch_up,
    parse_calendar_interval, parse_hhmm, parse_weekday, parse_weekly_spec, weekday_name,
    weekday_short,
};
pub use history::{
    HistoryStore, MAX_HISTORY_RECORDS, PendingSlotClaim, RunOutcome, RunRecord, RunTrigger,
    ScheduleRunState,
};
pub use locks::{
    ActiveRunLedger, ConcurrencyGateLock, ScheduleLock, SlotReservation, count_unique_active_runs,
};
pub use platform::{
    LaunchctlOps, LaunchdScheduler, NoopScheduler, ScheduledJobSpec, ScheduledJobStatus,
    SchedulerBackend, SystemctlOps, SystemdScheduler, build_job_spec, channel_schedule_prefix,
    default_scheduler, hc_session_override_from_env, plist_environment,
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
    Vibe,
}

impl ScheduledAgent {
    pub const ALL: [ScheduledAgent; 5] = [
        ScheduledAgent::Claude,
        ScheduledAgent::Codex,
        ScheduledAgent::Pi,
        ScheduledAgent::Antigravity,
        ScheduledAgent::Vibe,
    ];

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(ScheduledAgent::Claude),
            "codex" => Some(ScheduledAgent::Codex),
            "pi" => Some(ScheduledAgent::Pi),
            "antigravity" | "agy" => Some(ScheduledAgent::Antigravity),
            "vibe" | "mistral-vibe" | "mistral_vibe" | "mistralvibe" | "mistral" => {
                Some(ScheduledAgent::Vibe)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ScheduledAgent::Claude => "claude",
            ScheduledAgent::Codex => "codex",
            ScheduledAgent::Pi => "pi",
            ScheduledAgent::Antigravity => "antigravity",
            ScheduledAgent::Vibe => "vibe",
        }
    }
}

impl From<ScheduledAgent> for crate::types::AgentKind {
    fn from(agent: ScheduledAgent) -> Self {
        match agent {
            ScheduledAgent::Claude => crate::types::AgentKind::Claude,
            ScheduledAgent::Codex => crate::types::AgentKind::Codex,
            ScheduledAgent::Pi => crate::types::AgentKind::Pi,
            ScheduledAgent::Antigravity => crate::types::AgentKind::Antigravity,
            ScheduledAgent::Vibe => crate::types::AgentKind::Vibe,
        }
    }
}

impl From<crate::types::AgentKind> for ScheduledAgent {
    fn from(kind: crate::types::AgentKind) -> Self {
        match kind {
            crate::types::AgentKind::Claude => ScheduledAgent::Claude,
            crate::types::AgentKind::Codex => ScheduledAgent::Codex,
            crate::types::AgentKind::Pi => ScheduledAgent::Pi,
            crate::types::AgentKind::Antigravity => ScheduledAgent::Antigravity,
            crate::types::AgentKind::Vibe => ScheduledAgent::Vibe,
        }
    }
}

impl ScheduledAgent {
    pub fn label(self) -> &'static str {
        match self {
            ScheduledAgent::Claude => "Claude",
            ScheduledAgent::Codex => "Codex",
            ScheduledAgent::Pi => "Pi",
            ScheduledAgent::Antigravity => "Antigravity",
            ScheduledAgent::Vibe => "Mistral Vibe",
        }
    }

    /// Whether `mode` is supported by this agent CLI.
    pub fn supports_permission_mode(self, mode: PermissionMode) -> bool {
        match (self, mode) {
            (_, PermissionMode::Default) => true,
            (ScheduledAgent::Claude, PermissionMode::Plan) => true,
            (_, PermissionMode::Plan) => false,
            (
                ScheduledAgent::Claude | ScheduledAgent::Codex | ScheduledAgent::Vibe,
                PermissionMode::AutoEdit,
            ) => true,
            (_, PermissionMode::AutoEdit) => false,
            (
                ScheduledAgent::Claude
                | ScheduledAgent::Codex
                | ScheduledAgent::Antigravity
                | ScheduledAgent::Vibe,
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
    /// Explicit `TEMPEST_HC_SESSION` captured when the schedule was created so
    /// later edits/enables from another environment never silently reroute it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hc_session_override: Option<String>,
    /// Its runs keep their permission checks whatever the user has set
    /// (`LaunchParams::refuse_bypass`), because an agent held to that made
    /// or changed it. launchd starts a run with no agent to ask about.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuse_bypass: bool,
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

/// Ensure `parent` exists without mutating the permissions of an already
/// existing caller-owned root directory; newly created directories use `0700`.
fn ensure_parent_dir_exists(parent: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if !parent.exists() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)
    }
}

/// Atomically publish a private (`0600`) file inside a verified directory
/// descriptor (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW` + `fstat` ownership and
/// non-world-writable checks) using `openat(..., O_CREAT | O_EXCL | O_NOFOLLOW,
/// 0o600)` + `sync_all` + `renameat`. Never modifies the permissions of an
/// existing caller-owned parent directory.
pub(crate) fn write_private_atomic_via_temp(
    target: &Path,
    temp: &Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target path has no parent directory")
    })?;
    if temp.parent() != Some(parent) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "temporary file must be in the same directory as target",
        ));
    }
    ensure_parent_dir_exists(parent)?;

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let target_name = target.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "target path has no filename")
        })?;
        let temp_name = temp.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "temp path has no filename")
        })?;
        let c_parent = CString::new(parent.as_os_str().as_encoded_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "parent path contains NUL")
        })?;
        let c_target = CString::new(target_name.as_encoded_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "target name contains NUL")
        })?;
        let c_temp = CString::new(temp_name.as_encoded_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "temp name contains NUL")
        })?;

        // SAFETY: `c_parent` is NUL-terminated; returned fd is immediately wrapped in `OwnedFd`.
        let raw_dir = unsafe {
            libc::open(c_parent.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        };
        if raw_dir < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir) };

        // Verify ownership & non-world-writable mode on the open descriptor itself (no TOCTOU).
        // SAFETY: `st` is POD initialized by `fstat` on a valid open directory fd; `geteuid` has no preconditions.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Parent directory {} is not owned by the current user", parent.display()),
            ));
        }
        if (st.st_mode & 0o022) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Refusing to write private schedule data into group- or world-writable directory {}",
                    parent.display()
                ),
            ));
        }

        // Open temp file exclusively relative to the verified directory descriptor (`0600`).
        // SAFETY: `dir_fd` is valid, `c_temp` is NUL-terminated; `O_CREAT|O_EXCL|O_NOFOLLOW`
        // refuses pre-existing files or symlinks and creates with owner-only `0600` mode.
        let raw_file = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_temp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                0o600 as libc::c_uint,
            )
        };
        if raw_file < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(raw_file) };
        if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_temp.as_ptr(), 0);
            }
            return Err(err);
        }
        drop(file);

        // Publish atomically relative to the exact same verified directory descriptor.
        // SAFETY: `dir_fd` is valid and both C strings are NUL-terminated basenames.
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_temp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_target.as_ptr(),
            )
        } != 0
        {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_temp.as_ptr(), 0);
            }
            return Err(err);
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        let mut file = opts.open(temp)?;
        if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(temp);
            return Err(err);
        }
        drop(file);
        std::fs::rename(temp, target).inspect_err(|_| {
            let _ = std::fs::remove_file(temp);
        })
    }
}

/// Preserve unknown extension keys from `old_val` when `new_val` is an object of
/// the same tagged variant (`"type"`), without resurrecting intentionally
/// cleared known optional fields (such as `baseBranch`).
fn preserve_unknown_variant_keys(new_val: &mut Value, old_val: &Value, known_keys: &[&str]) {
    let (Some(new_obj), Some(old_obj)) = (new_val.as_object_mut(), old_val.as_object()) else {
        return;
    };
    if new_obj.get("type") != old_obj.get("type") {
        return;
    }
    for (k, v) in old_obj {
        if !known_keys.contains(&k.as_str()) && !new_obj.contains_key(k) {
            new_obj.insert(k.clone(), v.clone());
        }
    }
}

fn merge_target_extensions(new_target: &mut Value, old_target: &Value) {
    let known: &[&str] = match new_target.get("type").and_then(Value::as_str) {
        Some("existingWorktree") => &["type", "worktreePath"],
        Some("newWorktree") => &["type", "namePattern", "baseBranch"],
        _ => return,
    };
    preserve_unknown_variant_keys(new_target, old_target, known);
}

fn merge_cadence_extensions(new_cadence: &mut Value, old_cadence: &Value) {
    let known: &[&str] = match new_cadence.get("type").and_then(Value::as_str) {
        Some("hourly") => &["type", "minute"],
        Some("daily" | "weekdays") => &["type", "hour", "minute"],
        Some("weekly") => &["type", "weekday", "hour", "minute"],
        Some("custom") => &["type", "intervals"],
        _ => return,
    };
    preserve_unknown_variant_keys(new_cadence, old_cadence, known);
    // If both are `custom`, preserve unknown keys on surviving intervals by
    // matching known calendar fields `(month, day, weekday, hour, minute)`
    // rather than array position so insertion, deletion, and reordering keep
    // each rule's extension keys attached to the right rule.
    if new_cadence.get("type").and_then(Value::as_str) == Some("custom")
        && old_cadence.get("type").and_then(Value::as_str) == Some("custom")
        && let (Some(new_arr), Some(old_arr)) = (
            new_cadence.get_mut("intervals").and_then(Value::as_array_mut),
            old_cadence.get("intervals").and_then(Value::as_array),
        )
    {
        const INTERVAL_KEYS: &[&str] = &["month", "day", "weekday", "hour", "minute"];
        type IntervalKey = (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>);
        let interval_key = |obj: &Map<String, Value>| -> IntervalKey {
            (
                obj.get("month").and_then(Value::as_u64),
                obj.get("day").and_then(Value::as_u64),
                obj.get("weekday").and_then(Value::as_u64),
                obj.get("hour").and_then(Value::as_u64),
                obj.get("minute").and_then(Value::as_u64),
            )
        };
        let mut by_key: std::collections::HashMap<
            IntervalKey,
            std::collections::VecDeque<&Map<String, Value>>,
        > = std::collections::HashMap::new();
        for o in old_arr {
            if let Some(oo) = o.as_object() {
                by_key.entry(interval_key(oo)).or_default().push_back(oo);
            }
        }
        for n in new_arr.iter_mut() {
            if let Some(no) = n.as_object_mut() {
                let key = interval_key(no);
                if let Some(oo) = by_key.get_mut(&key).and_then(|q| q.pop_front()) {
                    for (k, v) in oo {
                        if !INTERVAL_KEYS.contains(&k.as_str()) && !no.contains_key(k) {
                            no.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
    }
}

/// Atomically write a private (`0600`) schedule file via a fresh unique
/// exclusive temporary file inside a verified private (`0700`) parent directory.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let temp = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    write_private_atomic_via_temp(path, &temp, bytes)
}

/// One element of `schedules.json`'s `"schedules"` array during mutation:
/// either a schedule this build understands (together with its original raw
/// JSON so unchanged records and unchanged nested sub-objects retain unknown
/// keys verbatim) or an opaque JSON entry from a newer version preserved verbatim.
enum RawScheduleEntry {
    Known { schedule: Box<Schedule>, raw: Value },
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
                    entries
                        .push(RawScheduleEntry::Known { schedule: Box::new(schedule), raw: item });
                }
                Err(_) => entries.push(RawScheduleEntry::Opaque(item)),
            }
        }
        Ok((ScheduleFile { version, max_concurrent_runs, schedules: known, unknown: obj }, entries))
    }

    /// Write `schedules.json` atomically with `0600` permissions.
    pub fn save(&self, file: &ScheduleFile) -> std::io::Result<()> {
        let mut text = serde_json::to_string_pretty(file).map_err(std::io::Error::other)?;
        text.push('\n');
        write_private_atomic(&self.path(), text.as_bytes())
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
                RawScheduleEntry::Known { schedule: old, raw } => {
                    if let Some(updated) = remaining.remove(&old.id) {
                        if updated == *old {
                            // Unchanged schedule: keep exact original JSON so
                            // any unknown nested keys survive verbatim.
                            serialized_items.push(raw);
                        } else {
                            let mut val =
                                serde_json::to_value(&updated).map_err(std::io::Error::other)?;
                            if let (Some(new_obj), Some(old_obj)) =
                                (val.as_object_mut(), raw.as_object())
                            {
                                if let Some(old_target) = old_obj.get("target") {
                                    if updated.target == old.target {
                                        new_obj.insert("target".into(), old_target.clone());
                                    } else if let Some(new_target) = new_obj.get_mut("target") {
                                        merge_target_extensions(new_target, old_target);
                                    }
                                }
                                if let Some(old_cadence) = old_obj.get("cadence") {
                                    if updated.cadence == old.cadence {
                                        new_obj.insert("cadence".into(), old_cadence.clone());
                                    } else if let Some(new_cadence) = new_obj.get_mut("cadence") {
                                        merge_cadence_extensions(new_cadence, old_cadence);
                                    }
                                }
                            }
                            serialized_items.push(val);
                        }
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
        write_private_atomic(&self.path(), text.as_bytes())
    }

    /// Lock `schedules/locks/store.lock`, load strictly (preserving opaque
    /// entries from newer versions and refusing malformed JSON), apply `f`,
    /// and save atomically (`0600`) if `f` succeeds.
    ///
    /// `on_save_error` is invoked if writing `schedules.json` fails AFTER `f`
    /// succeeded, allowing callers to roll back external side effects (such as
    /// launchd changes) before releasing the store lock. Both the save failure
    /// and any rollback failure are surfaced in the returned error.
    pub fn transact<T, E>(
        &self,
        f: impl FnOnce(&mut ScheduleFile) -> Result<T, E>,
        map_store_err: impl Fn(String) -> E,
        on_save_error: impl FnOnce(&T) -> Result<(), String>,
    ) -> Result<T, E> {
        let lock_path = self.paths.schedule_locks_dir().join("store.lock");
        if let Some(parent) = lock_path.parent() {
            ensure_parent_dir_exists(parent)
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
            let rollback_err = on_save_error(&result).err();
            drop(lock_file);
            let msg = match rollback_err {
                Some(rb) => {
                    format!("Could not save schedules.json: {err}; rollback also failed: {rb}")
                }
                None => format!("Could not save schedules.json: {err}"),
            };
            return Err(map_store_err(msg));
        }
        drop(lock_file);
        Ok(result)
    }

    /// Convenience wrapper around [`Self::transact`] for string errors.
    pub fn mutate<T>(
        &self,
        f: impl FnOnce(&mut ScheduleFile) -> Result<T, String>,
    ) -> Result<T, String> {
        self.transact(f, |msg| msg, |_| Ok(()))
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

/// Parse the release channel (`dev` or `stable`) from the first line of
/// `tempest --version` (format: `tempest <version> (<channel>)`).
pub fn parse_tempest_cli_channel(version_output: &str) -> Option<String> {
    let first = version_output.lines().next()?.trim();
    let rest = first.strip_prefix("tempest ")?;
    let start = rest.rfind('(')?;
    let end = rest.rfind(')')?;
    if end <= start + 1 {
        return None;
    }
    let ch = rest[start + 1..end].trim();
    (!ch.is_empty()).then(|| ch.to_owned())
}

fn probe_tempest_cli_channel(candidate: &Path) -> Result<String, String> {
    let output = std::process::Command::new(candidate)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| format!("Could not run {} --version: {err}", candidate.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version exited with status {}",
            candidate.display(),
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_tempest_cli_channel(&stdout).ok_or_else(|| {
        format!("Could not determine build channel from `{} --version`.", candidate.display())
    })
}

fn resolve_tempest_binary_with(
    current_exe: Option<&Path>,
    path_candidate: Option<&Path>,
    expected_channel: &str,
    probe: &dyn Fn(&Path) -> Result<String, String>,
) -> Result<PathBuf, String> {
    if let Some(exe) = current_exe {
        if exe.file_name().and_then(|n| n.to_str()) == Some("tempest") && exe.is_file() {
            return Ok(exe.to_path_buf());
        }
        if let Some(sibling) = exe.parent().map(|dir| dir.join("tempest"))
            && sibling.is_file()
        {
            let found = probe(&sibling)?;
            if found == expected_channel {
                return Ok(sibling);
            }
            return Err(format!(
                "Sibling `tempest` CLI at {} is channel '{found}', expected '{expected_channel}'. Build or install a matching-channel `tempest` CLI before enabling schedules.",
                sibling.display()
            ));
        }
    }
    if let Some(candidate) = path_candidate {
        let found = probe(candidate)?;
        if found == expected_channel {
            return Ok(candidate.to_path_buf());
        }
        return Err(format!(
            "Found `tempest` CLI at {} (channel '{found}'), but this build uses channel '{expected_channel}'. Refusing to register a cross-channel CLI; build `tempest` beside Tempest (`cargo build -p tempest-cli`) or install a matching '{expected_channel}' CLI.",
            candidate.display()
        ));
    }
    Err(format!(
        "Could not find a '{expected_channel}' channel `tempest` CLI binary beside Tempest or on PATH (build with `cargo build -p tempest-cli` or install Tempest)."
    ))
}

/// Resolve the `tempest` CLI binary to embed in a LaunchAgent plist.
/// Prefers a `tempest` sibling next to the current executable and verifies
/// that any candidate (sibling or PATH fallback) matches this build's channel
/// (`dev` vs `stable`) so a dev LaunchAgent can never invoke a stable CLI.
pub fn resolve_tempest_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().ok();
    let path_candidate = crate::config::PathResolver::default().resolve("tempest", None).ok();
    resolve_tempest_binary_with(
        exe.as_deref(),
        path_candidate.as_deref(),
        crate::config::CHANNEL,
        &probe_tempest_cli_channel,
    )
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
            hc_session_override: None,
            refuse_bypass: false,
            unknown: Map::new(),
        }
    }

    #[test]
    fn store_round_trips_preserves_nested_unknown_fields_and_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = ScheduleStore::of(&paths);

        // Write JSON containing unknown top-level, per-schedule, AND nested cadence/target fields plus one opaque entry.
        let raw = serde_json::json!({
            "version": 1,
            "maxConcurrentRuns": 3,
            "futureTopLevel": "keep-me",
            "schedules": [
                {
                    "id": "s-aaa111",
                    "name": "Morning Audit",
                    "repoPath": "/tmp/repo",
                    "target": {
                        "type": "existingWorktree",
                        "worktreePath": "/tmp/repo",
                        "futureTargetFlag": true
                    },
                    "agent": "claude",
                    "permissionMode": "default",
                    "prompt": "Check CI",
                    "cadence": {
                        "type": "daily",
                        "hour": 8,
                        "minute": 30,
                        "futureJitterSecs": 45
                    },
                    "enabled": true,
                    "createdAt": "2026-12-03T00:00:00.000Z",
                    "updatedAt": "2026-12-03T00:00:00.000Z",
                    "futureScheduleField": { "nested": true }
                },
                {
                    "id": "s-bbb222",
                    "name": "Unchanged Sibling",
                    "repoPath": "/tmp/repo",
                    "target": { "type": "existingWorktree", "worktreePath": "/tmp/repo" },
                    "agent": "claude",
                    "permissionMode": "default",
                    "prompt": "Check docs",
                    "cadence": {
                        "type": "hourly",
                        "minute": 15,
                        "futureCadenceHint": "keep-unchanged"
                    },
                    "enabled": true,
                    "createdAt": "2026-12-03T00:00:00.000Z",
                    "updatedAt": "2026-12-03T00:00:00.000Z"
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
        assert_eq!(loaded.schedules.len(), 2);
        // From before there was such a thing, so the user's own.
        assert!(loaded.schedules.iter().all(|schedule| !schedule.refuse_bypass));
        assert_eq!(
            loaded.schedules[0].unknown.get("futureScheduleField"),
            Some(&serde_json::json!({ "nested": true }))
        );

        // Mutate s-aaa111 (toggle enabled) without touching cadence/target or s-bbb222.
        store
            .mutate(|file| {
                file.schedules[0].enabled = false;
                Ok(())
            })
            .unwrap();
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(on_disk["schedules"].as_array().unwrap().len(), 3);
        assert!(on_disk["schedules"][0].get("refuseBypass").is_none());
        // Nested unknown fields on BOTH the edited record (unchanged cadence/target)
        // and the untouched sibling record survived verbatim!
        assert_eq!(on_disk["schedules"][0]["cadence"]["futureJitterSecs"], serde_json::json!(45));
        assert_eq!(on_disk["schedules"][0]["target"]["futureTargetFlag"], serde_json::json!(true));
        assert_eq!(
            on_disk["schedules"][1]["cadence"]["futureCadenceHint"],
            serde_json::json!("keep-unchanged")
        );
        assert_eq!(on_disk["schedules"][2], serde_json::json!({ "corrupt": true }));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "schedules.json must be written 0600");
            // Existing caller-owned 0750 config root MUST retain its 0750 mode across saves!
            let shared_root = dir.path().join("shared-root");
            std::fs::create_dir(&shared_root).unwrap();
            std::fs::set_permissions(&shared_root, std::fs::Permissions::from_mode(0o750)).unwrap();
            let shared_store = ScheduleStore::of(&Paths::new(&shared_root));
            shared_store
                .mutate(|f| {
                    f.schedules.push(sample_schedule());
                    Ok(())
                })
                .unwrap();
            let root_mode = std::fs::metadata(&shared_root).unwrap().permissions().mode() & 0o777;
            let file_mode =
                std::fs::metadata(shared_store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(root_mode, 0o750, "caller-owned root directory mode must be preserved");
            assert_eq!(file_mode, 0o600, "schedules.json inside 0750 root must still be 0600");

            // Group-writable (0770) and world-writable (0777) directories are refused
            // WITHOUT modifying their permissions!
            for bad_mode in [0o770_u32, 0o777_u32] {
                let bad_dir = dir.path().join(format!("bad-dir-{bad_mode:o}"));
                std::fs::create_dir(&bad_dir).unwrap();
                std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(bad_mode))
                    .unwrap();
                let bad_target = bad_dir.join("schedules.json");
                let err = write_private_atomic(&bad_target, b"{}").unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
                assert_eq!(
                    std::fs::metadata(&bad_dir).unwrap().permissions().mode() & 0o777,
                    bad_mode,
                    "unsuitable {bad_mode:o} root must fail without modifying its permissions"
                );
            }

            // Replacement write keeps 0600 (never downgrades to 0644).
            store
                .mutate(|file| {
                    file.schedules[0].name = "Renamed".into();
                    Ok(())
                })
                .unwrap();
            let mode2 = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode2, 0o600, "replacement write must keep 0600");
        }

        // Same-variant edit (e.g. changing baseBranch on newWorktree or hour on daily)
        // preserves unknown nested extension keys without dropping them.
        let ext_dir = tempfile::tempdir().unwrap();
        let ext_store = ScheduleStore::of(&Paths::new(ext_dir.path()));
        let ext_doc = serde_json::json!({
            "version": 1,
            "maxConcurrentRuns": 2,
            "schedules": [{
                "id": "s-ext1",
                "name": "Ext Test",
                "repoPath": "/tmp/repo",
                "target": {
                    "type": "newWorktree",
                    "namePattern": "nightly-{date}",
                    "baseBranch": "main",
                    "futureWorktreeHint": "shallow"
                },
                "agent": "claude",
                "permissionMode": "default",
                "prompt": "check",
                "cadence": {
                    "type": "daily",
                    "hour": 9,
                    "minute": 0,
                    "futureCadenceJitter": 120
                },
                "enabled": true,
                "createdAt": "2026-12-03T00:00:00.000Z",
                "updatedAt": "2026-12-03T00:00:00.000Z"
            }]
        });
        std::fs::write(ext_store.path(), serde_json::to_string_pretty(&ext_doc).unwrap()).unwrap();
        ext_store
            .mutate(|f| {
                f.schedules[0].target = ScheduleTarget::NewWorktree {
                    name_pattern: "nightly-{date}".into(),
                    base_branch: Some("release".into()),
                };
                f.schedules[0].cadence = ScheduleCadence::Daily { hour: 10, minute: 0 };
                Ok(())
            })
            .unwrap();
        let ext_after: Value =
            serde_json::from_str(&std::fs::read_to_string(ext_store.path()).unwrap()).unwrap();
        assert_eq!(ext_after["schedules"][0]["target"]["baseBranch"], serde_json::json!("release"));
        assert_eq!(
            ext_after["schedules"][0]["target"]["futureWorktreeHint"],
            serde_json::json!("shallow")
        );
        assert_eq!(ext_after["schedules"][0]["cadence"]["hour"], serde_json::json!(10));
        assert_eq!(
            ext_after["schedules"][0]["cadence"]["futureCadenceJitter"],
            serde_json::json!(120)
        );

        // Custom interval extensions survive insertion, reorder, and deletion by rule identity.
        let custom_dir = tempfile::tempdir().unwrap();
        let custom_store = ScheduleStore::of(&Paths::new(custom_dir.path()));
        let custom_doc = serde_json::json!({
            "version": 1,
            "maxConcurrentRuns": 2,
            "schedules": [{
                "id": "s-cust1",
                "name": "Custom Ext",
                "repoPath": "/tmp/repo",
                "target": { "type": "existingWorktree", "worktreePath": "/tmp/repo" },
                "agent": "claude",
                "permissionMode": "default",
                "prompt": "check",
                "cadence": {
                    "type": "custom",
                    "intervals": [
                        { "weekday": 1, "hour": 9, "minute": 0, "ruleTag": "monday-tag" },
                        { "weekday": 5, "hour": 17, "minute": 30, "ruleTag": "friday-tag" }
                    ]
                },
                "enabled": true,
                "createdAt": "2026-12-03T00:00:00.000Z",
                "updatedAt": "2026-12-03T00:00:00.000Z"
            }]
        });
        std::fs::write(custom_store.path(), serde_json::to_string_pretty(&custom_doc).unwrap())
            .unwrap();
        // Insert a new rule at index 0 AND reorder Friday before Monday.
        custom_store
            .mutate(|f| {
                f.schedules[0].cadence = ScheduleCadence::Custom {
                    intervals: vec![
                        CalendarInterval {
                            weekday: Some(3),
                            hour: Some(12),
                            minute: Some(0),
                            ..Default::default()
                        },
                        CalendarInterval {
                            weekday: Some(5),
                            hour: Some(17),
                            minute: Some(30),
                            ..Default::default()
                        },
                        CalendarInterval {
                            weekday: Some(1),
                            hour: Some(9),
                            minute: Some(0),
                            ..Default::default()
                        },
                    ],
                };
                Ok(())
            })
            .unwrap();
        let after_ins: Value =
            serde_json::from_str(&std::fs::read_to_string(custom_store.path()).unwrap()).unwrap();
        let arr = after_ins["schedules"][0]["cadence"]["intervals"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert!(arr[0].get("ruleTag").is_none());
        assert_eq!(arr[1]["ruleTag"], serde_json::json!("friday-tag"));
        assert_eq!(arr[2]["ruleTag"], serde_json::json!("monday-tag"));

        // Delete Friday rule -> Monday rule still retains "monday-tag".
        custom_store
            .mutate(|f| {
                f.schedules[0].cadence = ScheduleCadence::Custom {
                    intervals: vec![CalendarInterval {
                        weekday: Some(1),
                        hour: Some(9),
                        minute: Some(0),
                        ..Default::default()
                    }],
                };
                Ok(())
            })
            .unwrap();
        let after_del: Value =
            serde_json::from_str(&std::fs::read_to_string(custom_store.path()).unwrap()).unwrap();
        let arr2 = after_del["schedules"][0]["cadence"]["intervals"].as_array().unwrap();
        assert_eq!(arr2.len(), 1);
        assert_eq!(arr2[0]["ruleTag"], serde_json::json!("monday-tag"));

        // Pre-existing temp path is refused with AlreadyExists without clobbering either file.
        let existing_temp = dir.path().join(".preexisting.tmp");
        std::fs::write(&existing_temp, "sentinel").unwrap();
        let target = dir.path().join("target.json");
        std::fs::write(&target, "original").unwrap();
        let err = write_private_atomic_via_temp(&target, &existing_temp, b"new").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&existing_temp).unwrap(), "sentinel");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");

        // Malformed JSON refuses mutation and never overwrites the file.
        std::fs::write(store.path(), "{not valid json").unwrap();
        let err = store.mutate(|_| Ok(())).unwrap_err();
        assert!(err.contains("malformed"), "{err}");
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "{not valid json");
    }

    #[test]
    fn transact_reports_both_save_and_rollback_errors() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = ScheduleStore::of(&paths);
        // Make schedules.json a directory so atomic rename fails on save.
        std::fs::create_dir_all(store.path()).unwrap();
        // Wait: load_for_mutation reads schedules.json first; instead create a file,
        // let load succeed, and fail save by making the file unwritable? On macOS root/owner
        // can rename over read-only file, so replace target with a directory inside `f`!
        std::fs::remove_dir(store.path()).unwrap();
        let err = store
            .transact(
                |_file| {
                    std::fs::create_dir(store.path()).unwrap();
                    Ok::<_, String>(())
                },
                |msg| msg,
                |()| Err("injected launchd rollback failure".into()),
            )
            .unwrap_err();
        assert!(err.contains("Could not save schedules.json"), "{err}");
        assert!(err.contains("injected launchd rollback failure"), "{err}");
    }

    #[test]
    fn resolve_tempest_binary_refuses_opposite_channel_path_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let path_dir = dir.path().join("bin");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();

        let fake_app = app_dir.join("tempest-app");
        std::fs::write(&fake_app, "").unwrap();
        let path_cli = path_dir.join("tempest");
        std::fs::write(&path_cli, "").unwrap();

        assert_eq!(
            parse_tempest_cli_channel("tempest 0.30.0 (stable)\ndata: /tmp\n"),
            Some("stable".into())
        );
        assert_eq!(parse_tempest_cli_channel("tempest 0.30.0 (dev)\n"), Some("dev".into()));

        // Missing sibling + opposite-channel PATH candidate (`stable` when app is `dev`) -> refused!
        let err = resolve_tempest_binary_with(Some(&fake_app), Some(&path_cli), "dev", &|_| {
            Ok("stable".into())
        })
        .unwrap_err();
        assert!(err.contains("channel 'stable'"), "{err}");
        assert!(err.contains("channel 'dev'"), "{err}");

        // Matching-channel PATH candidate -> accepted!
        let ok = resolve_tempest_binary_with(Some(&fake_app), Some(&path_cli), "dev", &|_| {
            Ok("dev".into())
        })
        .unwrap();
        assert_eq!(ok, path_cli);

        // Matching sibling takes priority over PATH.
        let sibling_cli = app_dir.join("tempest");
        std::fs::write(&sibling_cli, "").unwrap();
        let ok_sib = resolve_tempest_binary_with(Some(&fake_app), Some(&path_cli), "dev", &|p| {
            Ok(if p == sibling_cli { "dev" } else { "stable" }.into())
        })
        .unwrap();
        assert_eq!(ok_sib, sibling_cli);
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

        // Mistral Vibe accepts Default, AutoEdit, and Bypass, and rejects Plan.
        s.agent = ScheduledAgent::Vibe;
        s.permission_mode = PermissionMode::Default;
        assert!(validate_schedule(&s).is_ok());
        s.permission_mode = PermissionMode::AutoEdit;
        assert!(validate_schedule(&s).is_ok());
        s.permission_mode = PermissionMode::Bypass;
        assert!(validate_schedule(&s).is_ok());
        s.permission_mode = PermissionMode::Plan;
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
