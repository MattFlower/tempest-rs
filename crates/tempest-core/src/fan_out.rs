//! Multi-agent fan-out: run one prompt across two to five agents in sibling
//! worktrees from the exact same base commit, remember the run, and decide
//! safely what "Keep this one" may offer to delete.
//!
//! Pure domain logic and persistence — no UI dependency.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::config::Paths;
use crate::redact::{
    CollectedSecrets, without_secrets_in_output_fields,
    without_secrets_in_output_fields_with_extra, without_secrets_in_output_with_extra,
    without_secrets_in_plain_path,
};
use crate::types::AgentKind;
use crate::vcs::BaseSpec;
use crate::worktree::is_valid_worktree_name;
use crate::worktree_include::WorktreeIncludeReport;

/// Minimum contestants allowed in one fan-out run.
pub const MIN_CONTESTANTS: usize = 2;

/// Maximum contestants allowed in one fan-out run.
pub const MAX_CONTESTANTS: usize = 5;

/// Default global cap on concurrently active agents (see [`counts_toward_agent_cap`])
/// when starting a fan-out run or picking up a Linear ticket.
pub const DEFAULT_MAX_CONCURRENT_AGENTS: usize = 8;

/// Maximum runs retained in `fan-out-runs.json`.
pub const MAX_STORED_RUNS: usize = 50;

/// Safety ceiling for non-self live PID entries in the reservation ledger
/// (guards against OS PID recycling after a crash; live owners also refresh via
/// `SlotReservationGuard::touch`).
const RESERVATION_STALE_PID_CEILING_MS: u64 = 24 * 60 * 60 * 1000;

/// Maximum JSON size accepted when reading private fan-out metadata files.
const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;
const MAX_LEDGER_BYTES: usize = 512 * 1024;

/// Maximum length of an auto-derived run name prefix.
const MAX_RUN_NAME_LEN: usize = 32;

/// Maximum length of a contestant slug component in a worktree name.
const MAX_CONTESTANT_SLUG_LEN: usize = 24;

/// Effective global concurrent-agent cap from `AppConfig::max_concurrent_agents`.
/// A configured cap below [`MIN_CONTESTANTS`] is respected (causing fan-out runs
/// to be refused rather than silently raising the user's cap).
pub fn effective_agent_cap(configured: Option<usize>) -> usize {
    configured.unwrap_or(DEFAULT_MAX_CONCURRENT_AGENTS)
}

/// Whether a live agent with this reported status word counts toward the
/// global concurrent-agent cap. Agents that are working or waiting at a prompt
/// count, and so does one that has reported nothing yet (just launched, or
/// without hooks). Idle and finished agents do not: they spend no quota until
/// someone sends them more work.
pub fn counts_toward_agent_cap(reported_state: Option<&str>) -> bool {
    matches!(reported_state, None | Some("working" | "blocked"))
}

/// Creation-specific filesystem identity of a worktree directory so revisiting
/// an old run after a directory was deleted and its name reused can never
/// delete the replacement worktree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeIdentity {
    pub dev: u64,
    pub ino: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ns: Option<u128>,
}

impl WorktreeIdentity {
    /// Capture identity from an already-opened directory's `fstat` metadata.
    pub fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        if !meta.file_type().is_dir() {
            return None;
        }
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);
        let created_ns = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());
        Some(Self { dev, ino, created_ns })
    }

    /// Capture the directory's current filesystem identity without following a
    /// final symlink.
    pub fn capture(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Self::from_metadata(&meta)
    }

    /// True only if `meta` (from `fstat` on an opened directory fd) matches this identity.
    pub fn matches_metadata(&self, meta: &std::fs::Metadata) -> bool {
        let Some(current) = Self::from_metadata(meta) else {
            return false;
        };
        if current.dev != self.dev || current.ino != self.ino {
            return false;
        }
        match (self.created_ns, current.created_ns) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// True only if `path` currently resolves to the exact same directory.
    pub fn matches(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        self.matches_metadata(&meta)
    }
}

/// One contestant requested for a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContestantSpec {
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ContestantSpec {
    pub fn new(agent: AgentKind, model: Option<String>, effort: Option<String>) -> Self {
        let clean = |s: Option<String>| s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        Self { agent, model: clean(model), effort: clean(effort) }
    }

    /// The default two contestants offered by the dialog.
    pub fn defaults() -> Vec<Self> {
        vec![Self::new(AgentKind::Claude, None, None), Self::new(AgentKind::Codex, None, None)]
    }

    /// Parse `agent[:model[:effort]]` as accepted by `tempest run fan-out --agent`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Agent specification cannot be empty".to_owned());
        }
        let mut parts = trimmed.splitn(3, ':');
        let kind_str = parts.next().unwrap_or_default().trim();
        let agent = AgentKind::parse(kind_str).ok_or_else(|| {
            format!(
                "Unsupported agent '{kind_str}'. Expected one of: claude, codex, pi, antigravity"
            )
        })?;
        let model = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let effort = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let spec = Self { agent, model, effort };
        spec.validate()?;
        Ok(spec)
    }

    /// Validate that optional model and effort cannot be misinterpreted as CLI flags
    /// or contain control characters.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(model) = &self.model
            && (model.starts_with('-') || model.chars().any(char::is_control))
        {
            return Err(format!("Invalid model name: '{model}'"));
        }
        if let Some(effort) = &self.effort
            && (effort.starts_with('-') || effort.chars().any(char::is_control))
        {
            return Err(format!("Invalid effort level: '{effort}'"));
        }
        Ok(())
    }

    /// Short human-readable label for a tab or comparison card.
    pub fn display_label(&self) -> String {
        let base = self.agent.default_label();
        match (&self.model, &self.effort) {
            (Some(model), Some(effort)) => format!("{base} ({model} · {effort})"),
            (Some(model), None) => format!("{base} ({model})"),
            (None, Some(effort)) => format!("{base} ({effort})"),
            (None, None) => base.to_owned(),
        }
    }

    /// Safe worktree-name suffix for this contestant (e.g. `claude`, `claude-opus`, `codex-gpt-5`).
    pub fn slug(&self) -> String {
        let mut raw = self.agent.as_str().to_owned();
        if let Some(model) = &self.model {
            let model_slug = sanitize_slug(model, 16);
            if !model_slug.is_empty() {
                raw.push('-');
                raw.push_str(&model_slug);
            }
        }
        sanitize_slug(&raw, MAX_CONTESTANT_SLUG_LEN)
    }
}

/// Errors raised while validating or planning a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FanOutError {
    #[error("Prompt cannot be empty")]
    EmptyPrompt,
    #[error("At least {MIN_CONTESTANTS} contestants are required (got {0})")]
    TooFewContestants(usize),
    #[error("At most {MAX_CONTESTANTS} contestants are allowed per run (got {0})")]
    TooManyContestants(usize),
    #[error("{0}")]
    InvalidContestant(String),
    #[error("Run name contains invalid characters: '{0}'")]
    InvalidRunName(String),
    #[error(
        "Starting {requested} agents would exceed the global limit of {cap} concurrent agents ({running} already active or reserved)"
    )]
    GlobalCapExceeded { running: usize, requested: usize, cap: usize },
    #[error("Could not coordinate capacity reservation: {0}")]
    ReservationFailed(String),
}

/// One planned contestant worktree, branch, and tab label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedContestant {
    pub spec: ContestantSpec,
    pub worktree_name: String,
    pub branch_name: String,
    pub tab_label: String,
}

/// A validated, collision-free plan for starting a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPlan {
    pub run_name: String,
    pub prompt: String,
    pub base: BaseSpec,
    pub contestants: Vec<PlannedContestant>,
}

/// Convert free-form text into a safe lowercase slug usable in worktree and branch names.
pub fn sanitize_slug(text: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    out
}

/// Derive a short, valid worktree-safe run name from a user-supplied name or prompt.
pub fn derive_run_name(explicit: Option<&str>, prompt: &str) -> Result<String, FanOutError> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if !is_valid_worktree_name(name) {
            return Err(FanOutError::InvalidRunName(name.to_owned()));
        }
        return Ok(name.to_owned());
    }
    let from_prompt = sanitize_slug(prompt, MAX_RUN_NAME_LEN);
    if from_prompt.is_empty() { Ok("fan-out".to_owned()) } else { Ok(from_prompt) }
}

/// Validate inputs, enforce caps, and compute unique worktree and branch names
/// for every contestant before touching disk or launching any agent.
#[allow(clippy::too_many_arguments)]
pub fn plan_run(
    prompt: &str,
    explicit_name: Option<&str>,
    base: BaseSpec,
    contestants: Vec<ContestantSpec>,
    existing_worktrees: &[String],
    existing_branches: &[String],
    running_agents: usize,
    max_concurrent_agents: Option<usize>,
) -> Result<RunPlan, FanOutError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(FanOutError::EmptyPrompt);
    }
    if contestants.len() < MIN_CONTESTANTS {
        return Err(FanOutError::TooFewContestants(contestants.len()));
    }
    if contestants.len() > MAX_CONTESTANTS {
        return Err(FanOutError::TooManyContestants(contestants.len()));
    }
    for spec in &contestants {
        spec.validate().map_err(FanOutError::InvalidContestant)?;
    }
    let cap = effective_agent_cap(max_concurrent_agents);
    if running_agents.saturating_add(contestants.len()) > cap {
        return Err(FanOutError::GlobalCapExceeded {
            running: running_agents,
            requested: contestants.len(),
            cap,
        });
    }

    let run_name = derive_run_name(explicit_name, prompt)?;

    // Track used names case-insensitively too, since macOS filesystems (APFS)
    // and git refs are often case-insensitive.
    let mut taken: HashSet<String> = existing_worktrees
        .iter()
        .chain(existing_branches.iter())
        .map(|name| name.to_ascii_lowercase())
        .collect();

    let raw_slugs: Vec<String> = contestants.iter().map(ContestantSpec::slug).collect();
    let mut slug_counts: BTreeMap<String, usize> = BTreeMap::new();
    for slug in &raw_slugs {
        *slug_counts.entry(slug.clone()).or_insert(0) += 1;
    }
    let mut slug_seen: BTreeMap<String, usize> = BTreeMap::new();

    let mut planned = Vec::with_capacity(contestants.len());
    for (spec, slug) in contestants.into_iter().zip(raw_slugs) {
        let ordinal = {
            let count = slug_seen.entry(slug.clone()).or_insert(0);
            *count += 1;
            *count
        };
        let needs_ordinal = slug_counts.get(&slug).copied().unwrap_or(0) > 1;
        let base_candidate = if needs_ordinal {
            format!("{run_name}-{slug}-{ordinal}")
        } else {
            format!("{run_name}-{slug}")
        };

        let mut candidate = base_candidate.clone();
        let mut suffix = 2usize;
        while taken.contains(&candidate.to_ascii_lowercase()) || !is_valid_worktree_name(&candidate)
        {
            candidate = format!("{base_candidate}-{suffix}");
            suffix += 1;
        }
        taken.insert(candidate.to_ascii_lowercase());

        let tab_label = if needs_ordinal {
            format!("{} #{ordinal}", spec.display_label())
        } else {
            spec.display_label()
        };

        planned.push(PlannedContestant {
            spec,
            branch_name: candidate.clone(),
            worktree_name: candidate,
            tab_label,
        });
    }

    Ok(RunPlan { run_name, prompt: prompt.to_owned(), base, contestants: planned })
}

// --- Private verified locking, bounded reads & 0600 atomic writes ---

#[cfg(unix)]
fn pinned_parent_and_leaf(dir: &Path) -> Option<(&Path, &std::ffi::OsStr)> {
    let leaf = dir.file_name()?;
    let parent = match dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Some((parent, leaf))
}

#[cfg(unix)]
fn open_verified_private_dir(dir: &Path, create: bool) -> std::io::Result<File> {
    open_verified_private_dir_in(libc::AT_FDCWD, dir, create)
}

#[cfg(unix)]
fn open_verified_private_dir_in(
    base_fd: libc::c_int,
    dir: &Path,
    create: bool,
) -> std::io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;

    let raw = if create {
        // Pin the parent directory (using `.` for a single-component relative
        // path) and create the leaf with `mkdirat(..., 0o700)` +
        // `openat(..., O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC)` so pathname
        // substitution can never redirect chmod to another directory.
        if let Some((parent, leaf)) = pinned_parent_and_leaf(dir) {
            if base_fd == libc::AT_FDCWD && parent != Path::new(".") && !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
            let c_parent = CString::new(parent.as_os_str().as_encoded_bytes()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Parent path contains NUL")
            })?;
            let raw_parent = unsafe {
                libc::openat(
                    base_fd,
                    c_parent.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if raw_parent < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let parent_file = unsafe { File::from_raw_fd(raw_parent) };
            let c_leaf = CString::new(leaf.as_encoded_bytes()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Dir name contains NUL")
            })?;
            let mk = unsafe { libc::mkdirat(parent_file.as_raw_fd(), c_leaf.as_ptr(), 0o700) };
            if mk < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(err);
                }
            }
            let raw_child = unsafe {
                libc::openat(
                    parent_file.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw_child < 0 {
                return Err(std::io::Error::last_os_error());
            }
            raw_child
        } else {
            let c_dir = CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Config directory contains NUL",
                )
            })?;
            let raw_dir = unsafe {
                libc::openat(
                    base_fd,
                    c_dir.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw_dir < 0 {
                return Err(std::io::Error::last_os_error());
            }
            raw_dir
        }
    } else {
        let c_dir = CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Config directory contains NUL")
        })?;
        let raw_dir = unsafe {
            libc::openat(
                base_fd,
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_dir < 0 {
            return Err(std::io::Error::last_os_error());
        }
        raw_dir
    };

    let dir_file = unsafe { File::from_raw_fd(raw) };
    let meta = dir_file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Config root is not a directory: {}", dir.display()),
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Config root is not owned by the current user: {}", dir.display()),
        ));
    }
    if (meta.mode() & 0o022) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Refusing to use shared group/world-writable config root: {}", dir.display()),
        ));
    }
    Ok(dir_file)
}

