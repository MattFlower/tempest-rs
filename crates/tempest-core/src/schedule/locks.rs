//! Cross-process file locks for Scheduled Work:
//!
//! - [`ScheduleLock`]: non-blocking exclusive lock per schedule id so two
//!   invocations of `tempest schedule run <id>` never overlap.
//! - [`ConcurrencyGateLock`]: short-lived blocking lock around checking the
//!   active scheduled-agent count and launching a new one, so two schedules
//!   firing at the exact same minute cannot both slip past `maxConcurrentRuns`.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Paths;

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

/// Exclusive per-schedule overlap lock. Released automatically on drop.
pub struct ScheduleLock {
    _file: File,
    path: PathBuf,
}

impl ScheduleLock {
    /// Try to acquire the lock for `schedule_id` without waiting.
    /// Returns `Ok(None)` if another process currently holds it.
    pub fn try_acquire(paths: &Paths, schedule_id: &str) -> std::io::Result<Option<Self>> {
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

/// Short-lived exclusive gate around counting live scheduled runs and starting
/// a new one, preventing races when several launchd jobs fire at the same minute.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_lock_blocks_overlapping_acquire_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let first = ScheduleLock::try_acquire(&paths, "sched-a").unwrap();
        assert!(first.is_some());
        // A second acquire while held reports busy (`None`).
        assert!(ScheduleLock::try_acquire(&paths, "sched-a").unwrap().is_none());
        // A different schedule is independent.
        assert!(ScheduleLock::try_acquire(&paths, "sched-b").unwrap().is_some());
        drop(first);
        // Once dropped, it can be acquired again.
        assert!(ScheduleLock::try_acquire(&paths, "sched-a").unwrap().is_some());
    }

    #[test]
    fn concurrency_gate_times_out_when_held_and_succeeds_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let held = ConcurrencyGateLock::acquire(&paths, Duration::from_millis(200)).unwrap();
        assert!(held.is_some());
        let blocked = ConcurrencyGateLock::acquire(&paths, Duration::from_millis(60)).unwrap();
        assert!(blocked.is_none());
        drop(held);
        let acquired = ConcurrencyGateLock::acquire(&paths, Duration::from_millis(200)).unwrap();
        assert!(acquired.is_some());
    }
}
