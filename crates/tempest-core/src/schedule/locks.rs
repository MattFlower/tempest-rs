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

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Paths;
use crate::schedule::validate_schedule_id;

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

    /// Count active reservations held by live processes, cleaning up stale
    /// unlocked reservation files from crashed processes. Must be called while
    /// holding [`ConcurrencyGateLock`].
    pub fn count_active(paths: &Paths) -> usize {
        let dir = reservations_dir(paths);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return 0;
        };
        let mut active = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("lock") {
                continue;
            }
            let Ok(file) = OpenOptions::new().write(true).open(&path) else {
                continue;
            };
            match file.try_lock() {
                Ok(()) => {
                    // Nobody holds this lock -> stale file from a dead process; clean up.
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    active += 1;
                }
                Err(std::fs::TryLockError::Error(_)) => {}
            }
        }
        active
    }
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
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
        assert_eq!(SlotReservation::count_active(&paths), 2);
        assert!(!stale.exists(), "stale reservation cleaned up");

        drop(r1);
        assert_eq!(SlotReservation::count_active(&paths), 1);
        drop(r2);
        assert_eq!(SlotReservation::count_active(&paths), 0);
    }
}