/// Ensure the Tempest data directory is verified owner-private and acquire an
/// advisory lock (exclusive or shared) on a verified regular, single-link,
/// owner-owned `0600` lock file opened relative to that directory descriptor.
#[cfg(unix)]
fn acquire_private_lock_mode(
    paths: &Paths,
    lock_name: &str,
    shared: bool,
    timeout: Duration,
) -> std::io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir_file = open_verified_private_dir(paths.root(), true)?;
    let c_name = CString::new(lock_name.as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid lock file name")
    })?;
    let euid = unsafe { libc::geteuid() };
    let deadline = Instant::now() + timeout;
    let mut inode_retries = 0u8;

    loop {
        let raw = unsafe {
            libc::openat(
                dir_file.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let lock_file = unsafe { File::from_raw_fd(raw) };
        let meta = lock_file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Lock path is not a regular file: {lock_name}"),
            ));
        }
        if meta.uid() != euid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Lock file is not owned by the current user: {lock_name}"),
            ));
        }
        if meta.nlink() != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Lock file has unexpected hard links: {lock_name}"),
            ));
        }
        lock_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;

        let locked = if shared { lock_file.try_lock_shared() } else { lock_file.try_lock() };
        if locked.is_ok() {
            // Confirm the directory entry still points to this exact lock inode.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::fstatat(
                    dir_file.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0
                && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                && st.st_uid == euid
                && st.st_nlink == 1
                && st.st_dev as u64 == meta.dev()
                && st.st_ino as u64 == meta.ino()
            {
                return Ok(lock_file);
            }
            // Lock inode was replaced while opening; release and retry briefly.
            inode_retries += 1;
            if inode_retries >= 5 && Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!("Could not acquire lock on {lock_name}"),
                ));
            }
            continue;
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!("Could not acquire lock on {lock_name}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(unix))]
fn acquire_private_lock_mode(
    paths: &Paths,
    lock_name: &str,
    shared: bool,
    timeout: Duration,
) -> std::io::Result<File> {
    let dir = paths.root();
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    let lock_path = dir.join(lock_name);
    let lock_file =
        OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
    let meta = lock_file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Lock path is not a regular file: {}", lock_path.display()),
        ));
    }
    let deadline = Instant::now() + timeout;
    loop {
        let locked = if shared { lock_file.try_lock_shared() } else { lock_file.try_lock() };
        if locked.is_ok() {
            return Ok(lock_file);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!("Could not acquire lock on {lock_name}"),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(crate) fn acquire_private_lock(paths: &Paths, lock_name: &str) -> std::io::Result<File> {
    acquire_private_lock_mode(paths, lock_name, false, Duration::from_secs(2))
}

/// [`acquire_private_lock`] without waiting: `WouldBlock` when it is held.
pub(crate) fn try_acquire_private_lock(paths: &Paths, lock_name: &str) -> std::io::Result<File> {
    acquire_private_lock_mode(paths, lock_name, false, Duration::ZERO)
}

fn worktree_archive_lock_name(worktree_path: &str) -> String {
    let canonical = std::fs::canonicalize(worktree_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| worktree_path.to_owned());
    format!(".worktree-archive-{}.lock", crate::worktree::stable_id(&canonical))
}

/// Acquire an exclusive cross-process per-worktree archive lock for
/// `worktree_path`. Held by Keep Phase 2 across final agent verification and
/// directory removal so any in-flight `Control::launch` finishes first and no
/// new launch can start while the worktree is being deleted.
pub fn acquire_worktree_archive_lock(paths: &Paths, worktree_path: &str) -> std::io::Result<File> {
    acquire_private_lock_mode(
        paths,
        &worktree_archive_lock_name(worktree_path),
        false,
        Duration::from_secs(2),
    )
}

/// How long a launch waits for the per-worktree archive lock before deciding
/// the worktree is being deleted. Not zero: a lock released a moment ago can
/// still be held for a few milliseconds by a child another thread forked while
/// it was held (the descriptor is close-on-exec, so the copy lasts until that
/// child execs, longer on a busy machine). Keep holds it for far longer than
/// this while it deletes a worktree, so a real archive still refuses the launch.
pub const WORKTREE_LAUNCH_LOCK_WAIT: Duration = Duration::from_millis(500);

/// Shared acquisition of the per-worktree archive lock, used by
/// `Control::launch` so concurrent agent launches into the same worktree do not
/// block one another, while any launch into a worktree being archived fails
/// with `WouldBlock` after at most [`WORKTREE_LAUNCH_LOCK_WAIT`].
pub fn try_acquire_worktree_launch_lock(
    paths: &Paths,
    worktree_path: &str,
) -> std::io::Result<File> {
    acquire_private_lock_mode(
        paths,
        &worktree_archive_lock_name(worktree_path),
        true,
        WORKTREE_LAUNCH_LOCK_WAIT,
    )
}

/// Read up to `max_bytes` from a verified regular owner-owned file inside a
/// verified owner-private directory using `openat(..., O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)`
/// so a symlink or FIFO can never redirect reads or hang app initialization.
/// Returns `Ok(None)` when the file or directory does not exist (`NotFound`).
#[cfg(unix)]
pub(crate) fn read_private_file_bounded(
    dir: &Path,
    file_name: &str,
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;

    let dir_file = match open_verified_private_dir(dir, false) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let c_name = CString::new(file_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid file name"))?;
    let raw = unsafe {
        libc::openat(
            dir_file.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(err);
    }
    let mut file = unsafe { File::from_raw_fd(raw) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to read non-regular file: {file_name}"),
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("File is not owned by the current user: {file_name}"),
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{file_name} exceeds maximum size ({max_bytes} bytes)"),
        ));
    }
    let mut buf = Vec::new();
    (&mut file).take((max_bytes as u64).saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{file_name} exceeds maximum size ({max_bytes} bytes)"),
        ));
    }
    Ok(Some(buf))
}

#[cfg(not(unix))]
pub(crate) fn read_private_file_bounded(
    dir: &Path,
    file_name: &str,
    max_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let path = dir.join(file_name);
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to read non-regular file: {file_name}"),
        ));
    }
    let mut buf = Vec::new();
    (&mut file).take((max_bytes as u64).saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{file_name} exceeds maximum size ({max_bytes} bytes)"),
        ));
    }
    Ok(Some(buf))
}

/// Write `bytes` atomically to `dir/file_name` with mode `0600` using
/// directory-relative `openat(..., O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC)`
/// and `renameat` inside a verified owner-private directory.
#[cfg(unix)]
pub(crate) fn write_private_atomic(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::PermissionsExt;

    let dir_file = open_verified_private_dir(dir, true)?;
    let euid = unsafe { libc::geteuid() };
    let c_target = CString::new(file_name.as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid target file name")
    })?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_rc = unsafe {
        libc::fstatat(dir_file.as_raw_fd(), c_target.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
    };
    if stat_rc == 0 {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Refusing to overwrite non-regular file: {file_name}"),
            ));
        }
        if st.st_uid != euid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing to overwrite file not owned by current user: {file_name}"),
            ));
        }
    }

    let tmp_name = format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4());
    let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid temp file name")
    })?;
    let raw = unsafe {
        libc::openat(
            dir_file.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(raw) };
    let write_res = (|| -> std::io::Result<()> {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        unsafe { libc::unlinkat(dir_file.as_raw_fd(), c_tmp.as_ptr(), 0) };
        return Err(err);
    }
    let rename_rc = unsafe {
        libc::renameat(
            dir_file.as_raw_fd(),
            c_tmp.as_ptr(),
            dir_file.as_raw_fd(),
            c_target.as_ptr(),
        )
    };
    if rename_rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::unlinkat(dir_file.as_raw_fd(), c_tmp.as_ptr(), 0) };
        return Err(err);
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn write_private_atomic(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
    }
    let target = dir.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && !meta.file_type().is_file()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to overwrite non-regular file: {}", target.display()),
        ));
    }
    let temp = dir.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new().create_new(true).write(true).open(&temp)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

// --- Cross-process capacity reservation ledger ---

const RESERVATIONS_FILE: &str = ".fan-out-reservations.json";
const RESERVATIONS_LOCK: &str = ".fan-out-reservations.lock";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReservationEntry {
    id: String,
    pid: u32,
    slots: usize,
    #[serde(default)]
    updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReservationLedger {
    #[serde(default)]
    entries: Vec<ReservationEntry>,
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        err == libc::EPERM
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn reservation_is_live(entry: &ReservationEntry, now: u64) -> bool {
    if entry.slots == 0 || !pid_is_alive(entry.pid) {
        return false;
    }
    if entry.pid == std::process::id() {
        return true;
    }
    // Keep foreign live-PID reservations for the owner's lifetime (supporting
    // arbitrarily slow prepare scripts), with a 24h ceiling against PID reuse.
    now.saturating_sub(entry.updated_at_ms) <= RESERVATION_STALE_PID_CEILING_MS
}

fn load_reservations_strict(paths: &Paths) -> std::io::Result<ReservationLedger> {
    let Some(bytes) = read_private_file_bounded(paths.root(), RESERVATIONS_FILE, MAX_LEDGER_BYTES)?
    else {
        return Ok(ReservationLedger::default());
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Corrupt reservation ledger (refusing to bypass cap): {e}"),
        )
    })
}

/// RAII reservation of concurrent-agent slots across Tempest processes (app and
/// CLI). Dropping releases any unconsumed slots automatically so failed or
/// cancelled launches never leak capacity.
pub struct SlotReservationGuard {
    paths: Paths,
    id: String,
    remaining: usize,
}

impl SlotReservationGuard {
    /// Refresh the reservation's heartbeat timestamp (call around long prepare
    /// scripts to keep the lease fresh).
    pub fn touch(&self) {
        if self.remaining == 0 {
            return;
        }
        let _ = update_reservation_slots(&self.paths, &self.id, self.remaining);
    }

    /// Release one reserved slot right after its agent actually launches (and
    /// is now counted among live terminals).
    pub fn consume_one(&mut self) {
        if self.remaining == 0 {
            return;
        }
        self.remaining -= 1;
        let _ = update_reservation_slots(&self.paths, &self.id, self.remaining);
    }

    /// Release all remaining reserved slots immediately.
    pub fn release(&mut self) {
        if self.remaining == 0 {
            return;
        }
        self.remaining = 0;
        let _ = update_reservation_slots(&self.paths, &self.id, 0);
    }
}

impl Drop for SlotReservationGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn update_reservation_slots(paths: &Paths, id: &str, remaining: usize) -> std::io::Result<()> {
    let _lock = acquire_private_lock(paths, RESERVATIONS_LOCK)?;
    let now = crate::time::now_ms();
    let mut ledger = load_reservations_strict(paths)?;
    ledger.entries.retain(|e| reservation_is_live(e, now));
    if remaining == 0 {
        ledger.entries.retain(|e| e.id != id);
    } else if let Some(entry) = ledger.entries.iter_mut().find(|e| e.id == id) {
        entry.slots = remaining;
        entry.updated_at_ms = now;
    }
    let bytes = serde_json::to_vec_pretty(&ledger).map_err(std::io::Error::other)?;
    write_private_atomic(paths.root(), RESERVATIONS_FILE, &bytes)
}

/// Atomically sample live agents and reserve `requested` concurrent-agent slots
/// across processes under the reservation transaction lock before creating
/// worktrees or launching agents. Because `sample_live` runs while the lock is
/// held, concurrent callers cannot race on stale live counts.
pub fn reserve_agent_slots<F>(
    paths: &Paths,
    requested: usize,
    max_concurrent_agents: Option<usize>,
    sample_live: F,
) -> Result<SlotReservationGuard, FanOutError>
where
    F: FnOnce() -> Result<usize, String>,
{
    let cap = effective_agent_cap(max_concurrent_agents);
    let _lock = acquire_private_lock(paths, RESERVATIONS_LOCK)
        .map_err(|e| FanOutError::ReservationFailed(e.to_string()))?;
    let running_agents = sample_live().map_err(FanOutError::ReservationFailed)?;
    let now = crate::time::now_ms();
    let mut ledger = load_reservations_strict(paths)
        .map_err(|e| FanOutError::ReservationFailed(e.to_string()))?;
    ledger.entries.retain(|e| reservation_is_live(e, now));

    let reserved_elsewhere: usize =
        ledger.entries.iter().fold(0usize, |acc, e| acc.saturating_add(e.slots));
    let total_occupied = running_agents.saturating_add(reserved_elsewhere);
    if total_occupied.saturating_add(requested) > cap {
        return Err(FanOutError::GlobalCapExceeded { running: total_occupied, requested, cap });
    }

    let id = uuid::Uuid::new_v4().to_string();
    ledger.entries.push(ReservationEntry {
        id: id.clone(),
        pid: std::process::id(),
        slots: requested,
        updated_at_ms: now,
    });
    let bytes = serde_json::to_vec_pretty(&ledger)
        .map_err(|e| FanOutError::ReservationFailed(e.to_string()))?;
    write_private_atomic(paths.root(), RESERVATIONS_FILE, &bytes)
        .map_err(|e| FanOutError::ReservationFailed(e.to_string()))?;

    Ok(SlotReservationGuard { paths: paths.clone(), id, remaining: requested })
}

// --- Persistent run record ---

