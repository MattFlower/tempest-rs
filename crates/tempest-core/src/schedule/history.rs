//! Run history and durable per-schedule catch-up state for Scheduled Work.
//!
//! - Display history lives in `<data_dir>/schedules/history.jsonl`, updated
//!   atomically via temp-file + fsync + rename under `schedules/locks/history.lock`
//!   so concurrent readers never see a truncated or half-written file.
//! - Catch-up deduplication state lives in `<data_dir>/schedules/state/<id>.json`
//!   (written atomically under the per-schedule lock), independent of the
//!   bounded 500-record display history so high-frequency runs of other
//!   schedules can never evict another schedule's catch-up marker.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::Paths;
use crate::redact::{
    CollectedSecrets, without_secrets_in_output_fields,
    without_secrets_in_output_fields_with_extra, without_secrets_in_plain_path,
};
use crate::schedule::{validate_schedule_id, write_private_atomic};

/// Maximum number of run records retained in `schedules/history.jsonl`.
pub const MAX_HISTORY_RECORDS: usize = 500;

/// What caused a scheduled run invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunTrigger {
    /// Fired on time by launchd.
    Scheduled,
    /// Fired once on wake after the Mac slept past one or more intervals.
    CatchUp,
    /// Triggered explicitly by the user (`tempest schedule run` or Run Now).
    Manual,
}

impl RunTrigger {
    pub fn label(self) -> &'static str {
        match self {
            RunTrigger::Scheduled => "Scheduled",
            RunTrigger::CatchUp => "Catch-up",
            RunTrigger::Manual => "Manual",
        }
    }
}

/// Outcome of a scheduled run invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunOutcome {
    /// Agent was launched into herdr-core successfully.
    Launched,
    /// Worktree creation, herdr-core connection, or agent launch failed.
    Failed,
    /// Skipped because an earlier run of this same schedule is still active.
    SkippedOverlap,
    /// Skipped because `maxConcurrentRuns` scheduled agents are already active.
    SkippedConcurrencyCap,
    /// Skipped because this missed calendar slot already ran (at-most-once catch-up).
    SkippedDuplicate,
}

impl RunOutcome {
    pub fn label(self) -> &'static str {
        match self {
            RunOutcome::Launched => "Launched",
            RunOutcome::Failed => "Failed",
            RunOutcome::SkippedOverlap => "Skipped (overlap)",
            RunOutcome::SkippedConcurrencyCap => "Skipped (limit)",
            RunOutcome::SkippedDuplicate => "Skipped (duplicate)",
        }
    }

    pub fn is_skipped(self) -> bool {
        matches!(
            self,
            RunOutcome::SkippedOverlap
                | RunOutcome::SkippedConcurrencyCap
                | RunOutcome::SkippedDuplicate
        )
    }
}

/// One recorded attempt to run a schedule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub id: String,
    pub schedule_id: String,
    pub schedule_name: String,
    /// When this invocation ran (ISO 8601 UTC).
    pub started_at: String,
    /// Calendar slot this run represents (ISO 8601 UTC), when scheduled or catch-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<String>,
    pub trigger: RunTrigger,
    pub outcome: RunOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Extra fields from newer versions are preserved on read.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl RunRecord {
    /// Scrub sign-ins, tokens, and other secrets from `error`, `warning`, and
    /// `worktree_path` in place (sharing discovered secret values across
    /// `error` and `warning` so bare repetitions in the sibling field are
    /// masked too). Returns `true` if any field changed.
    pub fn redact_secrets(&mut self) -> bool {
        self.redact_secrets_with_extra(&CollectedSecrets::default())
    }

    /// Like [`Self::redact_secrets`], also masking bare copies of secrets
    /// extracted from an earlier step (such as a failed prepare script).
    pub fn redact_secrets_with_extra(&mut self, extra_secrets: &CollectedSecrets) -> bool {
        let mut fields: Vec<&mut String> = Vec::with_capacity(2);
        if let Some(error) = self.error.as_mut() {
            fields.push(error);
        }
        if let Some(warning) = self.warning.as_mut() {
            fields.push(warning);
        }
        let mut changed = without_secrets_in_output_fields_with_extra(&mut fields, extra_secrets);
        let clean_name = without_secrets_in_plain_path(&self.schedule_name);
        if clean_name != self.schedule_name {
            self.schedule_name = clean_name;
            changed = true;
        }
        if let Some(path) = self.worktree_path.as_mut() {
            let clean = without_secrets_in_plain_path(path);
            if clean != *path {
                *path = clean;
                changed = true;
            }
        }
        changed
    }
}

