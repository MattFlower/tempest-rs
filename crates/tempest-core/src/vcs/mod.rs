//! Version control: detecting which system manages a repository, and the
//! worktree-level operations Tempest needs from it (git worktrees,
//! jj workspaces). Both are driven through their command lines.
//!
//! Every call here runs a subprocess and blocks; keep them off the main thread.

pub mod diff_filter;
mod git;
pub mod git_blame;
pub mod git_changes;
pub mod git_patch;
mod jj;
pub mod jj_changes;

pub use git::GitProvider;
pub(crate) use git::{
    GITLINK_HISTORY, Head, LogText, has_git_uncommitted_changes, has_own_commits,
};
pub use jj::{JjProvider, parse_workspace_name};

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, PathResolver};
use crate::redact::{
    without_secrets_in_command, without_secrets_in_output, without_secrets_in_path,
    without_secrets_in_plain_output,
};
use crate::types::VcsType;

/// Error message marker returned when a clean-only removal encounters
/// uncommitted changes, so the UI can re-prompt with explicit confirmation.
pub const DIRTY_WORKTREE_ERROR: &str = "Worktree has uncommitted changes";

/// As [`DIRTY_WORKTREE_ERROR`], for commits that only a submodule in the
/// worktree has.
pub const SUBMODULE_COMMITS_ERROR: &str = "Worktree has a submodule with commits of its own";

/// Work in submodules or other repositories in a worktree that removing it
/// would delete and that the worktree's own `git status` does not report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubmoduleWork {
    /// Commits or stashes in a submodule or other repository that are on no
    /// remote branch.
    pub commits: bool,
    /// Uncommitted changes in a submodule or other repository in the worktree.
    pub uncommitted: bool,
}

impl SubmoduleWork {
    /// Combine whether the outer worktree has uncommitted changes with whether
    /// an ignored repository does, staying `None` when either could not be told
    /// and the other found none.
    pub fn uncommitted_with(work: Option<Self>, outer: Option<bool>) -> Option<bool> {
        match (outer, work) {
            (Some(true), _) | (_, Some(Self { uncommitted: true, .. })) => Some(true),
            (Some(false), Some(Self { uncommitted: false, .. })) => Some(false),
            _ => None,
        }
    }
}

/// Why a branch was not deleted: it is not where it was when what is on it was
/// looked at.
pub const BRANCH_MOVED_ERROR: &str =
    "it has changed since Tempest looked at it, and may have new commits";

/// A branch (Git) or local bookmark (Jujutsu), and where it was when somebody
/// looked at what is on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchAt {
    pub name: String,
    /// As [`VcsProvider::branch_target`] tells it.
    pub at: String,
}

/// A failed VCS or worktree operation, with a message fit to show the user.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
#[error("{0}")]
pub struct VcsError(pub String);

impl VcsError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<String> for VcsError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Not a repository: {0}")]
pub struct NotARepository(pub String);

/// Which VCS manages a directory. Jujutsu wins when both are present, as in
/// a colocated repository.
pub fn detect_vcs_type(repo_path: &Path) -> Result<VcsType, NotARepository> {
    if repo_path.join(".jj").exists() {
        Ok(VcsType::Jj)
    } else if repo_path.join(".git").exists() {
        Ok(VcsType::Git)
    } else {
        Err(NotARepository(repo_path.to_string_lossy().into_owned()))
    }
}

/// The provider for a repository, using the binaries named in the config.
pub fn detect_vcs(
    repo_path: &Path,
    config: &AppConfig,
    resolver: &PathResolver,
) -> Result<Box<dyn VcsProvider>, VcsError> {
    let tool = |binary: &str, configured: &Option<String>| Tool {
        binary: binary.to_owned(),
        configured: configured.clone(),
        resolver: resolver.clone(),
    };
    match detect_vcs_type(repo_path).map_err(|error| {
        VcsError::new(format!("Not a repository: {}", without_secrets_in_path(&error.0)))
    })? {
        VcsType::Jj => Ok(Box::new(JjProvider::new(repo_path, tool("jj", &config.jj_path)))),
        VcsType::Git => Ok(Box::new(GitProvider::new(repo_path, tool("git", &config.git_path)))),
    }
}

/// A branch a new worktree could start from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchOption {
    /// As it is offered: bare for a branch on origin, `remote/name` for one
    /// only on another remote.
    pub name: String,
    /// False when the branch is only on a remote.
    pub local: bool,
}

/// A worktree as the VCS reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub name: String,
    /// The root of the worktree or worktree.
    pub path: PathBuf,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffStats {
    pub additions: u32,
    pub deletions: u32,
    pub files_changed: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BranchHealth {
    Ok,
    NeedsRebase,
    HasConflicts,
}

/// Which commit a fan-out run starts every contestant's worktree from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum BaseSpec {
    /// The repository's trunk (`main`/`master` or `origin/HEAD` in Git; `trunk()` in Jujutsu).
    #[default]
    Trunk,
    /// The current worktree's `HEAD` (Git) or `@` (Jujutsu).
    CurrentHead,
    /// A specific branch, bookmark, tag, or commit reference.
    Ref(String),
}

impl BaseSpec {
    /// Parse a CLI `--base` value (`trunk`, `head`/`HEAD`, or a branch/ref).
    pub fn parse_cli(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Base reference cannot be empty".to_owned());
        }
        if trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
            return Err(format!("Invalid base reference: {trimmed}"));
        }
        if trimmed.eq_ignore_ascii_case("trunk") {
            Ok(Self::Trunk)
        } else if trimmed.eq_ignore_ascii_case("head") {
            Ok(Self::CurrentHead)
        } else {
            Ok(Self::Ref(trimmed.to_owned()))
        }
    }
}

/// A resolved immutable base commit for a fan-out run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedBase {
    /// Human-readable label (e.g. `"main"`, `"feature-x"`, `"HEAD"`).
    pub label: String,
    /// Exact immutable commit identifier (40/64 hex chars).
    pub commit: String,
}