/// One contestant's recorded identity inside a [`FanOutRun`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanOutContestant {
    pub id: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub worktree_id: String,
    pub worktree_name: String,
    pub worktree_path: String,
    pub branch_name: String,
    /// Creation-specific filesystem identity of the worktree directory so
    /// path reuse cannot target a replacement worktree for deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_identity: Option<WorktreeIdentity>,
    /// On an SSH host, the clone there that the worktree was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_error: Option<String>,
    /// `.worktreeinclude` copy/skip report recorded when this contestant's worktree was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_include: Option<WorktreeIncludeReport>,
}

impl FanOutContestant {
    /// Scrub sign-ins, tokens, and other secrets from `prepare_error` and
    /// `launch_error` in place (sharing discovered secret values across both
    /// fields so bare repetitions in the sibling field are masked too).
    /// Returns `true` if either field changed.
    pub fn redact_secrets(&mut self) -> bool {
        self.redact_secrets_with_extra(&CollectedSecrets::default())
    }

    /// Like [`Self::redact_secrets`], also masking bare copies of secrets
    /// already collected while scrubbing an earlier field (such as a failed
    /// prepare script), plus any credentials embedded in `worktree_path`.
    pub fn redact_secrets_with_extra(&mut self, extra: &CollectedSecrets) -> bool {
        let mut fields: Vec<&mut String> = Vec::with_capacity(2);
        if let Some(err) = self.prepare_error.as_mut() {
            fields.push(err);
        }
        if let Some(err) = self.launch_error.as_mut() {
            fields.push(err);
        }
        let mut changed = without_secrets_in_output_fields_with_extra(&mut fields, extra);
        let clean_path = without_secrets_in_plain_path(&self.worktree_path);
        if clean_path != self.worktree_path {
            self.worktree_path = clean_path;
            changed = true;
        }
        let clean_id = without_secrets_in_plain_path(&self.worktree_id);
        if clean_id != self.worktree_id {
            self.worktree_id = clean_id;
            changed = true;
        }
        changed
    }

    pub fn display_label(&self) -> String {
        ContestantSpec::new(self.agent, self.model.clone(), self.effort.clone()).display_label()
    }

    /// True if the recorded worktree still exists AND matches its creation
    /// identity (when recorded). Legacy records without `worktree_identity`
    /// remain viewable via directory existence, whereas destructive operations
    /// MUST call [`Self::has_verified_identity_on_disk`].
    pub fn worktree_matches_on_disk(&self) -> bool {
        let path = Path::new(&self.worktree_path);
        match &self.worktree_identity {
            Some(identity) => identity.matches(path),
            None => std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir()),
        }
    }

    /// True ONLY when `worktree_identity` was positively recorded AND matches
    /// the directory currently at `worktree_path`. Required for destructive
    /// "Keep this one" cleanup and verified diff reads.
    pub fn has_verified_identity_on_disk(&self) -> bool {
        let path = Path::new(&self.worktree_path);
        self.worktree_identity.as_ref().is_some_and(|identity| identity.matches(path))
    }
}

/// One multi-agent fan-out run remembered by Tempest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanOutRun {
    pub id: String,
    pub name: String,
    pub repo_id: String,
    pub repo_path: String,
    pub repo_name: String,
    pub prompt: String,
    pub base_label: String,
    pub base_commit: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_worktree_path: Option<String>,
    #[serde(default)]
    pub contestants: Vec<FanOutContestant>,
}

/// One `.worktreeinclude` path that another contestant copied, which this
/// contestant did not copy, together with any recorded skip reason (such as
/// `"destination already exists"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotCopiedIncludeFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Callout for one contestant that did not copy ignored files that at least
/// one sibling contestant copied during the same fan-out run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContestantIncludeDiscrepancy {
    pub contestant_id: String,
    pub contestant_label: String,
    pub worktree_name: String,
    pub not_copied: Vec<NotCopiedIncludeFile>,
}

impl FanOutRun {
    /// Scrub secrets from run paths (`repo_path`, `kept_worktree_path`) and
    /// every contestant's `prepare_error`, `launch_error`, and `worktree_path`
    /// in place, sharing discovered secret values across all contestants in the
    /// run. Returns `true` if any field changed.
    pub fn redact_secrets(&mut self) -> bool {
        self.redact_secrets_with_extra(&CollectedSecrets::default())
    }

    /// Like [`Self::redact_secrets`], also masking bare copies of secrets
    /// already collected while scrubbing earlier stages across this fan-out run
    /// (such as an earlier contestant's prepare script or transport error).
    pub fn redact_secrets_with_extra(&mut self, extra: &CollectedSecrets) -> bool {
        let mut changed = false;
        let clean_repo = without_secrets_in_plain_path(&self.repo_path);
        if clean_repo != self.repo_path {
            self.repo_path = clean_repo;
            changed = true;
        }
        if let Some(kept) = self.kept_worktree_path.as_mut() {
            let clean_kept = without_secrets_in_plain_path(kept);
            if clean_kept != *kept {
                *kept = clean_kept;
                changed = true;
            }
        }
        let mut fields: Vec<&mut String> = Vec::with_capacity(self.contestants.len() * 2);
        for contestant in &mut self.contestants {
            if let Some(err) = contestant.prepare_error.as_mut() {
                fields.push(err);
            }
            if let Some(err) = contestant.launch_error.as_mut() {
                fields.push(err);
            }
        }
        if without_secrets_in_output_fields_with_extra(&mut fields, extra) {
            changed = true;
        }
        for contestant in &mut self.contestants {
            let clean_path = without_secrets_in_plain_path(&contestant.worktree_path);
            if clean_path != contestant.worktree_path {
                contestant.worktree_path = clean_path;
                changed = true;
            }
            let clean_id = without_secrets_in_plain_path(&contestant.worktree_id);
            if clean_id != contestant.worktree_id {
                contestant.worktree_id = clean_id;
                changed = true;
            }
        }
        changed
    }

    /// Re-redact every contestant's `prepare_error` and `launch_error` from
    /// their original un-cross-redacted text in `raw_errors` using `extra`, so
    /// a later contestant revealing a longer overlapping secret cannot leave a
    /// suffix behind from an earlier pass.
    pub fn redact_secrets_from_raw(
        &mut self,
        raw_errors: &[(Option<String>, Option<String>)],
        extra: &CollectedSecrets,
    ) -> bool {
        let before = self.clone();
        for (contestant, (raw_prepare, raw_launch)) in self.contestants.iter_mut().zip(raw_errors) {
            contestant.prepare_error = raw_prepare.clone();
            contestant.launch_error = raw_launch.clone();
        }
        self.redact_secrets_with_extra(extra);
        *self != before
    }

    /// Clone of this run with contestant `prepare_error` and `launch_error`
    /// withheld, for intermediate per-contestant checkpoints during a fan-out
    /// run so an un-cross-redacted diagnostic is never written to disk before
    /// later contestants have contributed their collected secrets.
    pub fn without_contestant_errors(&self) -> Self {
        let mut copy = self.clone();
        for contestant in &mut copy.contestants {
            contestant.prepare_error = None;
            contestant.launch_error = None;
        }
        copy
    }

    /// Format uncertain-launch warnings for contestants whose launch may have
    /// succeeded, applying `extra` across the entire formatted entry (including
    /// `worktree_name`).
    pub fn uncertain_launch_warnings(
        &self,
        may_be_running: &[bool],
        extra: &CollectedSecrets,
    ) -> Vec<String> {
        self.contestants
            .iter()
            .zip(may_be_running)
            .filter_map(|(saved, &uncertain)| {
                if !uncertain {
                    return None;
                }
                let clean_err = saved.launch_error.as_deref()?;
                let entry = format!("{}: {clean_err}", saved.worktree_name);
                Some(without_secrets_in_output_with_extra(&entry, extra))
            })
            .collect()
    }

    /// Short form of the base commit hash for display (UTF-8 char-boundary safe).
    pub fn short_base_commit(&self) -> String {
        self.base_commit.chars().take(8).collect()
    }

    /// True if any contestant recorded `.worktreeinclude` copied files, skipped
    /// entries, or a limit warning.
    pub fn has_any_include_activity(&self) -> bool {
        self.contestants.iter().any(|c| c.worktree_include.as_ref().is_some_and(|r| !r.is_empty()))
    }

    /// Sorted list of ignored files that at least one other contestant in this
    /// run copied, which `contestants[contestant_index]` did not copy, paired
    /// with any skip reason recorded for that path.
    pub fn uncopied_include_files(&self, contestant_index: usize) -> Vec<NotCopiedIncludeFile> {
        let Some(target) = self.contestants.get(contestant_index) else {
            return Vec::new();
        };
        let mut all_copied: BTreeSet<&str> = BTreeSet::new();
        for c in &self.contestants {
            if let Some(report) = &c.worktree_include {
                for path in &report.copied {
                    all_copied.insert(path.as_str());
                }
            }
        }
        if all_copied.is_empty() {
            return Vec::new();
        }
        let mine: BTreeSet<&str> = target
            .worktree_include
            .as_ref()
            .map(|r| r.copied.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let skipped_reasons: BTreeMap<&str, &str> = target
            .worktree_include
            .as_ref()
            .map(|r| r.skipped.iter().map(|e| (e.path.as_str(), e.reason.as_str())).collect())
            .unwrap_or_default();
        all_copied
            .difference(&mine)
            .map(|&path| NotCopiedIncludeFile {
                path: path.to_owned(),
                reason: skipped_reasons.get(path).map(|&r| r.to_owned()),
            })
            .collect()
    }

    /// Every contestant in this run that did not copy one or more
    /// `.worktreeinclude` files that at least one sibling contestant copied.
    pub fn include_discrepancies(&self) -> Vec<ContestantIncludeDiscrepancy> {
        self.contestants
            .iter()
            .enumerate()
            .filter_map(|(idx, c)| {
                let not_copied = self.uncopied_include_files(idx);
                (!not_copied.is_empty()).then(|| ContestantIncludeDiscrepancy {
                    contestant_id: c.id.clone(),
                    contestant_label: c.display_label(),
                    worktree_name: c.worktree_name.clone(),
                    not_copied,
                })
            })
            .collect()
    }
}

/// Persistent collection of fan-out runs (`fan-out-runs.json`).
/// Tolerant of missing or corrupt files on read, and fails closed on corrupt
/// files during write mutations so prior history is never silently wiped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanOutStore {
    #[serde(default)]
    pub runs: Vec<FanOutRun>,
}

const RUNS_LOCK: &str = ".fan-out-runs.lock";

