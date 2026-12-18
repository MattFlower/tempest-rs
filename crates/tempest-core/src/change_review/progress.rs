//! Live cross-process progress and report listing for Change Review.
//!
//! A review may run in a separate process (`tempest mcp` or `tempest review`)
//! or on a background thread in the app. Writing its current stage atomically
//! under `change-reviews/running/<id>.json` (mode `0600`) lets the app's
//! sidebar and Change Reviews screen show real-time progress regardless of
//! how the review was started.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::{REVIEWS_DIR, ReviewReport, reviews_dir, valid_id};
use crate::config::{Paths, write_atomic_private_under};

pub(super) const RUNNING_DIR: &str = "running";

/// A progress file whose heartbeat is older than this is treated as abandoned
/// even if its PID was reused by another process.
const STALE_AFTER_MS: u64 = 45 * 60 * 1000;

fn running_dir(paths: &Paths) -> PathBuf {
    reviews_dir(paths).join(RUNNING_DIR)
}

/// Which stage of the Change Review pipeline is currently running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStage {
    Collecting,
    Reviewing,
    Pairing,
    Checking,
    CheckingReading,
    WeighingHarm,
    Saving,
}

impl ReviewStage {
    /// Short user-facing label for the current stage.
    pub fn label(self) -> &'static str {
        match self {
            Self::Collecting => "Collecting diff",
            Self::Reviewing => "Running reviewers",
            Self::Pairing => "Comparing findings",
            Self::Checking => "Verifying findings",
            Self::CheckingReading => "Checking request readings",
            Self::WeighingHarm => "Ordering Ask first items",
            Self::Saving => "Saving report",
        }
    }

    /// 0-based index into the 4 high-level pipeline phases:
    /// 0 = Diff, 1 = Review, 2 = Pair, 3 = Check.
    pub fn phase_index(self) -> usize {
        match self {
            Self::Collecting => 0,
            Self::Reviewing => 1,
            Self::Pairing => 2,
            Self::Checking | Self::CheckingReading | Self::WeighingHarm | Self::Saving => 3,
        }
    }
}

/// Execution state of one parallel reviewer or focused pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Pending,
    Running,
    Done,
    Failed,
}

/// Progress of a single reviewer (or the focused filter pass).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewerTaskProgress {
    pub label: String,
    pub state: TaskState,
    #[serde(default)]
    pub reported: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

/// Live state of an in-flight Change Review, persisted under
/// `change-reviews/running/<id>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewProgress {
    pub id: String,
    pub worktree: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub stage: ReviewStage,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub invoked_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub base_name: Option<String>,
    #[serde(default)]
    pub files_changed: usize,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
    #[serde(default)]
    pub reviewers: Vec<ReviewerTaskProgress>,
    #[serde(default)]
    pub check_total: usize,
    #[serde(default)]
    pub check_completed: usize,
    #[serde(default)]
    pub findings_so_far: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
}

impl ReviewProgress {
    /// Estimated completion fraction in `[0.05, 0.98]` for progress bars.
    pub fn progress_fraction(&self) -> f32 {
        match self.stage {
            ReviewStage::Collecting => 0.06,
            ReviewStage::Reviewing => {
                let total = self.reviewers.len().max(1) as f32;
                let done = self
                    .reviewers
                    .iter()
                    .filter(|task| matches!(task.state, TaskState::Done | TaskState::Failed))
                    .count() as f32;
                0.12 + 0.44 * (done / total)
            }
            ReviewStage::Pairing => 0.60,
            ReviewStage::Checking => {
                let total = self.check_total.max(1) as f32;
                let done = (self.check_completed.min(self.check_total)) as f32;
                0.65 + 0.20 * (done / total)
            }
            ReviewStage::CheckingReading => {
                let total = self.check_total.max(1) as f32;
                let done = (self.check_completed.min(self.check_total)) as f32;
                0.86 + 0.07 * (done / total)
            }
            ReviewStage::WeighingHarm => 0.94,
            ReviewStage::Saving => 0.98,
        }
    }