/// Whether `text` is a valid hexadecimal commit identifier (Git SHA-1/SHA-256 or jj commit id).
pub fn is_commit_id(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What Tempest asks of a version control system for one repository.
pub trait VcsProvider: Send + Sync {
    fn vcs_type(&self) -> VcsType;
    fn repo_path(&self) -> &Path;

    /// Create a worktree at `at_path`. With `use_existing_branch` the
    /// worktree starts on `branch`; otherwise Git creates a new branch
    /// named `branch` (or `name`).
    fn create_worktree(
        &self,
        name: &str,
        at_path: &Path,
        branch: Option<&str>,
        use_existing_branch: bool,
    ) -> Result<(), VcsError>;

    /// Resolve a [`BaseSpec`] to one exact immutable commit id so every
    /// contestant in a fan-out run starts from the identical revision.
    fn resolve_base(
        &self,
        base: &BaseSpec,
        current_worktree: Option<&Path>,
    ) -> Result<ResolvedBase, VcsError>;

    /// Create a worktree at `at_path` on a brand-new branch/bookmark named
    /// `branch`, starting at the exact resolved commit `start_point`.
    fn create_worktree_at(
        &self,
        name: &str,
        at_path: &Path,
        branch: &str,
        start_point: &str,
    ) -> Result<(), VcsError>;

    /// Changes in `worktree_path` relative to a specific base commit
    /// (including committed, staged, unstaged, and untracked files).
    fn diff_stats_from(
        &self,
        worktree_path: &Path,
        base_commit: &str,
    ) -> Result<DiffStats, VcsError>;

    /// Paths of files changed in `worktree_path` relative to `base_commit`
    /// (sorted, unique, repository-relative).
    fn changed_files_from(
        &self,
        worktree_path: &Path,
        base_commit: &str,
    ) -> Result<Vec<String>, VcsError>;

    /// Whether `worktree_path` currently has uncommitted working-tree changes.
    fn has_uncommitted_changes(&self, worktree_path: &Path) -> Result<bool, VcsError>;

    /// Whether `worktree_path` has changes that no commit holds, not even
    /// the working-copy commit of Jujutsu.
    fn has_changes_in_no_commit(&self, worktree_path: &Path) -> Result<bool, VcsError> {
        self.has_uncommitted_changes(worktree_path)
    }

    /// Create a worktree at `at_path` with a fresh branch named `name`,
    /// starting from `base_branch` (or the repository's current HEAD when `None`).
    fn create_worktree_from_base(
        &self,
        name: &str,
        at_path: &Path,
        base_branch: Option<&str>,
    ) -> Result<(), VcsError> {
        let _ = base_branch;
        self.create_worktree(name, at_path, None, false)
    }

    /// Create a worktree at `at_path` checked out on `branch` at `start_point`
    /// (verified commit `head_oid`), without overwriting any existing
    /// divergent local branch.
    fn create_worktree_at_ref(
        &self,
        name: &str,
        at_path: &Path,
        branch: &str,
        start_point: &str,
        head_oid: &str,
    ) -> Result<(), VcsError>;
    /// Every worktree the VCS knows. `worktree_root` is where Tempest
    /// keeps this repository's worktrees; Jujutsu needs it because it does
    /// not record worktree paths.
    fn list_worktrees(&self, worktree_root: &Path) -> Result<Vec<WorktreeEntry>, VcsError>;

    /// Every worktree path registered in VCS metadata for this repository,
    /// including entries whose directories are currently offline or missing on
    /// disk.
    fn all_worktree_paths(&self, worktree_root: &Path) -> Result<Vec<PathBuf>, VcsError> {
        self.list_worktrees(worktree_root)
            .map(|entries| entries.into_iter().map(|entry| entry.path).collect())
    }

    /// Whether the directory at `path` is a worktree of this repository. The
    /// VCS can still list one there after something else took its place.
    fn is_worktree_at(&self, path: &Path) -> bool;

    fn archive_worktree(&self, name: &str, path: &Path) -> Result<(), VcsError>;

    /// Like [`Self::archive_worktree`], calling `before_remove` immediately
    /// before each destructive removal step so callers can refuse if another
    /// worktree was created inside `path` in the meantime.
    fn archive_worktree_before(
        &self,
        name: &str,
        path: &Path,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        before_remove()?;
        self.archive_worktree(name, path)
    }

    /// Whether removing the worktree would delete work in a submodule or
    /// another repository in it that the worktree's own `git status` does not
    /// report: commits or stashes on no remote branch, or uncommitted changes
    /// in an ignored repository.
    fn submodule_work(&self, _worktree_path: &Path) -> Result<SubmoduleWork, VcsError> {
        Ok(SubmoduleWork::default())
    }

    /// As [`Self::submodule_work`], checking only the requested kinds of work.
    fn submodule_work_for(
        &self,
        worktree_path: &Path,
        uncommitted: bool,
        commits: bool,
    ) -> Result<SubmoduleWork, VcsError> {
        if !uncommitted && !commits {
            return Ok(SubmoduleWork::default());
        }
        let work = self.submodule_work(worktree_path)?;
        Ok(SubmoduleWork {
            commits: commits && work.commits,
            uncommitted: uncommitted && work.uncommitted,
        })
    }

    /// Whether removing the worktree would delete the only copy of commits or
    /// stashes made in a submodule, or in another repository that is in it. No
    /// status tells of them.
    fn has_commits_only_in_submodules(&self, worktree_path: &Path) -> Result<bool, VcsError> {
        Ok(self.submodule_work_for(worktree_path, false, true)?.commits)
    }

    /// Like [`Self::archive_worktree`], but when `allow_dirty` is `false`,
    /// refuses with [`DIRTY_WORKTREE_ERROR`] if the worktree has uncommitted
    /// changes, and with [`SUBMODULE_COMMITS_ERROR`] if
    /// [`Self::has_commits_only_in_submodules`], and avoids forced removal.
    fn archive_worktree_checked(
        &self,
        name: &str,
        path: &Path,
        allow_dirty: bool,
    ) -> Result<(), VcsError> {
        self.archive_worktree_checked_before(name, path, allow_dirty, &mut || Ok(()))
    }

    /// Like [`Self::archive_worktree_checked`], calling `before_remove`
    /// immediately before each destructive removal step (and before reporting
    /// dirty/submodule errors that a nested worktree could otherwise trigger).
    fn archive_worktree_checked_before(
        &self,
        name: &str,
        path: &Path,
        allow_dirty: bool,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        if !allow_dirty {
            if self.has_uncommitted_changes(path)? {
                before_remove()?;
                return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
            }
            let work = self.submodule_work(path)?;
            if work.uncommitted {
                before_remove()?;
                return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
            }
            if work.commits {
                before_remove()?;
                return Err(VcsError::new(SUBMODULE_COMMITS_ERROR));
            }
        }
        self.archive_worktree_before(name, path, before_remove)
    }

    /// [`Self::archive_worktree_checked`] for a worktree without uncommitted
    /// changes whose submodules may go with it. Git keeps one that has any
    /// unless it is told otherwise. One of them with commits that are nowhere
    /// else stops it with [`SUBMODULE_COMMITS_ERROR`], unless `lose_commits`.
    fn archive_clean_worktree(
        &self,
        name: &str,
        path: &Path,
        lose_commits: bool,
    ) -> Result<(), VcsError> {
        self.archive_clean_worktree_before(name, path, lose_commits, &mut || Ok(()))
    }

    /// Like [`Self::archive_clean_worktree`], calling `before_remove`
    /// immediately before each removal step (both unforced and forced).
    fn archive_clean_worktree_before(
        &self,
        name: &str,
        path: &Path,
        _lose_commits: bool,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        self.archive_worktree_checked_before(name, path, false, before_remove)
    }

    fn rename_worktree(&self, path: &Path, new_name: &str, new_path: &Path)
    -> Result<(), VcsError>;

    /// The branch (Git) or first bookmark (Jujutsu) a worktree is on.
    fn bookmark_name(&self, worktree_path: &Path) -> Result<Option<String>, VcsError>;

    /// The branch (Git) or local bookmark (Jujutsu) that may be deleted when
    /// archiving this worktree, or `None` if there is none or it must be kept
    /// (such as the repository's default branch or the branch checked out in
    /// the main worktree).
    fn deletable_branch(&self, worktree_path: &Path) -> Option<String>;

    /// What a local branch or bookmark points at, or `None` if there is none of
    /// that name. For Git, its commit. For Jujutsu, its change: the commit
    /// is made anew whenever a file in the worktree changes.
    fn branch_target(&self, branch: &str) -> Result<Option<String>, VcsError>;

    /// Delete a local branch (Git) or forget a local bookmark (Jujutsu) after
    /// its worktree has been removed, but only if it is still where it was
    /// seen: otherwise it is kept, with [`BRANCH_MOVED_ERROR`].
    fn delete_branch(&self, branch: &BranchAt) -> Result<(), VcsError>;

    /// When the worktree's latest commit was made, in seconds since the
    /// epoch (committer time). For Jujutsu, the newest non-empty change
    /// below the working copy: `@` itself is rewritten with every edit.
    /// `None` when there is no commit or it cannot be read.
    fn last_commit_time(&self, worktree_path: &Path) -> Option<i64>;

    /// When the worktree was last modified, in milliseconds since the epoch:
    /// the latest of its latest commit, any uncommitted working-tree changes,
    /// and the worktree directory itself.
    fn last_modified_time_ms(&self, worktree_path: &Path) -> Option<i64> {
        max_timestamp(
            self.last_commit_time(worktree_path).and_then(|s| s.checked_mul(1000)),
            path_modified_ms(worktree_path),
        )
    }

    /// Changes relative to the trunk.
    fn diff_stats(&self, worktree_path: &Path) -> Result<DiffStats, VcsError>;

    /// `None` when it cannot be determined.
    fn branch_health(&self, worktree_path: &Path) -> Option<BranchHealth>;

    /// Branches a new worktree could start from, sorted.
    fn list_branches(&self) -> Result<Vec<String>, VcsError> {
        Ok(self.list_branch_options()?.into_iter().map(|option| option.name).collect())
    }

    /// The same branches as [`Self::list_branches`], each saying whether it
    /// exists locally or only on a remote.
    fn list_branch_options(&self) -> Result<Vec<BranchOption>, VcsError>;

    /// Every local branch (Git) or bookmark (Jujutsu): the names a new one
    /// cannot take. Unlike [`Self::list_branch_options`], this never leaves out
    /// one that is checked out.
    fn local_branches(&self) -> Result<Vec<String>, VcsError> {
        let options = self.list_branch_options()?;
        Ok(options.into_iter().filter(|option| option.local).map(|option| option.name).collect())
    }

    /// Whether `branch` exists on the remote, so a link to it would resolve.
    fn is_branch_pushed(&self, branch: &str) -> bool;
}

/// Convert a [`std::time::SystemTime`] to milliseconds since the Unix epoch.
pub(crate) fn system_time_ms(time: std::time::SystemTime) -> Option<i64> {
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// The greater of two optional timestamps.
pub(crate) fn max_timestamp(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// When `path` was created, in milliseconds since the Unix epoch. `None` on
/// filesystems without birth time or when `path` cannot be stat'd.
pub fn path_created_ms(path: &Path) -> Option<i64> {
    system_time_ms(std::fs::metadata(path).ok()?.created().ok()?)
}

/// When `path` was last modified, in milliseconds since the Unix epoch.
pub fn path_modified_ms(path: &Path) -> Option<i64> {
    system_time_ms(std::fs::metadata(path).ok()?.modified().ok()?)
}

/// Like [`path_modified_ms`], without following symlinks.
pub(crate) fn symlink_modified_ms(path: &Path) -> Option<i64> {
    system_time_ms(std::fs::symlink_metadata(path).ok()?.modified().ok()?)
}

/// Decode stderr bytes preserving standalone 8-bit C1 control bytes
/// (`0x80..=0x9F`, such as raw CSI `0x9B`) as their C1 Unicode scalars
/// (`U+0080..=U+009F`) instead of `U+FFFD`, so escape stripping and redaction
/// still recognize raw 8-bit terminal escapes.
fn decode_stderr_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        match chunk.invalid() {
            [] => {}
            // Only a standalone 8-bit C1 byte (not a continuation byte of a
            // truncated UTF-8 sequence like `[0xE2, 0x9D]`) maps to C1.
            [byte] if (0x80..=0x9F).contains(byte) => out.push(char::from(*byte)),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

/// Clean text that a local VCS tool printed on stderr before returning or
/// embedding it in an error message: sign-ins, queries, fragments, and
/// token-like path segments in any address (including single-slash,
/// escaped-slash, and escape- or CR-split forms), as well as non-address
/// secrets (auth headers, `Bearer` tokens, secret assignments, well-known
/// token prefixes, JWTs, and PEM private keys), are replaced with `…`.
fn clean_stderr(bytes: &[u8]) -> String {
    without_secrets_in_plain_output(&decode_stderr_bytes(bytes))
}

/// Clean stderr captured with a byte cap of `max_bytes` (having read up to
/// `max_bytes + 1` bytes). When truncated, nothing of the partial output is
/// repeated, because a cut-off address does not show where its sign-in ends.
fn clean_bounded_stderr(bytes: &[u8], max_bytes: u64) -> String {
    if bytes.len() as u64 > max_bytes {
        "what it said was cut off".to_owned()
    } else {
        clean_stderr(bytes)
    }
}

/// Format a command invocation (`binary arg1 arg2 ...`) for an error message,
/// redacting split credential flags and bare copies across arguments while
/// keeping address redaction per argument so an address in one argument cannot
/// swallow `@` in a later argument (such as `jj -r @-`).
pub(crate) fn redacted_command(binary: &str, args: &[&str]) -> String {
    without_secrets_in_command(binary, args)
}

fn resolve_error(error: impl std::fmt::Display) -> VcsError {
    VcsError::new(without_secrets_in_output(&error.to_string()))
}

fn io_command_error(binary: &str, args: &[&str], error: impl std::fmt::Display) -> VcsError {
    VcsError::new(format!(
        "{}: {}",
        redacted_command(binary, args),
        without_secrets_in_output(&error.to_string())
    ))
}

/// A command-line tool: how to find it and how to run it.
#[derive(Clone, Debug)]
pub struct Tool {
    binary: String,
    configured: Option<String>,
    resolver: PathResolver,
}

/// The result of a command that ran to completion.
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Tool {
    pub fn new(binary: &str, configured: Option<String>, resolver: PathResolver) -> Self {
        Self { binary: binary.to_owned(), configured, resolver }
    }

    pub(crate) fn resolved_path(&self) -> Option<std::path::PathBuf> {
        self.resolver.resolve(&self.binary, self.configured.as_deref()).ok()
    }

    /// Build a [`Command`] with the resolved binary and login-shell `PATH`.
    pub(crate) fn command(&self, args: &[&str]) -> Result<Command, VcsError> {
        let program = self
            .resolver
            .resolve(&self.binary, self.configured.as_deref())
            .map_err(resolve_error)?;
        let mut cmd = Command::new(program);
        cmd.args(args).env("PATH", self.resolver.search_path());
        Ok(cmd)
    }

    /// Run to completion, whatever the exit status.
    pub(crate) fn output(&self, args: &[&str], cwd: &Path) -> Result<Output, VcsError> {
        self.output_with_env(args, cwd, &[])
    }

    /// Run to completion, returning raw stdout bytes for strict UTF-8 handling.
    pub(crate) fn output_raw(
        &self,
        args: &[&str],
        cwd: &Path,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.run_with_env_raw(args, cwd, &[], None)
    }

    /// The same, with more in the tool's environment.
    pub(crate) fn output_with_env(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &[(&str, &str)],
    ) -> Result<Output, VcsError> {
        self.run_with_env(args, cwd, env, None)
    }

    /// The same, writing `input` to the tool's standard input.
    pub(crate) fn output_with_env_and_stdin(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &[(&str, &str)],
        input: &[u8],
    ) -> Result<Output, VcsError> {
        self.run_with_env(args, cwd, env, Some(input))
    }

    /// Run with `input` on standard input, returning raw stdout bytes without
    /// lossy UTF-8 conversion.
    pub(crate) fn output_raw_with_stdin(
        &self,
        args: &[&str],
        cwd: &Path,
        input: &[u8],
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.run_with_env_raw(args, cwd, &[], Some(input))
    }

    /// Run with OS-string environment overrides and optional stdin, returning
    /// raw stdout bytes without lossy UTF-8 conversion.
    pub(crate) fn output_raw_with_os_env_and_stdin(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &[(&str, &OsStr)],
        input: Option<&[u8]>,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.run_with_env_raw(args, cwd, env, input)
    }

    fn run_with_env(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> Result<Output, VcsError> {
        let env: Vec<_> = env.iter().map(|(name, value)| (*name, OsStr::new(*value))).collect();
        let (code, stdout, stderr) = self.run_with_env_raw(args, cwd, &env, input)?;
        Ok(Output { code, stdout: String::from_utf8_lossy(&stdout).into_owned(), stderr })
    }

    fn run_with_env_raw(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &[(&str, &OsStr)],
        input: Option<&[u8]>,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        use std::io::Write;
        let program = self
            .resolver
            .resolve(&self.binary, self.configured.as_deref())
            .map_err(resolve_error)?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env("PATH", self.resolver.search_path())
            .envs(env.iter().copied())
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (output, write_result) = match input {
            None => (
                command.output().map_err(|error| io_command_error(&self.binary, args, error))?,
                Ok(()),
            ),
            Some(bytes) => {
                let mut child =
                    command.spawn().map_err(|error| io_command_error(&self.binary, args, error))?;
                let mut stdin = child.stdin.take();
                let (output, write_result) = std::thread::scope(|scope| {
                    let writer = stdin.take().map(|mut pipe| {
                        scope.spawn(move || {
                            pipe.write_all(bytes)?;
                            pipe.flush()
                        })
                    });
                    let output = child.wait_with_output();
                    let write_result = match writer {
                        Some(handle) => handle.join().unwrap_or_else(|_| {
                            Err(std::io::Error::other("stdin writer thread panicked"))
                        }),
                        None => Ok(()),
                    };
                    (output, write_result)
                });
                let output = output.map_err(|error| io_command_error(&self.binary, args, error))?;
                (output, write_result)
            }
        };
        let code = output.status.code().unwrap_or(-1);
        // If the child exited nonzero, let the caller report its stderr diagnostic;
        // if it exited zero after closing stdin early, surface the write failure.
        if code == 0
            && let Err(error) = write_result
        {
            return Err(VcsError::new(format!(
                "{}: failed writing stdin: {}",
                redacted_command(&self.binary, args),
                without_secrets_in_output(&error.to_string())
            )));
        }
        Ok((code, output.stdout, clean_stderr(&output.stderr)))
    }

    /// Run with the child's working directory bound directly to a pinned open
    /// directory file descriptor (`fchdir` in `pre_exec`) and return exact raw
    /// stdout bytes without lossy UTF-8 conversion.
    #[cfg(unix)]
    pub fn output_raw_in_dir_fd(
        &self,
        args: &[&str],
        dir_fd: std::os::unix::io::RawFd,
        env: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        use std::io::Write;
        use std::os::unix::process::CommandExt;

        let program = self
            .resolver
            .resolve(&self.binary, self.configured.as_deref())
            .map_err(resolve_error)?;
        let mut command = Command::new(program);
        command
            .args(args)
            .env("PATH", self.resolver.search_path())
            .envs(env.iter().copied())
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Bind the child's cwd directly to `dir_fd` before `exec` (at which
        // point `O_CLOEXEC` closes `dir_fd`), immune to concurrent pathname
        // swap/restore races on the worktree path.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(dir_fd) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (output, write_result) = match input {
            None => (
                command.output().map_err(|error| io_command_error(&self.binary, args, error))?,
                Ok(()),
            ),
            Some(bytes) => {
                let mut child =
                    command.spawn().map_err(|error| io_command_error(&self.binary, args, error))?;
                let mut stdin = child.stdin.take();
                let (output, write_result) = std::thread::scope(|scope| {
                    let writer = stdin.take().map(|mut pipe| {
                        scope.spawn(move || {
                            pipe.write_all(bytes)?;
                            pipe.flush()
                        })
                    });
                    let output = child.wait_with_output();
                    let write_result = match writer {
                        Some(handle) => handle.join().unwrap_or_else(|_| {
                            Err(std::io::Error::other("stdin writer thread panicked"))
                        }),
                        None => Ok(()),
                    };
                    (output, write_result)
                });
                let output = output.map_err(|error| io_command_error(&self.binary, args, error))?;
                (output, write_result)
            }
        };
        let code = output.status.code().unwrap_or(-1);
        if code == 0
            && let Err(error) = write_result
        {
            return Err(VcsError::new(format!(
                "{}: failed writing stdin: {}",
                redacted_command(&self.binary, args),
                without_secrets_in_output(&error.to_string())
            )));
        }
        Ok((code, output.stdout, clean_stderr(&output.stderr)))
    }

    /// Run and capture stdout up to `max_bytes` (plus stderr up to 64 KiB).
    /// Kills the child process and returns an error if stdout exceeds `max_bytes`.
    pub fn output_bounded(
        &self,
        args: &[&str],
        cwd: &Path,
        max_bytes: u64,
    ) -> Result<Output, VcsError> {
        let (code, stdout, stderr) = self.output_raw_bounded(args, cwd, max_bytes)?;
        Ok(Output { code, stdout: String::from_utf8_lossy(&stdout).into_owned(), stderr })
    }

    /// Run and capture raw stdout bytes up to `max_bytes` (plus stderr up to
    /// 64 KiB) without lossy UTF-8 conversion. Kills the child process and
    /// returns an error if stdout exceeds `max_bytes`.
    pub fn output_raw_bounded(
        &self,
        args: &[&str],
        cwd: &Path,
        max_bytes: u64,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.output_raw_bounded_with_stdin(args, cwd, None, max_bytes)
    }

    /// Run with optional stdin bytes and capture raw stdout up to `max_bytes`
    /// (plus stderr up to 64 KiB) without lossy UTF-8 conversion. Kills the
    /// child process and returns an error if stdout exceeds `max_bytes`.
    pub fn output_raw_bounded_with_stdin(
        &self,
        args: &[&str],
        cwd: &Path,
        input: Option<&[u8]>,
        max_bytes: u64,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        use std::io::{Read as _, Write as _};
        const MAX_STDERR_BYTES: u64 = 64 * 1024;

        let binary = self
            .resolver
            .resolve(&self.binary, self.configured.as_deref())
            .map_err(resolve_error)?;
        let mut command = Command::new(&binary);
        command
            .args(args)
            .current_dir(cwd)
            .env("PATH", self.resolver.search_path())
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child =
            command.spawn().map_err(|error| io_command_error(&self.binary, args, error))?;
        let mut stdin_pipe = child.stdin.take();
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let (write_res, stdout_res, stderr_res) = std::thread::scope(|scope| {
            let stdin_writer = input.map(|bytes| {
                let mut pipe = stdin_pipe.take();
                scope.spawn(move || -> std::io::Result<()> {
                    if let Some(mut pipe) = pipe.take() {
                        pipe.write_all(bytes)?;
                    }
                    Ok(())
                })
            });
            let err_reader = scope.spawn(move || -> std::io::Result<Vec<u8>> {
                let mut buf = Vec::new();
                if let Some(pipe) = stderr_pipe.take() {
                    pipe.take(MAX_STDERR_BYTES + 1).read_to_end(&mut buf)?;
                }
                Ok(buf)
            });
            let mut out_buf = Vec::new();
            let out_res = match stdout_pipe.take() {
                Some(pipe) => pipe.take(max_bytes + 1).read_to_end(&mut out_buf),
                None => Ok(0),
            };
            if out_buf.len() as u64 > max_bytes {
                let _ = child.kill();
            }
            let write_res = match stdin_writer {
                Some(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err(std::io::Error::other("stdin writer thread panicked"))),
                None => Ok(()),
            };
            let err_res = err_reader
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stderr reader thread panicked")));
            (write_res, out_res.map(|_| out_buf), err_res)
        });
        let status = child.wait().map_err(|error| io_command_error(&self.binary, args, error))?;
        let stdout_bytes =
            stdout_res.map_err(|error| io_command_error(&self.binary, args, error))?;
        if stdout_bytes.len() as u64 > max_bytes {
            return Err(VcsError::new(format!(
                "Output is too large to diff (exceeds {} MB).",
                max_bytes / (1024 * 1024)
            )));
        }
        let code = status.code().unwrap_or(-1);
        if code == 0
            && let Err(error) = write_res
        {
            return Err(VcsError::new(format!(
                "{}: failed writing stdin: {}",
                redacted_command(&self.binary, args),
                without_secrets_in_output(&error.to_string())
            )));
        }
        let stderr_bytes = stderr_res.unwrap_or_default();
        Ok((code, stdout_bytes, clean_bounded_stderr(&stderr_bytes, MAX_STDERR_BYTES)))
    }

    /// Run and capture up to `max_bytes` of raw stdout without buffering the
    /// rest of the stream. If stdout exceeds `max_bytes`, kills the child early
    /// and returns the prefix captured so far with `truncated == true`.
    /// When not truncated, returns an error on non-zero exit status.
    pub fn output_raw_prefix(
        &self,
        args: &[&str],
        cwd: &Path,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, bool), VcsError> {
        use std::io::Read as _;
        const MAX_STDERR_BYTES: u64 = 4 * 1024;

        let binary = self
            .resolver
            .resolve(&self.binary, self.configured.as_deref())
            .map_err(resolve_error)?;
        let mut command = Command::new(&binary);
        command
            .args(args)
            .current_dir(cwd)
            .env("PATH", self.resolver.search_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child =
            command.spawn().map_err(|error| io_command_error(&self.binary, args, error))?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let (stdout_res, stderr_res) = std::thread::scope(|scope| {
            let err_reader = scope.spawn(move || -> std::io::Result<Vec<u8>> {
                let mut buf = Vec::new();
                if let Some(pipe) = stderr_pipe.take() {
                    pipe.take(MAX_STDERR_BYTES + 1).read_to_end(&mut buf)?;
                }
                Ok(buf)
            });
            let mut out_buf = Vec::new();
            let out_res = match stdout_pipe.take() {
                Some(pipe) => pipe.take(max_bytes + 1).read_to_end(&mut out_buf),
                None => Ok(0),
            };
            if out_buf.len() as u64 > max_bytes {
                let _ = child.kill();
            }
            let err_res = err_reader
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stderr reader thread panicked")));
            (out_res.map(|_| out_buf), err_res)
        });
        let status = child.wait().map_err(|error| io_command_error(&self.binary, args, error))?;
        let mut stdout_bytes =
            stdout_res.map_err(|error| io_command_error(&self.binary, args, error))?;
        let truncated = stdout_bytes.len() as u64 > max_bytes;
        if truncated {
            stdout_bytes.truncate(max_bytes as usize);
            return Ok((stdout_bytes, true));
        }
        if !status.success() {
            let stderr = clean_bounded_stderr(&stderr_res.unwrap_or_default(), MAX_STDERR_BYTES);
            return Err(VcsError::new(format!(
                "{} failed (exit {}): {}",
                redacted_command(&self.binary, args),
                status.code().unwrap_or(-1),
                stderr.trim()
            )));
        }
        Ok((stdout_bytes, false))
    }

    /// Run and return stdout; a non-zero exit is an error carrying cleaned stderr.
    pub(crate) fn run(&self, args: &[&str], cwd: &Path) -> Result<String, VcsError> {
        let output = self.output(args, cwd)?;
        if output.code != 0 {
            return Err(VcsError::new(format!(
                "{} failed (exit {}): {}",
                redacted_command(&self.binary, args),
                output.code,
                output.stderr
            )));
        }
        Ok(output.stdout)
    }
}

/// Interpret a `git show` or `jj file show` result for [`committed_content`].
/// `Some("")` means the file does not exist in the commit (it is new).
pub fn parse_committed_output(code: i32, stdout: String, stderr: &str) -> Option<String> {
    if code == 0 {
        return Some(stdout);
    }
    // Not in the commit: the whole file is new.
    let absent = ["does not exist in", "exists on disk, but not in", "No such path"];
    absent.iter().any(|marker| stderr.contains(marker)).then(String::new)
}

/// A file as it was in the last commit, for showing what has changed in
/// it since. `Some("")` for a file the commit does not have (it is new);
/// `None` when the file is in no repository or the version control tool
/// could not answer.
pub fn committed_content(
    file: &Path,
    config: &AppConfig,
    resolver: &PathResolver,
) -> Option<String> {
    let dir = file.parent()?;
    let name = file.file_name()?.to_string_lossy().into_owned();
    // The nearest repository above the file decides which tool to ask.
    let vcs = dir.ancestors().find_map(|dir| detect_vcs_type(dir).ok())?;
    let (tool, args): (Tool, Vec<String>) = match vcs {
        VcsType::Jj => (
            Tool::new("jj", config.jj_path.clone(), resolver.clone()),
            // `@-` is the commit the working copy sits on.
            vec!["file".into(), "show".into(), "-r".into(), "@-".into(), "--".into(), name],
        ),
        VcsType::Git => (
            Tool::new("git", config.git_path.clone(), resolver.clone()),
            vec!["show".into(), format!("HEAD:./{name}")],
        ),
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = tool.output(&args, dir).ok()?;
    parse_committed_output(output.code, output.stdout, &output.stderr)
}

/// Bounded variant of [`committed_content`] that caps VCS stdout at `max_bytes`
/// at the source so huge committed blobs cannot exhaust memory.
pub fn committed_content_bounded(
    file: &Path,
    config: &AppConfig,
    resolver: &PathResolver,
    max_bytes: u64,
) -> Result<Option<String>, String> {
    let Some(dir) = file.parent() else {
        return Ok(None);
    };
    let Some(name) = file.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Ok(None);
    };
    let Some(vcs) = dir.ancestors().find_map(|dir| detect_vcs_type(dir).ok()) else {
        return Ok(None);
    };
    let (tool, run_dir, args): (Tool, PathBuf, Vec<String>) = match vcs {
        VcsType::Jj => {
            let jj = Tool::new("jj", config.jj_path.clone(), resolver.clone());
            let Ok(root_out) = jj.output_bounded(&["workspace", "root"], dir, 4096) else {
                return Ok(None);
            };
            if root_out.code != 0 {
                return Ok(None);
            }
            let raw_root = PathBuf::from(root_out.stdout.trim());
            let canonical_root =
                std::fs::canonicalize(&raw_root).unwrap_or_else(|_| raw_root.clone());
            let canonical_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            let full_canonical = canonical_dir.join(&name);
            let Ok(rel) = full_canonical.strip_prefix(&canonical_root) else {
                return Ok(None);
            };
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let operand = jj_changes::exact_file(&rel_str);
            (
                jj,
                canonical_root,
                vec!["file".into(), "show".into(), "-r".into(), "@-".into(), "--".into(), operand],
            )
        }
        VcsType::Git => (
            Tool::new("git", config.git_path.clone(), resolver.clone()),
            dir.to_path_buf(),
            vec!["show".into(), format!("HEAD:./{name}")],
        ),
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match tool.output_bounded(&args, &run_dir, max_bytes) {
        Ok(output) => Ok(parse_committed_output(output.code, output.stdout, &output.stderr)),
        Err(err) if err.0.contains("too large") => Err(err.0),
        Err(_) => Ok(None),
    }
}

/// Resolve `file` through symlinks when it is a symbolic link so `git blame`
/// attributes the target file's content against the target's history rather
/// than comparing the target's text against the 1-line symlink blob.
fn resolve_blame_target(file: &Path) -> PathBuf {
    match std::fs::symlink_metadata(file) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf())
        }
        _ => file.to_path_buf(),
    }
}

/// Run `git blame --porcelain` on a local file.
///
/// When `contents` is `Some`, passes those bytes via `--contents -` so unsaved
/// editor buffers and uncommitted edits annotate at their exact live line numbers.
pub fn git_blame(
    file: &Path,
    contents: Option<&[u8]>,
    config: &AppConfig,
    resolver: &PathResolver,
) -> Result<git_blame::BlameFile, git_blame::BlameError> {
    use git_blame::{BlameError, MAX_BLAME_BYTES, interpret_blame_error, parse_blame_porcelain};
    let target_file = resolve_blame_target(file);
    let dir = target_file.parent().ok_or(BlameError::NotAGitRepo)?;
    let name = target_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| BlameError::Failed("Invalid file path.".to_owned()))?;
    // Colocated jj+git repos also carry `.git`, so check for `.git` directly.
    if !dir.ancestors().any(|ancestor| ancestor.join(".git").exists()) {
        return Err(BlameError::NotAGitRepo);
    }
    let git = Tool::new("git", config.git_path.clone(), resolver.clone());
    let target = format!("./{name}");
    let mut args = vec!["--literal-pathspecs", "blame", "--porcelain"];
    if contents.is_some() {
        args.extend(["--contents", "-"]);
    }
    args.extend(["--", &target]);
    let (code, stdout, stderr) = git
        .output_raw_bounded_with_stdin(&args, dir, contents, MAX_BLAME_BYTES)
        .map_err(|err| {
            if err.0.contains("too large") {
                BlameError::TooLarge
            } else {
                BlameError::Failed(err.0)
            }
        })?;
    if code != 0 {
        return Err(interpret_blame_error(code, &stderr));
    }
    parse_blame_porcelain(&stdout)
}

/// Fetch the full commit message (`%B`) for `hash` in the repository containing `file`.
pub fn git_commit_message(
    file: &Path,
    hash: &str,
    config: &AppConfig,
    resolver: &PathResolver,
) -> Result<String, git_blame::BlameError> {
    use git_blame::{BlameError, MAX_COMMIT_MESSAGE_BYTES, is_full_blame_hash};
    if !is_full_blame_hash(hash) || hash.bytes().all(|b| b == b'0') {
        return Err(BlameError::Failed("Invalid commit hash.".to_owned()));
    }
    let target_file = resolve_blame_target(file);
    let dir = target_file.parent().ok_or(BlameError::NotAGitRepo)?;
    if !dir.ancestors().any(|ancestor| ancestor.join(".git").exists()) {
        return Err(BlameError::NotAGitRepo);
    }
    let git = Tool::new("git", config.git_path.clone(), resolver.clone());
    let (code, stdout, stderr) = git
        .output_raw_bounded(
            &["--literal-pathspecs", "show", "--no-patch", "--format=%B", hash, "--"],
            dir,
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .map_err(|err| {
            if err.0.contains("too large") {
                BlameError::TooLarge
            } else {
                BlameError::Failed(err.0)
            }
        })?;
    if code != 0 {
        let msg = stderr.trim();
        return Err(BlameError::Failed(if msg.is_empty() {
            format!("git show failed (exit {code}).")
        } else {
            msg.to_owned()
        }));
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

/// Read the totals from the last line of `diff --stat` output, e.g.
/// ` 3 files changed, 10 insertions(+), 2 deletions(-)`.
pub fn parse_diff_stat_summary(output: &str) -> DiffStats {
    let last_line = output.trim().lines().last().unwrap_or("");
    let number_before = |word: &str| -> u32 {
        last_line
            .find(word)
            .and_then(|index| last_line[..index].split_whitespace().last())
            .and_then(|number| number.parse().ok())
            .unwrap_or(0)
    };
    DiffStats {
        additions: number_before(" insertion"),
        deletions: number_before(" deletion"),
        files_changed: number_before(" file"),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A resolver that searches the test process's own `PATH`.
    pub fn resolver() -> PathResolver {
        PathResolver::with_search_path(std::env::var("PATH").unwrap_or_default())
    }

    pub fn tool(binary: &str) -> Tool {
        Tool::new(binary, None, resolver())
    }

    /// As [`resolver`], but finds first a git, made in `dir`, that refuses
    /// `check-attr --source` as one before 2.40 does.
    pub fn old_git_resolver(dir: &Path) -> PathResolver {
        use std::os::unix::fs::PermissionsExt;
        const GIT: &str = r#"#!/bin/sh
PATH=${PATH#*:}
before=
for arg; do
  case "$before $arg" in
  'check-attr --source') echo "error: unknown option \`source'" >&2; exit 129 ;;
  esac
  before=$arg
done
exec git "$@"
"#;
        let bin = dir.join("old-git");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("git"), GIT).unwrap();
        std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        PathResolver::with_search_path(format!("{}:{path}", bin.display()))
    }

    pub fn has(binary: &str) -> bool {
        resolver().resolve(binary, None).is_ok()
    }

    /// Whether the installed Jujutsu, 0.40 or newer, says where the workspaces
    /// of `repo` are.
    pub fn jj_records_roots(repo: &Path) -> bool {
        let jj = resolver().resolve("jj", None).unwrap();
        let list = ["workspace", "list", "--ignore-working-copy", "-T", "root"];
        let listed = Command::new(jj).args(list).current_dir(repo).output().unwrap();
        let said = VcsError::new(String::from_utf8_lossy(&listed.stderr).into_owned());
        let too_old = jj_changes::is_unsupported_template_flag(&said)
            || said.0.contains("Failed to parse template");
        assert!(listed.status.success() || too_old, "{}: {said:?}", listed.status);
        !too_old
    }

    /// Run a setup command, panicking with its output if it fails.
    pub fn sh(cwd: &Path, script: &str) {
        let output = Command::new("/bin/sh")
            .args(["-c", script])
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.test")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.test")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("JJ_USER", "Test")
            .env("JJ_EMAIL", "test@example.test")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{script}\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A temporary directory with symlinks resolved, since Git reports real paths.
    pub fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        (dir, real)
    }

    fn copy_dir_all(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            // A lock file git made and removed while this ran is not part
            // of the repository: skip what is gone by the time it is read.
            let kind = match entry.file_type() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                kind => kind.unwrap(),
            };
            let target = dst.join(entry.file_name());
            if kind.is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else {
                match std::fs::copy(entry.path(), target) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    copied => {
                        copied.unwrap();
                    }
                }
            }
        }
    }

    /// Copy a pre-initialized empty Git repository on `main` (with test user
    /// identity, `commit.gpgsign=false`, `core.autocrlf=false`) into `dst`,
    /// avoiding spawning five `git` processes per test.
    pub fn init_empty_git_repo(dst: &Path) {
        static TEMPLATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let src = TEMPLATE
            .get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                sh(
                    dir.path(),
                    "git init -q -b main && git config gc.auto 0 && git config maintenance.auto false && git config user.name Tester && git config user.email t@example.com && git config commit.gpgsign false && git config core.autocrlf false",
                );
                dir
            })
            .path();
        copy_dir_all(src, dst);
    }

    /// A Git repository on `main` with one commit.
    pub fn git_repo(parent: &Path, name: &str) -> PathBuf {
        static TEMPLATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let src = TEMPLATE
            .get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                sh(
                    dir.path(),
                    "git init -q -b main && git config gc.auto 0 && git config maintenance.auto false && echo one > file.txt && git add . && git commit -q -m first",
                );
                dir
            })
            .path();
        let repo = parent.join(name);
        copy_dir_all(src, &repo);
        repo
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jj_is_preferred_over_git() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_vcs_type(dir.path()).is_err());
        // A worktree has a `.git` file rather than a directory.
        std::fs::write(dir.path().join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(detect_vcs_type(dir.path()), Ok(VcsType::Git));
        std::fs::create_dir(dir.path().join(".jj")).unwrap();
        assert_eq!(detect_vcs_type(dir.path()), Ok(VcsType::Jj));
    }

    #[test]
    fn diff_stat_totals() {
        let output = " a.rs | 4 ++--\n b.rs | 9 +++++++++\n 2 files changed, 11 insertions(+), 2 deletions(-)\n";
        assert_eq!(
            parse_diff_stat_summary(output),
            DiffStats { additions: 11, deletions: 2, files_changed: 2 }
        );
        assert_eq!(
            parse_diff_stat_summary(" 1 file changed, 1 insertion(+)"),
            DiffStats { additions: 1, deletions: 0, files_changed: 1 }
        );
        assert_eq!(parse_diff_stat_summary(""), DiffStats::default());
        assert_eq!(
            parse_diff_stat_summary("0 files changed, 0 insertions(+), 0 deletions(-)"),
            DiffStats::default()
        );
    }

    #[test]
    fn tool_errors_and_stderr_hide_secrets_and_truncated_stderr() {
        let (_guard, root) = test_support::scratch();
        let sh = test_support::tool("sh");

        // Tool::run cleans sign-ins, queries, path tokens, single-slash and
        // escaped-slash addresses from stderr, and cleans command arguments
        // independently so an address in one arg never swallows `@` in a later arg.
        let err = sh
            .run(
                &[
                    "-c",
                    concat!(
                        "printf '%s\\n' ",
                        "'fatal: bad config line 2 in file /tmp/https://build:s3cret@forge.test/config' ",
                        "'fatal: single /tmp/https:/build:s3cret@forge.test/config' ",
                        "'fatal: escaped https:\\/\\/build:s3cret@forge.test/repo' ",
                        "'fatal: query https://forge.test/repo?token=q_secret#frag_secret' ",
                        "'fatal: token https://forge.test/tok1234567890abcd/repo' >&2; exit 128"
                    ),
                    "--",
                    "/tmp/https://arguser:argpass@forge.test/wt",
                    "/tmp/https://forge.test/ws",
                    "-r",
                    "@-",
                ],
                &root,
            )
            .unwrap_err();
        for leaked in
            ["s3cret", "build:", "q_secret", "frag_secret", "tok1234567890abcd", "argpass"]
        {
            assert!(!err.0.contains(leaked), "leaked {leaked:?} in: {}", err.0);
        }
        assert!(err.0.contains("https://…@forge.test/config"), "{}", err.0);
        assert!(err.0.contains("https:/…@forge.test/config"), "{}", err.0);
        assert!(err.0.contains("https://…@forge.test/repo"), "{}", err.0);
        assert!(err.0.contains("https://forge.test/repo?…"), "{}", err.0);
        assert!(err.0.contains("https://forge.test/…/repo"), "{}", err.0);
        assert!(err.0.contains("/tmp/https://…@forge.test/wt"), "{}", err.0);
        assert!(err.0.contains("/tmp/https://forge.test/ws -r @-"), "{}", err.0);

        // Bounded stderr truncation refuses to repeat partial output that could
        // cut an address before `@`.
        let (code, _, stderr) = sh
            .output_raw_bounded(
                &[
                    "-c",
                    "python3 -c 'import sys; sys.stderr.write(\"a\" * 65520 + \"https://build:s3cret@forge.test/repo\")'; exit 1",
                ],
                &root,
                1024,
            )
            .unwrap();
        assert_eq!(code, 1);
        assert!(!stderr.contains("s3cret"), "{stderr}");
        assert_eq!(stderr, "what it said was cut off");

        let prefix_err = sh
            .output_raw_prefix(
                &[
                    "-c",
                    "python3 -c 'import sys; sys.stderr.write(\"a\" * 4085 + \"https://build:s3cret@forge.test/repo\")'; exit 1",
                ],
                &root,
                1024,
            )
            .unwrap_err();
        assert!(!prefix_err.0.contains("s3cret"), "{}", prefix_err.0);
        assert!(prefix_err.0.contains("what it said was cut off"), "{}", prefix_err.0);

        // Tool::run also hides non-address secrets from both stderr and command
        // arguments (`Bearer` tokens, `Authorization` headers, secret assignments,
        // and provider tokens).
        let ghp = "ghp_0123456789abcdef0123456789abcdef0123";
        let non_addr_err = sh
            .run(
                &[
                    "-c",
                    &format!(
                        "printf '%s\\n' \
                         'fatal: authentication failed: Bearer sample-value' \
                         'Authorization: Basic dXNlcjpwYXNz' \
                         'GITHUB_TOKEN=secret-token-12345' \
                         'rejected {ghp}' >&2; exit 128"
                    ),
                    "--",
                    "http.extraHeader=Authorization: Bearer arg-bearer-123",
                    &format!("/tmp/{ghp}/repo"),
                ],
                &root,
            )
            .unwrap_err();
        for leaked in ["sample-value", "dXNlcjpwYXNz", "secret-token-12345", ghp, "arg-bearer-123"]
        {
            assert!(!non_addr_err.0.contains(leaked), "leaked {leaked:?} in: {}", non_addr_err.0);
        }
        assert!(
            non_addr_err.0.contains("fatal: authentication failed: Bearer …"),
            "{}",
            non_addr_err.0
        );
        assert!(non_addr_err.0.contains("Authorization: Basic …"), "{}", non_addr_err.0);
        assert!(non_addr_err.0.contains("GITHUB_TOKEN=…"), "{}", non_addr_err.0);
        assert!(non_addr_err.0.contains("rejected …"), "{}", non_addr_err.0);
        assert!(
            non_addr_err.0.contains("http.extraHeader=Authorization: Bearer …"),
            "{}",
            non_addr_err.0
        );
        assert!(non_addr_err.0.contains("/tmp/…/repo"), "{}", non_addr_err.0);

        // Split credential flags (`--token value`), bare copies across args,
        // password assignments after a URL in an arg, raw 8-bit CSI (`0x9B`),
        // and CR-split schemes are all hidden.
        let emit = root.join("emit-split-secrets.sh");
        std::fs::write(
            &emit,
            "printf 'fatal: https:\\23331m//build:s3cret@forge.test/cfg\\nhttps:\\r//cruser:crpass@forge.test/cfg\\n' >&2\nexit 128\n",
        )
        .unwrap();
        let emit_path = emit.to_string_lossy().into_owned();
        let split_err = sh
            .run(
                &[
                    &emit_path,
                    "--token",
                    "split-flag-secret",
                    "split-flag-secret",
                    "Deploy https://forge.test/repo PASSWORD=ops@private-suffix",
                ],
                &root,
            )
            .unwrap_err();
        for leaked in
            ["s3cret", "build:", "cruser", "crpass", "split-flag-secret", "private-suffix"]
        {
            assert!(!split_err.0.contains(leaked), "leaked {leaked:?} in: {}", split_err.0);
        }
        assert!(split_err.0.contains("https://…@forge.test/cfg"), "{}", split_err.0);
        assert!(split_err.0.contains("https:\n//…@forge.test/cfg"), "{}", split_err.0);
        assert!(split_err.0.contains("--token … …"), "{}", split_err.0);
        assert!(
            split_err.0.contains("Deploy https://forge.test/repo PASSWORD=…"),
            "{}",
            split_err.0
        );

        // Truncated UTF-8 bytes whose continuation byte is in 0x80..=0x9F
        // (such as E2 9D) must decode to U+FFFD rather than a C1 OSC introducer
        // that would swallow the rest of the diagnostic.
        let truncated_utf8 = clean_stderr(b"bad path \xe2\x9d: permission denied");
        assert_eq!(truncated_utf8, "bad path \u{FFFD}: permission denied");

        // detect_vcs hides sign-ins in a non-repository path.
        let not_repo = root.join("https:").join("build:s3cret@forge.test");
        let detect_err =
            detect_vcs(&not_repo, &AppConfig::default(), &test_support::resolver()).err().unwrap();
        assert!(!detect_err.0.contains("s3cret"), "{}", detect_err.0);
    }
}