fn scrub_store_json(value: &mut serde_json::Value) -> bool {
    let Some(runs) = value.get_mut("runs").and_then(serde_json::Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for run in runs {
        if let Some(run_obj) = run.as_object_mut() {
            for path_key in ["repoPath", "keptWorktreePath"] {
                if let Some(serde_json::Value::String(path)) = run_obj.get_mut(path_key) {
                    let clean = without_secrets_in_plain_path(path);
                    if clean != *path {
                        *path = clean;
                        changed = true;
                    }
                }
            }
        }
        let Some(contestants) =
            run.get_mut("contestants").and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        let mut entries: Vec<(usize, &'static str, String)> = Vec::new();
        for (idx, contestant) in contestants.iter().enumerate() {
            let Some(obj) = contestant.as_object() else {
                continue;
            };
            for key in ["prepareError", "launchError"] {
                if let Some(serde_json::Value::String(s)) = obj.get(key) {
                    entries.push((idx, key, s.clone()));
                }
            }
        }
        let mut fields: Vec<&mut String> = entries.iter_mut().map(|(_, _, s)| s).collect();
        if without_secrets_in_output_fields(&mut fields) {
            for (idx, key, clean) in entries {
                if let Some(obj) = contestants[idx].as_object_mut() {
                    obj.insert(key.to_owned(), serde_json::Value::String(clean));
                }
            }
            changed = true;
        }
        for contestant in contestants {
            let Some(obj) = contestant.as_object_mut() else {
                continue;
            };
            for path_key in ["worktreePath", "worktreeId"] {
                if let Some(serde_json::Value::String(path)) = obj.get_mut(path_key) {
                    let clean = without_secrets_in_plain_path(path);
                    if clean != *path {
                        *path = clean;
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

impl FanOutStore {
    /// Scrub secrets from every stored run in place. Returns `true` if any
    /// field changed.
    pub fn redact_secrets(&mut self) -> bool {
        let mut changed = false;
        for run in &mut self.runs {
            if run.redact_secrets() {
                changed = true;
            }
        }
        changed
    }

    /// Read and parse `fan-out-runs.json` without acquiring `RUNS_LOCK` or
    /// rewriting disk, returning the redacted store alongside whether any
    /// loaded record contained unredacted secrets.
    fn load_strict_raw(paths: &Paths) -> std::io::Result<(Self, bool)> {
        let Some(bytes) =
            read_private_file_bounded(paths.root(), "fan-out-runs.json", MAX_STORE_BYTES)?
        else {
            return Ok((Self::default(), false));
        };
        let mut store: Self = serde_json::from_slice(&bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Corrupt fan-out-runs.json (refusing to overwrite): {e}"),
            )
        })?;
        let dirty = store.redact_secrets();
        Ok((store, dirty))
    }

    /// Rewrite `fan-out-runs.json` atomically while `RUNS_LOCK` is held,
    /// scrubbing only `prepareError` and `launchError` fields in place so
    /// unknown keys survive and runs are never evicted on read.
    fn scrub_on_disk_locked(paths: &Paths) -> std::io::Result<()> {
        let Some(bytes) =
            read_private_file_bounded(paths.root(), "fan-out-runs.json", MAX_STORE_BYTES)?
        else {
            return Ok(());
        };
        // Refuse to rewrite corrupt files.
        let _: Self = serde_json::from_slice(&bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Corrupt fan-out-runs.json (refusing to overwrite): {e}"),
            )
        })?;
        let mut value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        if !scrub_store_json(&mut value) {
            return Ok(());
        }
        let encoded = match serde_json::to_vec_pretty(&value) {
            Ok(pretty) if pretty.len() <= MAX_STORE_BYTES => pretty,
            Ok(_) => {
                let compact = serde_json::to_vec(&value).map_err(std::io::Error::other)?;
                if compact.len() > MAX_STORE_BYTES {
                    return Ok(());
                }
                compact
            }
            Err(err) => return Err(std::io::Error::other(err)),
        };
        write_private_atomic(paths.root(), "fan-out-runs.json", &encoded)
    }

    fn scrub_on_disk(paths: &Paths) -> std::io::Result<()> {
        let _lock = acquire_private_lock(paths, RUNS_LOCK)?;
        Self::scrub_on_disk_locked(paths)
    }

    /// Lenient read for display: missing or unparseable files yield an empty store.
    pub fn load(paths: &Paths) -> Self {
        Self::load_strict(paths).unwrap_or_default()
    }

    /// Fallible read used before mutations: returns empty ONLY when the file
    /// does not exist (`NotFound`), refuses symlinks/FIFOs/foreign files via
    /// bounded nonblocking `openat`, returns an error on corrupt JSON so a
    /// malformed file never wipes existing run history, and redacts any secrets
    /// in `prepareError` / `launchError` (scrubbing older files on disk
    /// best-effort).
    pub fn load_strict(paths: &Paths) -> std::io::Result<Self> {
        let (store, dirty) = Self::load_strict_raw(paths)?;
        if dirty {
            let _ = Self::scrub_on_disk(paths);
        }
        Ok(store)
    }

    /// Save atomically with `0600` permissions to `fan-out-runs.json`,
    /// enforcing the same `MAX_STORE_BYTES` budget that [`Self::load_strict`]
    /// requires so a write can never publish an unreadable file. Older runs are
    /// trimmed under retention if needed (updating `self.runs` to match what
    /// was persisted); if even a single run exceeds the budget, the write fails
    /// before replacing existing history.
    pub fn save(&mut self, paths: &Paths) -> std::io::Result<()> {
        self.save_with_budget(paths, MAX_STORE_BYTES, None)
    }

    fn save_with_budget(
        &mut self,
        paths: &Paths,
        max_bytes: usize,
        pinned_run_id: Option<&str>,
    ) -> std::io::Result<()> {
        let mut candidate = self.clone();
        candidate.redact_secrets();
        let bytes = loop {
            let encoded = serde_json::to_vec_pretty(&candidate).map_err(std::io::Error::other)?;
            if encoded.len() <= max_bytes {
                break encoded;
            }
            // Trim the oldest non-pinned run (runs are stored newest first).
            let evict_idx =
                candidate.runs.iter().rposition(|run| pinned_run_id != Some(run.id.as_str()));
            if candidate.runs.len() > 1
                && let Some(idx) = evict_idx
            {
                candidate.runs.remove(idx);
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Fan-out run record exceeds maximum store size ({} > {max_bytes} bytes); existing history preserved",
                        encoded.len()
                    ),
                ));
            }
        };
        write_private_atomic(paths.root(), "fan-out-runs.json", &bytes)?;
        self.runs = candidate.runs;
        Ok(())
    }

    /// Insert or update a run at the front (newest first), trimming to [`MAX_STORED_RUNS`].
    pub fn add_run(&mut self, run: FanOutRun) {
        self.runs.retain(|existing| existing.id != run.id);
        self.runs.insert(0, run);
        self.runs.truncate(MAX_STORED_RUNS);
    }

    /// Record which contestant's worktree was chosen via "Keep this one".
    pub fn mark_kept(&mut self, run_id: &str, worktree_path: &str) -> bool {
        if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
            run.kept_worktree_path = Some(worktree_path.to_owned());
            return true;
        }
        false
    }

    /// Remove a run record by id (does not touch worktrees on disk).
    pub fn remove_run(&mut self, run_id: &str) -> bool {
        let before = self.runs.len();
        self.runs.retain(|r| r.id != run_id);
        self.runs.len() != before
    }

    /// Find the newest run that owns `worktree_path`, if any.
    pub fn run_for_worktree(&self, worktree_path: &str) -> Option<&FanOutRun> {
        self.runs
            .iter()
            .find(|run| run.contestants.iter().any(|c| c.worktree_path == worktree_path))
    }

    /// Find a run by its id.
    pub fn find(&self, run_id: &str) -> Option<&FanOutRun> {
        self.runs.iter().find(|r| r.id == run_id)
    }

    /// Acquire a verified private cross-process lock and strictly reload the
    /// store, returning the held lock guard alongside the reloaded store.
    /// Holding the guard serializes final Keep verification and teardown
    /// against any concurrent `mark_kept` from another window or CLI process.
    pub fn read_locked(paths: &Paths) -> std::io::Result<(File, Self)> {
        let lock = acquire_private_lock(paths, RUNS_LOCK)?;
        let (store, dirty) = Self::load_strict_raw(paths)?;
        if dirty {
            let _ = Self::scrub_on_disk_locked(paths);
        }
        Ok((lock, store))
    }

    /// Acquire a verified private cross-process lock, strictly reload, apply
    /// `mutate`, and save atomically with `0600` permissions. Refuses to
    /// overwrite a corrupt `fan-out-runs.json`. The returned store reflects the
    /// exact persisted state (including any retention trimming).
    pub fn update_locked<F>(paths: &Paths, mutate: F) -> std::io::Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        Self::update_locked_with_budget(paths, MAX_STORE_BYTES, None, mutate)
    }

    fn update_locked_with_budget<F>(
        paths: &Paths,
        max_bytes: usize,
        pinned_run_id: Option<&str>,
        mutate: F,
    ) -> std::io::Result<Self>
    where
        F: FnOnce(&mut Self),
    {
        let _lock = acquire_private_lock(paths, RUNS_LOCK)?;
        let (mut store, _dirty) = Self::load_strict_raw(paths)?;
        mutate(&mut store);
        store.save_with_budget(paths, max_bytes, pinned_run_id)?;
        Ok(store)
    }

    /// Insert or update a run safely across processes, pinning the inserted run
    /// against budget trimming.
    pub fn append_run(paths: &Paths, run: FanOutRun) -> std::io::Result<Self> {
        let pinned_id = run.id.clone();
        Self::update_locked_with_budget(paths, MAX_STORE_BYTES, Some(&pinned_id), |store| {
            store.add_run(run);
        })
    }

    /// Checkpoint an in-progress run under lock: merges new contestants into
    /// the existing record while preserving any concurrent `kept_worktree_path`
    /// selection, does not resurrect a run that the user removed after the
    /// initial checkpoint (`is_initial = false`), and pins the checkpointed run
    /// so retention trimming never silently drops an active run.
    pub fn checkpoint_run(
        paths: &Paths,
        run: FanOutRun,
        is_initial: bool,
    ) -> std::io::Result<Self> {
        Self::checkpoint_run_with_budget(paths, run, is_initial, MAX_STORE_BYTES)
    }

    fn checkpoint_run_with_budget(
        paths: &Paths,
        run: FanOutRun,
        is_initial: bool,
        max_bytes: usize,
    ) -> std::io::Result<Self> {
        let pinned_id = run.id.clone();
        Self::update_locked_with_budget(paths, max_bytes, Some(&pinned_id), |store| {
            if let Some(existing) = store.runs.iter_mut().find(|r| r.id == run.id) {
                for contestant in run.contestants {
                    if let Some(slot) =
                        existing.contestants.iter_mut().find(|c| c.id == contestant.id)
                    {
                        *slot = contestant;
                    } else {
                        existing.contestants.push(contestant);
                    }
                }
            } else if is_initial {
                store.add_run(run);
            }
        })
    }
}

// --- "Keep this one" cleanup policy ---

/// Live state of one sibling contestant's worktree evaluated for cleanup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContestantCleanupInput {
    pub worktree_path: String,
    pub worktree_name: String,
    /// Whether the worktree still exists in Tempest / on disk.
    pub exists: bool,
    /// Whether the directory on disk still matches the contestant's recorded
    /// creation identity (`false` means the path was deleted and reused).
    pub identity_matches: bool,
    /// The repository's main/default checkout must never be deleted.
    pub is_default: bool,
    /// Names of any worktrees nested inside this directory.
    pub holds_nested: Vec<String>,
    /// True if any live agent in this worktree is working, awaiting input, or
    /// running without activity hooks (unknown live state).
    pub agent_busy: bool,
    /// True if any built-in editor tab in this worktree has unsaved changes.
    pub has_unsaved_editors: bool,
    /// `Some(true)` = uncommitted changes present; `Some(false)` = clean;
    /// `None` = could not be determined (fail closed: warn and require confirmation).
    pub has_uncommitted: Option<bool>,
}

/// Decision for one sibling contestant's worktree when keeping another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CleanupDisposition {
    /// May be offered to the user through the standard archive/delete confirmation
    /// dialog (never deleted silently).
    Eligible {
        /// True when the worktree has uncommitted work (or its status could not be
        /// read), so the confirmation must explicitly warn about discarding changes.
        needs_dirty_confirmation: bool,
        /// True when uncommitted-change detection failed (fail-closed warning).
        uncommitted_unknown: bool,
    },
    /// Already removed (or replaced by a different directory at the same path);
    /// nothing to delete.
    AlreadyGone,
    /// Must NOT be offered for deletion right now (e.g., busy/live unknown agent
    /// or unsaved editor buffers).
    Blocked { reason: String },
}

/// One entry in a [`KeepCleanupPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeepCleanupItem {
    pub worktree_path: String,
    pub worktree_name: String,
    pub disposition: CleanupDisposition,
}

/// Complete cleanup evaluation when keeping one contestant of a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeepCleanupPlan {
    pub kept_worktree_path: String,
    pub items: Vec<KeepCleanupItem>,
}

impl KeepCleanupPlan {
    /// Worktrees that may be offered for user-confirmed deletion.
    pub fn eligible(&self) -> Vec<&KeepCleanupItem> {
        self.items
            .iter()
            .filter(|item| matches!(item.disposition, CleanupDisposition::Eligible { .. }))
            .collect()
    }

    /// Worktrees that are blocked from deletion (with reasons).
    pub fn blocked(&self) -> Vec<(&KeepCleanupItem, &str)> {
        self.items
            .iter()
            .filter_map(|item| match &item.disposition {
                CleanupDisposition::Blocked { reason } => Some((item, reason.as_str())),
                _ => None,
            })
            .collect()
    }
}

/// Decide what "Keep this one" may offer to delete among sibling contestants.
///
/// Rules:
/// - Never includes `kept_worktree_path`.
/// - Already-deleted worktrees or replaced directories (`!identity_matches`) are
///   marked [`CleanupDisposition::AlreadyGone`].
/// - Default worktree, worktrees holding nested worktrees, worktrees with a
///   busy/unknown-activity live agent, and worktrees with unsaved built-in editor
///   buffers are always [`CleanupDisposition::Blocked`] (never offered).
/// - Worktrees with uncommitted changes (or unknown clean state) require explicit
///   dirty confirmation (`needs_dirty_confirmation = true`).
/// - Clean worktrees are eligible, and callers still route them through the
///   existing Archive/Delete confirmation dialog (never silently).
pub fn plan_keep_cleanup(
    kept_worktree_path: &str,
    contestants: &[ContestantCleanupInput],
) -> KeepCleanupPlan {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for entry in contestants {
        if entry.worktree_path == kept_worktree_path || !seen.insert(entry.worktree_path.as_str()) {
            continue;
        }
        let disposition = if !entry.exists || !entry.identity_matches {
            CleanupDisposition::AlreadyGone
        } else if entry.is_default {
            CleanupDisposition::Blocked { reason: "Cannot delete the default worktree.".to_owned() }
        } else if !entry.holds_nested.is_empty() {
            CleanupDisposition::Blocked {
                reason: format!(
                    "Holds nested worktrees ({}). Delete those first.",
                    entry.holds_nested.join(", ")
                ),
            }
        } else if entry.agent_busy {
            CleanupDisposition::Blocked {
                reason: "Agent is still busy or running without status hooks. Wait for it to finish or stop it first.".to_owned(),
            }
        } else if entry.has_unsaved_editors {
            CleanupDisposition::Blocked {
                reason: "Has unsaved editor buffers. Save or close them first.".to_owned(),
            }
        } else {
            match entry.has_uncommitted {
                Some(false) => CleanupDisposition::Eligible {
                    needs_dirty_confirmation: false,
                    uncommitted_unknown: false,
                },
                Some(true) => CleanupDisposition::Eligible {
                    needs_dirty_confirmation: true,
                    uncommitted_unknown: false,
                },
                None => CleanupDisposition::Eligible {
                    needs_dirty_confirmation: true,
                    uncommitted_unknown: true,
                },
            }
        };
        items.push(KeepCleanupItem {
            worktree_path: entry.worktree_path.clone(),
            worktree_name: entry.worktree_name.clone(),
            disposition,
        });
    }
    KeepCleanupPlan { kept_worktree_path: kept_worktree_path.to_owned(), items }
}

/// Files modified by at least two contestants, mapping `relative_path -> contestant indices`.
/// Useful for offering a side-by-side comparison of two contestants' edits to the same file.
pub fn shared_changed_files(per_contestant: &[Vec<String>]) -> Vec<(String, Vec<usize>)> {
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, files) in per_contestant.iter().enumerate() {
        for file in files {
            let list = by_file.entry(file.clone()).or_default();
            if list.last().copied() != Some(index) {
                list.push(index);
            }
        }
    }
    by_file.into_iter().filter(|(_, indices)| indices.len() >= 2).collect()
}

