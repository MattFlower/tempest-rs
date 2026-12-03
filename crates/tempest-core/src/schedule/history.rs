//! Run history for Scheduled Work: append-only JSONL under
//! `<data_dir>/schedules/history.jsonl`, locked across processes and capped
//! to a bounded tail so it never grows unboundedly.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::Paths;

/// Maximum number of run records retained on disk.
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

/// Persistent run history store backed by `schedules/history.jsonl`.
#[derive(Clone, Debug)]
pub struct HistoryStore {
    file: PathBuf,
    max_records: usize,
}

impl HistoryStore {
    pub fn of(paths: &Paths) -> Self {
        Self { file: paths.schedule_history_file(), max_records: MAX_HISTORY_RECORDS }
    }

    pub fn with_max_records(paths: &Paths, max_records: usize) -> Self {
        Self { file: paths.schedule_history_file(), max_records: max_records.max(1) }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Append one record under an exclusive file lock, trimming old entries
    /// past `max_records`.
    pub fn append(&self, record: &RunRecord) -> std::io::Result<()> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.file)?;
        file.lock()?;

        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let mut lines: Vec<String> = text
            .lines()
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
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    /// Read all parseable run records, newest first. Unknown fields are
    /// tolerated and corrupted lines are skipped.
    pub fn list(&self, schedule_id: Option<&str>, limit: Option<usize>) -> Vec<RunRecord> {
        let Ok(text) = std::fs::read_to_string(&self.file) else {
            return Vec::new();
        };
        let mut records: Vec<RunRecord> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<RunRecord>(line).ok())
            .filter(|record| schedule_id.is_none_or(|id| record.schedule_id == id))
            .collect();
        records.reverse();
        if let Some(limit) = limit {
            records.truncate(limit);
        }
        records
    }

    /// The most recent `scheduled_for` epoch ms for `schedule_id` among
    /// non-skipped scheduled/catch-up runs, used for at-most-once catch-up.
    pub fn last_scheduled_slot_ms(&self, schedule_id: &str) -> Option<u64> {
        self.list(Some(schedule_id), None)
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
            .max()
    }

    /// The most recent run record for `schedule_id`, if any.
    pub fn latest_for(&self, schedule_id: &str) -> Option<RunRecord> {
        self.list(Some(schedule_id), Some(1)).into_iter().next()
    }
}

#[cfg(test)]
mod tests {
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
    fn history_appends_caps_and_tolerates_unknown_fields() {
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

        // Corrupt line and unknown field are tolerated.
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
}
