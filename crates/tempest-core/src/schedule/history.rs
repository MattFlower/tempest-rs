//! Run history and durable per-schedule catch-up state for Scheduled Work.
//!
//! - Display history lives in `<data_dir>/schedules/history.jsonl`, updated
//!   atomically via temp-file + fsync + rename under `schedules/locks/history.lock`
//!   so concurrent readers never see a truncated or half-written file.
//! - Catch-up deduplication state lives in `<data_dir>/schedules/state/<id>.json`
//!   (written atomically under the per-schedule lock), independent of the
//!   bounded 500-record display history so high-frequency runs of other
//!   schedules can never evict another schedule's catch-up marker.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::Paths;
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

    /// Append one record atomically under `schedules/locks/history.lock`,
    /// publishing the updated file via temp-file + fsync + rename so concurrent
    /// readers never observe a truncated file.
    ///
    /// Returns an error on unreadable existing history (defaulting to empty
    /// ONLY on `NotFound`) and recovers intact UTF-8 lines bytewise so a
    /// single malformed byte never wipes older records.
    pub fn append(&self, record: &RunRecord) -> std::io::Result<()> {
        let lock_path = self.paths.schedule_locks_dir().join("history.lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let lock_file = opts.open(&lock_path)?;
        lock_file.lock()?;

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
            .map(str::to_owned)
            .collect();
        let encoded = serde_json::to_string(record).map_err(std::io::Error::other)?;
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

    /// Read all parseable run records, newest first. Unknown fields are
    /// tolerated and corrupted / invalid-UTF-8 lines are skipped bytewise
    /// without discarding intact records.
    pub fn list(&self, schedule_id: Option<&str>, limit: Option<usize>) -> Vec<RunRecord> {
        let Ok(bytes) = std::fs::read(&self.file) else {
            return Vec::new();
        };
        let mut records: Vec<RunRecord> = bytes
            .split(|&b| b == b'\n')
            .filter(|raw| !raw.is_empty())
            .filter_map(|raw| serde_json::from_slice::<RunRecord>(raw).ok())
            .filter(|record| schedule_id.is_none_or(|id| record.schedule_id == id))
            .collect();
        records.reverse();
        if let Some(limit) = limit {
            records.truncate(limit);
        }
        records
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
}