/// Read up to `max_bytes` from a repository-relative file inside `worktree_path`
/// by opening `worktree_path` with `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`,
/// optionally verifying `expected_identity` on that exact directory descriptor,
/// and walking every component with `openat(..., O_NOFOLLOW | O_CLOEXEC)` before
/// validating `fstat` + bounded read on the opened file descriptor.
///
/// Returns `Ok(None)` if the file does not exist (`ENOENT`), `Err` on identity
/// mismatch, symlink traversal, non-regular files (FIFOs/devices/directories),
/// or oversized files.
#[cfg(unix)]
pub fn read_worktree_bytes_verified(
    worktree_path: &Path,
    expected_identity: Option<&WorktreeIdentity>,
    relative: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let rel = Path::new(relative);
    if relative.is_empty() || rel.is_absolute() {
        return Err(format!("Invalid relative path: {relative}"));
    }
    let mut components: Vec<CString> = Vec::new();
    for comp in rel.components() {
        let std::path::Component::Normal(part) = comp else {
            return Err(format!("Invalid relative path: {relative}"));
        };
        let c = CString::new(part.as_encoded_bytes())
            .map_err(|_| format!("Invalid relative path: {relative}"))?;
        components.push(c);
    }
    if components.is_empty() {
        return Err(format!("Invalid relative path: {relative}"));
    }

    let c_root = CString::new(worktree_path.as_os_str().as_encoded_bytes())
        .map_err(|_| "Invalid worktree path".to_owned())?;
    let raw_root = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_root < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("Worktree unavailable: {err}"));
    }
    let root_file = unsafe { File::from_raw_fd(raw_root) };
    let root_meta = root_file.metadata().map_err(|e| format!("Worktree unavailable: {e}"))?;
    if !root_meta.file_type().is_dir() {
        return Err("Worktree root is not a directory".to_owned());
    }
    if let Some(expected) = expected_identity
        && !expected.matches_metadata(&root_meta)
    {
        return Err(
            "Worktree directory identity changed; refusing to read file for comparison.".to_owned()
        );
    }
    let mut dir_fd: OwnedFd = root_file.into();

    let last_idx = components.len() - 1;
    for comp in &components[..last_idx] {
        let next = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                comp.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(None);
            }
            return Err(format!("Could not traverse {relative}: {err}"));
        }
        dir_fd = unsafe { OwnedFd::from_raw_fd(next) };
    }

    let raw_file = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            components[last_idx].as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_file < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(format!("Could not open {relative}: {err}"));
    }
    let mut file = unsafe { File::from_raw_fd(raw_file) };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("Not a regular file: {relative}"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!("{relative} is too large to diff ({} bytes)", meta.len()));
    }
    let mut buf = Vec::new();
    (&mut file)
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max_bytes {
        return Err(format!("{relative} is too large to diff (> {max_bytes} bytes)"));
    }
    Ok(Some(buf))
}

#[cfg(not(unix))]
pub fn read_worktree_bytes_verified(
    worktree_path: &Path,
    expected_identity: Option<&WorktreeIdentity>,
    relative: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(expected) = expected_identity
        && !expected.matches(worktree_path)
    {
        return Err(
            "Worktree directory identity changed; refusing to read file for comparison.".to_owned()
        );
    }
    let rel = Path::new(relative);
    if relative.is_empty()
        || rel.is_absolute()
        || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("Invalid relative path: {relative}"));
    }
    let root = worktree_path.canonicalize().map_err(|e| format!("Worktree unavailable: {e}"))?;
    let target = root.join(rel);
    if !target.exists() {
        return Ok(None);
    }
    let canonical = target.canonicalize().map_err(|e| format!("Could not open {relative}: {e}"))?;
    if !canonical.starts_with(&root) {
        return Err(format!("Path escapes worktree: {relative}"));
    }
    let mut file = File::open(&canonical).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err(format!("Not a regular file: {relative}"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!("{relative} is too large to diff ({} bytes)", meta.len()));
    }
    let mut buf = Vec::new();
    (&mut file)
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max_bytes {
        return Err(format!("{relative} is too large to diff (> {max_bytes} bytes)"));
    }
    Ok(Some(buf))
}

/// Read up to `max_bytes` from a repository-relative file inside `worktree_path`
/// without following symlinks at the root or any path component.
pub fn read_worktree_bytes_nofollow(
    worktree_path: &Path,
    relative: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    read_worktree_bytes_verified(worktree_path, None, relative, max_bytes)
}