#[cfg(test)]
mod committed_tests {
    use super::*;

    #[test]
    fn the_committed_version_of_a_file_is_read_from_git() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let done = Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/a.txt"), "committed\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "first",
        ]);
        std::fs::write(repo.join("src/a.txt"), "edited\n").unwrap();
        std::fs::write(repo.join("src/new.txt"), "new\n").unwrap();

        let (config, resolver) = (AppConfig::default(), PathResolver::default());
        let read = |path: &str| committed_content(&repo.join(path), &config, &resolver);
        assert_eq!(read("src/a.txt").as_deref(), Some("committed\n"));
        assert_eq!(read("src/new.txt").as_deref(), Some(""), "a file the commit lacks is new");
        // Outside any repository there is nothing to compare with.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("x"), "").unwrap();
        // (The temporary directory may itself sit inside a repository on
        // some machines; only assert when it does not.)
        if outside.path().ancestors().all(|dir| detect_vcs_type(dir).is_err()) {
            assert_eq!(committed_content(&outside.path().join("x"), &config, &resolver), None);
        }
    }

    #[test]
    fn real_git_blame_handles_commits_unsaved_edits_symlinks_and_messages() {
        if !test_support::has("git") {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let run_git = |args: &[&str], author: &str, email: &str, date: &str| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", author)
                .env("GIT_AUTHOR_EMAIL", email)
                .env("GIT_COMMITTER_NAME", author)
                .env("GIT_COMMITTER_EMAIL", email)
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init"], "Alice Dev", "alice@example.com", "1700000000 +0000");
        let file = dir.path().join("hello.rs");
        std::fs::write(&file, "line 1\nline 2\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("hello.rs", dir.path().join("link.rs")).unwrap();
        }
        run_git(&["add", "."], "Alice Dev", "alice@example.com", "1700000000 +0000");
        run_git(
            &["commit", "-m", "First commit\n\nDetailed body text."],
            "Alice Dev",
            "alice@example.com",
            "1700000000 +0000",
        );

        std::fs::write(&file, "line 1\nline 2\nline 3\n").unwrap();
        run_git(
            &["commit", "-am", "Second commit"],
            "Bob Ops",
            "bob@example.com",
            "1700086400 +0000",
        );

        let config = AppConfig::default();
        let res = test_support::resolver();

        // Blame with unsaved in-memory edit on line 2.
        let edited = b"line 1\nline 2 edited\nline 3\n";
        let blame = git_blame(&file, Some(edited), &config, &res).expect("git blame");
        assert_eq!(blame.lines.len(), 3);
        let (_, c0) = blame.line_info(0).unwrap();
        let (_, c1) = blame.line_info(1).unwrap();
        let (_, c2) = blame.line_info(2).unwrap();
        assert_eq!(c0.author, "Alice Dev");
        assert_eq!(c0.summary, "First commit");
        assert!(!c0.is_uncommitted);
        assert!(c1.is_uncommitted);
        assert_eq!(c2.author, "Bob Ops");
        assert_eq!(c2.summary, "Second commit");
        assert!(!c2.is_uncommitted);

        // Tracked symlink resolves to its target file instead of blaming the symlink blob.
        #[cfg(unix)]
        {
            let link = dir.path().join("link.rs");
            let target_bytes = std::fs::read(&link).unwrap();
            let link_blame = git_blame(&link, Some(&target_bytes), &config, &res).expect("symlink");
            assert_eq!(link_blame.lines.len(), 3);
            assert!(!link_blame.line_info(0).unwrap().1.is_uncommitted);
            assert_eq!(link_blame.line_info(0).unwrap().1.author, "Alice Dev");
            assert_eq!(link_blame.line_info(2).unwrap().1.author, "Bob Ops");
        }

        // Fetch full multi-line commit message for the first commit.
        let full_msg =
            git_commit_message(&file, &c0.hash, &config, &res).expect("full commit message");
        assert!(full_msg.contains("First commit"));
        assert!(full_msg.contains("Detailed body text."));

        // Untracked file produces Untracked error.
        let untracked = dir.path().join("new.rs");
        std::fs::write(&untracked, "brand new\n").unwrap();
        assert_eq!(
            git_blame(&untracked, None, &config, &res),
            Err(git_blame::BlameError::Untracked)
        );

        // File outside a git repo produces NotAGitRepo.
        let outside_dir = tempfile::tempdir().expect("outside");
        let outside_file = outside_dir.path().join("plain.txt");
        std::fs::write(&outside_file, "hi\n").unwrap();
        assert_eq!(
            git_blame(&outside_file, None, &config, &res),
            Err(git_blame::BlameError::NotAGitRepo)
        );
    }
}