    /// Rounded percentage (0..=100) for display.
    pub fn percent(&self) -> u8 {
        (self.progress_fraction() * 100.0).round().clamp(0.0, 100.0) as u8
    }

    /// Human-readable source badge (`MCP`, `CLI`, `App`).
    pub fn source_label(&self) -> Option<&str> {
        match self.invoked_by.as_deref() {
            Some("mcp") => Some("MCP"),
            Some("cli") => Some("CLI"),
            Some("app") => Some("App"),
            Some(other) if !other.trim().is_empty() => Some(other),
            _ => None,
        }
    }
}

/// Normalize a worktree path for matching (resolving symlinks when possible
/// and trimming trailing slashes).
pub(crate) fn canonical_worktree_key(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    std::fs::canonicalize(trimmed)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.to_owned())
}

/// Whether two worktree paths refer to the same directory.
pub fn same_worktree(a: &str, b: &str) -> bool {
    let a_trim = a.trim_end_matches('/');
    let b_trim = b.trim_end_matches('/');
    if a_trim == b_trim {
        return true;
    }
    canonical_worktree_key(a_trim) == canonical_worktree_key(b_trim)
}

/// Whether a process with `pid` is currently alive on this machine.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill(pid, 0)` sends no signal and only checks process existence.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    // EPERM means the process exists even if we cannot signal it; ESRCH means gone.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(pid: u32) -> bool {
    pid != 0
}

/// Atomically persist an active review's progress file (mode `0600`).
pub fn save_progress(paths: &Paths, progress: &ReviewProgress) -> Result<(), String> {
    if !valid_id(&progress.id) {
        return Err(format!("'{}' is not a review's id.", progress.id));
    }
    let json = serde_json::to_vec_pretty(progress).map_err(|e| e.to_string())?;
    write_atomic_private_under(
        paths.root(),
        &[REVIEWS_DIR, RUNNING_DIR],
        &format!("{}.json", progress.id),
        &json,
    )
    .map(|_| ())
    .map_err(|e| format!("Review progress could not be saved: {e}"))
}

/// Return `true` only when every directory component from `paths.root()` down
/// through `change-reviews/running` is a real directory (never a symlink).
fn running_dir_is_private_no_symlink(paths: &Paths) -> bool {
    let reviews = reviews_dir(paths);
    let Ok(reviews_meta) = std::fs::symlink_metadata(&reviews) else {
        return false;
    };
    if !reviews_meta.file_type().is_dir() {
        return false;
    }
    let running = running_dir(paths);
    let Ok(running_meta) = std::fs::symlink_metadata(&running) else {
        return false;
    };
    running_meta.file_type().is_dir()
}

/// Remove an active review's progress file if it exists inside a non-symlink
/// `change-reviews/running` directory.
pub fn remove_progress(paths: &Paths, id: &str) {
    if !valid_id(id) || !running_dir_is_private_no_symlink(paths) {
        return;
    }
    let path = running_dir(paths).join(format!("{id}.json"));
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
        let _ = std::fs::remove_file(&path);
    }
}

/// List currently active (live) reviews, optionally filtered to a single worktree.
/// Stale progress files whose process has exited or exceeded the timeout are
/// cleaned up automatically.
pub fn list_active_reviews(paths: &Paths, worktree: Option<&str>) -> Vec<ReviewProgress> {
    if !running_dir_is_private_no_symlink(paths) {
        return Vec::new();
    }
    let dir = running_dir(paths);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let now = crate::time::now_ms();
    let filter_key = worktree.map(canonical_worktree_key);
    let mut active = Vec::new();
    for entry in entries.flatten() {
        // Never follow symlinked entries inside `running/`.
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(progress) = serde_json::from_slice::<ReviewProgress>(&bytes) else {
            continue;
        };
        let stale = now.saturating_sub(progress.updated_at_ms) > STALE_AFTER_MS;
        if stale || !pid_alive(progress.pid) {
            if running_dir_is_private_no_symlink(paths)
                && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file())
            {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if let Some(target) = &filter_key {
            let wt_matches = progress.worktree.trim_end_matches('/')
                == worktree.unwrap_or("").trim_end_matches('/')
                || canonical_worktree_key(&progress.worktree) == *target;
            if !wt_matches {
                continue;
            }
        }
        active.push(progress);
    }
    active.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then_with(|| a.id.cmp(&b.id)));
    active
}