/// Read a repository-relative text file safely inside `worktree_path` for
/// side-by-side comparison, verifying `expected_identity` on the opened root fd.
pub fn read_worktree_file_for_diff_verified(
    worktree_path: &Path,
    expected_identity: &WorktreeIdentity,
    relative: &str,
) -> Result<String, String> {
    const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
    let Some(bytes) = read_worktree_bytes_verified(
        worktree_path,
        Some(expected_identity),
        relative,
        MAX_DIFF_BYTES,
    )?
    else {
        return Ok(String::new());
    };
    if bytes.contains(&0) {
        return Err(format!("{relative} appears to be a binary file"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read a repository-relative text file safely inside `worktree_path` for
/// side-by-side comparison.
pub fn read_worktree_file_for_diff(worktree_path: &Path, relative: &str) -> Result<String, String> {
    const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
    let Some(bytes) = read_worktree_bytes_nofollow(worktree_path, relative, MAX_DIFF_BYTES)? else {
        return Ok(String::new());
    };
    if bytes.contains(&0) {
        return Err(format!("{relative} appears to be a binary file"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathResolver;
    use crate::vcs::DIRTY_WORKTREE_ERROR;
    use crate::worktree::WorktreeManager;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn contestant_spec_parsing_covers_agent_model_and_effort() {
        assert_eq!(
            ContestantSpec::parse("claude").unwrap(),
            ContestantSpec::new(AgentKind::Claude, None, None)
        );
        assert_eq!(
            ContestantSpec::parse("claude:opus").unwrap(),
            ContestantSpec::new(AgentKind::Claude, Some("opus".into()), None)
        );
        assert_eq!(
            ContestantSpec::parse("codex:gpt-5.3-codex:high").unwrap(),
            ContestantSpec::new(
                AgentKind::Codex,
                Some("gpt-5.3-codex".into()),
                Some("high".into())
            )
        );
        assert_eq!(
            ContestantSpec::parse("pi::medium").unwrap(),
            ContestantSpec::new(AgentKind::Pi, None, Some("medium".into()))
        );
        assert_eq!(
            ContestantSpec::parse("antigravity:gemini-3-pro:low").unwrap(),
            ContestantSpec::new(
                AgentKind::Antigravity,
                Some("gemini-3-pro".into()),
                Some("low".into())
            )
        );

        assert!(ContestantSpec::parse("").is_err());
        assert!(ContestantSpec::parse("unknown").is_err());
        assert!(ContestantSpec::parse("claude:--bad-flag").is_err());
        assert!(ContestantSpec::parse("codex:gpt-5:-effort").is_err());
        assert!(ContestantSpec::parse("claude:bad\nmodel").is_err());
    }

    #[test]
    fn base_spec_cli_parsing_handles_trunk_head_and_refs() {
        assert_eq!(BaseSpec::parse_cli("trunk").unwrap(), BaseSpec::Trunk);
        assert_eq!(BaseSpec::parse_cli("TRUNK").unwrap(), BaseSpec::Trunk);
        assert_eq!(BaseSpec::parse_cli("head").unwrap(), BaseSpec::CurrentHead);
        assert_eq!(BaseSpec::parse_cli("HEAD").unwrap(), BaseSpec::CurrentHead);
        assert_eq!(
            BaseSpec::parse_cli("feature/auth").unwrap(),
            BaseSpec::Ref("feature/auth".into())
        );
        assert!(BaseSpec::parse_cli("").is_err());
        assert!(BaseSpec::parse_cli("--all").is_err());
    }

    #[test]
    fn plan_run_enforces_contestant_count_and_global_cap_including_cap_of_one() {
        let two = ContestantSpec::defaults();
        assert_eq!(
            plan_run("  ", None, BaseSpec::Trunk, two.clone(), &[], &[], 0, None),
            Err(FanOutError::EmptyPrompt)
        );
        assert_eq!(
            plan_run(
                "Fix bug",
                None,
                BaseSpec::Trunk,
                vec![ContestantSpec::new(AgentKind::Claude, None, None)],
                &[],
                &[],
                0,
                None,
            ),
            Err(FanOutError::TooFewContestants(1))
        );
        let six: Vec<ContestantSpec> =
            (0..6).map(|_| ContestantSpec::new(AgentKind::Claude, None, None)).collect();
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, six, &[], &[], 0, None),
            Err(FanOutError::TooManyContestants(6))
        );

        // Configured cap of 1 is honored (NOT raised to 2): a 2-agent run is refused.
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two.clone(), &[], &[], 0, Some(1)),
            Err(FanOutError::GlobalCapExceeded { running: 0, requested: 2, cap: 1 })
        );

        // Default cap 8: 7 running + 2 requested -> refused.
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two.clone(), &[], &[], 7, None),
            Err(FanOutError::GlobalCapExceeded { running: 7, requested: 2, cap: 8 })
        );
        // Custom cap 4: 2 running + 2 requested -> allowed; 3 running + 2 -> refused.
        assert!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two.clone(), &[], &[], 2, Some(4)).is_ok()
        );
        assert_eq!(
            plan_run("Fix bug", None, BaseSpec::Trunk, two, &[], &[], 3, Some(4)),
            Err(FanOutError::GlobalCapExceeded { running: 3, requested: 2, cap: 4 })
        );
    }

    #[test]
    fn only_busy_or_unreported_agents_count_toward_the_cap() {
        assert!(counts_toward_agent_cap(Some("working")));
        assert!(counts_toward_agent_cap(Some("blocked")));
        // Just launched, or an agent without hooks: assume it is busy.
        assert!(counts_toward_agent_cap(None));
        assert!(!counts_toward_agent_cap(Some("idle")));
        assert!(!counts_toward_agent_cap(Some("done")));
    }

    #[test]
    fn capacity_reservation_blocks_concurrent_overflow_and_releases_on_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let live_agents = Arc::new(AtomicUsize::new(0));

        // Caller A reserves 2 slots against cap 3 while live == 0.
        let mut first =
            reserve_agent_slots(&paths, 2, Some(3), || Ok(live_agents.load(Ordering::SeqCst)))
                .unwrap();

        // Concurrent caller B asking for 2 more against cap 3 is refused.
        let err =
            reserve_agent_slots(&paths, 2, Some(3), || Ok(live_agents.load(Ordering::SeqCst)))
                .err()
                .unwrap();
        assert_eq!(err, FanOutError::GlobalCapExceeded { running: 2, requested: 2, cap: 3 });

        // Caller A launches 2 real agents and consumes its reservations; live_agents becomes 2.
        live_agents.fetch_add(1, Ordering::SeqCst);
        first.consume_one();
        // Still 1 reserved + 1 live = 2 -> asking for 2 fails.
        assert!(
            reserve_agent_slots(&paths, 2, Some(3), || Ok(live_agents.load(Ordering::SeqCst)))
                .is_err()
        );
        live_agents.fetch_add(1, Ordering::SeqCst);
        first.consume_one();
        drop(first);

        // Even with zero ledger reservations left, sampling live inside the lock sees 2 live
        // agents and refuses a 2-slot reservation at cap 3 (closing the stale-snapshot race).
        let err =
            reserve_agent_slots(&paths, 2, Some(3), || Ok(live_agents.load(Ordering::SeqCst)))
                .err()
                .unwrap();
        assert_eq!(err, FanOutError::GlobalCapExceeded { running: 2, requested: 2, cap: 3 });

        // Once 1 live agent finishes (live == 1), a new 2-slot run fits (1 + 2 == 3).
        live_agents.store(1, Ordering::SeqCst);
        let second =
            reserve_agent_slots(&paths, 2, Some(3), || Ok(live_agents.load(Ordering::SeqCst)))
                .unwrap();
        second.touch();
        drop(second);

        // Corrupt reservation ledger fails closed rather than bypassing the global cap.
        std::fs::write(paths.root().join(RESERVATIONS_FILE), "corrupt{{{").unwrap();
        assert!(matches!(
            reserve_agent_slots(&paths, 2, Some(8), || Ok(0)),
            Err(FanOutError::ReservationFailed(_))
        ));
    }

    #[test]
    fn plan_run_derives_unique_valid_names_and_avoids_collisions() {
        let contestants = vec![
            ContestantSpec::new(AgentKind::Claude, Some("opus".into()), Some("high".into())),
            ContestantSpec::new(AgentKind::Claude, Some("sonnet".into()), None),
            ContestantSpec::new(AgentKind::Codex, None, None),
            ContestantSpec::new(AgentKind::Codex, None, None),
        ];
        let existing_wt = vec!["auth-fix-claude-opus".to_owned()];
        let existing_br = vec!["auth-fix-codex-1".to_owned()];

        let plan = plan_run(
            "Fix OAuth token refresh",
            Some("auth-fix"),
            BaseSpec::Trunk,
            contestants,
            &existing_wt,
            &existing_br,
            0,
            None,
        )
        .unwrap();

        assert_eq!(plan.run_name, "auth-fix");
        let names: Vec<&str> = plan.contestants.iter().map(|c| c.worktree_name.as_str()).collect();
        assert_eq!(
            names,
            [
                "auth-fix-claude-opus-2",
                "auth-fix-claude-sonnet",
                "auth-fix-codex-1-2",
                "auth-fix-codex-2",
            ]
        );
        for contestant in &plan.contestants {
            assert!(is_valid_worktree_name(&contestant.worktree_name));
            assert_eq!(contestant.worktree_name, contestant.branch_name);
        }
        let derived = plan_run(
            "Refactor the HTTP retry backoff!!",
            None,
            BaseSpec::CurrentHead,
            ContestantSpec::defaults(),
            &[],
            &[],
            0,
            None,
        )
        .unwrap();
        assert_eq!(derived.run_name, "refactor-the-http-retry-backoff");
        assert_eq!(derived.contestants[0].worktree_name, "refactor-the-http-retry-backoff-claude");
        assert_eq!(derived.contestants[1].worktree_name, "refactor-the-http-retry-backoff-codex");

        assert!(matches!(
            plan_run(
                "Prompt",
                Some("../bad"),
                BaseSpec::Trunk,
                ContestantSpec::defaults(),
                &[],
                &[],
                0,
                None,
            ),
            Err(FanOutError::InvalidRunName(_))
        ));
    }

    #[test]
    fn store_persists_privately_refuses_corrupt_overwrite_and_handles_utf8_commit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());

        assert!(FanOutStore::load(&paths).runs.is_empty());

        let run = FanOutRun {
            id: "run-1".into(),
            name: "my-run".into(),
            repo_id: "repo-1".into(),
            repo_path: "/nonexistent/repo".into(),
            repo_name: "repo".into(),
            prompt: "Secret prompt".into(),
            base_label: "main".into(),
            // Non-ASCII base commit must never panic in short_base_commit.
            base_commit: "αβγδεζηθικλμ".into(),
            created_at_ms: 1_700_000_000_000,
            kept_worktree_path: None,
            contestants: vec![FanOutContestant {
                host_repo: None,
                id: "c1".into(),
                agent: AgentKind::Claude,
                model: Some("opus".into()),
                effort: Some("high".into()),
                worktree_id: "wt1".into(),
                worktree_name: "my-run-claude".into(),
                worktree_path: "/definitely/deleted/worktree".into(),
                branch_name: "my-run-claude".into(),
                worktree_identity: None,
                agent_id: Some("agent-1".into()),
                prepare_error: None,
                launch_error: None,
                worktree_include: None,
            }],
        };
        assert_eq!(run.short_base_commit(), "αβγδεζηθ");

        let store = FanOutStore::append_run(&paths, run.clone()).unwrap();
        assert_eq!(store.runs.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                std::fs::metadata(paths.fan_out_runs_file()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "fan-out-runs.json must be mode 0600");
        }

        // Corrupt file loads empty leniently for display, but REFUSES locked mutation so history is not wiped.
        std::fs::write(paths.fan_out_runs_file(), "not json{{{").unwrap();
        assert!(FanOutStore::load(&paths).runs.is_empty());
        assert!(FanOutStore::append_run(&paths, run.clone()).is_err());
        assert_eq!(std::fs::read_to_string(paths.fan_out_runs_file()).unwrap(), "not json{{{");

        // Checkpoint preserves concurrent `kept_worktree_path` and never resurrects a removed run.
        let cp_dir = tempfile::tempdir().unwrap();
        let cp_paths = Paths::new(cp_dir.path());
        FanOutStore::checkpoint_run(&cp_paths, run.clone(), true).unwrap();
        FanOutStore::update_locked(&cp_paths, |s| {
            assert!(s.mark_kept(&run.id, "/definitely/deleted/worktree"));
        })
        .unwrap();
        let mut second_stage = run.clone();
        second_stage.kept_worktree_path = None;
        second_stage.contestants.push(FanOutContestant {
            host_repo: None,
            id: "c2".into(),
            agent: AgentKind::Codex,
            model: None,
            effort: None,
            worktree_id: "wt2".into(),
            worktree_name: "my-run-codex".into(),
            worktree_path: "/definitely/deleted/worktree-2".into(),
            branch_name: "my-run-codex".into(),
            worktree_identity: None,
            agent_id: Some("agent-2".into()),
            prepare_error: None,
            launch_error: None,
            worktree_include: None,
        });
        let merged = FanOutStore::checkpoint_run(&cp_paths, second_stage.clone(), false).unwrap();
        assert_eq!(merged.runs[0].contestants.len(), 2);
        assert_eq!(
            merged.runs[0].kept_worktree_path.as_deref(),
            Some("/definitely/deleted/worktree"),
            "checkpoint must preserve concurrent Keep selection"
        );
        // Removing the run prevents a later non-initial checkpoint from resurrecting it.
        FanOutStore::update_locked(&cp_paths, |s| {
            s.remove_run(&run.id);
        })
        .unwrap();
        let after_remove = FanOutStore::checkpoint_run(&cp_paths, second_stage, false).unwrap();
        assert!(after_remove.runs.is_empty());

        // Pre-planted symlink, shared world-writable root, hardlinked lock, and FIFO record are refused.
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::fs::PermissionsExt;

            let sym_dir = tempfile::tempdir().unwrap();
            let sym_paths = Paths::new(sym_dir.path());
            let victim = sym_dir.path().join("victim.txt");
            std::fs::write(&victim, "untouched").unwrap();
            std::os::unix::fs::symlink(&victim, sym_paths.fan_out_runs_file()).unwrap();
            assert!(FanOutStore::append_run(&sym_paths, run.clone()).is_err());
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");

            // Shared group/world-writable config root is refused.
            let shared_dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(shared_dir.path(), std::fs::Permissions::from_mode(0o777))
                .unwrap();
            let shared_paths = Paths::new(shared_dir.path());
            assert!(FanOutStore::append_run(&shared_paths, run.clone()).is_err());

            // Hardlinked lock file (nlink > 1) is refused.
            let link_dir = tempfile::tempdir().unwrap();
            let link_paths = Paths::new(link_dir.path());
            let lock_file = link_dir.path().join(RUNS_LOCK);
            std::fs::write(&lock_file, "").unwrap();
            std::fs::hard_link(&lock_file, link_dir.path().join("extra-link")).unwrap();
            assert!(FanOutStore::append_run(&link_paths, run.clone()).is_err());

            // FIFO at fan-out-runs.json fails immediately without blocking!
            let fifo_dir = tempfile::tempdir().unwrap();
            let fifo_paths = Paths::new(fifo_dir.path());
            let fifo_c =
                CString::new(fifo_paths.fan_out_runs_file().as_os_str().as_encoded_bytes())
                    .unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
            assert!(FanOutStore::load_strict(&fifo_paths).is_err());
            assert!(FanOutStore::append_run(&fifo_paths, run.clone()).is_err());

            // Missing config root is created via mkdirat with mode 0700 (no pathname chmod).
            let fresh_parent = tempfile::tempdir().unwrap();
            let fresh_root = fresh_parent.path().join("new-config-root");
            let fresh_paths = Paths::new(&fresh_root);
            FanOutStore::append_run(&fresh_paths, run.clone()).unwrap();
            let dir_mode = std::fs::metadata(&fresh_root).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "newly initialized config root must be mode 0700");

            // Missing single-component relative config root uses `.` as its pinned parent.
            assert_eq!(
                pinned_parent_and_leaf(Path::new("rel-cfg")),
                Some((Path::new("."), std::ffi::OsStr::new("rel-cfg")))
            );
            let rel_base = tempfile::tempdir().unwrap();
            let rel_base_file = File::open(rel_base.path()).unwrap();
            let created_rel = open_verified_private_dir_in(
                std::os::fd::AsRawFd::as_raw_fd(&rel_base_file),
                Path::new("rel-cfg"),
                true,
            )
            .unwrap();
            let rel_mode = created_rel.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(rel_mode, 0o700, "single-component relative root must be created 0700");
            assert!(rel_base.path().join("rel-cfg").is_dir());
        }

        // Write budget: trimming older runs updates the returned store to match
        // `load_strict`, pins an older in-progress run during `checkpoint_run`
        // against competing newer runs, and fails without overwriting existing
        // history when a single pinned run cannot fit.
        let budget_dir = tempfile::tempdir().unwrap();
        let budget_paths = Paths::new(budget_dir.path());
        let mut old_run = run.clone();
        old_run.id = "old-run".into();
        let mut new_run = run.clone();
        new_run.id = "new-run".into();
        let mut store_two = FanOutStore { runs: vec![new_run.clone(), old_run.clone()] };
        let one_len =
            serde_json::to_vec_pretty(&FanOutStore { runs: vec![new_run.clone()] }).unwrap().len();
        store_two.save_with_budget(&budget_paths, one_len + 16, None).unwrap();
        let reloaded = FanOutStore::load_strict(&budget_paths).unwrap();
        assert_eq!(store_two, reloaded, "in-memory store must match trimmed persisted state");
        assert_eq!(reloaded.runs.len(), 1);
        assert_eq!(reloaded.runs[0].id, "new-run");

        // Competing runs: older in-progress run at the back grows during
        // checkpoint_run; pinning preserves the active run and returns the exact
        // persisted store matching `load_strict`.
        let compete_dir = tempfile::tempdir().unwrap();
        let compete_paths = Paths::new(compete_dir.path());
        FanOutStore::append_run(&compete_paths, old_run.clone()).unwrap();
        FanOutStore::append_run(&compete_paths, new_run.clone()).unwrap();
        let mut grown_old = old_run;
        let mut extra = run.contestants[0].clone();
        extra.id = "c2".into();
        grown_old.contestants.push(extra);
        let grown_len = serde_json::to_vec_pretty(&FanOutStore { runs: vec![grown_old.clone()] })
            .unwrap()
            .len();
        let returned = FanOutStore::checkpoint_run_with_budget(
            &compete_paths,
            grown_old.clone(),
            false,
            grown_len + 16,
        )
        .unwrap();
        let on_disk = FanOutStore::load_strict(&compete_paths).unwrap();
        assert_eq!(returned, on_disk, "checkpoint_run return must match load_strict");
        assert_eq!(on_disk.runs.len(), 1);
        assert_eq!(on_disk.runs[0].id, "old-run", "pinned active run must survive trimming");
        assert_eq!(on_disk.runs[0].contestants.len(), 2);

        let mut huge = new_run;
        huge.id = "huge-run".into();
        huge.prompt = "x".repeat(one_len + 500);
        store_two.runs = vec![huge];
        assert!(store_two.save_with_budget(&budget_paths, one_len + 16, None).is_err());
        let preserved = FanOutStore::load_strict(&budget_paths).unwrap();
        assert_eq!(preserved.runs.len(), 1);
        assert_eq!(preserved.runs[0].id, "new-run");

        // Per-worktree archive lock: shared launch locks coexist, exclusive
        // archive lock blocks shared launch lock with WouldBlock.
        let lock_dir = tempfile::tempdir().unwrap();
        let lock_paths = Paths::new(lock_dir.path());
        let wt_dir = tempfile::tempdir().unwrap();
        let wt_str = wt_dir.path().to_string_lossy().into_owned();
        let s1 = try_acquire_worktree_launch_lock(&lock_paths, &wt_str).unwrap();
        let s2 = try_acquire_worktree_launch_lock(&lock_paths, &wt_str).unwrap();
        drop((s1, s2));
        let excl = acquire_worktree_archive_lock(&lock_paths, &wt_str).unwrap();
        let conflict = try_acquire_worktree_launch_lock(&lock_paths, &wt_str).unwrap_err();
        assert_eq!(conflict.kind(), std::io::ErrorKind::WouldBlock);
        drop(excl);
        let _reacquired = try_acquire_worktree_launch_lock(&lock_paths, &wt_str).unwrap();
    }

    /// A child forked while the archive lock was held keeps a copy of its
    /// descriptor (close-on-exec only closes it at exec), so the lock stays
    /// held for a moment after Keep releases it. A launch then waits rather
    /// than calling the worktree "being deleted".
    #[cfg(unix)]
    #[test]
    fn launch_lock_waits_out_a_forked_copy_of_a_released_archive_lock() {
        let lock_dir = tempfile::tempdir().unwrap();
        let lock_paths = Paths::new(lock_dir.path());
        let wt_dir = tempfile::tempdir().unwrap();
        let wt_str = wt_dir.path().to_string_lossy().into_owned();

        let archive = acquire_worktree_archive_lock(&lock_paths, &wt_str).unwrap();
        // SAFETY: the child only sleeps and exits, both async-signal-safe.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed");
        if child == 0 {
            unsafe {
                libc::usleep(150_000);
                libc::_exit(0);
            }
        }
        drop(archive);
        // The child's copy still holds the lock: a zero wait would refuse.
        assert!(
            acquire_private_lock_mode(
                &lock_paths,
                &worktree_archive_lock_name(&wt_str),
                true,
                Duration::ZERO,
            )
            .is_err()
        );
        let launch = try_acquire_worktree_launch_lock(&lock_paths, &wt_str);
        let mut status = 0;
        unsafe { libc::waitpid(child, &mut status, 0) };
        assert!(launch.is_ok(), "launch refused after the archive lock was released: {launch:?}");
    }

    #[test]
    fn keep_cleanup_enforces_safety_rules() {
        let contestants = vec![
            ContestantCleanupInput {
                worktree_path: "/wt/winner".into(),
                worktree_name: "winner".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/clean".into(),
                worktree_name: "clean".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/dirty".into(),
                worktree_name: "dirty".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(true),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/unknown-dirty".into(),
                worktree_name: "unknown-dirty".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: None,
            },
            ContestantCleanupInput {
                worktree_path: "/wt/busy".into(),
                worktree_name: "busy".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: true,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/unsaved-editor".into(),
                worktree_name: "unsaved-editor".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: true,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/reused-path".into(),
                worktree_name: "reused-path".into(),
                exists: true,
                identity_matches: false,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/gone".into(),
                worktree_name: "gone".into(),
                exists: false,
                identity_matches: false,
                is_default: false,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/default".into(),
                worktree_name: "default".into(),
                exists: true,
                identity_matches: true,
                is_default: true,
                holds_nested: vec![],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
            ContestantCleanupInput {
                worktree_path: "/wt/nested".into(),
                worktree_name: "nested".into(),
                exists: true,
                identity_matches: true,
                is_default: false,
                holds_nested: vec!["child".into()],
                agent_busy: false,
                has_unsaved_editors: false,
                has_uncommitted: Some(false),
            },
        ];

        let plan = plan_keep_cleanup("/wt/winner", &contestants);
        assert!(plan.items.iter().all(|i| i.worktree_path != "/wt/winner"));

        let by_name =
            |name: &str| &plan.items.iter().find(|i| i.worktree_name == name).unwrap().disposition;
        assert_eq!(
            by_name("clean"),
            &CleanupDisposition::Eligible {
                needs_dirty_confirmation: false,
                uncommitted_unknown: false,
            }
        );
        assert_eq!(
            by_name("dirty"),
            &CleanupDisposition::Eligible {
                needs_dirty_confirmation: true,
                uncommitted_unknown: false,
            }
        );
        assert_eq!(
            by_name("unknown-dirty"),
            &CleanupDisposition::Eligible {
                needs_dirty_confirmation: true,
                uncommitted_unknown: true,
            }
        );
        assert!(
            matches!(by_name("busy"), CleanupDisposition::Blocked { reason } if reason.contains("busy"))
        );
        assert!(
            matches!(by_name("unsaved-editor"), CleanupDisposition::Blocked { reason } if reason.contains("unsaved editor"))
        );
        assert_eq!(by_name("reused-path"), &CleanupDisposition::AlreadyGone);
        assert_eq!(by_name("gone"), &CleanupDisposition::AlreadyGone);
        assert!(matches!(by_name("default"), CleanupDisposition::Blocked { .. }));
        assert!(
            matches!(by_name("nested"), CleanupDisposition::Blocked { reason } if reason.contains("child"))
        );
        assert_eq!(plan.eligible().len(), 3);
        assert_eq!(plan.blocked().len(), 4);
    }

    #[test]
    fn shared_changed_files_finds_overlaps() {
        let shared = shared_changed_files(&[
            vec!["a.rs".into(), "b.rs".into()],
            vec!["b.rs".into(), "c.rs".into()],
            vec!["a.rs".into(), "b.rs".into()],
        ]);
        assert_eq!(shared, vec![("a.rs".into(), vec![0, 2]), ("b.rs".into(), vec![0, 1, 2])]);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_reader_rejects_symlinks_and_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, "top secret").unwrap();
        std::fs::write(wt.join("sub/ok.txt"), "hello").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("leak.txt")).unwrap();
        std::os::unix::fs::symlink(dir.path(), wt.join("linkdir")).unwrap();
        let wt_id = WorktreeIdentity::capture(&wt).unwrap();

        assert_eq!(
            read_worktree_file_for_diff_verified(&wt, &wt_id, "sub/ok.txt").unwrap(),
            "hello"
        );
        assert!(read_worktree_file_for_diff(&wt, "leak.txt").is_err());
        assert!(read_worktree_file_for_diff(&wt, "linkdir/secret.txt").is_err());
        assert!(read_worktree_file_for_diff(&wt, "../secret.txt").is_err());

        // Replacing the worktree root with a symlink or another directory after
        // identity capture must be refused!
        let decoy = dir.path().join("decoy");
        std::fs::create_dir_all(decoy.join("sub")).unwrap();
        std::fs::write(decoy.join("sub/ok.txt"), "spoofed").unwrap();
        std::fs::remove_dir_all(&wt).unwrap();
        std::os::unix::fs::symlink(&decoy, &wt).unwrap();
        assert!(read_worktree_file_for_diff(&wt, "sub/ok.txt").is_err());
        assert!(read_worktree_file_for_diff_verified(&wt, &wt_id, "sub/ok.txt").is_err());
        std::fs::remove_file(&wt).unwrap();
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::fs::write(wt.join("sub/ok.txt"), "replaced").unwrap();
        assert!(read_worktree_file_for_diff_verified(&wt, &wt_id, "sub/ok.txt").is_err());
    }

    #[test]
    fn worktree_identity_detects_directory_replacement_at_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contestant");
        std::fs::create_dir_all(&path).unwrap();
        let id = WorktreeIdentity::capture(&path).unwrap();
        assert!(id.matches(&path));

        std::fs::remove_dir_all(&path).unwrap();
        assert!(!id.matches(&path));

        // Recreating a different directory at the same path must not match.
        std::fs::create_dir_all(&path).unwrap();
        assert!(!id.matches(&path));
    }

    #[test]
    fn base_resolution_worktree_creation_untracked_checks_and_checked_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let data = root.join("data");
        let worktrees_dir = root.join("worktrees");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "commit.gpgsign", "false"]);
        // Disable default untracked display in git config to prove --untracked-files=all overrides it!
        run_git(&repo, &["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(repo.join("base.txt"), "line1\nline2\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "initial"]);
        let main_sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();

        // Create an origin-only remote ref (`refs/remotes/origin/remote-only`)
        // AND a same-named tag pointing at a DIFFERENT commit (`feat_sha`), to
        // verify origin-only branches win over tags (matching `list_branches`).
        run_git(&repo, &["update-ref", "refs/remotes/origin/remote-only", &main_sha]);

        run_git(&repo, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(repo.join("feat.txt"), "feature\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "feat commit"]);
        let feat_sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_ne!(main_sha, feat_sha);
        run_git(&repo, &["tag", "remote-only", &feat_sha]);

        let paths = Paths::new(&data);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            paths.config_file(),
            serde_json::json!({ "worktreeRoot": worktrees_dir }).to_string(),
        )
        .unwrap();

        let mut manager = WorktreeManager::load(paths, PathResolver::default(), &|_| false);
        let added = manager.add_repo(repo.to_str().unwrap()).unwrap();

        let trunk = manager.resolve_base(&added.id, &BaseSpec::Trunk, None).unwrap();
        assert_eq!(trunk.label, "main");
        assert_eq!(trunk.commit, main_sha);

        let origin_only =
            manager.resolve_base(&added.id, &BaseSpec::Ref("remote-only".into()), None).unwrap();
        assert_eq!(origin_only.commit, main_sha);

        let current = manager.resolve_base(&added.id, &BaseSpec::CurrentHead, Some(&repo)).unwrap();
        assert_eq!(current.label, "feat");
        assert_eq!(current.commit, feat_sha);

        let wt1 = manager
            .create_worktree_at(&added.id, "try-claude", "try-claude", &trunk.commit)
            .unwrap();
        let wt2 =
            manager.create_worktree_at(&added.id, "try-codex", "try-codex", &trunk.commit).unwrap();
        let wt1_identity = WorktreeIdentity::capture(Path::new(&wt1.worktree.path)).unwrap();
        let wt2_identity = WorktreeIdentity::capture(Path::new(&wt2.worktree.path)).unwrap();

        // Untracked-only worktree must be detected as dirty even with status.showUntrackedFiles=no!
        std::fs::write(Path::new(&wt1.worktree.path).join("untracked.txt"), "hello\nworld\n")
            .unwrap();
        let targets = manager.sidebar_targets();
        let t1 = targets.iter().find(|t| t.worktree_path == wt1.worktree.path).unwrap();
        let t2 = targets.iter().find(|t| t.worktree_path == wt2.worktree.path).unwrap();

        assert!(t1.has_uncommitted_changes().unwrap());
        assert!(!t2.has_uncommitted_changes().unwrap());

        let stats = t1.diff_stats_from(&trunk.commit).unwrap();
        assert_eq!(stats.files_changed, 1);
        assert_eq!(stats.additions, 2);

        // Clean-only archive refuses the dirty worktree!
        let dirty_err = manager
            .archive_worktree_checked(
                &wt1.worktree.id,
                manager.deletable_branch(&wt1.worktree.path).as_ref(),
                false,
                Some(&wt1_identity),
            )
            .unwrap_err();
        assert_eq!(dirty_err.0, DIRTY_WORKTREE_ERROR);
        assert!(Path::new(&wt1.worktree.path).exists());

        // Mismatched identity refuses archive!
        let mismatch_err = manager
            .archive_worktree_checked(
                &wt2.worktree.id,
                manager.deletable_branch(&wt2.worktree.path).as_ref(),
                false,
                Some(&wt1_identity),
            )
            .unwrap_err();
        assert!(mismatch_err.0.contains("different directory"));
        assert!(Path::new(&wt2.worktree.path).exists());

        // Matching identity + clean tree succeeds without --force!
        manager
            .archive_worktree_checked(
                &wt2.worktree.id,
                manager.deletable_branch(&wt2.worktree.path).as_ref(),
                false,
                Some(&wt2_identity),
            )
            .unwrap();
        assert!(!Path::new(&wt2.worktree.path).exists());
    }

    #[test]
    fn fan_out_include_report_round_trip_legacy_compat_and_discrepancies() {
        use crate::worktree_include::{SkippedEntry, WorktreeIncludeReport};

        // Older `fan-out-runs.json` without `worktreeInclude` must load cleanly.
        let legacy_json = r#"{
            "runs": [{
                "id": "r-old",
                "name": "legacy-run",
                "repoId": "repo-1",
                "repoPath": "/tmp/repo",
                "repoName": "repo",
                "prompt": "hi",
                "baseLabel": "main",
                "baseCommit": "abcdef123456",
                "createdAtMs": 1700000000000,
                "contestants": [{
                    "id": "c1",
                    "agent": "claude",
                    "worktreeId": "w1",
                    "worktreeName": "legacy-claude",
                    "worktreePath": "/tmp/w1",
                    "branchName": "legacy-claude"
                }]
            }]
        }"#;
        let parsed: FanOutStore = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.runs.len(), 1);
        assert_eq!(parsed.runs[0].contestants[0].worktree_include, None);
        assert!(!parsed.runs[0].has_any_include_activity());
        assert!(parsed.runs[0].include_discrepancies().is_empty());

        // Discrepancy detection: contestant 0 got `.env` + `.env.local`,
        // contestant 1 only got `.env` (with `.env.local` skipped).
        let run = FanOutRun {
            id: "r-new".into(),
            name: "inc-run".into(),
            repo_id: "repo-1".into(),
            repo_path: "/tmp/repo".into(),
            repo_name: "repo".into(),
            prompt: "test".into(),
            base_label: "main".into(),
            base_commit: "1234567890".into(),
            created_at_ms: 1_700_000_000_000,
            kept_worktree_path: None,
            contestants: vec![
                FanOutContestant {
                    host_repo: None,
                    id: "c1".into(),
                    agent: AgentKind::Claude,
                    model: None,
                    effort: None,
                    worktree_id: "w1".into(),
                    worktree_name: "inc-claude".into(),
                    worktree_path: "/tmp/w1".into(),
                    branch_name: "inc-claude".into(),
                    worktree_identity: None,
                    agent_id: None,
                    prepare_error: None,
                    launch_error: None,
                    worktree_include: Some(WorktreeIncludeReport {
                        copied: vec![".env".into(), ".env.local".into()],
                        skipped: Vec::new(),
                        skipped_overflow: 0,
                        limit_reached: None,
                    }),
                },
                FanOutContestant {
                    host_repo: None,
                    id: "c2".into(),
                    agent: AgentKind::Codex,
                    model: None,
                    effort: None,
                    worktree_id: "w2".into(),
                    worktree_name: "inc-codex".into(),
                    worktree_path: "/tmp/w2".into(),
                    branch_name: "inc-codex".into(),
                    worktree_identity: None,
                    agent_id: None,
                    prepare_error: None,
                    launch_error: None,
                    worktree_include: Some(WorktreeIncludeReport {
                        copied: vec![".env".into()],
                        skipped: vec![SkippedEntry {
                            path: ".env.local".into(),
                            reason: "file disappeared".into(),
                        }],
                        skipped_overflow: 0,
                        limit_reached: None,
                    }),
                },
            ],
        };
        assert!(run.has_any_include_activity());
        assert!(run.uncopied_include_files(0).is_empty());
        assert_eq!(
            run.uncopied_include_files(1),
            vec![NotCopiedIncludeFile {
                path: ".env.local".to_owned(),
                reason: Some("file disappeared".to_owned()),
            }]
        );
        let disc = run.include_discrepancies();
        assert_eq!(disc.len(), 1);
        assert_eq!(disc[0].contestant_id, "c2");
        assert_eq!(
            disc[0].not_copied,
            vec![NotCopiedIncludeFile {
                path: ".env.local".to_owned(),
                reason: Some("file disappeared".to_owned()),
            }]
        );

        // Round-trip via FanOutStore preserves `worktree_include`.
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        FanOutStore::append_run(&paths, run.clone()).unwrap();
        let reloaded = FanOutStore::load(&paths);
        assert_eq!(reloaded.runs[0], run);
    }

    #[test]
    fn store_redacts_legacy_secrets_on_load_read_locked_and_save_and_scrubs_disk() {
        let legacy_json = r#"{
            "runs": [
                {
                    "id": "run-legacy",
                    "name": "demo",
                    "repoId": "repo-1",
                    "repoPath": "/tmp/repo",
                    "repoName": "repo",
                    "prompt": "test prompt",
                    "baseLabel": "main",
                    "baseCommit": "abcdef123456",
                    "createdAtMs": 1700000000000,
                    "futureRunField": "preserve-me",
                    "contestants": [
                        {
                            "id": "c1",
                            "agent": "claude",
                            "worktreeId": "w1",
                            "worktreeName": "demo-claude",
                            "worktreePath": "/tmp/w1",
                            "branchName": "demo-claude",
                            "agentId": "a1",
                            "prepareError": "Prepare script failed (exit 1):\nfatal: https://build:demo-pass@forge.test/app.git",
                            "futureContestantField": 7
                        },
                        {
                            "id": "c2",
                            "agent": "codex",
                            "worktreeId": "w2",
                            "worktreeName": "demo-codex",
                            "worktreePath": "/tmp/w2",
                            "branchName": "demo-codex",
                            "launchError": "fetch failed: https://example.com/file?access_token=demo123\nAuthorization: Bearer secret-token-1234567890"
                        }
                    ]
                }
            ]
        }"#;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::fs::write(paths.fan_out_runs_file(), legacy_json).unwrap();

        let loaded = FanOutStore::load(&paths);
        assert_eq!(loaded.runs.len(), 1);
        let c1 = &loaded.runs[0].contestants[0];
        let c2 = &loaded.runs[0].contestants[1];
        assert_eq!(
            c1.prepare_error.as_deref(),
            Some("Prepare script failed (exit 1):\nfatal: https://…@forge.test/app.git")
        );
        let launch_err = c2.launch_error.as_deref().unwrap();
        assert!(!launch_err.contains("demo123") && !launch_err.contains("secret-token-1234567890"));
        assert!(launch_err.contains("https://example.com/file?…"), "{launch_err}");

        // Legacy secrets are scrubbed from disk while preserving unknown fields and 0600 mode.
        let disk = std::fs::read_to_string(paths.fan_out_runs_file()).unwrap();
        assert!(!disk.contains("demo-pass"), "{disk}");
        assert!(!disk.contains("demo123"), "{disk}");
        assert!(!disk.contains("secret-token-1234567890"), "{disk}");
        assert!(disk.contains("https://…@forge.test/app.git"), "{disk}");
        assert!(disk.contains("https://example.com/file?…"), "{disk}");
        assert!(disk.contains(r#""futureRunField": "preserve-me""#), "{disk}");
        assert!(disk.contains(r#""futureContestantField": 7"#), "{disk}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                std::fs::metadata(paths.fan_out_runs_file()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "scrubbed fan-out-runs.json must be mode 0600");
        }

        // `read_locked` redacts and scrubs without deadlocking on RUNS_LOCK.
        let dir_locked = tempfile::tempdir().unwrap();
        let paths_locked = Paths::new(dir_locked.path());
        std::fs::write(paths_locked.fan_out_runs_file(), legacy_json).unwrap();
        let (guard, locked_store) = FanOutStore::read_locked(&paths_locked).unwrap();
        drop(guard);
        assert!(
            !locked_store.runs[0].contestants[0]
                .prepare_error
                .as_deref()
                .unwrap()
                .contains("demo-pass")
        );
        let disk_locked = std::fs::read_to_string(paths_locked.fan_out_runs_file()).unwrap();
        assert!(!disk_locked.contains("demo-pass") && !disk_locked.contains("demo123"));

        // `append_run` redacts incoming runs before saving.
        let dir_save = tempfile::tempdir().unwrap();
        let paths_save = Paths::new(dir_save.path());
        let mut run = loaded.runs[0].clone();
        run.contestants[0].prepare_error =
            Some("https://ci:fresh-secret@forge.test/repo.git".into());
        run.contestants[1].launch_error = Some("https://example.com/dl?token=fresh-token".into());
        let saved = FanOutStore::append_run(&paths_save, run).unwrap();
        assert_eq!(
            saved.runs[0].contestants[0].prepare_error.as_deref(),
            Some("https://…@forge.test/repo.git")
        );
        assert_eq!(
            saved.runs[0].contestants[1].launch_error.as_deref(),
            Some("https://example.com/dl?…")
        );
        let disk_save = std::fs::read_to_string(paths_save.fan_out_runs_file()).unwrap();
        assert!(!disk_save.contains("fresh-secret") && !disk_save.contains("fresh-token"));

        // Read-only config directory still returns redacted records in memory without failing.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = tempfile::tempdir().unwrap();
            let ro_paths = Paths::new(ro_dir.path());
            std::fs::write(ro_paths.fan_out_runs_file(), legacy_json).unwrap();
            std::fs::set_permissions(ro_dir.path(), std::fs::Permissions::from_mode(0o500))
                .unwrap();
            let ro_loaded = FanOutStore::load_strict(&ro_paths).unwrap();
            std::fs::set_permissions(ro_dir.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            assert!(
                !ro_loaded.runs[0].contestants[0]
                    .prepare_error
                    .as_deref()
                    .unwrap()
                    .contains("demo-pass")
            );
            assert!(
                !ro_loaded.runs[0].contestants[1]
                    .launch_error
                    .as_deref()
                    .unwrap()
                    .contains("demo123")
            );
        }
    }

    #[test]
    fn store_redacts_cross_field_bare_secret_repetitions() {
        let legacy_json = r#"{
            "runs": [
                {
                    "id": "run-cross",
                    "name": "demo",
                    "repoId": "repo-1",
                    "repoPath": "/tmp/repo",
                    "repoName": "repo",
                    "prompt": "test prompt",
                    "baseLabel": "main",
                    "baseCommit": "abcdef123456",
                    "createdAtMs": 1700000000000,
                    "contestants": [
                        {
                            "id": "c1",
                            "agent": "claude",
                            "worktreeId": "w1",
                            "worktreeName": "demo-claude",
                            "worktreePath": "/tmp/w1",
                            "branchName": "demo-claude",
                            "prepareError": "PASSWORD=demo-pass-42",
                            "launchError": "authentication rejected for demo-pass-42"
                        },
                        {
                            "id": "c2",
                            "agent": "codex",
                            "worktreeId": "w2",
                            "worktreeName": "demo-codex",
                            "worktreePath": "/tmp/w2",
                            "branchName": "demo-codex",
                            "prepareError": "failed with bare-token-77",
                            "launchError": "API_TOKEN=bare-token-77"
                        }
                    ]
                }
            ]
        }"#;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::fs::write(paths.fan_out_runs_file(), legacy_json).unwrap();

        let loaded = FanOutStore::load(&paths);
        let c1 = &loaded.runs[0].contestants[0];
        let c2 = &loaded.runs[0].contestants[1];
        assert_eq!(c1.prepare_error.as_deref(), Some("PASSWORD=…"));
        assert_eq!(c1.launch_error.as_deref(), Some("authentication rejected for …"));
        assert_eq!(c2.prepare_error.as_deref(), Some("failed with …"));
        assert_eq!(c2.launch_error.as_deref(), Some("API_TOKEN=…"));

        let disk = std::fs::read_to_string(paths.fan_out_runs_file()).unwrap();
        assert!(!disk.contains("demo-pass-42"), "{disk}");
        assert!(!disk.contains("bare-token-77"), "{disk}");
    }

    #[test]
    fn contestant_redact_secrets_with_extra_cleans_both_directions() {
        let (clean_prepare, prepare_secrets) = crate::redact::without_secrets_in_output_collecting(
            "PASSWORD=demo-pass-42\nauthentication rejected for orchid-7391",
        );
        let mut contestant = FanOutContestant {
            id: "c1".into(),
            agent: AgentKind::Claude,
            model: None,
            effort: None,
            worktree_id: "w1".into(),
            worktree_name: "demo-claude".into(),
            worktree_path: "/tmp/w1".into(),
            branch_name: "demo-claude".into(),
            worktree_identity: None,
            host_repo: None,
            agent_id: None,
            prepare_error: Some(clean_prepare),
            launch_error: Some("PASSWORD=orchid-7391\nrejected demo-pass-42".into()),
            worktree_include: None,
        };
        assert!(contestant.redact_secrets_with_extra(&prepare_secrets));
        assert_eq!(
            contestant.prepare_error.as_deref(),
            Some("PASSWORD=…\nauthentication rejected for …")
        );
        assert_eq!(contestant.launch_error.as_deref(), Some("PASSWORD=…\nrejected …"));

        // Credential-bearing worktreePath / repoPath in saved fan-out runs are scrubbed too.
        let path_json = r#"{
            "runs": [
                {
                    "id": "run-paths",
                    "name": "demo",
                    "repoId": "repo-1",
                    "repoPath": "/tmp/https:/alice:repo-pass@forge.test/repo",
                    "repoName": "repo",
                    "prompt": "test prompt",
                    "baseLabel": "main",
                    "baseCommit": "abcdef123456",
                    "createdAtMs": 1700000000000,
                    "contestants": [
                        {
                            "id": "c1",
                            "agent": "claude",
                            "worktreeId": "ssh://box/tmp/https:/alice:wt-pass@forge.test/repo",
                            "worktreeName": "demo-claude",
                            "worktreePath": "/tmp/https:/alice:wt-pass@forge.test/repo",
                            "branchName": "demo-claude",
                            "launchError": "fetch https://alice:wt-pass@forge.test/repo"
                        }
                    ]
                }
            ]
        }"#;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::fs::write(paths.fan_out_runs_file(), path_json).unwrap();
        let loaded = FanOutStore::load(&paths);
        assert_eq!(loaded.runs[0].repo_path, "/tmp/https:/…@forge.test/repo");
        assert_eq!(loaded.runs[0].contestants[0].worktree_path, "/tmp/https:/…@forge.test/repo");
        assert_eq!(loaded.runs[0].contestants[0].worktree_id, "ssh://…@forge.test/repo");
        let disk = std::fs::read_to_string(paths.fan_out_runs_file()).unwrap();
        assert!(!disk.contains("repo-pass") && !disk.contains("wt-pass"), "{disk}");
    }

    #[test]
    fn run_redact_secrets_with_extra_shares_secrets_across_contestants() {
        let (clean_prepare_a, secrets_a) =
            crate::redact::without_secrets_in_output_collecting("NPM_TOKEN=sample-value-12345");
        let mut run = FanOutRun {
            id: "run-shared".into(),
            name: "demo".into(),
            repo_id: "repo-1".into(),
            repo_path: "/tmp/repo".into(),
            repo_name: "repo".into(),
            prompt: "test".into(),
            base_label: "main".into(),
            base_commit: "abcdef123456".into(),
            created_at_ms: 1700000000000,
            kept_worktree_path: None,
            contestants: vec![
                FanOutContestant {
                    id: "c1".into(),
                    agent: AgentKind::Claude,
                    model: None,
                    effort: None,
                    worktree_id: "ssh://box/srv/w1".into(),
                    worktree_name: "demo-1".into(),
                    worktree_path: "ssh://box/srv/w1".into(),
                    branch_name: "demo-1".into(),
                    worktree_identity: None,
                    host_repo: Some("/srv/repo".into()),
                    agent_id: None,
                    prepare_error: Some(clean_prepare_a),
                    launch_error: Some("earlier rejected late-token-98765".into()),
                    worktree_include: None,
                },
                FanOutContestant {
                    id: "c2".into(),
                    agent: AgentKind::Codex,
                    model: None,
                    effort: None,
                    worktree_id: "ssh://box/srv/w2".into(),
                    worktree_name: "demo-2".into(),
                    worktree_path: "ssh://box/srv/w2".into(),
                    branch_name: "demo-2".into(),
                    worktree_identity: None,
                    host_repo: Some("/srv/repo".into()),
                    agent_id: None,
                    prepare_error: Some("API_TOKEN=late-token-98765".into()),
                    launch_error: Some("authentication rejected sample-value-12345".into()),
                    worktree_include: None,
                },
            ],
        };
        assert!(run.redact_secrets_with_extra(&secrets_a));
        assert_eq!(run.contestants[0].prepare_error.as_deref(), Some("NPM_TOKEN=…"));
        assert_eq!(run.contestants[0].launch_error.as_deref(), Some("earlier rejected …"));
        assert_eq!(run.contestants[1].prepare_error.as_deref(), Some("API_TOKEN=…"));
        assert_eq!(run.contestants[1].launch_error.as_deref(), Some("authentication rejected …"));

        // Re-redacting from raw fields prevents a shorter earlier secret from
        // leaving the suffix of a longer secret discovered on a later contestant.
        let (clean_short, short_secrets) =
            crate::redact::without_secrets_in_output_collecting("PASSWORD=shared123");
        let (clean_long, long_secrets) =
            crate::redact::without_secrets_in_output_collecting("PASSWORD=shared123-private");
        let raw_errors = vec![
            (Some(clean_short.clone()), Some("rejected shared123-private".to_owned())),
            (Some(clean_long.clone()), None),
        ];
        let mut overlap_run = FanOutRun {
            contestants: vec![
                FanOutContestant {
                    prepare_error: Some(clean_short),
                    launch_error: Some("rejected shared123-private".into()),
                    ..run.contestants[0].clone()
                },
                FanOutContestant {
                    prepare_error: Some(clean_long),
                    launch_error: None,
                    ..run.contestants[1].clone()
                },
            ],
            ..run
        };
        let mut shared_secrets = short_secrets;
        assert!(overlap_run.redact_secrets_from_raw(&raw_errors[..1], &shared_secrets));
        assert_eq!(overlap_run.contestants[0].launch_error.as_deref(), Some("rejected …-private"));
        assert!(!overlap_run.redact_secrets_from_raw(&raw_errors[..1], &shared_secrets));
        shared_secrets.merge_from(long_secrets);
        assert!(overlap_run.redact_secrets_from_raw(&raw_errors, &shared_secrets));
        assert_eq!(overlap_run.contestants[0].launch_error.as_deref(), Some("rejected …"));
        assert!(!overlap_run.redact_secrets_from_raw(&raw_errors, &shared_secrets));

        // Intermediate checkpoints omit contestant errors until all contestants
        // have contributed secrets, and uncertain-launch warnings also mask
        // collected secrets appearing in the worktree name.
        let intermediate = overlap_run.without_contestant_errors();
        assert!(intermediate.contestants.iter().all(|c| c.prepare_error.is_none()));
        assert!(intermediate.contestants.iter().all(|c| c.launch_error.is_none()));
        overlap_run.contestants[0].worktree_name = "shared123-private-claude".into();
        let warnings = overlap_run.uncertain_launch_warnings(&[true, false], &shared_secrets);
        assert_eq!(warnings, vec!["…-claude: rejected …"]);
    }
}