/// Redact secrets in `"error"`, `"warning"`, `"scheduleName"`, and
/// `"worktreePath"` string fields of one JSONL history line. Returns
/// `Some(cleaned_bytes)` only when the line is a JSON object and at least one
/// field changed; otherwise `None` so callers keep the original bytes verbatim.
fn scrub_history_line(raw: &[u8]) -> Option<Vec<u8>> {
    let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(raw) else {
        return None;
    };
    let mut error = match obj.get("error") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let mut warning = match obj.get("warning") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let mut fields: Vec<&mut String> = Vec::with_capacity(2);
    if let Some(s) = error.as_mut() {
        fields.push(s);
    }
    if let Some(s) = warning.as_mut() {
        fields.push(s);
    }
    let mut changed = without_secrets_in_output_fields(&mut fields);
    if changed {
        if let Some(s) = error {
            obj.insert("error".to_owned(), Value::String(s));
        }
        if let Some(s) = warning {
            obj.insert("warning".to_owned(), Value::String(s));
        }
    }
    if let Some(Value::String(name)) = obj.get_mut("scheduleName") {
        let clean = without_secrets_in_plain_path(name);
        if clean != *name {
            *name = clean;
            changed = true;
        }
    }
    if let Some(Value::String(path)) = obj.get_mut("worktreePath") {
        let clean = without_secrets_in_plain_path(path);
        if clean != *path {
            *path = clean;
            changed = true;
        }
    }
    changed.then(|| serde_json::to_vec(&Value::Object(obj)).ok()).flatten()
}

/// Read `path` only if it is a regular file owned by the current user inside a
/// verified non-group/world-writable parent directory, without following
/// symlinks. Returns `Ok(None)` when the file or parent directory does not
/// exist.
#[cfg(unix)]
fn read_regular_history_file(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;

    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let Some(file_name) = path.file_name() else {
        return Ok(None);
    };
    let c_parent = CString::new(parent.as_os_str().as_encoded_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "parent path contains NUL")
    })?;
    let c_name = CString::new(file_name.as_encoded_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "file name contains NUL")
    })?;

    let raw_dir = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(err);
    }
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir) };
    let mut dir_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut dir_st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let euid = unsafe { libc::geteuid() };
    if dir_st.st_uid != euid || (dir_st.st_mode & 0o022) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Refusing to rewrite history in unsafe directory {}", parent.display()),
        ));
    }

    let raw_file = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_file < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(err);
    }
    let mut file = unsafe { File::from_raw_fd(raw_file) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to read non-regular history file {}", path.display()),
        ));
    }
    if meta.uid() != euid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("History file is not owned by the current user: {}", path.display()),
        ));
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(Some(buf))
}

#[cfg(not(unix))]
fn read_regular_history_file(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to read non-regular history file {}", path.display()),
        ));
    }
    let mut file = File::open(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(Some(buf))
}

/// Pre-launch durable claim persisted before `control.launch` so a crash
/// between `herdr-core` accepting a launch and writing the final history record
/// can never allow a replay of the same scheduled slot to launch a second agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSlotClaim {
    pub slot_ms: u64,
    pub run_id: String,
    pub claimed_at_ms: u64,
}

/// Durable per-schedule catch-up state stored in `schedules/state/<id>.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRunState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scheduled_slot_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_claim: Option<PendingSlotClaim>,
}

/// Persistent run history + durable per-schedule slot state store.
#[derive(Clone, Debug)]
pub struct HistoryStore {
    paths: Paths,
    file: PathBuf,
    max_records: usize,
}

impl HistoryStore {
    pub fn of(paths: &Paths) -> Self {
        Self {
            paths: paths.clone(),
            file: paths.schedule_history_file(),
            max_records: MAX_HISTORY_RECORDS,
        }
    }