/// List all saved review reports on disk, newest first, optionally filtered
/// to a single worktree.
pub fn list_reports(paths: &Paths, worktree: Option<&str>) -> Vec<ReviewReport> {
    let dir = reviews_dir(paths);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let filter_raw = worktree.map(|w| w.trim_end_matches('/'));
    let filter_key = worktree.map(canonical_worktree_key);
    let mut reports = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // Only top-level `<id>.json` files (exclude `.snapshot.json` and subdirectories).
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name.ends_with(".snapshot.json") {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(mut report) = serde_json::from_slice::<ReviewReport>(&bytes) else {
            continue;
        };
        if let (Some(raw), Some(key)) = (filter_raw, &filter_key) {
            let wt_raw = report.worktree.trim_end_matches('/');
            if wt_raw != raw && canonical_worktree_key(wt_raw) != *key {
                continue;
            }
        }
        super::sanitize_report_harm_why(&mut report);
        reports.push(report);
    }
    reports.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then_with(|| b.id.cmp(&a.id)));
    reports
}

/// All distinct worktree paths that have at least one saved or active review,
/// preserving the newest-activity order.
pub fn reviewed_worktrees(paths: &Paths) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for active in list_active_reviews(paths, None) {
        let key = canonical_worktree_key(&active.worktree);
        if seen.insert(key) {
            ordered.push(active.worktree);
        }
    }
    for report in list_reports(paths, None) {
        let key = canonical_worktree_key(&report.worktree);
        if seen.insert(key) {
            ordered.push(report.worktree);
        }
    }
    ordered
}

/// Thread-safe RAII progress writer used by [`super::run_review`].
/// Automatically removes the `running/<id>.json` file on drop (normal return,
/// error return, or panic).
pub(super) struct ProgressTracker {
    paths: Paths,
    state: Mutex<ReviewProgress>,
}

impl ProgressTracker {
    pub(super) fn start(
        paths: &Paths,
        id: String,
        worktree: &Path,
        invoked_by: Option<&str>,
    ) -> Self {
        let now = crate::time::now_ms();
        let canonical = std::fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
        let progress = ReviewProgress {
            id,
            worktree: canonical.to_string_lossy().into_owned(),
            pid: std::process::id(),
            started_at_ms: now,
            updated_at_ms: now,
            stage: ReviewStage::Collecting,
            invoked_by: invoked_by.map(str::to_owned),
            base_name: None,
            files_changed: 0,
            additions: 0,
            deletions: 0,
            reviewers: Vec::new(),
            check_total: 0,
            check_completed: 0,
            findings_so_far: 0,
            detail: Some("Collecting diff against base…".to_owned()),
        };
        let _ = save_progress(paths, &progress);
        Self { paths: paths.clone(), state: Mutex::new(progress) }
    }

    pub(super) fn update(&self, mutate: impl FnOnce(&mut ReviewProgress)) {
        if let Ok(mut guard) = self.state.lock() {
            mutate(&mut guard);
            guard.updated_at_ms = crate::time::now_ms();
            let _ = save_progress(&self.paths, &guard);
        }
    }
}

impl Drop for ProgressTracker {
    fn drop(&mut self) {
        if let Ok(guard) = self.state.lock() {
            remove_progress(&self.paths, &guard.id);
        }
    }
}
