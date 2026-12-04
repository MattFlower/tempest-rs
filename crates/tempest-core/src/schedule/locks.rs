//! Cross-process file locks and capacity reservations for Scheduled Work:
//!
//! - [`ScheduleLock`]: non-blocking exclusive lock per schedule id so two
//!   invocations of `tempest schedule run <id>` never overlap. Enforces strict
//!   schedule-id validation at the lock boundary.
//! - [`ConcurrencyGateLock`]: short-lived blocking lock held ONLY while checking
//!   active terminals + reservations and creating a new [`SlotReservation`],
//!   never across slow worktree creation or prepare scripts.
//! - [`SlotReservation`]: exclusive per-run reservation lock held while a run
//!   is preparing its worktree and launching its agent, automatically released
//!   when the run launches, fails, or crashes.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::Paths;
use crate::schedule::{validate_schedule_id, write_private_atomic};

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn validate_lock_token(id: &str) -> std::io::Result<()> {
    validate_schedule_id(id)
        .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
}

/// Exclusive per-schedule overlap lock. Released automatically on drop.
pub struct ScheduleLock {
    _file: File,
    path: PathBuf,
}

impl ScheduleLock {
    /// Try to acquire the lock for `schedule_id` without waiting.
    /// Returns `Ok(None)` if another process currently holds it.
    /// Rejects invalid / path-like schedule IDs before touching the filesystem.
    pub fn try_acquire(paths: &Paths, schedule_id: &str) -> std::io::Result<Option<Self>> {
        validate_lock_token(schedule_id)?;
        let path = paths.schedule_locks_dir().join(format!("{schedule_id}.lock"));
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file, path })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(err),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScheduleLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

/// Short-lived exclusive gate around counting active runs + reservations and
/// claiming a new [`SlotReservation`].
pub struct ConcurrencyGateLock {
    _file: File,
}

impl ConcurrencyGateLock {
    /// Acquire the gate lock, polling up to `timeout`.
    pub fn acquire(paths: &Paths, timeout: Duration) -> std::io::Result<Option<Self>> {
        let path = paths.schedule_locks_dir().join("concurrency.lock");
        let file = open_lock_file(&path)?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(Self { _file: file })),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
        }
    }
}

impl Drop for ConcurrencyGateLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

fn reservations_dir(paths: &Paths) -> PathBuf {
    paths.schedules_dir().join("reservations")
}

/// An in-flight concurrency slot held outside [`ConcurrencyGateLock`] while
/// worktree creation, prepare scripts, and `control.launch` run. Dropping the
/// reservation releases the `flock` and removes the file.
pub struct SlotReservation {
    _file: File,
    path: PathBuf,
}

impl SlotReservation {
    /// Claim a reservation lock for `run_id` (must be called while holding
    /// [`ConcurrencyGateLock`]).
    pub fn acquire(paths: &Paths, run_id: &str) -> std::io::Result<Self> {
        validate_lock_token(run_id)?;
        let path = reservations_dir(paths).join(format!("{run_id}.lock"));
        let file = open_lock_file(&path)?;
        file.try_lock().map_err(|err| match err {
            std::fs::TryLockError::WouldBlock => {
                std::io::Error::new(std::io::ErrorKind::WouldBlock, "reservation already held")
            }
            std::fs::TryLockError::Error(e) => e,
        })?;
        Ok(Self { _file: file, path })
    }

    /// Snapshot run IDs of active reservations held by live processes, cleaning
    /// up stale unlocked reservation files from crashed processes. Propagates
    /// real filesystem/enumeration errors so admission fails closed instead of
    /// silently treating an unreadable reservations directory as zero.
    ///
    /// Must be called while holding [`ConcurrencyGateLock`] and BEFORE querying
    /// `herdr-core` terminals so a reservation-to-terminal handoff can never
    /// fall through a gap.
    pub fn active_run_ids(paths: &Paths) -> std::io::Result<Vec<String>> {
        let dir = reservations_dir(paths);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut active = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("lock") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let file = match OpenOptions::new().write(true).open(&path) {
                Ok(file) => file,
                // A concurrent runner may have just unlinked its reservation after launching.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            match file.try_lock() {
                Ok(()) => {
                    // Nobody holds this lock -> stale file from a dead process; clean up.
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    active.push(stem.to_owned());
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
        }
        Ok(active)
    }
}

/// Union active in-flight reservation run IDs with active scheduled terminals
/// (by `SCHEDULE_RUN` label, falling back to terminal ID when unlabeled) so a
/// run that has already launched its terminal while still releasing its
/// reservation is counted exactly once, and snapshotting reservations before
/// terminals never under-counts a handoff.
pub fn count_unique_active_runs(
    reserved_run_ids: &[String],
    active_terminal_runs: &[(Option<String>, String)],
) -> usize {
    let mut unique = HashSet::with_capacity(reserved_run_ids.len() + active_terminal_runs.len());
    for run_id in reserved_run_ids {
        unique.insert(format!("run:{run_id}"));
    }
    for (run_id, terminal_id) in active_terminal_runs {
        match run_id {
            Some(rid) if !rid.is_empty() => {
                unique.insert(format!("run:{rid}"));
            }
            _ => {
                unique.insert(format!("terminal:{terminal_id}"));
            }
        }
    }
    unique.len()
}

/// Store-wide ledger (`schedules/active-runs.json`) mapping active `run_id` ->
/// `herdr-core` session name, maintained under [`ConcurrencyGateLock`].
///
/// Keeping session routing per active run (independent of `schedules.json`)
/// ensures removing a schedule while its agent is still running never causes
/// other schedules in the store to lose track of that live peer core.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRunLedger {
    #[serde(default)]
    pub runs: BTreeMap<String, String>,
}