    pub fn with_max_records(paths: &Paths, max_records: usize) -> Self {
        Self {
            paths: paths.clone(),
            file: paths.schedule_history_file(),
            max_records: max_records.max(1),
        }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    fn state_path(&self, schedule_id: &str) -> std::io::Result<PathBuf> {
        validate_schedule_id(schedule_id)
            .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
        Ok(self.paths.schedules_dir().join("state").join(format!("{schedule_id}.json")))
    }

    /// Read durable per-schedule slot/claim state strictly: returns default
    /// only when the file does not yet exist, and propagates I/O or corruption
    /// errors so callers can fail closed rather than double-launching.
    pub fn read_schedule_state(&self, schedule_id: &str) -> std::io::Result<ScheduleRunState> {
        let path = self.state_path(schedule_id)?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ScheduleRunState::default());
            }
            Err(err) => return Err(err),
        };
        serde_json::from_slice(&bytes).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Corrupted schedule state {}: {err}", path.display()),
            )
        })
    }

    fn write_schedule_state(
        &self,
        schedule_id: &str,
        state: &ScheduleRunState,
    ) -> std::io::Result<()> {
        let path = self.state_path(schedule_id)?;
        let mut bytes = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        write_private_atomic(&path, &bytes)
    }

    /// Persist a pre-launch claim for `slot_ms` + `run_id` BEFORE calling
    /// `herdr-core` so a crash immediately after launch still prevents a
    /// duplicate run of the same slot. Must be called under [`ScheduleLock`].
    pub fn claim_scheduled_slot(
        &self,
        schedule_id: &str,
        slot_ms: u64,
        run_id: &str,
        claimed_at_ms: u64,
    ) -> std::io::Result<()> {
        let mut state = self.read_schedule_state(schedule_id)?;
        state.pending_claim =
            Some(PendingSlotClaim { slot_ms, run_id: run_id.to_owned(), claimed_at_ms });
        self.write_schedule_state(schedule_id, &state)
    }

    /// Clear a matching pre-launch claim after confirming that `herdr-core`
    /// did not start an agent for `run_id`. Must be called under [`ScheduleLock`].
    pub fn clear_pending_claim(&self, schedule_id: &str, run_id: &str) -> std::io::Result<()> {
        let mut state = self.read_schedule_state(schedule_id)?;
        if state.pending_claim.as_ref().is_some_and(|c| c.run_id == run_id) {
            state.pending_claim = None;
            self.write_schedule_state(schedule_id, &state)?;
        }
        Ok(())
    }

    /// Promote `slot_ms` to the durable consumed slot marker and clear any
    /// pending claim. Must be called under [`ScheduleLock`].
    pub fn confirm_scheduled_slot(&self, schedule_id: &str, slot_ms: u64) -> std::io::Result<()> {
        let mut state = self.read_schedule_state(schedule_id)?;
        let next = state.last_scheduled_slot_ms.unwrap_or(0).max(slot_ms);
        state.last_scheduled_slot_ms = Some(next);
        state.pending_claim = None;
        self.write_schedule_state(schedule_id, &state)
    }

    /// Record the consumed scheduled calendar slot durably under
    /// `schedules/state/<schedule_id>.json` (independent of bounded history).
    /// Must be called while holding the per-schedule [`ScheduleLock`].
    pub fn record_scheduled_slot(&self, schedule_id: &str, slot_ms: u64) -> std::io::Result<()> {
        self.confirm_scheduled_slot(schedule_id, slot_ms)
    }

    /// Remove durable slot state when a schedule is deleted.
    pub fn remove_schedule_state(&self, schedule_id: &str) {
        if let Ok(path) = self.state_path(schedule_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    fn open_history_lock(&self) -> std::io::Result<File> {
        let lock_path = self.paths.schedule_locks_dir().join("history.lock");
        if let Some(parent) = lock_path.parent() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                if !parent.exists() {
                    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
                }
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let lock_file = opts.open(&lock_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = lock_file.metadata()?;
            if !meta.file_type().is_file() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("Refusing to use unsafe lock file {}", lock_path.display()),
                ));
            }
        }
        lock_file.lock()?;
        Ok(lock_file)
    }

    /// Best-effort rewrite of `schedules/history.jsonl` under `history.lock`
    /// when a read encountered unredacted secrets in older records. Re-reads
    /// under the lock so concurrent appends are never lost, preserves clean
    /// and unparseable lines verbatim, and writes atomically with `0600`.
    fn scrub_on_disk(&self) -> std::io::Result<()> {
        let lock_file = self.open_history_lock()?;
        let Some(existing_bytes) = read_regular_history_file(&self.file)? else {
            return Ok(());
        };
        let mut changed = false;
        let mut out = Vec::with_capacity(existing_bytes.len());
        for raw in existing_bytes.split(|&b| b == b'\n') {
            if raw.is_empty() {
                continue;
            }
            if let Some(clean) = scrub_history_line(raw) {
                changed = true;
                out.extend_from_slice(&clean);
            } else {
                out.extend_from_slice(raw);
            }
            out.push(b'\n');
        }
        if changed {
            write_private_atomic(&self.file, &out)?;
        }
        drop(lock_file);
        Ok(())
    }

    /// Append one record atomically under `schedules/locks/history.lock`,
    /// publishing the updated file via temp-file + fsync + rename so concurrent
    /// readers never observe a truncated file.
    ///
    /// Returns an error on unreadable existing history (defaulting to empty
    /// ONLY on `NotFound`) and recovers intact UTF-8 lines bytewise so a
    /// single malformed byte never wipes older records.
    pub fn append(&self, record: &RunRecord) -> std::io::Result<()> {
        let lock_file = self.open_history_lock()?;

        let existing_bytes = match std::fs::read(&self.file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        let mut lines: Vec<String> = existing_bytes
            .split(|&b| b == b'\n')
            .filter_map(|raw| std::str::from_utf8(raw).ok())
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                scrub_history_line(line.as_bytes())
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .unwrap_or_else(|| line.to_owned())
            })
            .collect();
        let mut sanitized = record.clone();
        sanitized.redact_secrets();
        let encoded = serde_json::to_string(&sanitized).map_err(std::io::Error::other)?;
        lines.push(encoded);
        if lines.len() > self.max_records {
            let keep_from = lines.len() - self.max_records;
            lines = lines.split_off(keep_from);
        }

        let mut body = lines.join("\n");
        body.push('\n');
        write_private_atomic(&self.file, body.as_bytes())?;
        drop(lock_file);
        Ok(())
    }

    /// Read parseable run records, newest first. Unknown fields are tolerated,
    /// corrupted / invalid-UTF-8 lines are skipped bytewise without discarding
    /// intact records, secrets in returned records are redacted, and a
    /// best-effort atomic rewrite on disk runs whenever any line in the file
    /// still held unredacted secrets.
    pub fn list(&self, schedule_id: Option<&str>, limit: Option<usize>) -> Vec<RunRecord> {
        if limit == Some(0) {
            return Vec::new();
        }
        let Ok(bytes) = std::fs::read(&self.file) else {
            return Vec::new();
        };
        let mut any_dirty = false;
        let mut records = Vec::new();
        let mut iter = bytes.split(|&b| b == b'\n').rev();
        for raw in iter.by_ref() {
            if raw.is_empty() {
                continue;
            }
            let mut record = match serde_json::from_slice::<RunRecord>(raw) {
                Ok(record) => record,
                Err(_) => {
                    if !any_dirty && scrub_history_line(raw).is_some() {
                        any_dirty = true;
                    }
                    continue;
                }
            };
            if !schedule_id.is_none_or(|id| record.schedule_id == id) {
                if !any_dirty && record.redact_secrets() {
                    any_dirty = true;
                }
                continue;
            }
            if record.redact_secrets() {
                any_dirty = true;
            }
            records.push(record);
            if limit.is_some_and(|max| records.len() >= max) {
                break;
            }
        }
        if !any_dirty {
            for raw in iter {
                if !raw.is_empty() && scrub_history_line(raw).is_some() {
                    any_dirty = true;
                    break;
                }
            }
        }
        if any_dirty {
            let _ = self.scrub_on_disk();
        }
        records
    }

    /// The most recent run record for every schedule present in history, read
    /// in a single pass. Redacts only the newest record per schedule and scrubs
    /// the file on disk if any of them held secrets.
    pub fn latest_by_schedule(&self) -> HashMap<String, RunRecord> {
        let Ok(bytes) = std::fs::read(&self.file) else {
            return HashMap::new();
        };
        let mut any_dirty = false;
        let mut latest = HashMap::new();
        for raw in bytes.split(|&b| b == b'\n').rev() {
            if raw.is_empty() {
                continue;
            }
            let mut record = match serde_json::from_slice::<RunRecord>(raw) {
                Ok(record) => record,
                Err(_) => {
                    if !any_dirty && scrub_history_line(raw).is_some() {
                        any_dirty = true;
                    }
                    continue;
                }
            };
            if latest.contains_key(&record.schedule_id) {
                continue;
            }
            if record.redact_secrets() {
                any_dirty = true;
            }
            latest.insert(record.schedule_id.clone(), record);
        }
        if any_dirty {
            let _ = self.scrub_on_disk();
        }
        latest
    }

    /// The most recent consumed `scheduled_for` epoch ms for `schedule_id`,
    /// reading durable `schedules/state/<id>.json` first and falling back to
    /// history for backwards compatibility.
    pub fn last_scheduled_slot_ms(&self, schedule_id: &str) -> Option<u64> {
        let from_state =
            self.read_schedule_state(schedule_id).ok().and_then(|s| s.last_scheduled_slot_ms);
        let from_history = self
            .list(Some(schedule_id), None)
            .into_iter()
            .filter(|record| {
                matches!(record.trigger, RunTrigger::Scheduled | RunTrigger::CatchUp)
                    && matches!(record.outcome, RunOutcome::Launched)
            })
            .filter_map(|record| {
                record
                    .scheduled_for
                    .as_deref()
                    .and_then(crate::time::parse_iso8601)
                    .and_then(|ms| u64::try_from(ms).ok())
            })
            .max();
        match (from_state, from_history) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// The most recent run record for `schedule_id`, if any.
    pub fn latest_for(&self, schedule_id: &str) -> Option<RunRecord> {
        self.list(Some(schedule_id), Some(1)).into_iter().next()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn sample(id: &str, schedule_id: &str, outcome: RunOutcome) -> RunRecord {
        RunRecord {
            id: id.into(),
            schedule_id: schedule_id.into(),
            schedule_name: "Nightly".into(),
            started_at: "2026-12-03T09:00:00.000Z".into(),
            scheduled_for: Some("2026-12-03T09:00:00.000Z".into()),
            trigger: RunTrigger::Scheduled,
            outcome,
            worktree_path: Some("/tmp/repo".into()),
            agent_id: Some("agent-1".into()),
            error: None,
            warning: None,
            unknown: Map::new(),
        }
    }

    #[test]
    fn history_appends_atomically_caps_and_tolerates_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = HistoryStore::with_max_records(&paths, 3);
        for i in 1..=5 {
            store.append(&sample(&format!("run-{i}"), "s1", RunOutcome::Launched)).unwrap();
        }
        let all = store.list(None, None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, "run-5");
        assert_eq!(all[2].id, "run-3");

        let mut f = OpenOptions::new().append(true).open(store.path()).unwrap();
        writeln!(f, "not valid json").unwrap();
        writeln!(
            f,
            r#"{{"id":"run-6","scheduleId":"s2","scheduleName":"Other","startedAt":"2026-12-03T10:00:00.000Z","trigger":"catch-up","outcome":"failed","error":"no hc","futureField":42}}"#
        )
        .unwrap();

        let s2 = store.list(Some("s2"), None);
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].trigger, RunTrigger::CatchUp);
        assert_eq!(s2[0].outcome, RunOutcome::Failed);
        assert_eq!(s2[0].unknown.get("futureField"), Some(&Value::from(42)));
    }

    #[test]
    fn durable_slot_state_survives_display_history_eviction_and_concurrent_writes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = HistoryStore::with_max_records(&paths, 5);

        let slot = 1_796_288_400_000_u64;
        store.record_scheduled_slot("s-alpha", slot).unwrap();
        store.append(&sample("run-alpha", "s-alpha", RunOutcome::Launched)).unwrap();

        // Evict s-alpha's record completely from display history by appending 20 other runs.
        for i in 0..20 {
            store
                .append(&sample(&format!("run-other-{i}"), "s-other", RunOutcome::Launched))
                .unwrap();
        }
        assert!(store.list(Some("s-alpha"), None).is_empty());
        // Durable slot marker is STILL intact!
        assert_eq!(store.last_scheduled_slot_ms("s-alpha"), Some(slot));

        // Concurrent readers never see an empty/truncated history during concurrent appends.
        let writer_store = store.clone();
        let reader_store = store.clone();
        let writer = std::thread::spawn(move || {
            for i in 20..60 {
                writer_store
                    .append(&sample(&format!("run-other-{i}"), "s-other", RunOutcome::Launched))
                    .unwrap();
            }
        });
        for _ in 0..60 {
            let snap = reader_store.list(None, None);
            assert_eq!(snap.len(), 5, "atomic rename should never expose empty/partial history");
        }
        writer.join().unwrap();
    }

    #[test]
    fn history_recovers_valid_records_around_invalid_utf8_and_propagates_read_errors() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = HistoryStore::with_max_records(&paths, 10);

        let r1 = serde_json::to_vec(&sample("run-1", "s1", RunOutcome::Launched)).unwrap();
        let r2 = serde_json::to_vec(&sample("run-2", "s1", RunOutcome::Launched)).unwrap();
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(&r1);
        raw.push(b'\n');
        raw.extend_from_slice(&[0xff, 0xfe, b'b', b'a', b'd', b'\n']);
        raw.extend_from_slice(&r2);
        raw.push(b'\n');
        std::fs::write(store.path(), &raw).unwrap();

        // list() recovers both valid records around the invalid-UTF-8 line.
        let listed = store.list(None, None);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "run-2");
        assert_eq!(listed[1].id, "run-1");

        // append() preserves both valid records + appends run-3 cleanly.
        store.append(&sample("run-3", "s1", RunOutcome::Launched)).unwrap();
        let after = store.list(None, None);
        assert_eq!(
            after.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["run-3", "run-2", "run-1"]
        );

        // Pre-launch claim lifecycle works durably.
        store
            .claim_scheduled_slot("s1", 1_796_288_400_000, "run-claim-1", 1_796_288_401_000)
            .unwrap();
        let state = store.read_schedule_state("s1").unwrap();
        assert_eq!(state.pending_claim.as_ref().unwrap().run_id, "run-claim-1");
        store.confirm_scheduled_slot("s1", 1_796_288_400_000).unwrap();
        let state2 = store.read_schedule_state("s1").unwrap();
        assert!(state2.pending_claim.is_none());
        assert_eq!(state2.last_scheduled_slot_ms, Some(1_796_288_400_000));

        // Non-NotFound read error on append (e.g., history path is a directory) propagates.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = Paths::new(dir2.path());
        let store2 = HistoryStore::of(&paths2);
        std::fs::create_dir_all(store2.path()).unwrap();
        let mut _dummy = Vec::new();
        let _ = writeln!(&mut _dummy, "x");
        assert!(store2.append(&sample("run-x", "s1", RunOutcome::Failed)).is_err());
    }

    #[test]
    fn history_redacts_legacy_secrets_on_load_append_and_scrubs_disk() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = HistoryStore::of(&paths);
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();

        let legacy_lines = [
            r#"{"id":"run-1","scheduleId":"s1","scheduleName":"Nightly","startedAt":"2026-12-03T09:00:00.000Z","trigger":"scheduled","outcome":"launched","warning":"Prepare script failed (exit 1):\nfatal: could not read from https://build:demo-pass@forge.test/app.git","futureField":"keep-me"}"#,
            r#"{"id":"run-2","scheduleId":"s2","scheduleName":"Audit","startedAt":"2026-12-03T10:00:00.000Z","trigger":"manual","outcome":"failed","error":"download failed: https://example.com/file?access_token=demo123\nAuthorization: Bearer secret-token-1234567890"}"#,
            r#"{"id":"run-3","scheduleId":"s3","scheduleName":"Clean","startedAt":"2026-12-03T11:00:00.000Z","trigger":"manual","outcome":"launched","warning":"plain warning"}"#,
        ];
        std::fs::write(store.path(), format!("{}\n", legacy_lines.join("\n"))).unwrap();

        // `latest_by_schedule` reads once, returns redacted records per schedule,
        // and scrubs legacy secrets across the file on disk.
        let latest = store.latest_by_schedule();
        assert_eq!(latest.len(), 3);
        assert_eq!(latest["s3"].warning.as_deref(), Some("plain warning"));
        assert_eq!(
            latest["s1"].warning.as_deref(),
            Some(
                "Prepare script failed (exit 1):\nfatal: could not read from https://…@forge.test/app.git"
            )
        );
        assert!(
            !latest["s2"].error.as_deref().unwrap().contains("demo123")
                && !latest["s2"].error.as_deref().unwrap().contains("secret-token-1234567890")
        );

        let on_disk = std::fs::read_to_string(store.path()).unwrap();
        assert!(!on_disk.contains("demo-pass"), "password leaked on disk: {on_disk}");
        assert!(!on_disk.contains("demo123"), "query token leaked on disk: {on_disk}");
        assert!(!on_disk.contains("secret-token-1234567890"), "bearer leaked on disk: {on_disk}");
        assert!(on_disk.contains("https://…@forge.test/app.git"), "{on_disk}");
        assert!(on_disk.contains("https://example.com/file?…"), "{on_disk}");
        assert!(on_disk.contains(r#""futureField":"keep-me""#), "unknown field lost: {on_disk}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "scrubbed history.jsonl must be mode 0600");
        }

        let all = store.list(None, None);
        assert_eq!(all.len(), 3);
        let run1 = all.iter().find(|r| r.id == "run-1").unwrap();
        assert_eq!(
            run1.warning.as_deref(),
            Some(
                "Prepare script failed (exit 1):\nfatal: could not read from https://…@forge.test/app.git"
            )
        );
        assert_eq!(run1.unknown.get("futureField"), Some(&Value::from("keep-me")));
        let run2 = all.iter().find(|r| r.id == "run-2").unwrap();
        let err = run2.error.as_deref().unwrap();
        assert!(!err.contains("demo123") && !err.contains("secret-token-1234567890"), "{err}");
        assert!(err.contains("https://example.com/file?…"), "{err}");

        // `latest_for` also returns redacted records.
        let latest_s1 = store.latest_for("s1").unwrap();
        assert!(!latest_s1.warning.as_deref().unwrap().contains("demo-pass"));

        // `append` redacts the incoming record and scrubs any unredacted existing lines.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = Paths::new(dir2.path());
        let store2 = HistoryStore::of(&paths2);
        std::fs::create_dir_all(store2.path().parent().unwrap()).unwrap();
        std::fs::write(store2.path(), format!("{}\n", legacy_lines[0])).unwrap();
        let mut incoming = sample("run-new", "s1", RunOutcome::Failed);
        incoming.error = Some("curl https://alice:topsecret@example.test/api".into());
        store2.append(&incoming).unwrap();
        let disk2 = std::fs::read_to_string(store2.path()).unwrap();
        assert!(!disk2.contains("demo-pass") && !disk2.contains("topsecret"), "{disk2}");
        assert!(disk2.contains("https://…@example.test/api"), "{disk2}");

        // Read-only directory and symlinked history still return redacted records without crashing
        // or modifying symlink targets.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let ro_dir = tempfile::tempdir().unwrap();
            let ro_paths = Paths::new(ro_dir.path());
            let ro_store = HistoryStore::of(&ro_paths);
            let sched_dir = ro_store.path().parent().unwrap();
            std::fs::create_dir_all(sched_dir).unwrap();
            std::fs::write(ro_store.path(), format!("{}\n", legacy_lines[0])).unwrap();
            std::fs::set_permissions(sched_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let loaded = ro_store.list(None, None);
            std::fs::set_permissions(sched_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(loaded.len(), 1);
            assert!(!loaded[0].warning.as_deref().unwrap().contains("demo-pass"));

            let sym_dir = tempfile::tempdir().unwrap();
            let sym_paths = Paths::new(sym_dir.path());
            let sym_store = HistoryStore::of(&sym_paths);
            std::fs::create_dir_all(sym_store.path().parent().unwrap()).unwrap();
            let target = sym_dir.path().join("outside.jsonl");
            std::fs::write(&target, format!("{}\n", legacy_lines[0])).unwrap();
            std::os::unix::fs::symlink(&target, sym_store.path()).unwrap();
            let loaded = sym_store.list(None, None);
            assert_eq!(loaded.len(), 1);
            assert!(!loaded[0].warning.as_deref().unwrap().contains("demo-pass"));
            // Symlink and its external target must remain untouched.
            assert!(
                std::fs::symlink_metadata(sym_store.path()).unwrap().file_type().is_symlink(),
                "scrub must not replace symlink"
            );
            assert!(
                std::fs::read_to_string(&target).unwrap().contains("demo-pass"),
                "scrub must not overwrite symlink target"
            );
        }
    }

    #[test]
    fn history_redacts_cross_field_repeats_and_scrubs_unrecognized_outcomes() {
        // Cross-field bare repetition: secret labeled in `warning` and repeated bare in `error`
        // (and vice versa) is redacted in memory and on disk.
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let store = HistoryStore::of(&paths);
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let cross_line = r#"{"id":"run-x","scheduleId":"s1","scheduleName":"Nightly","startedAt":"2026-12-03T09:00:00.000Z","trigger":"manual","outcome":"failed","warning":"PASSWORD=demo-pass-42","error":"authentication rejected for demo-pass-42"}"#;
        std::fs::write(store.path(), format!("{cross_line}\n")).unwrap();

        let listed = store.list(None, None);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].warning.as_deref(), Some("PASSWORD=…"));
        assert_eq!(listed[0].error.as_deref(), Some("authentication rejected for …"));
        let disk = std::fs::read_to_string(store.path()).unwrap();
        assert!(!disk.contains("demo-pass-42"), "cross-field secret stayed on disk: {disk}");

        // Unrecognized `outcome` line (e.g. written by a newer build) still triggers
        // disk cleanup on both `list` and `latest_by_schedule` even when it is the
        // only line in the file.
        let future_line = r#"{"id":"r","scheduleId":"s","scheduleName":"Nightly","startedAt":"2026-01-01T00:00:00Z","trigger":"manual","outcome":"cancelled","warning":"PASSWORD=demo-pass-99","error":"rejected demo-pass-99"}"#;
        for via_latest in [false, true] {
            let fdir = tempfile::tempdir().unwrap();
            let fpaths = Paths::new(fdir.path());
            let fstore = HistoryStore::of(&fpaths);
            std::fs::create_dir_all(fstore.path().parent().unwrap()).unwrap();
            std::fs::write(fstore.path(), format!("{future_line}\n")).unwrap();
            if via_latest {
                assert!(fstore.latest_by_schedule().is_empty());
            } else {
                assert!(fstore.list(None, None).is_empty());
            }
            let fdisk = std::fs::read_to_string(fstore.path()).unwrap();
            assert!(!fdisk.contains("demo-pass-99"), "via_latest={via_latest}: {fdisk}");
            assert!(fdisk.contains(r#""outcome":"cancelled""#), "{fdisk}");
            assert!(fdisk.contains("PASSWORD=…"), "{fdisk}");
            assert!(fdisk.contains("rejected …"), "{fdisk}");
        }

        // Credentials embedded in `worktreePath` (URLs, provider tokens, assignments)
        // and `scheduleName` are redacted on load and scrubbed on disk, even when
        // sitting behind newer clean runs on a limited `list(..., Some(1))` read.
        let pdir = tempfile::tempdir().unwrap();
        let ppaths = Paths::new(pdir.path());
        let pstore = HistoryStore::of(&ppaths);
        std::fs::create_dir_all(pstore.path().parent().unwrap()).unwrap();
        let older_future = r#"{"id":"run-old","scheduleId":"s1","scheduleName":"Nightly PASSWORD=old-pass-1","startedAt":"2026-12-03T08:00:00.000Z","trigger":"manual","outcome":"cancelled","worktreePath":"/tmp/ghp_0123456789abcdef0123456789abcdef01234567/repo","warning":"PASSWORD=demo-pass-88"}"#;
        let path_line = r#"{"id":"run-p","scheduleId":"s1","scheduleName":"Nightly PASSWORD=name-pass-2","startedAt":"2026-12-03T09:00:00.000Z","trigger":"manual","outcome":"failed","worktreePath":"/tmp/https:/alice:demo-pass@forge.test/repo","error":"Worktree directory no longer exists: /tmp/https:/alice:demo-pass@forge.test/repo"}"#;
        let clean_newest = r#"{"id":"run-clean","scheduleId":"s1","scheduleName":"Nightly","startedAt":"2026-12-03T10:00:00.000Z","trigger":"manual","outcome":"launched","worktreePath":"/tmp/PASSWORD=path-assign-3"}"#;
        std::fs::write(pstore.path(), format!("{older_future}\n{path_line}\n{clean_newest}\n"))
            .unwrap();
        let limited = pstore.list(None, Some(1));
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].worktree_path.as_deref(), Some("/tmp/PASSWORD=…"));
        let pdisk = std::fs::read_to_string(pstore.path()).unwrap();
        for leaked in [
            "old-pass-1",
            "ghp_0123456789abcdef0123456789abcdef01234567",
            "demo-pass-88",
            "name-pass-2",
            "demo-pass",
            "path-assign-3",
        ] {
            assert!(!pdisk.contains(leaked), "leaked {leaked:?} on disk: {pdisk}");
        }
        let all = pstore.list(None, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].schedule_name, "Nightly PASSWORD=…");
        assert_eq!(all[1].worktree_path.as_deref(), Some("/tmp/https:/…@forge.test/repo"));
    }
}