impl ActiveRunLedger {
    fn path(paths: &Paths) -> PathBuf {
        paths.schedules_dir().join("active-runs.json")
    }

    /// Load the ledger strictly: missing file yields an empty ledger; any I/O
    /// or parse error propagates so admission fails closed.
    pub fn load(paths: &Paths) -> std::io::Result<Self> {
        let path = Self::path(paths);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        serde_json::from_slice(&bytes).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Corrupted active-runs ledger {}: {err}", path.display()),
            )
        })
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        write_private_atomic(&Self::path(paths), &bytes)
    }

    /// Distinct session names referenced by currently tracked active runs.
    pub fn sessions(&self) -> Vec<String> {
        let mut out: Vec<String> = self.runs.values().cloned().collect();
        out.sort();
        out.dedup();
        out
    }

    /// Retain only entries whose `run_id` is still present in `live_run_ids`.
    /// Returns `true` if any stale entries were removed.
    pub fn prune(&mut self, live_run_ids: &HashSet<String>) -> bool {
        let before = self.runs.len();
        self.runs.retain(|run_id, _| live_run_ids.contains(run_id));
        self.runs.len() != before
    }
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = self._file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_lock_blocks_overlapping_acquire_and_rejects_invalid_ids() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        // Path traversal / invalid IDs are refused before touching disk.
        let err = ScheduleLock::try_acquire(&paths, "../escape").err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!dir.path().join("escape.lock").exists());

        let first = ScheduleLock::try_acquire(&paths, "sched-a").unwrap();
        assert!(first.is_some());
        assert!(ScheduleLock::try_acquire(&paths, "sched-a").unwrap().is_none());
        assert!(ScheduleLock::try_acquire(&paths, "sched-b").unwrap().is_some());
        drop(first);
        assert!(ScheduleLock::try_acquire(&paths, "sched-a").unwrap().is_some());
    }

    #[test]
    fn concurrency_gate_and_slot_reservations_track_active_and_clean_stale() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let held = ConcurrencyGateLock::acquire(&paths, Duration::from_millis(200)).unwrap();
        assert!(held.is_some());
        let blocked = ConcurrencyGateLock::acquire(&paths, Duration::from_millis(60)).unwrap();
        assert!(blocked.is_none());
        drop(held);

        // Create a stale unlocked reservation file simulating a crashed run.
        let stale = reservations_dir(&paths).join("run-stale.lock");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "").unwrap();

        let r1 = SlotReservation::acquire(&paths, "run-1").unwrap();
        let r2 = SlotReservation::acquire(&paths, "run-2").unwrap();
        let mut active = SlotReservation::active_run_ids(&paths).unwrap();
        active.sort();
        assert_eq!(active, vec!["run-1", "run-2"]);
        assert!(!stale.exists(), "stale reservation cleaned up");

        // Union deduplicates a run that appears in BOTH reservations and live terminals.
        assert_eq!(
            count_unique_active_runs(
                &active,
                &[(Some("run-1".into()), "term-1".into()), (Some("run-3".into()), "term-3".into()),]
            ),
            3
        );
        // Unlabeled terminal falls back to terminal ID.
        assert_eq!(count_unique_active_runs(&active, &[(None, "term-legacy".into())]), 3);

        drop(r1);
        assert_eq!(SlotReservation::active_run_ids(&paths).unwrap(), vec!["run-2"]);
        drop(r2);
        assert!(SlotReservation::active_run_ids(&paths).unwrap().is_empty());

        // Enumeration error propagates instead of silently returning empty.
        std::fs::remove_dir_all(reservations_dir(&paths)).unwrap();
        std::fs::write(reservations_dir(&paths), "not a directory").unwrap();
        assert!(SlotReservation::active_run_ids(&paths).is_err());
    }
}
