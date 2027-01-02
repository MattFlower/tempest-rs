//! Repositories the user has added and the worktrees in them.
//!
//! [`WorktreeManager`] is the authority on both. Its methods run VCS
//! commands and block, so it belongs on a background thread behind a lock;
//! the UI keeps its own copy of the lists and refreshes it from what these
//! methods return. Sidebar details are gathered without the lock: take
//! [`WorktreeManager::sidebar_targets`], then call
//! [`SidebarTarget::info`] on each.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{
    AppConfig, PathResolver, Paths, RepoSettings, RepoSettingsStore, WorktreeOrder,
    load_repo_paths, save_repo_paths, to_pretty_json, write_atomic,
};
use crate::redact::{
    CollectedSecrets, path_known_secrets, redact_host_paths_error, redact_path_preserving_breaks,
    without_secrets_in_output, without_secrets_in_output_collecting,
    without_secrets_in_plain_output_with_known, without_secrets_in_plain_path,
};
use crate::types::{SUBMODULE_COMMITS, UNCOMMITTED_CHANGES, VcsType};
use crate::vcs::{
    BaseSpec, BranchAt, BranchHealth, DiffStats, GitProvider, ResolvedBase, SubmoduleWork, Tool,
    VcsError, VcsProvider, detect_vcs, detect_vcs_type, path_created_ms,
};
use crate::worktree_include::{
    CopyLimits, DirIdentity, ExpectedWorktreeIdentity, PinnedDir, WORKTREE_INCLUDE_FILE,
    WorktreeIncludeReport, copy_worktree_includes_pinned, open_pinned_dir,
    snapshot_git_worktree_dirs,
};
use crate::worktree_titles::{self, TitleOutcome, TitleSource};

/// A pull request that a worktree was checked out from, persisted in
/// `pr-checkouts.json` keyed by worktree path so both Git and Jujutsu checkouts
/// (including fork PRs, non-`origin` remotes, custom names, and CLI/MCP
/// creations) retain their exact pull request target across restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrCheckoutLink {
    /// Repository slug (`owner/repo`) the pull request belongs to.
    pub repo_slug: String,
    pub number: u64,
    pub url: String,
    /// Local branch checked out for the PR (Git: `tempest/pr-…`; Jujutsu: `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Verified commit OID of the fetched pull request head.
    pub head_oid: String,
}

/// Persistent mapping from worktree paths to the pull request they were checked
/// out from (`pr-checkouts.json`). Uses a locked, fail-closed read-modify-write
/// cycle so CLI, MCP, and app processes never clobber each other.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrCheckoutStore {
    file: PathBuf,
    links: BTreeMap<String, PrCheckoutLink>,
}

struct PrCheckoutFileLock {
    _file: fs::File,
}

impl PrCheckoutFileLock {
    fn acquire(target_file: &Path) -> io::Result<Self> {
        if let Some(parent) = target_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut lock_name = target_file.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        #[cfg(unix)]
        {
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if rc == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
impl Drop for PrCheckoutFileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl PrCheckoutStore {
    /// Load for read-only display. Returns an empty map if the file is missing
    /// or unreadable; mutations must use [`Self::update`] / [`Self::update_if_changed`]
    /// so a corrupt or unreadable file is never overwritten with an empty map.
    pub fn load(paths: &Paths) -> Self {
        Self::load_from(paths.pr_checkouts_file())
    }

    pub fn load_from(file: PathBuf) -> Self {
        Self::try_load_from(file.clone()).unwrap_or_else(|_| Self { file, links: BTreeMap::new() })
    }

    pub fn try_load_from(file: PathBuf) -> Result<Self, String> {
        let raw = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self { file, links: BTreeMap::new() });
            }
            Err(error) => return Err(format!("could not read {}: {error}", file.display())),
        };
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|error| format!("corrupt {}: {error}", file.display()))?;
        let Some(map) = parsed.as_object() else {
            return Err(format!("corrupt {}: expected JSON object", file.display()));
        };
        let mut links = BTreeMap::new();
        for (path, value) in map {
            let link =
                serde_json::from_value::<PrCheckoutLink>(value.clone()).map_err(|error| {
                    format!("corrupt entry for {path:?} in {}: {error}", file.display())
                })?;
            links.insert(path.clone(), link);
        }
        Ok(Self { file, links })
    }

    pub fn update_if_changed(
        paths: &Paths,
        f: impl FnOnce(&mut Self) -> bool,
    ) -> Result<bool, String> {
        Self::update_if_changed_at(paths, f).map(|(changed, _)| changed)
    }

    pub(crate) fn update_if_changed_at(
        paths: &Paths,
        f: impl FnOnce(&mut Self) -> bool,
    ) -> Result<(bool, Instant), String> {
        let file = paths.pr_checkouts_file();
        let _lock = PrCheckoutFileLock::acquire(&file)
            .map_err(|error| format!("could not lock {}: {error}", file.display()))?;
        let mut store = Self::try_load_from(file)?;
        let changed = f(&mut store);
        if changed {
            store
                .save()
                .map_err(|error| format!("could not write {}: {error}", store.file.display()))?;
        }
        // Sample while still holding the file lock so any later writer on this
        // path starts strictly after this timestamp.
        Ok((changed, Instant::now()))
    }

    pub fn update<R>(paths: &Paths, f: impl FnOnce(&mut Self) -> R) -> Result<R, String> {
        Self::update_at(paths, f).map(|(out, _)| out)
    }

    pub(crate) fn update_at<R>(
        paths: &Paths,
        f: impl FnOnce(&mut Self) -> R,
    ) -> Result<(R, Instant), String> {
        let file = paths.pr_checkouts_file();
        let _lock = PrCheckoutFileLock::acquire(&file)
            .map_err(|error| format!("could not lock {}: {error}", file.display()))?;
        let mut store = Self::try_load_from(file)?;
        let out = f(&mut store);
        store
            .save()
            .map_err(|error| format!("could not write {}: {error}", store.file.display()))?;
        // Sample while still holding the file lock so any later writer on this
        // path starts strictly after this timestamp.
        Ok((out, Instant::now()))
    }

    pub fn get(&self, worktree_path: &str) -> Option<&PrCheckoutLink> {
        self.links.get(worktree_path)
    }

    pub fn all(&self) -> &BTreeMap<String, PrCheckoutLink> {
        &self.links
    }

    pub fn set(&mut self, worktree_path: &str, link: PrCheckoutLink) {
        self.links.insert(worktree_path.to_owned(), link);
    }

    pub fn remove(&mut self, worktree_path: &str) -> bool {
        self.links.remove(worktree_path).is_some()
    }

    pub fn migrate(&mut self, old_path: &str, new_path: &str) -> bool {
        let Some(link) = self.links.remove(old_path) else {
            return false;
        };
        self.links.insert(new_path.to_owned(), link);
        true
    }

    fn save(&self) -> io::Result<()> {
        write_atomic(&self.file, &to_pretty_json(&self.links))
    }
}

/// The remote a repository here is known by: `origin`, or the only one it has.
fn origin_name(git: &Tool, repo_path: &str) -> Result<Option<String>, String> {
    let names = git.output(&["remote"], Path::new(repo_path)).map_err(|error| error.to_string())?;
    if names.code != 0 {
        return Err(format!("git remote failed: {}", names.stderr.trim()));
    }
    let names: Vec<&str> =
        names.stdout.lines().map(str::trim).filter(|name| !name.is_empty()).collect();
    Ok(match names[..] {
        _ if names.contains(&"origin") => Some("origin".to_owned()),
        [only] => Some(only.to_owned()),
        _ => None,
    })
}

/// [`WorktreeManager::read_origin_url`] without the manager, whose lock is
/// held for as long as a worktree is being made.
pub fn read_origin_url(git: &Tool, repo_path: &str) -> Result<Option<String>, String> {
    let Some(remote) = origin_name(git, repo_path)? else {
        return Ok(None);
    };
    // As configured, not as `insteadOf` rewrites it.
    let key = format!("remote.{remote}.url");
    let url = git
        .output(&["config", "--null", "--get-all", &key], Path::new(repo_path))
        .map_err(|error| error.to_string())?;
    // 1 is for one that is not set.
    if !matches!(url.code, 0 | 1) {
        return Err(format!("git config failed: {}", url.stderr.trim()));
    }
    let url = printed_remote_url(&url.stdout).map(|url| url.trim().to_owned());
    Ok(url.filter(|url| !url.is_empty()))
}

/// Where a worktree on a host starts for one that starts from a bookmark here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartOnHost {
    /// The branch of the remote's that it is. `jj` calls one that is only
    /// there `name@remote`.
    pub branch: String,
    /// Whether the remote is known here to have it.
    pub is_on_remote: bool,
    /// Whether the remote is known here to have all that the bookmark has.
    pub is_pushed: bool,
}

impl StartOnHost {
    pub fn of_bookmark(tools: &crate::pr::Tools, repo_path: &str, bookmark: &str) -> Self {
        let Ok(Some(remote)) = origin_name(&tools.git, repo_path) else {
            return Self { branch: bookmark.to_owned(), is_on_remote: false, is_pushed: false };
        };
        let of_remote = bookmark.strip_suffix(&format!("@{remote}"));
        let branch = of_remote.unwrap_or(bookmark);
        let there = format!("refs/remotes/{remote}/{branch}");
        let git = |args: &[&str]| {
            tools.git.output(args, Path::new(repo_path)).is_ok_and(|said| said.code == 0)
        };
        let is_on_remote = git(&["show-ref", "--verify", "--quiet", &there]);
        let has_all = || {
            // One that cannot be asked about may have more.
            bookmark_commits(&tools.jj, repo_path, branch).is_some_and(|commits| {
                commits.iter().all(|commit| git(&["merge-base", "--is-ancestor", commit, &there]))
            })
        };
        Self {
            branch: branch.to_owned(),
            is_on_remote,
            is_pushed: is_on_remote && (of_remote.is_some() || has_all()),
        }
    }
}

/// The commits the bookmark `name` is at here: none when only a remote has it,
/// more than one when it is in conflict. `jj` is asked, as git's own branch
/// stays behind when the bookmark is moved in another workspace. None when `jj`
/// could not tell.
fn bookmark_commits(jj: &Tool, repo_path: &str, name: &str) -> Option<Vec<String>> {
    let name = name.replace('\\', "\\\\").replace('"', "\\\"");
    let revset = format!("bookmarks(exact:\"{name}\")");
    let args = [
        "--no-pager",
        "--color=never",
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        &revset,
        "-T",
        r#"commit_id ++ "\n""#,
    ];
    let said = jj.output(&args, Path::new(repo_path)).ok().filter(|said| said.code == 0)?;
    Some(said.stdout.lines().map(str::to_owned).collect())
}

/// Whether there is a `.git` beside the `.jj` of a repository kept with `vcs`.
fn is_colocated(vcs: VcsType, repo_path: &str) -> bool {
    vcs == VcsType::Jj && Path::new(repo_path).join(".git").exists()
}

/// A repository in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRepo {
    pub id: String,
    pub path: String,
    pub name: String,
    pub is_expanded: bool,
    pub vcs_type: VcsType,
    /// Whether there is a `.git` beside a Jujutsu repository's `.jj`.
    #[serde(default)]
    pub is_colocated: bool,
}

impl SourceRepo {
    /// Whether it can have worktrees on SSH hosts, where all is plain Git: a
    /// host clones it from its remote. A Jujutsu repository without a `.git`
    /// folder has nothing git here could read that remote from.
    pub fn can_have_host_worktrees(&self) -> bool {
        match self.vcs_type {
            VcsType::Git => true,
            VcsType::Jj => self.is_colocated,
        }
    }
}

/// A working copy of a repository: the repository itself ("default"), or a
/// worktree / jj workspace under the worktree root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub id: String,
    pub name: String,
    pub path: String,
    pub repo_path: String,
    /// What a person or an agent has called it, shown in place of its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl Worktree {
    /// What to call it on screen: its title if it has one, or else its name.
    pub fn label(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }
}

/// What the sidebar shows beside a worktree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bookmark_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_stats: Option<DiffStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_health: Option<BranchHealth>,
    /// When the worktree directory was created, in milliseconds since Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    /// When the worktree was last modified, in milliseconds since Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified_at_ms: Option<i64>,
}

/// Order any slice of worktree items (local worktrees, SSH host worktrees, or a
/// mix of both) for display in the sidebar according to `order`.
///
/// - [`WorktreeOrder::Manual`]: follows `manual_order`; items not yet listed in
///   `manual_order` appear after the listed ones in their original order.
/// - [`WorktreeOrder::Created`]: newest creation timestamp first; ties and
///   unknown timestamps keep their original order.
/// - [`WorktreeOrder::LastModified`]: most recently modified first; ties fall
///   back to creation timestamp descending, then original order.
pub fn ordered_worktree_items<'a, T>(
    items: &'a [T],
    order: WorktreeOrder,
    manual_order: &[String],
    path_of: impl Fn(&T) -> &str,
    timestamps: impl Fn(&str) -> (Option<i64>, Option<i64>),
) -> Vec<&'a T> {
    let mut indexed: Vec<(usize, &'a T)> = items.iter().enumerate().collect();
    match order {
        WorktreeOrder::Manual => {
            if !manual_order.is_empty() {
                let positions: HashMap<&str, usize> = manual_order
                    .iter()
                    .enumerate()
                    .map(|(index, path)| (path.as_str(), index))
                    .collect();
                indexed.sort_by_key(|(orig_idx, item)| {
                    match positions.get(path_of(item)).copied() {
                        Some(pos) => (0u8, pos, *orig_idx),
                        None => (1u8, *orig_idx, *orig_idx),
                    }
                });
            }
        }
        WorktreeOrder::Created => {
            indexed.sort_by_key(|(orig_idx, item)| {
                let (created, _) = timestamps(path_of(item));
                (std::cmp::Reverse(created), *orig_idx)
            });
        }
        WorktreeOrder::LastModified => {
            indexed.sort_by_key(|(orig_idx, item)| {
                let (created, modified) = timestamps(path_of(item));
                (std::cmp::Reverse(modified), std::cmp::Reverse(created), *orig_idx)
            });
        }
    }
    indexed.into_iter().map(|(_, item)| item).collect()
}

/// Order a repository's local worktrees for display in the sidebar.
pub fn ordered_worktrees<'a>(
    worktrees: &'a [Worktree],
    order: WorktreeOrder,
    manual_order: &[String],
    timestamps: impl Fn(&str) -> (Option<i64>, Option<i64>),
) -> Vec<&'a Worktree> {
    ordered_worktree_items(worktrees, order, manual_order, |wt| wt.path.as_str(), timestamps)
}

/// Move `dragged_path` before (`place_after == false`) or after
/// (`place_after == true`) `target_path` inside `current_order`.
///
/// Returns `None` when either path is absent, they are identical, or the move
/// would leave the order unchanged.
pub fn reorder_worktree_paths(
    current_order: &[String],
    dragged_path: &str,
    target_path: &str,
    place_after: bool,
) -> Option<Vec<String>> {
    if dragged_path == target_path {
        return None;
    }
    if !current_order.iter().any(|p| p == dragged_path)
        || !current_order.iter().any(|p| p == target_path)
    {
        return None;
    }
    let mut next: Vec<String> =
        current_order.iter().filter(|p| p.as_str() != dragged_path).cloned().collect();
    let target_index = next.iter().position(|p| p == target_path)?;
    let insert_at = if place_after { target_index + 1 } else { target_index };
    next.insert(insert_at, dragged_path.to_owned());
    (next != current_order).then_some(next)
}

/// A worktree paired with its provider, for work done outside the manager's lock.
#[derive(Clone)]
pub struct SidebarTarget {
    pub worktree_path: String,
    provider: Arc<dyn VcsProvider>,
}

impl SidebarTarget {
    /// The worktree's branch or bookmark, asked of the VCS without the
    /// manager's lock. `None` for a detached head or when it cannot be read.
    pub fn branch(&self) -> Option<String> {
        self.provider.bookmark_name(Path::new(&self.worktree_path)).ok()?
    }

    /// When the worktree's latest commit was made, in seconds since the
    /// epoch. `None` when there is none or it cannot be read.
    pub fn last_commit_time(&self) -> Option<i64> {
        self.provider.last_commit_time(Path::new(&self.worktree_path))
    }

    /// Creation and last-modified timestamps (in ms since Unix epoch), asked
    /// without the manager's lock.
    pub fn timestamps(&self) -> (Option<i64>, Option<i64>) {
        let path = Path::new(&self.worktree_path);
        (path_created_ms(path), self.provider.last_modified_time_ms(path))
    }

    /// Ask the VCS. `None` if the branch or the diff could not be read, in
    /// which case whatever was shown before should stay.
    pub fn info(&self) -> Option<SidebarInfo> {
        let path = Path::new(&self.worktree_path);
        let bookmark_name = self.provider.bookmark_name(path).ok()?;
        let diff_stats = Some(self.provider.diff_stats(path).ok()?);
        let branch_health = self.provider.branch_health(path);
        let (created_at_ms, last_modified_at_ms) = self.timestamps();
        Some(SidebarInfo {
            bookmark_name,
            diff_stats,
            branch_health,
            created_at_ms,
            last_modified_at_ms,
        })
    }

    /// What would stop archiving the worktree with [`UnsavedWork::KeepIf`], as
    /// it is now, without holding the manager's lock.
    pub fn work_to_lose(&self, would_lose: &WouldLose) -> Result<Option<&'static str>, VcsError> {
        work_to_lose(self.provider.as_ref(), Path::new(&self.worktree_path), would_lose)
    }

    /// Diff stats against a specific base commit, without holding the manager's lock.
    pub fn diff_stats_from(&self, base_commit: &str) -> Result<DiffStats, VcsError> {
        self.provider.diff_stats_from(Path::new(&self.worktree_path), base_commit)
    }

    /// Changed files against a specific base commit, without holding the manager's lock.
    pub fn changed_files_from(&self, base_commit: &str) -> Result<Vec<String>, VcsError> {
        self.provider.changed_files_from(Path::new(&self.worktree_path), base_commit)
    }

    /// Whether the worktree currently has uncommitted changes, without holding the manager's lock.
    pub fn has_uncommitted_changes(&self) -> Result<bool, VcsError> {
        self.provider.has_uncommitted_changes(Path::new(&self.worktree_path))
    }

    /// Whether a submodule or other repository in it has commits, stashes, or
    /// uncommitted changes in an ignored repository that would be lost with it.
    pub fn submodule_work(&self) -> Result<SubmoduleWork, VcsError> {
        self.provider.submodule_work(Path::new(&self.worktree_path))
    }

    /// Whether a submodule in it has commits or stashes that would be lost with it.
    pub fn has_commits_only_in_submodules(&self) -> Result<bool, VcsError> {
        self.provider.has_commits_only_in_submodules(Path::new(&self.worktree_path))
    }

    /// What would be lost with the worktree, but for what it was agreed to lose.
    pub fn work_not_agreed_to(
        &self,
        changes: bool,
        submodules: bool,
    ) -> Result<Option<VcsError>, VcsError> {
        let path = Path::new(&self.worktree_path);
        work_not_agreed_to(self.provider.as_ref(), path, changes, submodules)
    }
}

/// Policy controlling whether and how a repository's prepare script runs
/// after worktree creation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PreparePolicy {
    /// Run whatever prepare script is configured (standard trusted branch creation).
    #[default]
    RunConfigured,
    /// Never run the prepare script (noninteractive pull-request checkout).
    Skip,
    /// Do not run the prepare script here; the caller runs it itself afterwards
    /// (for example once an automatic pickup launch is recorded on disk).
    Defer,
    /// Run the prepare script only if the repository's currently configured
    /// script still matches `expected` verbatim (interactive PR checkout after
    /// the user approved that exact script snapshot). If it changed in the
    /// meantime, skip execution and report a warning.
    RunIfExact(String),
}

/// Options controlling post-creation behavior when creating a worktree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateWorktreeOptions {
    pub prepare: PreparePolicy,
}

/// A created worktree, and what happened afterwards (`.worktreeinclude`
/// copies, prepare-script outcome, and any non-fatal warnings).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub worktree: Worktree,
    /// Files copied or skipped from `.worktreeinclude`, when present.
    pub include_report: Option<WorktreeIncludeReport>,
    /// The prepare script failed. The worktree exists all the same.
    pub prepare_error: Option<String>,
    /// Secret values extracted while redacting `prepare_error` (in-memory only,
    /// never persisted) so a subsequent launch error can mask bare copies of
    /// credentials labeled by the prepare script.
    pub prepare_secrets: CollectedSecrets,
    /// A repository prepare script was configured but intentionally skipped
    /// (for example on a noninteractive pull request checkout).
    pub prepare_skipped: bool,
    /// Non-fatal setup warnings (for example a bookmark creation or link
    /// persistence error).
    pub warnings: Vec<String>,
    /// When the issue it was made from was saved in `issue-links.json`; `None`
    /// for one made without, or when that failed.
    pub linked_at: Option<Instant>,
    /// The pull request checkout link saved in `pr-checkouts.json`, if any.
    pub pr_checkout: Option<PrCheckoutLink>,
    /// When `pr-checkouts.json` was updated for this worktree (saving
    /// `pr_checkout` or clearing any stale link at this path); `None` if that
    /// failed.
    pub pr_checkout_at: Option<Instant>,
}

impl CreatedWorktree {
    /// A single user-facing notice combining `.worktreeinclude`, prepare-script
    /// status, and any non-fatal setup warnings.
    pub fn notice(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(include) = self.include_report.as_ref().and_then(WorktreeIncludeReport::summary)
        {
            parts.push(include);
        }
        if self.prepare_skipped {
            parts.push(
                "Skipped repository prepare script for pull request checkout; run it manually if you trust this PR."
                    .to_owned(),
            );
        }
        if let Some(error) = &self.prepare_error {
            parts.push(error.clone());
        }
        parts.extend(self.warnings.iter().cloned());
        (!parts.is_empty()).then(|| parts.join("\n"))
    }
}

/// The result of archiving a worktree, and what went wrong afterwards if
/// anything did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchivedWorktree {
    /// Deleting the branch or bookmark failed. The worktree is archived all
    /// the same.
    pub branch_delete_error: Option<String>,
    /// Updating `issue-links.json` failed. The worktree is archived all the same.
    pub issue_link_error: Option<String>,
    /// The issue that was linked to this worktree before archiving, if any.
    pub removed_issue_link: Option<crate::issue::LinkedIssue>,
    /// When `issue-links.json` had no issue for it any more. One that is there
    /// later is that of a worktree made at the same path since.
    pub unlinked_at: Option<Instant>,
    /// When `pr-checkouts.json` had no entry for it any more. One that is there
    /// later is that of a worktree made at the same path since.
    pub pr_checkout_unlinked_at: Option<Instant>,
    /// Part of its directory could not be deleted. It is no worktree any more.
    pub leftover: Option<String>,
}

/// What archiving does about work in the worktree that would be lost.
#[derive(Default)]
pub enum UnsavedWork {
    /// It was agreed to lose what is true here, by somebody who was told of
    /// it. Anything else stops the archive as with `Keep`.
    Discard {
        /// Uncommitted changes.
        changes: bool,
        /// Commits and stashes of a submodule ([`SUBMODULE_COMMITS`]).
        submodules: bool,
    },
    /// Nobody agreed to lose it: uncommitted changes stop the archive, also
    /// ones that turn up while the archive script runs.
    #[default]
    Keep,
    /// As `Keep`, but what would be lost is for this to say: in Jujutsu the
    /// uncommitted changes can be the pull request that is done
    /// ([`crate::pr::watch::archive_blocker`]).
    KeepIf(WouldLose),
}

impl UnsavedWork {
    /// Whether it was agreed to lose uncommitted changes, and a submodule's commits.
    pub fn agreed(&self) -> (bool, bool) {
        match self {
            UnsavedWork::Discard { changes, submodules } => (*changes, *submodules),
            UnsavedWork::Keep | UnsavedWork::KeepIf(_) => (false, false),
        }
    }
}

/// Why removing the worktree at a path would lose work, if it would.
pub type WouldLose = Box<dyn Fn(&Path) -> Option<&'static str> + Send>;

/// Whether archiving runs the repository's archive script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveScript {
    #[default]
    Run,
    /// The archive was stopped after it and now goes on. Run again, it would
    /// do its work twice, or write once more what stopped the archive.
    Skip,
}

/// Why a worktree was not archived. It is still there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotArchived {
    /// It has work that would be lost, and nobody agreed to lose it.
    WouldLoseWork {
        /// What is in the way, such as [`UNCOMMITTED_CHANGES`].
        why: &'static str,
        /// The archive script ran before this was found, and may be behind it.
        script_ran: bool,
    },
    /// Other worktrees are in its folder, as this says to the user. That is
    /// looked for once the archive script has run, which may have made them.
    HoldsOthers {
        why: String,
        /// The archive script had succeeded before this was found.
        script_ran: bool,
    },
    Failed {
        error: VcsError,
        /// The archive script had succeeded before the failure.
        script_ran: bool,
    },
}

impl NotArchived {
    pub fn new(error: VcsError, script_ran: bool) -> NotArchived {
        let why = match error.0.as_str() {
            crate::vcs::DIRTY_WORKTREE_ERROR => UNCOMMITTED_CHANGES,
            crate::vcs::SUBMODULE_COMMITS_ERROR => SUBMODULE_COMMITS,
            _ => return NotArchived::Failed { error, script_ran },
        };
        NotArchived::WouldLoseWork { why, script_ran }
    }

    /// Whether the archive script had succeeded before the archive stopped.
    pub fn script_ran(&self) -> bool {
        match self {
            NotArchived::WouldLoseWork { script_ran, .. }
            | NotArchived::HoldsOthers { script_ran, .. }
            | NotArchived::Failed { script_ran, .. } => *script_ran,
        }
    }

    /// That the archive script may be behind what keeps a worktree, to be said
    /// after it: one that leaves files there on purpose does so every time.
    pub fn script_hint(&self) -> &'static str {
        match self {
            NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: true } => {
                " Its archive script may have written them."
            }
            NotArchived::WouldLoseWork { script_ran: true, .. } => {
                " Its archive script may be the reason."
            }
            _ => "",
        }
    }
}

impl From<VcsError> for NotArchived {
    fn from(error: VcsError) -> NotArchived {
        NotArchived::Failed { error, script_ran: false }
    }
}

impl From<NotArchived> for VcsError {
    fn from(kept: NotArchived) -> VcsError {
        match kept {
            NotArchived::WouldLoseWork { .. } => VcsError::new(crate::vcs::DIRTY_WORKTREE_ERROR),
            NotArchived::HoldsOthers { why, .. } => VcsError::new(why),
            NotArchived::Failed { error, .. } => error,
        }
    }
}

enum ArchiveBranch {
    Keep,
    Current,
    Expected(BranchAt),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamedWorktree {
    pub repo_id: String,
    pub worktree: Worktree,
    pub old_path: String,
    pub new_path: String,
    /// Updating `issue-links.json` failed. The worktree is renamed all the same.
    pub issue_link_error: Option<String>,
    /// The issue that is linked to it, if any.
    pub moved_issue_link: Option<crate::issue::LinkedIssue>,
    /// When that was at the new path in `issue-links.json`; `None` if it could
    /// not be moved there.
    pub link_moved_at: Option<Instant>,
    /// The pull request checkout link moved with it, if any.
    pub moved_pr_checkout: Option<PrCheckoutLink>,
    /// When that was at the new path in `pr-checkouts.json`; `None` if it could
    /// not be moved there.
    pub pr_checkout_moved_at: Option<Instant>,
    /// The title could not be moved with it. The worktree is renamed all
    /// the same.
    pub title_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptResult {
    pub exit_code: i32,
    /// What it wrote to stdout and stderr, in the order it did, trimmed.
    pub output: String,
}

/// Whether the worktree at `outer` holds the one at `inner` in its
/// directory, as Claude Code's `.claude/worktrees` sit in a checkout.
/// Removing `outer` would remove `inner` with it.
pub fn holds(outer: &str, inner: &str) -> bool {
    let inner = Path::new(inner);
    inner != Path::new(outer) && inner.starts_with(outer)
}

/// A stable id for a path: the first 16 hex digits of its SHA-256. The same
/// path always gives the same id, and tempest2 derives it the same way.
pub fn stable_id(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// The directory name for a repository's worktrees: its last two path
/// components, e.g. `/Users/me/code/app` → `code-app`.
pub fn repo_slug(repo_path: &str) -> String {
    let components: Vec<&str> = repo_path.split('/').filter(|part| !part.is_empty()).collect();
    components[components.len().saturating_sub(2)..].join("-")
}

/// Extract `owner/repo` from each URL in `git remote -v` output, in first-seen order.
pub fn parse_remote_slugs(remote_output: &str) -> Vec<String> {
    let mut slugs: Vec<String> = Vec::new();
    for url in remote_output.lines().filter_map(|line| line.split_whitespace().nth(1)) {
        let url = url.strip_suffix(".git").unwrap_or(url);
        // SSH (`git@host:owner/repo`) keeps what follows the colon; HTTPS
        // keeps the last two path components.
        let tail = match url.rsplit_once(':') {
            Some((_, tail)) if !tail.starts_with("//") && tail.matches('/').count() == 1 => tail,
            _ => {
                let mut parts = url.rsplitn(3, '/');
                let (Some(repo), Some(owner), Some(_)) = (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                &url[url.len() - owner.len() - repo.len() - 1..]
            }
        };
        let valid = tail.split('/').count() == 2 && tail.split('/').all(|part| !part.is_empty());
        if valid && !slugs.iter().any(|seen| seen == tail) {
            slugs.push(tail.to_owned());
        }
    }
    slugs
}

/// Build the login-shell [`Command`] for a prepare or archive script, removing
/// Tempest's internal browser capability tokens so scripts never inherit or
/// print them.
fn script_command(script: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(crate::shell::login_shell());
    cmd.args(["-l", "-c", script])
        .current_dir(cwd)
        .env_remove("TEMPEST_BROWSER_TOKEN")
        .env_remove("TEMPEST_BROWSER_CLI_TOKEN")
        .stdin(Stdio::null());
    cmd
}

/// Run a script with the user's login shell and collect what it printed.
pub fn run_script(script: &str, cwd: &Path) -> ScriptResult {
    let run = || {
        // One pipe for both: an address can be written partly to each, and its
        // sign-in is only found in the whole.
        let (mut said, to_us) = io::pipe()?;
        let mut child =
            script_command(script, cwd).stdout(to_us.try_clone()?).stderr(to_us).spawn()?;
        let mut output = Vec::new();
        let read = said.read_to_end(&mut output);
        let status = child.wait()?;
        read.map(|_| (status, output))
    };
    match run() {
        Ok((status, output)) => ScriptResult {
            exit_code: status.code().unwrap_or(-1),
            output: String::from_utf8_lossy(&output).trim().to_owned(),
        },
        Err(error) => ScriptResult { exit_code: 1, output: error.to_string() },
    }
}

/// What a worktree may have in it that goes with it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    /// Anything, uncommitted changes as well.
    Forced,
    /// Submodules, but no uncommitted changes, nor commits that are nowhere else.
    Clean,
    /// Submodules, and any commits in them, but no uncommitted changes.
    CleanButCommits,
    /// None of these.
    Unforced,
}

impl Removal {
    /// For "Keep this one", which leaves alone what Git does not remove.
    fn checked(allow_dirty: bool, lose_commits: bool) -> Self {
        match (allow_dirty, lose_commits) {
            (true, _) => Removal::Forced,
            (false, true) => Removal::CleanButCommits,
            (false, false) => Removal::Unforced,
        }
    }
}

/// Why archiving a worktree would lose work, going by [`UnsavedWork::KeepIf`].
fn work_to_lose(
    provider: &dyn VcsProvider,
    path: &Path,
    would_lose: &WouldLose,
) -> Result<Option<&'static str>, VcsError> {
    if is_gone(path) {
        return Ok(None);
    }
    // What Jujutsu calls changed can be the pull request itself, except for
    // what it has not taken into any commit.
    if provider.vcs_type() == VcsType::Jj && provider.has_changes_in_no_commit(path)? {
        return Ok(Some(UNCOMMITTED_CHANGES));
    }
    let work = provider.submodule_work(path)?;
    if work.uncommitted {
        return Ok(Some(UNCOMMITTED_CHANGES));
    }
    if work.commits {
        return Ok(Some(SUBMODULE_COMMITS));
    }
    // Last, as every look at a Jujutsu worktree takes the files as they are
    // into its commit: this is the one that is checked.
    Ok(would_lose(path))
}

/// What is in a worktree that would be lost with it, except for what it was
/// agreed to lose.
fn work_not_agreed_to(
    provider: &dyn VcsProvider,
    path: &Path,
    changes: bool,
    submodules: bool,
) -> Result<Option<VcsError>, VcsError> {
    if is_gone(path) {
        return Ok(None);
    }
    if !changes && provider.has_uncommitted_changes(path)? {
        return Ok(Some(VcsError::new(crate::vcs::DIRTY_WORKTREE_ERROR)));
    }
    if !changes || !submodules {
        let work = provider.submodule_work_for(path, !changes, !submodules)?;
        if !changes && work.uncommitted {
            return Ok(Some(VcsError::new(crate::vcs::DIRTY_WORKTREE_ERROR)));
        }
        if !submodules && work.commits {
            return Ok(Some(VcsError::new(crate::vcs::SUBMODULE_COMMITS_ERROR)));
        }
    }
    Ok(None)
}

/// Whether nothing is at `path` any more, as after a script that removed it.
fn is_gone(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// That a script failed and what it said, to be shown ([`without_secrets_in_output`]).
fn script_failure(kind: &str, result: &ScriptResult) -> String {
    script_failure_collecting(kind, result).0
}

fn script_failure_collecting(kind: &str, result: &ScriptResult) -> (String, CollectedSecrets) {
    let (said, secrets) = without_secrets_in_output_collecting(&result.output);
    (format!("{kind} script failed (exit {}):\n{said}", result.exit_code), secrets)
}

/// Run a repository's prepare script in `cwd`, unless `script` is blank.
/// Returns the redacted failure message if it exited non-zero.
pub fn prepare_worktree(script: &str, cwd: &Path) -> Option<String> {
    if script.trim().is_empty() {
        return None;
    }
    let result = run_script(script, cwd);
    (result.exit_code != 0).then(|| script_failure("Prepare", &result))
}

/// Run a repository's prepare script in `cwd` under an exclusive per-worktree
/// lock file under `paths.root()/linear-prepare-locks/`. On Unix, the script
/// runs in its own process group while inheriting the locked file descriptor,
/// so if Tempest quits mid-script and restarts while the earlier script (or
/// its children) is still running, the next run stops that process group and
/// waits for the lock before starting the script again.
///
/// Returns `Ok(None)` on success (or blank script), `Ok(Some(warning))` if the
/// script ran and exited non-zero, or `Err(why)` if an earlier run could not
/// be stopped or the lock could not be acquired.
pub fn prepare_worktree_exclusive(
    paths: &Paths,
    script: &str,
    cwd: &Path,
) -> Result<Option<String>, String> {
    if script.trim().is_empty() {
        return Ok(None);
    }
    #[cfg(not(unix))]
    {
        let _ = paths;
        Ok(prepare_worktree(script, cwd))
    }
    #[cfg(unix)]
    {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        use std::os::unix::io::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::time::{Duration, Instant};

        let locks_dir = paths.root().join("linear-prepare-locks");
        std::fs::create_dir_all(&locks_dir)
            .map_err(|err| format!("could not create prepare lock directory: {err}"))?;
        let _ = std::fs::set_permissions(&locks_dir, std::fs::Permissions::from_mode(0o700));
        let key = hex::encode(Sha256::digest(cwd.to_string_lossy().as_bytes()));
        let lock_path = locks_dir.join(format!("{key}.lock"));

        let lock_file = loop {
            let lock_file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(|err| format!("could not open prepare lock file: {err}"))?;
            let lock_fd = lock_file.as_raw_fd();

            let fd_meta = lock_file
                .metadata()
                .map_err(|err| format!("could not stat prepare lock file: {err}"))?;
            let (lock_dev, lock_ino) = (fd_meta.dev(), fd_meta.ino());

            let try_lock = || -> io::Result<bool> {
                let rc = unsafe { libc::flock(lock_fd, libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    return Ok(true);
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock { Ok(false) } else { Err(err) }
            };

            if !try_lock().map_err(|err| format!("could not lock prepare script: {err}"))? {
                // An earlier prepare script (cut off when Tempest quit) is still
                // running in this worktree. Wait briefly for its pre_exec pwrite
                // if it only just forked, verify that a process in that group
                // actually holds this lock inode (so a stale PGID reused by an
                // unrelated job is never signalled), then stop it and wait for
                // the lock to clear.
                use std::os::unix::fs::FileExt;
                let own_pgid = unsafe { libc::getpgrp() };
                let read_pgid = || -> Option<i32> {
                    let mut buf = [0u8; 32];
                    let n = lock_file.read_at(&mut buf, 0).ok()?;
                    std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .filter(|&pgid| pgid > 1 && pgid != own_pgid)
                };
                let mut pgid = read_pgid();
                let wait_for_pid = Instant::now() + Duration::from_millis(500);
                while pgid.is_none() && Instant::now() < wait_for_pid {
                    if try_lock().map_err(|err| format!("could not lock prepare script: {err}"))? {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                    pgid = read_pgid();
                }
                let mut acquired =
                    try_lock().map_err(|err| format!("could not lock prepare script: {err}"))?;
                if !acquired {
                    if let Some(pgid) =
                        pgid.filter(|&pgid| pgrp_holds_lock_inode(pgid, lock_dev, lock_ino))
                    {
                        unsafe {
                            libc::kill(-pgid, libc::SIGTERM);
                        }
                        let term_deadline = Instant::now() + Duration::from_secs(2);
                        while !acquired && Instant::now() < term_deadline {
                            std::thread::sleep(Duration::from_millis(50));
                            acquired = try_lock()
                                .map_err(|err| format!("could not lock prepare script: {err}"))?;
                            if !acquired && !pgrp_holds_lock_inode(pgid, lock_dev, lock_ino) {
                                break;
                            }
                        }
                        if !acquired && pgrp_holds_lock_inode(pgid, lock_dev, lock_ino) {
                            unsafe {
                                libc::kill(-pgid, libc::SIGKILL);
                            }
                            let kill_deadline = Instant::now() + Duration::from_secs(3);
                            while !acquired && Instant::now() < kill_deadline {
                                std::thread::sleep(Duration::from_millis(50));
                                acquired = try_lock().map_err(|err| {
                                    format!("could not lock prepare script: {err}")
                                })?;
                                if !acquired && !pgrp_holds_lock_inode(pgid, lock_dev, lock_ino) {
                                    break;
                                }
                            }
                        }
                    } else {
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while !acquired && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(50));
                            acquired = try_lock()
                                .map_err(|err| format!("could not lock prepare script: {err}"))?;
                        }
                    }
                }
                if !acquired {
                    return Err(
                        "an earlier prepare script is still running in this worktree and could not be stopped"
                            .to_owned(),
                    );
                }
            }

            // Re-open if the lock file was unlinked while we waited to acquire it.
            let path_matches = std::fs::metadata(&lock_path)
                .map(|m| m.dev() == lock_dev && m.ino() == lock_ino)
                .unwrap_or(false);
            if path_matches {
                break lock_file;
            }
        };
        let lock_fd = lock_file.as_raw_fd();

        // Clear any stale PGID before spawning the new script.
        let _ = lock_file.set_len(0);

        let run = || -> io::Result<(std::process::ExitStatus, Vec<u8>, i32)> {
            let (mut said, to_us) = io::pipe()?;
            let mut cmd = script_command(script, cwd);
            cmd.stdout(to_us.try_clone()?).stderr(to_us).process_group(0);
            unsafe {
                cmd.pre_exec(move || {
                    // Inherit the locked file description across exec so the
                    // child and all its descendants hold the flock until exit.
                    if libc::fcntl(lock_fd, libc::F_SETFD, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    // Write child PID (== PGID due to process_group(0)) using
                    // only async-signal-safe syscalls.
                    let mut pid = libc::getpid() as u64;
                    let mut buf = [0u8; 24];
                    let mut pos = buf.len();
                    if pid == 0 {
                        pos -= 1;
                        buf[pos] = b'0';
                    } else {
                        while pid > 0 {
                            pos -= 1;
                            buf[pos] = b'0' + (pid % 10) as u8;
                            pid /= 10;
                        }
                    }
                    let slice = &buf[pos..];
                    let _ = libc::ftruncate(lock_fd, 0);
                    let _ = libc::pwrite(lock_fd, slice.as_ptr().cast(), slice.len(), 0);
                    Ok(())
                });
            }
            let mut child = cmd.spawn()?;
            // Drop `cmd` immediately so our copies of the pipe write ends close
            // and `said.read_to_end` observes EOF as soon as the child exits.
            drop(cmd);
            let child_pgid = child.id() as i32;
            let mut output = Vec::new();
            let read = said.read_to_end(&mut output);
            let status = child.wait()?;
            read.map(|_| (status, output, child_pgid))
        };

        let result = match run() {
            Ok((status, output, child_pgid)) => {
                // Only unlink the lock file if no process remains in the
                // script's process group (e.g. a detached background child
                // that still holds the lock inode).
                let pgid_gone = child_pgid <= 1
                    || (unsafe { libc::kill(-child_pgid, 0) } == -1
                        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH));
                if pgid_gone {
                    let _ = std::fs::remove_file(&lock_path);
                }
                ScriptResult {
                    exit_code: status.code().unwrap_or(-1),
                    output: String::from_utf8_lossy(&output).trim().to_owned(),
                }
            }
            Err(error) => {
                let _ = std::fs::remove_file(&lock_path);
                ScriptResult { exit_code: 1, output: error.to_string() }
            }
        };
        drop(lock_file);
        Ok((result.exit_code != 0).then(|| script_failure("Prepare", &result)))
    }
}

/// Whether any live process in process group `pgid` currently holds an open
/// file descriptor to the lock file `(lock_dev, lock_ino)`. Prevents recovery
/// from signalling a stale PGID that was reused by an unrelated user job after
/// a descendant detached into another process group while keeping the lock fd.
#[cfg(unix)]
fn pgrp_holds_lock_inode(pgid: i32, lock_dev: u64, lock_ino: u64) -> bool {
    #[cfg(target_os = "macos")]
    {
        const PROC_PIDFDVNODEINFO: libc::c_int = 1;
        #[repr(C)]
        struct ProcFileInfo {
            fi_openflags: u32,
            fi_status: u32,
            fi_offset: libc::off_t,
            fi_type: i32,
            fi_guardflags: u32,
        }
        #[repr(C)]
        struct VnodeFdInfo {
            pfi: ProcFileInfo,
            pvi: libc::vnode_info,
        }

        let pid_size = std::mem::size_of::<libc::pid_t>();
        // `proc_listpgrppids` returns a count of PIDs (unlike `proc_listpids`,
        // which returns bytes), while `buffersize` is in bytes.
        let needed = unsafe { libc::proc_listpgrppids(pgid, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return false;
        }
        let mut pids = vec![0 as libc::pid_t; (needed as usize) + 16];
        let filled = unsafe {
            libc::proc_listpgrppids(
                pgid,
                pids.as_mut_ptr().cast(),
                (pids.len() * pid_size) as libc::c_int,
            )
        };
        if filled <= 0 {
            return false;
        }
        let pid_count = (filled as usize).min(pids.len());
        let fd_size = std::mem::size_of::<libc::proc_fdinfo>();
        let vnode_size = std::mem::size_of::<VnodeFdInfo>() as libc::c_int;
        for &pid in &pids[..pid_count] {
            if pid <= 0 {
                continue;
            }
            let fds_needed = unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
            };
            if fds_needed <= 0 {
                continue;
            }
            let mut fds = vec![
                // SAFETY: `proc_fdinfo` is plain data.
                unsafe { std::mem::zeroed::<libc::proc_fdinfo>() };
                (fds_needed as usize / fd_size) + 16
            ];
            let fds_filled = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast(),
                    (fds.len() * fd_size) as libc::c_int,
                )
            };
            if fds_filled <= 0 {
                continue;
            }
            for fd in &fds[..(fds_filled as usize / fd_size)] {
                if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                    continue;
                }
                // SAFETY: `VnodeFdInfo` matches `struct vnode_fdinfo` in
                // `<sys/proc_info.h>` and is plain data filled by `proc_pidfdinfo`.
                let mut vnode: VnodeFdInfo = unsafe { std::mem::zeroed() };
                let got = unsafe {
                    libc::proc_pidfdinfo(
                        pid,
                        fd.proc_fd,
                        PROC_PIDFDVNODEINFO,
                        (&mut vnode as *mut VnodeFdInfo).cast(),
                        vnode_size,
                    )
                };
                if got == vnode_size
                    && (vnode.pvi.vi_stat.vst_dev as libc::dev_t as u64) == lock_dev
                    && vnode.pvi.vi_stat.vst_ino == lock_ino
                {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else { continue };
            if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let stat_path = entry.path().join("stat");
            let Ok(stat) = std::fs::read_to_string(stat_path) else { continue };
            // Format: `<pid> (<comm>) <state> <ppid> <pgrp> ...`
            let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
                continue;
            };
            let mut fields = after_comm.split_whitespace();
            let _state = fields.next();
            let _ppid = fields.next();
            let Some(pgrp) = fields.next().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            if pgrp != pgid {
                continue;
            }
            let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else { continue };
            for fd in fds.flatten() {
                if let Ok(meta) = std::fs::metadata(fd.path())
                    && meta.dev() == lock_dev
                    && meta.ino() == lock_ino
                {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (pgid, lock_dev, lock_ino);
        false
    }
}

/// Create a Jujutsu bookmark named `branch` at `@` in `cwd`. Returns a
/// non-fatal warning string (with credentials redacted) if `jj` fails.
pub fn create_jj_bookmark(
    jj_path: Option<String>,
    resolver: PathResolver,
    cwd: &Path,
    branch: &str,
) -> Option<String> {
    let jj = Tool::new("jj", jj_path, resolver);
    match jj.output(&["bookmark", "create", "-r", "@", "--", branch], cwd) {
        Ok(output) if output.code == 0 => None,
        Ok(output) => {
            let detail = without_secrets_in_output(output.stderr.trim());
            Some(if detail.is_empty() {
                format!("Could not create Jujutsu bookmark '{branch}' (exit {}).", output.code)
            } else {
                format!("Could not create Jujutsu bookmark '{branch}': {detail}")
            })
        }
        Err(error) => {
            let detail = without_secrets_in_output(&error.to_string());
            Some(format!("Could not create Jujutsu bookmark '{branch}': {detail}"))
        }
    }
}

struct RepoEntry {
    repo: SourceRepo,
    provider: Arc<dyn VcsProvider>,
    worktrees: Vec<Worktree>,
}

pub struct WorktreeManager {
    paths: Paths,
    resolver: PathResolver,
    config: AppConfig,
    repo_settings: RepoSettingsStore,
    repos: Vec<RepoEntry>,
    /// Repositories in `repos.json` that could not be opened this time.
    unopened: Vec<String>,
    remote_repos_cache: HashMap<String, Vec<String>>,
}

/// The address git fetches from, of those it printed as the values of a
/// remote's `url` (`config --null --get-all`): the first, or the first after
/// an empty one, which starts the list over. None for one of several lines: its
/// first alone would be another remote's.
pub(crate) fn printed_remote_url(printed: &str) -> Option<String> {
    let values: Vec<&str> = printed.split_terminator('\0').collect();
    let url = values.rsplit(|value| value.is_empty()).next()?.first()?;
    (!url.contains('\n')).then(|| (*url).to_owned())
}

/// Whether a worktree may be called this: one plain directory name.
/// The same rule as tempest2's dialog.
pub fn is_valid_worktree_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.chars().any(|c| "/\\:*?\"<>|. ".contains(c) || c.is_control())
}

impl WorktreeManager {
    /// Load the config, repository settings and repository list. Repositories
    /// that no longer exist or cannot be read are left out, but stay in
    /// `repos.json`. `is_collapsed` says which repositories start folded.
    pub fn load(paths: Paths, resolver: PathResolver, is_collapsed: &dyn Fn(&str) -> bool) -> Self {
        let mut manager = Self {
            config: AppConfig::load(&paths),
            repo_settings: RepoSettingsStore::load(&paths),
            paths,
            resolver,
            repos: Vec::new(),
            unopened: Vec::new(),
            remote_repos_cache: HashMap::new(),
        };
        for path in load_repo_paths(&manager.paths) {
            let expanded = !is_collapsed(&stable_id(&path));
            let opened =
                Path::new(&path).exists() && manager.add_repo_internal(&path, expanded).is_ok();
            if !opened {
                manager.unopened.push(path);
            }
        }
        manager
    }

    // --- Config ---

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn resolver(&self) -> &PathResolver {
        &self.resolver
    }

    pub fn save_config(&mut self, config: AppConfig) -> std::io::Result<()> {
        let baseline = crate::config::ChangeReviewBackendBaseline::from_config(&self.config);
        self.save_config_with_baseline(config, &baseline)
    }

    /// Save `config` atomically under `config.json.lock`, preserving external
    /// CLI changes to `changeReviewBackend`, `changeReviewLocalOmlx.endpoint`,
    /// and `changeReviewLocalOmlx.model` independently whenever each field
    /// matches `baseline` (the caller's last-synced UI snapshot) (F11/F17/F18).
    pub fn save_config_with_baseline(
        &mut self,
        mut config: AppConfig,
        baseline: &crate::config::ChangeReviewBackendBaseline,
    ) -> std::io::Result<()> {
        let (merged, ()) = AppConfig::update_locked(&self.paths, |disk| {
            if config.change_review_backend == baseline.backend {
                config.change_review_backend = disk.change_review_backend;
            }
            let cur_ep = config.change_review_local_omlx.as_ref().and_then(|c| c.endpoint.clone());
            let base_ep = baseline.local_omlx.as_ref().and_then(|c| c.endpoint.clone());
            let cur_model = config.change_review_local_omlx.as_ref().and_then(|c| c.model.clone());
            let base_model = baseline.local_omlx.as_ref().and_then(|c| c.model.clone());

            let mut merged_local = config.change_review_local_omlx.clone().unwrap_or_default();
            if cur_ep == base_ep
                && config.change_review_local_omlx_endpoint_invalid == baseline.endpoint_invalid
                && config.change_review_local_omlx_raw_invalid_endpoint
                    == baseline.raw_invalid_endpoint
            {
                merged_local.endpoint =
                    disk.change_review_local_omlx.as_ref().and_then(|c| c.endpoint.clone());
                config.change_review_local_omlx_endpoint_invalid =
                    disk.change_review_local_omlx_endpoint_invalid;
                config.change_review_local_omlx_raw_invalid_endpoint =
                    disk.change_review_local_omlx_raw_invalid_endpoint.clone();
            }
            if cur_model == base_model {
                merged_local.model =
                    disk.change_review_local_omlx.as_ref().and_then(|c| c.model.clone());
            }
            config.change_review_local_omlx = merged_local.normalized();
            // Authoritatively reflect disk's unmigrated legacy apiKey state so
            // an unrelated Settings save neither drops a key whose startup
            // migration failed (F17) nor resurrects one already scrubbed on disk.
            config.legacy_change_review_local_omlx_api_key =
                disk.legacy_change_review_local_omlx_api_key.clone();
            *disk = config.clone();
            Ok::<_, std::io::Error>((true, ()))
        })?;
        self.config = merged;
        Ok(())
    }

    /// Clear the in-memory legacy oMLX API key after startup migration
    /// succeeds and scrubs `config.json`.
    pub fn clear_legacy_change_review_local_omlx_api_key(&mut self) {
        self.config.clear_legacy_change_review_local_omlx_api_key();
    }

    /// Read the current Change Review backend settings from `config.json`
    /// without mutating `self.config`, so an in-flight unrelated save carrying
    /// an older UI snapshot cannot mistake the refresh for a user edit back to
    /// the old backend (F3).
    pub fn read_change_review_backend_from_disk(
        &self,
    ) -> crate::config::ChangeReviewBackendBaseline {
        crate::config::ChangeReviewBackendBaseline::from_config(&AppConfig::load(&self.paths))
    }

    // --- Repositories ---

    pub fn repos(&self) -> Vec<SourceRepo> {
        self.repos.iter().map(|entry| entry.repo.clone()).collect()
    }

    fn entry(&self, repo_id: &str) -> Option<&RepoEntry> {
        self.repos.iter().find(|entry| entry.repo.id == repo_id)
    }

    fn entry_mut(&mut self, repo_id: &str) -> Option<&mut RepoEntry> {
        self.repos.iter_mut().find(|entry| entry.repo.id == repo_id)
    }

    pub fn set_repo_expanded(&mut self, repo_id: &str, is_expanded: bool) {
        if let Some(entry) = self.entry_mut(repo_id) {
            entry.repo.is_expanded = is_expanded;
        }
    }

    /// Add a repository. Adding one that is already present succeeds.
    pub fn add_repo(&mut self, path: &str) -> Result<SourceRepo, VcsError> {
        let normalized = path.trim_end_matches('/');
        if let Some(entry) = self.repos.iter().find(|entry| entry.repo.path == normalized) {
            return Ok(entry.repo.clone());
        }
        let repo = self.add_repo_internal(normalized, true)?;
        if let Err(error) = self.persist_repo_list() {
            // Not kept when it could not be saved: adding it again would
            // find it here and save nothing.
            self.repos.pop();
            return Err(error);
        }
        Ok(repo)
    }

    fn add_repo_internal(
        &mut self,
        repo_path: &str,
        is_expanded: bool,
    ) -> Result<SourceRepo, VcsError> {
        let provider: Arc<dyn VcsProvider> =
            detect_vcs(Path::new(repo_path), &self.config, &self.resolver)?.into();
        let repo = SourceRepo {
            id: stable_id(repo_path),
            path: repo_path.to_owned(),
            name: repo_path.rsplit('/').next().unwrap_or(repo_path).to_owned(),
            is_expanded,
            vcs_type: provider.vcs_type(),
            is_colocated: is_colocated(provider.vcs_type(), repo_path),
        };
        let worktrees = self.list_worktrees(&repo, provider.as_ref())?;
        self.repos.push(RepoEntry { repo: repo.clone(), provider, worktrees });
        Ok(repo)
    }

    pub fn remove_repo(&mut self, repo_id: &str) -> Result<(), VcsError> {
        if let Some(index) = self.repos.iter().position(|entry| entry.repo.id == repo_id) {
            let entry = self.repos.remove(index);
            self.remote_repos_cache.remove(&entry.repo.path);
        }
        self.persist_repo_list()
    }

    fn persist_repo_list(&self) -> Result<(), VcsError> {
        // With those that could not be opened this time: a repository on
        // a disk that is not plugged in is still the user's.
        let paths: Vec<String> = self
            .repos
            .iter()
            .map(|entry| entry.repo.path.clone())
            .chain(self.unopened.iter().cloned())
            .collect();
        save_repo_paths(&self.paths, &paths).map_err(|error| VcsError::new(error.to_string()))
    }

    // --- Worktrees ---

    /// Where Tempest keeps the worktrees of a repository.
    fn worktree_root(&self, repo_path: &str) -> PathBuf {
        Path::new(&self.config.worktree_root).join(repo_slug(repo_path))
    }

    fn list_worktrees(
        &self,
        repo: &SourceRepo,
        provider: &dyn VcsProvider,
    ) -> Result<Vec<Worktree>, VcsError> {
        let entries = provider.list_worktrees(&self.worktree_root(&repo.path))?;
        let mut titles = worktree_titles::load(&self.paths);
        Ok(entries
            .into_iter()
            .filter(|entry| entry.path.exists())
            .filter_map(|entry| {
                // One whose path is not valid UTF-8 is left out: a path is
                // kept as text here, which could be another worktree's.
                let path = entry.path.to_str()?.to_owned();
                Some(Worktree {
                    id: stable_id(&path),
                    name: entry.name,
                    title: titles.remove(&path).map(|title| title.title),
                    path,
                    repo_path: repo.path.clone(),
                })
            })
            .collect())
    }

    pub fn worktrees(&self, repo_id: &str) -> Vec<Worktree> {
        self.entry(repo_id).map(|entry| entry.worktrees.clone()).unwrap_or_default()
    }

    /// All worktree paths associated with `repo_id`, including cached entries
    /// and any worktrees still registered in VCS metadata whose directories are
    /// currently offline or missing on disk. Those whose path is not valid
    /// UTF-8 are left out, as they are from [`Self::worktrees`].
    pub fn all_repo_worktree_paths(&self, repo_id: &str) -> Vec<String> {
        let Some(entry) = self.entry(repo_id) else {
            return Vec::new();
        };
        let mut paths: Vec<String> = entry.worktrees.iter().map(|w| w.path.clone()).collect();
        if !paths.contains(&entry.repo.path) {
            paths.push(entry.repo.path.clone());
        }
        let root = self.worktree_root(&entry.repo.path);
        if let Ok(vcs_paths) = entry.provider.all_worktree_paths(&root) {
            for path in vcs_paths {
                let Some(path) = path.to_str() else { continue };
                if !paths.iter().any(|known| known == path) {
                    paths.push(path.to_owned());
                }
            }
        }
        paths
    }

    pub fn all_worktrees(&self) -> Vec<Worktree> {
        self.repos.iter().flat_map(|entry| entry.worktrees.iter().cloned()).collect()
    }

    pub fn find_worktree_by_path(&self, path: &str) -> Option<&Worktree> {
        self.repos.iter().flat_map(|entry| entry.worktrees.iter()).find(|ws| ws.path == path)
    }

    fn locate(&self, worktree_id: &str) -> Option<(usize, usize)> {
        self.repos.iter().enumerate().find_map(|(repo_index, entry)| {
            let index = entry.worktrees.iter().position(|ws| ws.id == worktree_id)?;
            Some((repo_index, index))
        })
    }

    /// Branches a new worktree could start from. Empty if they cannot be listed.
    pub fn branches(&self, repo_id: &str) -> Vec<String> {
        self.entry(repo_id)
            .and_then(|entry| entry.provider.list_branches().ok())
            .unwrap_or_default()
    }

    /// Like [`Self::branches`], each saying whether it is local or only on a remote.
    pub fn branch_options(&self, repo_id: &str) -> Vec<crate::vcs::BranchOption> {
        self.entry(repo_id)
            .and_then(|entry| entry.provider.list_branch_options().ok())
            .unwrap_or_default()
    }

    /// Every local branch or bookmark, checked out or not: the names a new one
    /// cannot take. Empty if they cannot be listed.
    pub fn local_branches(&self, repo_id: &str) -> Vec<String> {
        self.entry(repo_id)
            .and_then(|entry| entry.provider.local_branches().ok())
            .unwrap_or_default()
    }

    /// Resolve a base specification for `repo_id` to an exact immutable commit.
    pub fn resolve_base(
        &self,
        repo_id: &str,
        base: &BaseSpec,
        current_worktree: Option<&Path>,
    ) -> Result<ResolvedBase, VcsError> {
        let entry = self.entry(repo_id).ok_or_else(|| VcsError::new("Repository not found"))?;
        entry.provider.resolve_base(base, current_worktree)
    }

    /// Create a worktree at an exact resolved base commit on a new branch of
    /// its own, copy `.worktreeinclude` files, then run the repository's
    /// prepare script in it.
    pub fn create_worktree_at(
        &mut self,
        repo_id: &str,
        name: &str,
        branch: &str,
        start_point: &str,
    ) -> Result<CreatedWorktree, VcsError> {
        if !is_valid_worktree_name(name) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        if branch.is_empty() || branch.starts_with('-') || branch.chars().any(char::is_control) {
            return Err(VcsError::new("That is not a branch's name"));
        }
        let entry = self.entry(repo_id).ok_or_else(|| VcsError::new("Repository not found"))?;
        let repo_path = entry.repo.path.clone();
        let provider = entry.provider.clone();
        let root = self.worktree_root(&repo_path).join(name);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|error| VcsError::new(error.to_string()))?;
        }
        let src_pinned = open_pinned_dir(Path::new(&repo_path));
        let pre_existing_gitdirs = src_pinned
            .as_ref()
            .ok()
            .filter(|_| provider.vcs_type() == VcsType::Git)
            .and_then(snapshot_git_worktree_dirs);
        let parent_pinned = root
            .parent()
            .ok_or_else(|| "missing worktree parent".to_owned())
            .and_then(open_pinned_dir);
        let reserved_dst: Result<PinnedDir, String> = match &parent_pinned {
            Ok(parent) => match parent.reserve_empty_child(OsStr::new(name)) {
                Ok(Some(reserved)) => Ok(reserved),
                Ok(None) => Err(
                    "destination directory already existed before creation; skipped .worktreeinclude for safety"
                        .to_owned(),
                ),
                Err(err) => {
                    Err(format!("could not reserve destination directory before creation: {err}"))
                }
            },
            Err(err) => Err(err.clone()),
        };
        let expected_dir_id: Result<DirIdentity, String> =
            reserved_dst.as_ref().map(PinnedDir::id).map_err(Clone::clone);
        if let Err(err) = provider.create_worktree_at(name, &root, branch, start_point) {
            drop(reserved_dst);
            if expected_dir_id.is_ok()
                && let Ok(parent) = &parent_pinned
            {
                parent.remove_empty_child(OsStr::new(name));
            }
            return Err(err);
        }
        let dst_pinned = parent_pinned.and_then(|parent| {
            parent
                .open_child(OsStr::new(name))
                .map_err(|e| format!("destination worktree not found inside pinned root: {e}"))
        });
        let created = self.finish_created_worktree(
            repo_id,
            &repo_path,
            provider,
            name,
            &root,
            src_pinned,
            dst_pinned,
            None,
            expected_dir_id,
            pre_existing_gitdirs,
            CreateWorktreeOptions::default(),
        );
        drop(reserved_dst);
        Ok(created)
    }

    /// Create a worktree, copy `.worktreeinclude` files, then run the
    /// repository's prepare script in it.
    pub fn create_worktree(
        &mut self,
        repo_id: &str,
        name: &str,
        branch: Option<&str>,
        use_existing_branch: bool,
    ) -> Result<CreatedWorktree, VcsError> {
        self.create_worktree_with_options(
            repo_id,
            name,
            branch,
            use_existing_branch,
            CreateWorktreeOptions::default(),
        )
    }

    /// Like [`Self::create_worktree`], with explicit post-creation options.
    pub fn create_worktree_with_options(
        &mut self,
        repo_id: &str,
        name: &str,
        branch: Option<&str>,
        use_existing_branch: bool,
        options: CreateWorktreeOptions,
    ) -> Result<CreatedWorktree, VcsError> {
        if !is_valid_worktree_name(name) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        if branch.is_some_and(|branch| branch.starts_with('-') || branch.is_empty()) {
            return Err(VcsError::new("That is not a branch's name"));
        }
        let entry = self.entry(repo_id).ok_or_else(|| VcsError::new("Repository not found"))?;
        let repo_path = entry.repo.path.clone();
        let provider = entry.provider.clone();
        let root = self.worktree_root(&repo_path).join(name);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|error| VcsError::new(error.to_string()))?;
        }
        // Pin source checkout and worktree parent BEFORE creation so the new
        // worktree leaf is opened directly via `openat(parent_fd, name, O_NOFOLLOW)`
        // Pin source checkout and worktree parent BEFORE creation, snapshot
        // existing Git worktree registrations, and atomically reserve an empty
        // destination directory inode so any sibling substitution (even via
        // `git worktree move`) is detected before `.worktreeinclude` runs.
        let src_pinned = open_pinned_dir(Path::new(&repo_path));
        let pre_existing_gitdirs = src_pinned
            .as_ref()
            .ok()
            .filter(|_| provider.vcs_type() == VcsType::Git)
            .and_then(snapshot_git_worktree_dirs);
        let parent_pinned = root
            .parent()
            .ok_or_else(|| "missing worktree parent".to_owned())
            .and_then(open_pinned_dir);
        let reserved_dst: Result<PinnedDir, String> = match &parent_pinned {
            Ok(parent) => match parent.reserve_empty_child(OsStr::new(name)) {
                Ok(Some(reserved)) => Ok(reserved),
                Ok(None) => Err(
                    "destination directory already existed before creation; skipped .worktreeinclude for safety"
                        .to_owned(),
                ),
                Err(err) => {
                    Err(format!("could not reserve destination directory before creation: {err}"))
                }
            },
            Err(err) => Err(err.clone()),
        };
        let expected_dir_id: Result<DirIdentity, String> =
            reserved_dst.as_ref().map(PinnedDir::id).map_err(Clone::clone);
        if let Err(err) = provider.create_worktree(name, &root, branch, use_existing_branch) {
            drop(reserved_dst);
            if expected_dir_id.is_ok()
                && let Ok(parent) = &parent_pinned
            {
                parent.remove_empty_child(OsStr::new(name));
            }
            return Err(err);
        }
        let dst_pinned = parent_pinned.and_then(|parent| {
            parent
                .open_child(OsStr::new(name))
                .map_err(|e| format!("destination worktree not found inside pinned root: {e}"))
        });
        let created = self.finish_created_worktree(
            repo_id,
            &repo_path,
            provider,
            name,
            &root,
            src_pinned,
            dst_pinned,
            None,
            expected_dir_id,
            pre_existing_gitdirs,
            options,
        );
        // Keep `reserved_dst` open until after include verification so the
        // kernel cannot reuse its `(st_dev, st_ino)` during creation.
        drop(reserved_dst);
        Ok(created)
    }

    /// Create a worktree checked out at a fetched pull request's verified
    /// start point without overwriting any existing divergent local branch.
    pub fn create_worktree_from_pr(
        &mut self,
        repo_id: &str,
        name_override: Option<&str>,
        review: &crate::pr::review::ReviewBranch,
        options: CreateWorktreeOptions,
    ) -> Result<CreatedWorktree, VcsError> {
        let name =
            name_override.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&review.worktree_name);
        if !is_valid_worktree_name(name) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        if review.branch.is_empty() || review.branch.starts_with('-') {
            return Err(VcsError::new("That is not a branch's name"));
        }
        let entry = self.entry(repo_id).ok_or_else(|| VcsError::new("Repository not found"))?;
        let repo_path = entry.repo.path.clone();
        let provider = entry.provider.clone();
        let root = self.worktree_root(&repo_path).join(name);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|error| VcsError::new(error.to_string()))?;
        }
        let src_pinned = open_pinned_dir(Path::new(&repo_path));
        let pre_existing_gitdirs = src_pinned
            .as_ref()
            .ok()
            .filter(|_| provider.vcs_type() == VcsType::Git)
            .and_then(snapshot_git_worktree_dirs);
        let parent_pinned = root
            .parent()
            .ok_or_else(|| "missing worktree parent".to_owned())
            .and_then(open_pinned_dir);
        let reserved_dst: Result<PinnedDir, String> = match &parent_pinned {
            Ok(parent) => match parent.reserve_empty_child(OsStr::new(name)) {
                Ok(Some(reserved)) => Ok(reserved),
                Ok(None) => Err(
                    "destination directory already existed before creation; skipped .worktreeinclude for safety"
                        .to_owned(),
                ),
                Err(err) => {
                    Err(format!("could not reserve destination directory before creation: {err}"))
                }
            },
            Err(err) => Err(err.clone()),
        };
        let expected_dir_id: Result<DirIdentity, String> =
            reserved_dst.as_ref().map(PinnedDir::id).map_err(Clone::clone);
        if let Err(err) = provider.create_worktree_at_ref(
            name,
            &root,
            &review.branch,
            &review.start_point,
            &review.head_oid,
        ) {
            drop(reserved_dst);
            if expected_dir_id.is_ok()
                && let Ok(parent) = &parent_pinned
            {
                parent.remove_empty_child(OsStr::new(name));
            }
            return Err(err);
        }
        let dst_pinned = parent_pinned.and_then(|parent| {
            parent
                .open_child(OsStr::new(name))
                .map_err(|e| format!("destination worktree not found inside pinned root: {e}"))
        });
        let vcs_type = provider.vcs_type();
        let mut created = self.finish_created_worktree(
            repo_id,
            &repo_path,
            provider,
            name,
            &root,
            src_pinned,
            dst_pinned,
            Some(review.head_oid.as_str()),
            expected_dir_id,
            pre_existing_gitdirs,
            options,
        );
        if !review.repo_slug.is_empty() && review.number > 0 {
            let link = PrCheckoutLink {
                repo_slug: review.repo_slug.clone(),
                number: review.number,
                url: review.url.clone(),
                branch: (vcs_type == VcsType::Git).then(|| review.branch.clone()),
                head_oid: review.head_oid.clone(),
            };
            match PrCheckoutStore::update_at(&self.paths, |links| {
                links.set(&created.worktree.path, link.clone());
            }) {
                Ok(((), at)) => {
                    created.pr_checkout = Some(link);
                    created.pr_checkout_at = Some(at);
                }
                Err(error) => {
                    created.warnings.push(format!("Could not save PR checkout link: {error}"));
                }
            }
        }
        drop(reserved_dst);
        Ok(created)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_created_worktree(
        &mut self,
        repo_id: &str,
        repo_path: &str,
        provider: Arc<dyn VcsProvider>,
        name: &str,
        root: &Path,
        src_pinned: Result<PinnedDir, String>,
        dst_pinned: Result<PinnedDir, String>,
        expected_head_oid: Option<&str>,
        expected_dir_id: Result<DirIdentity, String>,
        pre_existing_gitdirs: Option<HashSet<DirIdentity>>,
        options: CreateWorktreeOptions,
    ) -> CreatedWorktree {
        let path = root.to_string_lossy().into_owned();
        // A worktree once at this path, removed without Tempest, may have
        // left its title or PR checkout link behind; it is not this one's.
        let _ = worktree_titles::remove(&self.paths, &path);
        let pr_checkout_at =
            PrCheckoutStore::update_if_changed_at(&self.paths, |links| links.remove(&path))
                .ok()
                .map(|(_, at)| at);
        let worktree = Worktree {
            id: stable_id(&path),
            name: name.to_owned(),
            path,
            repo_path: repo_path.to_owned(),
            title: None,
        };
        if let Some(entry) = self.entry_mut(repo_id) {
            entry.worktrees.push(worktree.clone());
        }

        let settings = self.repo_settings.get(repo_path);
        let include_enabled = self.config.worktree_include_disabled != Some(true)
            && settings.disable_worktree_include != Some(true);
        let include_report = if include_enabled {
            let vcs_type = provider.vcs_type();
            let vcs_tool = match vcs_type {
                VcsType::Git => {
                    Tool::new("git", self.config.git_path.clone(), self.resolver.clone())
                }
                VcsType::Jj => Tool::new("jj", self.config.jj_path.clone(), self.resolver.clone()),
            };
            match (src_pinned, dst_pinned, expected_dir_id) {
                (Ok(src), Ok(dst), Ok(dir_id)) => copy_worktree_includes_pinned(
                    src,
                    dst,
                    vcs_type,
                    &vcs_tool,
                    CopyLimits::default(),
                    ExpectedWorktreeIdentity {
                        workspace_name: Some(name),
                        head_oid: expected_head_oid,
                        expected_dir_id: Some(dir_id),
                        pre_existing_gitdirs: pre_existing_gitdirs.as_ref(),
                    },
                ),
                (Err(reason), _, _) => {
                    if !reason.contains("symlink")
                        && !Path::new(repo_path).join(WORKTREE_INCLUDE_FILE).exists()
                    {
                        None
                    } else {
                        let mut report = WorktreeIncludeReport::default();
                        report.skipped.push(crate::worktree_include::SkippedEntry {
                            path: WORKTREE_INCLUDE_FILE.to_owned(),
                            reason: format!("could not open source checkout: {reason}"),
                        });
                        Some(report)
                    }
                }
                (Ok(_), Err(reason), _) => {
                    if !Path::new(repo_path).join(WORKTREE_INCLUDE_FILE).exists() {
                        None
                    } else {
                        let mut report = WorktreeIncludeReport::default();
                        report.skipped.push(crate::worktree_include::SkippedEntry {
                            path: WORKTREE_INCLUDE_FILE.to_owned(),
                            reason: format!("could not open destination worktree: {reason}"),
                        });
                        Some(report)
                    }
                }
                (Ok(_), Ok(_), Err(reason)) => {
                    if !Path::new(repo_path).join(WORKTREE_INCLUDE_FILE).exists() {
                        None
                    } else {
                        let mut report = WorktreeIncludeReport::default();
                        report.skipped.push(crate::worktree_include::SkippedEntry {
                            path: WORKTREE_INCLUDE_FILE.to_owned(),
                            reason,
                        });
                        Some(report)
                    }
                }
            }
        } else {
            None
        };

        let prepare = settings.prepare_script;
        let has_prepare = !prepare.trim().is_empty();
        let mut warnings = Vec::new();
        let (prepare_error, prepare_secrets, prepare_skipped) = match &options.prepare {
            PreparePolicy::Skip => (None, CollectedSecrets::default(), has_prepare),
            PreparePolicy::Defer => (None, CollectedSecrets::default(), false),
            PreparePolicy::RunConfigured => {
                if !has_prepare {
                    (None, CollectedSecrets::default(), false)
                } else {
                    match Some(run_script(&prepare, root))
                        .filter(|result| result.exit_code != 0)
                        .map(|result| script_failure_collecting("Prepare", &result))
                    {
                        Some((err, secrets)) => (Some(err), secrets, false),
                        None => (None, CollectedSecrets::default(), false),
                    }
                }
            }
            PreparePolicy::RunIfExact(expected) => {
                if prepare != *expected {
                    if has_prepare {
                        warnings.push(
                            "Skipped repository prepare script because it changed while checking out the pull request."
                                .to_owned(),
                        );
                        (None, CollectedSecrets::default(), true)
                    } else {
                        (None, CollectedSecrets::default(), false)
                    }
                } else if !has_prepare {
                    (None, CollectedSecrets::default(), false)
                } else {
                    match Some(run_script(expected, root))
                        .filter(|result| result.exit_code != 0)
                        .map(|result| script_failure_collecting("Prepare", &result))
                    {
                        Some((err, secrets)) => (Some(err), secrets, false),
                        None => (None, CollectedSecrets::default(), false),
                    }
                }
            }
        };
        CreatedWorktree {
            worktree,
            include_report,
            prepare_error,
            prepare_secrets,
            prepare_skipped,
            warnings,
            linked_at: None,
            pr_checkout: None,
            pr_checkout_at,
        }
    }

    /// Create a worktree for a tracked issue on a new branch named from the
    /// issue, persist the issue link, and return the created worktree.
    pub fn create_worktree_from_issue(
        &mut self,
        repo_id: &str,
        name_override: Option<&str>,
        branch_override: Option<&str>,
        issue: &crate::issue::IssueDetail,
    ) -> Result<CreatedWorktree, VcsError> {
        self.create_worktree_from_issue_with_options(
            repo_id,
            name_override,
            branch_override,
            issue,
            CreateWorktreeOptions::default(),
        )
    }

    /// Like [`Self::create_worktree_from_issue`], with explicit post-creation
    /// options (for example [`PreparePolicy::Defer`] so automatic pickup can
    /// record the launch before running the prepare script).
    pub fn create_worktree_from_issue_with_options(
        &mut self,
        repo_id: &str,
        name_override: Option<&str>,
        branch_override: Option<&str>,
        issue: &crate::issue::IssueDetail,
        options: CreateWorktreeOptions,
    ) -> Result<CreatedWorktree, VcsError> {
        let default_name = issue.worktree_name();
        let name = name_override.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&default_name);
        let default_branch = issue.branch_name();
        let branch =
            branch_override.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&default_branch);
        let defer_prepare = options.prepare == PreparePolicy::Defer;
        let vcs_type = self.entry(repo_id).map(|e| e.provider.vcs_type());
        let mut created =
            self.create_worktree_with_options(repo_id, name, Some(branch), false, options)?;
        // For Jujutsu workspaces, create a local bookmark matching the issue
        // branch name at `@` (flags must precede `--`). When preparation is
        // deferred, the caller creates the bookmark after the prepare script
        // finishes so a script that runs `jj new` receives the bookmark on the
        // new `@`, matching eager creation.
        if vcs_type == Some(VcsType::Jj)
            && !defer_prepare
            && let Some(warning) = create_jj_bookmark(
                self.config.jj_path.clone(),
                self.resolver.clone(),
                Path::new(&created.worktree.path),
                branch,
            )
        {
            created.warnings.push(warning);
        }
        let linked = crate::issue::IssueLinkStore::update(&self.paths, |links| {
            links.set(&created.worktree.path, issue.to_linked());
        });
        match linked {
            Ok(()) => created.linked_at = Some(Instant::now()),
            Err(error) => created.warnings.push(format!("Could not save issue link: {error}")),
        }
        Ok(created)
    }

    /// Create a new worktree with a fresh branch named `name`, starting from
    /// `base_branch` (or the repository's current HEAD when `None`), copy any
    /// `.worktreeinclude` files, and run the repository's prepare script.
    pub fn create_worktree_from_base(
        &mut self,
        repo_id: &str,
        name: &str,
        base_branch: Option<&str>,
    ) -> Result<CreatedWorktree, VcsError> {
        if !is_valid_worktree_name(name) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        if base_branch.is_some_and(|branch| branch.starts_with('-') || branch.is_empty()) {
            return Err(VcsError::new("That is not a branch's name"));
        }
        let entry = self.entry(repo_id).ok_or_else(|| VcsError::new("Repository not found"))?;
        let repo_path = entry.repo.path.clone();
        let provider = entry.provider.clone();
        let root = self.worktree_root(&repo_path).join(name);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|error| VcsError::new(error.to_string()))?;
        }
        let src_pinned = open_pinned_dir(Path::new(&repo_path));
        let pre_existing_gitdirs = src_pinned
            .as_ref()
            .ok()
            .filter(|_| provider.vcs_type() == VcsType::Git)
            .and_then(snapshot_git_worktree_dirs);
        let parent_pinned = root
            .parent()
            .ok_or_else(|| "missing worktree parent".to_owned())
            .and_then(open_pinned_dir);
        let reserved_dst: Result<PinnedDir, String> = match &parent_pinned {
            Ok(parent) => match parent.reserve_empty_child(OsStr::new(name)) {
                Ok(Some(reserved)) => Ok(reserved),
                Ok(None) => Err(
                    "destination directory already existed before creation; skipped .worktreeinclude for safety"
                        .to_owned(),
                ),
                Err(err) => {
                    Err(format!("could not reserve destination directory before creation: {err}"))
                }
            },
            Err(err) => Err(err.clone()),
        };
        let expected_dir_id: Result<DirIdentity, String> =
            reserved_dst.as_ref().map(PinnedDir::id).map_err(Clone::clone);
        if let Err(err) = provider.create_worktree_from_base(name, &root, base_branch) {
            drop(reserved_dst);
            if expected_dir_id.is_ok()
                && let Ok(parent) = &parent_pinned
            {
                parent.remove_empty_child(OsStr::new(name));
            }
            return Err(err);
        }
        let dst_pinned = parent_pinned.and_then(|parent| {
            parent
                .open_child(OsStr::new(name))
                .map_err(|e| format!("destination worktree not found inside pinned root: {e}"))
        });
        let created = self.finish_created_worktree(
            repo_id,
            &repo_path,
            provider,
            name,
            &root,
            src_pinned,
            dst_pinned,
            None,
            expected_dir_id,
            pre_existing_gitdirs,
            CreateWorktreeOptions::default(),
        );
        drop(reserved_dst);
        Ok(created)
    }

    /// Give a worktree a title to be shown by in place of its name, or with
    /// `None` take it away. Nothing about the worktree itself changes. An
    /// agent's title does not replace one a person chose.
    pub fn set_worktree_title(
        &mut self,
        worktree_id: &str,
        title: Option<&str>,
        by: TitleSource,
    ) -> Result<TitleOutcome, VcsError> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let worktree = &mut self.repos[repo_index].worktrees[index];
        let outcome = worktree_titles::set(&self.paths, &worktree.path, title, by)
            .map_err(|error| VcsError::new(format!("Could not save the title: {error}")))?;
        worktree.title = outcome.title().map(str::to_owned);
        Ok(outcome)
    }

    /// Rename a worktree and move its directory. The worktree gets a new
    /// id, because ids derive from paths.
    pub fn rename_worktree(
        &mut self,
        worktree_id: &str,
        new_name: &str,
    ) -> Result<RenamedWorktree, VcsError> {
        if new_name.is_empty() || new_name.chars().any(|c| "/\\:*?\"<>|. ".contains(c)) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let entry = &self.repos[repo_index];
        let worktree = entry.worktrees[index].clone();
        if worktree.name == "default" {
            return Err(VcsError::new("Cannot rename the default worktree"));
        }
        if worktree.name == new_name {
            return Err(VcsError::new("New name is the same as the current name"));
        }
        if entry.worktrees.iter().any(|ws| ws.name == new_name) {
            return Err(VcsError::new("A worktree with that name already exists"));
        }
        let new_path = self.worktree_root(&entry.repo.path).join(new_name);
        if new_path.exists() {
            return Err(VcsError::new("A directory with that name already exists"));
        }
        entry.provider.rename_worktree(Path::new(&worktree.path), new_name, &new_path)?;

        let new_path = new_path.to_string_lossy().into_owned();
        let renamed = Worktree {
            id: stable_id(&new_path),
            name: new_name.to_owned(),
            path: new_path.clone(),
            repo_path: worktree.repo_path.clone(),
            title: worktree.title.clone(),
        };
        let title_error = worktree_titles::move_path(&self.paths, &worktree.path, &new_path)
            .err()
            .filter(|_| worktree.title.is_some())
            .map(|error| format!("Renamed {new_name}, but could not keep its title: {error}"));
        // Page previews are filed under the worktree id.
        let previews = self.paths.webpage_previews_dir();
        let _ = std::fs::rename(previews.join(&worktree.id), previews.join(&renamed.id));
        let mut moved_issue_link = None;
        let issue_link_error =
            crate::issue::IssueLinkStore::update_if_changed(&self.paths, |links| {
                moved_issue_link = links.get(&worktree.path).cloned();
                links.migrate(&worktree.path, &new_path)
            })
            .err()
            .map(|error| {
                format!(
                    "Renamed worktree to {}, but could not migrate its issue link from {}: {error}",
                    new_path, worktree.path
                )
            });
        let link_moved_at = issue_link_error.is_none().then(Instant::now);
        let mut moved_pr_checkout = None;
        let pr_checkout_moved_at = PrCheckoutStore::update_if_changed_at(&self.paths, |links| {
            moved_pr_checkout = links.get(&worktree.path).cloned();
            links.migrate(&worktree.path, &new_path)
        })
        .ok()
        .map(|(_, at)| at);
        if pr_checkout_moved_at.is_none() {
            moved_pr_checkout = None;
        }

        let entry = &mut self.repos[repo_index];
        entry.worktrees[index] = renamed.clone();
        Ok(RenamedWorktree {
            repo_id: entry.repo.id.clone(),
            worktree: renamed,
            old_path: worktree.path,
            new_path,
            issue_link_error,
            moved_issue_link,
            link_moved_at,
            moved_pr_checkout,
            pr_checkout_moved_at,
            title_error,
        })
    }

    /// Run the repository's archive script, then remove the worktree. A
    /// failing script stops the archive. When `delete_branch` is true and the
    /// worktree is on a deletable branch or bookmark, delete it after the
    /// worktree is gone; a failure there is reported on the result rather
    /// than undoing the archive.
    pub fn archive_worktree(
        &mut self,
        worktree_id: &str,
        delete_branch: bool,
    ) -> Result<ArchivedWorktree, VcsError> {
        let policy = if delete_branch { ArchiveBranch::Current } else { ArchiveBranch::Keep };
        self.archive_worktree_with_policy(worktree_id, policy, true, None)
    }

    /// Like [`Self::archive_worktree`], but deletes `expected_branch` only if
    /// the worktree is still exclusively on that exact deletable branch or
    /// bookmark immediately before removal. If the worktree switched refs (or
    /// the ref became protected), both refs are kept and a notice is returned
    /// on [`ArchivedWorktree::branch_delete_error`]. So is a branch that is no
    /// longer where it was seen: with [`UnsavedWork::KeepIf`] that is where it
    /// is when the check is made, otherwise where `expected_branch` says.
    /// `work` says whether the worktree may be removed with uncommitted changes
    /// in it; that is looked at after the archive script, right before the
    /// removal.
    pub fn archive_worktree_deleting_branch(
        &mut self,
        worktree_id: &str,
        expected_branch: Option<&BranchAt>,
        work: &UnsavedWork,
        script: ArchiveScript,
    ) -> Result<ArchivedWorktree, NotArchived> {
        let mut expected_branch = expected_branch.cloned();
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let entry = &self.repos[repo_index];
        let worktree = &entry.worktrees[index];
        let script_ran = self.run_archive_script(worktree, script)?;
        let kept = |error| NotArchived::new(error, script_ran);
        // Before changes are looked for: where Git does not ignore the folder
        // it is in, a worktree counts as one, and could be agreed to be lost.
        self.refuse_if_it_holds_others(worktree, script_ran)?;
        let removal = match work {
            UnsavedWork::Discard { changes, submodules } => {
                let path = Path::new(&worktree.path);
                if let Some(error) =
                    work_not_agreed_to(entry.provider.as_ref(), path, *changes, *submodules)
                        .map_err(kept)?
                {
                    return Err(kept(error));
                }
                match (*changes, *submodules) {
                    (true, _) => Removal::Forced,
                    (false, true) => Removal::CleanButCommits,
                    (false, false) => Removal::Clean,
                }
            }
            UnsavedWork::Keep => Removal::Clean,
            UnsavedWork::KeepIf(would_lose) => {
                let provider = entry.provider.as_ref();
                let path = Path::new(&worktree.path);
                // Before the check, so that a commit the check did not see is
                // one the branch has moved to.
                if let Some(branch) = &mut expected_branch
                    && let Some(at) = provider.branch_target(&branch.name).map_err(kept)?
                {
                    branch.at = at;
                }
                if let Some(why) = work_to_lose(provider, path, would_lose).map_err(kept)? {
                    return Err(NotArchived::WouldLoseWork { why, script_ran });
                }
                match provider.vcs_type() {
                    VcsType::Jj => Removal::Forced,
                    VcsType::Git => Removal::Clean,
                }
            }
        };
        let policy = expected_branch.map_or(ArchiveBranch::Keep, ArchiveBranch::Expected);
        self.commit_archive_worktree_with_policy(worktree_id, policy, removal, None, script_ran)
    }

    /// Run the repository's archive script in a worktree of it, if it has
    /// one. Returns whether it has run, now or before.
    fn run_archive_script(
        &self,
        worktree: &Worktree,
        script: ArchiveScript,
    ) -> Result<bool, VcsError> {
        let command = self.repo_settings.get(&worktree.repo_path).archive_script;
        if command.trim().is_empty() {
            return Ok(false);
        }
        if script == ArchiveScript::Skip {
            return Ok(true);
        }
        let result = run_script(&command, Path::new(&worktree.path));
        if result.exit_code != 0 {
            return Err(VcsError::new(script_failure("Archive", &result)));
        }
        Ok(true)
    }

    /// Every worktree path registered for `entry`: its own provider's, and
    /// Git's as well for a colocated Jujutsu repository whose `.git` can hold
    /// linked worktrees of its own.
    fn registered_worktree_paths(
        &self,
        entry: &RepoEntry,
        is_target_repo: bool,
        script_ran: bool,
    ) -> Result<Vec<PathBuf>, NotArchived> {
        let root = self.worktree_root(&entry.repo.path);
        let mut paths = match entry.provider.all_worktree_paths(&root) {
            Ok(paths) => paths,
            Err(error) if is_target_repo => {
                return Err(NotArchived::Failed { error, script_ran });
            }
            // Another repository that cannot be read does not keep this
            // one's worktrees from being archived. What it had still counts.
            Err(_) => entry.worktrees.iter().map(|it| PathBuf::from(&it.path)).collect(),
        };
        if entry.provider.vcs_type() == VcsType::Jj
            && !is_gone(&Path::new(&entry.repo.path).join(".git"))
        {
            let git = GitProvider::new(
                Path::new(&entry.repo.path),
                Tool::new("git", self.config.git_path.clone(), self.resolver.clone()),
            );
            match git.all_worktree_paths(&root) {
                Ok(git_paths) => paths.extend(git_paths),
                Err(error) if is_target_repo => {
                    return Err(NotArchived::Failed { error, script_ran });
                }
                Err(_) => {}
            }
        }
        Ok(paths)
    }

    /// Other worktrees still on disk inside `worktree`, formatted for display.
    /// Goes by what Git and Jujutsu list now, as the archive script or a
    /// command still running can have made one.
    ///
    /// Asks the worktree's own repository last: a nested worktree made while
    /// other open repositories are being asked most likely belongs to it.
    fn held_worktrees(
        &self,
        worktree: &Worktree,
        script_ran: bool,
    ) -> Result<Vec<String>, NotArchived> {
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let folder = real(Path::new(&worktree.path));
        let mut inside = std::collections::BTreeSet::new();
        let others = self.repos.iter().filter(|entry| entry.repo.path != worktree.repo_path);
        let own = self.repos.iter().filter(|entry| entry.repo.path == worktree.repo_path);
        for entry in others.chain(own) {
            let is_target_repo = entry.repo.path == worktree.repo_path;
            let paths = self.registered_worktree_paths(entry, is_target_repo, script_ran)?;
            for path in paths.iter().filter(|path| !is_gone(path)) {
                if let Ok(within) = real(path).strip_prefix(&folder)
                    && within != Path::new("")
                {
                    inside.insert(within.to_owned());
                }
            }
        }
        if inside.is_empty() {
            return Ok(Vec::new());
        }
        // In quotes and escaped, so that any name can be told, also one of spaces
        // or with a line break. Redact the full path before stripping the outer
        // folder so an address scheme that starts above the nested worktree is
        // still recognised.
        let folder_hidden = redact_path_preserving_breaks(&folder.display().to_string());
        let shown = |within: &PathBuf| {
            let full = folder.join(within);
            let full_name = full.display().to_string();
            let full_hidden = redact_path_preserving_breaks(&full_name);
            if full_hidden == full_name {
                return format!("{within:?}");
            }
            let rel = Path::new(&full_hidden)
                .strip_prefix(&folder_hidden)
                .ok()
                .filter(|rel| !rel.as_os_str().is_empty());
            match rel {
                Some(rel) => format!("{:?}", rel.display().to_string()),
                None => format!("{:?}", "…"),
            }
        };
        Ok(inside.iter().map(shown).collect())
    }

    /// Refuse to remove a worktree that others are in the folder of: they would
    /// go with it, and their uncommitted work.
    fn refuse_if_it_holds_others(
        &self,
        worktree: &Worktree,
        script_ran: bool,
    ) -> Result<(), NotArchived> {
        let inside = self.held_worktrees(worktree, script_ran)?;
        if inside.is_empty() {
            return Ok(());
        }
        Err(NotArchived::HoldsOthers { why: holds_others_message(worktree, &inside), script_ran })
    }

    /// Return whether `worktree_id` currently has uncommitted changes according
    /// to its VCS provider.
    pub fn worktree_has_uncommitted_changes(&self, worktree_id: &str) -> Result<bool, VcsError> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let entry = &self.repos[repo_index];
        let path = Path::new(&entry.worktrees[index].path);
        entry.provider.has_uncommitted_changes(path)
    }

    /// Whether a submodule in `worktree_id` has commits or stashes that would be
    /// lost with it.
    pub fn worktree_has_commits_only_in_submodules(
        &self,
        worktree_id: &str,
    ) -> Result<bool, VcsError> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let entry = &self.repos[repo_index];
        entry.provider.has_commits_only_in_submodules(Path::new(&entry.worktrees[index].path))
    }

    /// Phase 1 of checked Keep deletion: verifies `expected_identity`, runs the
    /// repository's archive script (if configured), and re-verifies identity
    /// afterwards WITHOUT removing the worktree yet. This lets the caller
    /// re-establish agent/editor quiescence before Phase 2 commits removal.
    /// Returns whether an archive script has run, now or before.
    pub fn prepare_archive_worktree_checked(
        &self,
        worktree_id: &str,
        expected_identity: &crate::fan_out::WorktreeIdentity,
        script: ArchiveScript,
    ) -> Result<bool, NotArchived> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let worktree = &self.repos[repo_index].worktrees[index];
        let path = Path::new(&worktree.path);
        if !expected_identity.matches(path) {
            return Err(VcsError::new(format!(
                "Refused to remove {}: a different directory now exists at that path.",
                display_worktree_name(worktree)
            ))
            .into());
        }
        let script_ran = self.run_archive_script(worktree, script)?;
        self.refuse_if_it_holds_others(worktree, script_ran)?;
        if !expected_identity.matches(path) {
            return Err(NotArchived::new(
                VcsError::new(format!(
                    "Refused to remove {}: directory identity changed before removal.",
                    display_worktree_name(worktree)
                )),
                script_ran,
            ));
        }
        Ok(script_ran)
    }

    /// Phase 2 of checked Keep deletion: re-verifies `expected_identity`, checks
    /// clean status when `allow_dirty` is `false`, removes the worktree, and deletes
    /// `expected_branch` if still exclusively checked out. `lose_commits` says that
    /// it was agreed to lose those of submodules ([`SUBMODULE_COMMITS`]), which are
    /// not looked for either if `allow_dirty`. `script_ran` is what Phase 1 returned.
    pub fn commit_archive_worktree_checked(
        &mut self,
        worktree_id: &str,
        expected_branch: Option<&BranchAt>,
        allow_dirty: bool,
        lose_commits: bool,
        expected_identity: &crate::fan_out::WorktreeIdentity,
        script_ran: bool,
    ) -> Result<ArchivedWorktree, NotArchived> {
        let policy = match expected_branch {
            Some(branch) => ArchiveBranch::Expected(branch.clone()),
            None => ArchiveBranch::Keep,
        };
        self.commit_archive_worktree_with_policy(
            worktree_id,
            policy,
            Removal::checked(allow_dirty, lose_commits),
            Some(expected_identity),
            script_ran,
        )
    }

    /// Checked archive used by multi-agent fan-out cleanup ("Keep this one"):
    /// verifies `expected_identity` (preventing deletion of a replacement
    /// worktree that reused the same path) before running the archive script
    /// and again before removal, and when `allow_dirty` is `false` refuses
    /// with [`crate::vcs::DIRTY_WORKTREE_ERROR`] if the tree has uncommitted
    /// changes after the archive script runs.
    pub fn archive_worktree_checked(
        &mut self,
        worktree_id: &str,
        expected_branch: Option<&BranchAt>,
        allow_dirty: bool,
        expected_identity: Option<&crate::fan_out::WorktreeIdentity>,
    ) -> Result<ArchivedWorktree, VcsError> {
        let policy = match expected_branch {
            Some(branch) => ArchiveBranch::Expected(branch.clone()),
            None => ArchiveBranch::Keep,
        };
        self.archive_worktree_with_policy(worktree_id, policy, allow_dirty, expected_identity)
    }

    fn archive_worktree_with_policy(
        &mut self,
        worktree_id: &str,
        policy: ArchiveBranch,
        allow_dirty: bool,
        expected_identity: Option<&crate::fan_out::WorktreeIdentity>,
    ) -> Result<ArchivedWorktree, VcsError> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let worktree = self.repos[repo_index].worktrees[index].clone();
        let path = Path::new(&worktree.path);
        if let Some(expected) = expected_identity
            && !expected.matches(path)
        {
            return Err(VcsError::new(format!(
                "Refused to remove {}: a different directory now exists at that path.",
                display_worktree_name(&worktree)
            )));
        }

        let script_ran = self.run_archive_script(&worktree, ArchiveScript::Run)?;
        self.commit_archive_worktree_with_policy(
            worktree_id,
            policy,
            Removal::checked(allow_dirty, false),
            expected_identity,
            script_ran,
        )
        .map_err(VcsError::from)
    }

    fn commit_archive_worktree_with_policy(
        &mut self,
        worktree_id: &str,
        policy: ArchiveBranch,
        removal: Removal,
        expected_identity: Option<&crate::fan_out::WorktreeIdentity>,
        script_ran: bool,
    ) -> Result<ArchivedWorktree, NotArchived> {
        let kept = |error| NotArchived::new(error, script_ran);
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| kept(VcsError::new("Worktree not found")))?;
        let entry = &self.repos[repo_index];
        let worktree = entry.worktrees[index].clone();
        let provider = entry.provider.clone();
        let path = Path::new(&worktree.path);
        let kind = match provider.vcs_type() {
            VcsType::Git => "branch",
            VcsType::Jj => "bookmark",
        };
        if let Some(expected) = expected_identity
            && !expected.matches(path)
        {
            return Err(kept(VcsError::new(format!(
                "Refused to remove {}: directory identity changed before removal.",
                display_worktree_name(&worktree)
            ))));
        }
        // Nothing is left to lose of a directory that is gone, and nothing
        // can be asked about it.
        let removal = if is_gone(path) { Removal::Forced } else { removal };
        if removal != Removal::Forced && provider.has_uncommitted_changes(path).map_err(kept)? {
            self.refuse_if_it_holds_others(&worktree, script_ran)?;
            return Err(kept(VcsError::new(crate::vcs::DIRTY_WORKTREE_ERROR)));
        }
        // Re-check the branch right before removing the worktree, since its
        // directory will no longer exist afterwards and the archive script or
        // another terminal may have changed it.
        let path_secrets = path_known_secrets(&[&worktree.path, &worktree.repo_path]);
        let (branch_to_delete, stale_notice) = match policy {
            ArchiveBranch::Keep => (None, None),
            ArchiveBranch::Current => (self.deletable_branch(&worktree.path), None),
            ArchiveBranch::Expected(expected) => {
                let current =
                    (worktree.name != "default").then(|| provider.deletable_branch(path)).flatten();
                if current.as_ref() == Some(&expected.name) {
                    (Some(expected), None)
                } else {
                    (
                        None,
                        Some(format!(
                            "Archived {}, but kept {kind} “{}” because the worktree is no longer exclusively on it (or it is now protected).",
                            display_worktree_name(&worktree),
                            display_branch_name(&expected.name, &path_secrets)
                        )),
                    )
                }
            }
        };
        let is_listed = || {
            let listed = self.list_worktrees(&entry.repo, provider.as_ref());
            listed.map(|listed| listed.iter().any(|it| it.path == worktree.path))
        };
        let was_listed = matches!(is_listed(), Ok(true));
        let mut leftover = None;
        let mut refused: Option<NotArchived> = None;
        let mut held: Option<Vec<String>> = None;
        // Look right before each destructive removal step, as a nested worktree
        // can be made at any time until the removal.
        let mut before_remove = || -> Result<(), VcsError> {
            match self.held_worktrees(&worktree, script_ran) {
                Ok(inside) if inside.is_empty() => Ok(()),
                Ok(inside) => {
                    let why = holds_others_message(&worktree, &inside);
                    held = Some(inside);
                    refused = Some(NotArchived::HoldsOthers { why: why.clone(), script_ran });
                    Err(VcsError::new(why))
                }
                Err(reason) => {
                    let error = VcsError::from(reason.clone());
                    refused = Some(reason);
                    Err(error)
                }
            }
        };
        let removed = match removal {
            Removal::Clean => provider.archive_clean_worktree_before(
                &worktree.name,
                path,
                false,
                &mut before_remove,
            ),
            Removal::CleanButCommits => provider.archive_clean_worktree_before(
                &worktree.name,
                path,
                true,
                &mut before_remove,
            ),
            Removal::Forced | Removal::Unforced => {
                let forced = removal == Removal::Forced;
                provider.archive_worktree_checked_before(
                    &worktree.name,
                    path,
                    forced,
                    &mut before_remove,
                )
            }
        };
        if let Err(error) = removed {
            // The VCS drops a worktree also when it cannot delete all of its
            // directory. What is left is no worktree to go on working in.
            if !was_listed || !matches!(is_listed(), Ok(false)) {
                return Err(refused.unwrap_or_else(|| kept(error)));
            }
            leftover = (!is_gone(path)).then(|| {
                let name = display_worktree_name(&worktree);
                let path_shown = display_worktree_path(&worktree.path);
                match &held {
                    Some(inside) => format!(
                        "Archived {name}, but its folder was kept at {path_shown}: it holds other worktrees ({}).",
                        inside.join(", ")
                    ),
                    None => format!(
                        "Archived {name}, but part of its folder could not be deleted. It is still at {path_shown}: {}",
                        crate::issue::one_line_error(&redact_host_paths_error(
                            &[&worktree.repo_path, &worktree.path],
                            error.0.trim(),
                        ))
                    ),
                }
            });
        }
        let _ = std::fs::remove_dir_all(self.paths.webpage_previews_dir().join(&worktree.id));
        let mut removed_issue_link = None;
        let issue_link_error =
            crate::issue::IssueLinkStore::update_if_changed(&self.paths, |links| {
                removed_issue_link = links.take(&worktree.path);
                removed_issue_link.is_some()
            })
            .err()
            .map(|error| {
                format!(
                    "Archived {}, but could not remove its issue link for {}: {error}",
                    display_worktree_name(&worktree),
                    display_worktree_path(&worktree.path)
                )
            });
        // Before its branch is deleted, which can take a while.
        let unlinked_at = issue_link_error.is_none().then(Instant::now);
        // Should this fail, the entry is cleared when a worktree is next
        // made at this path.
        let _ = worktree_titles::remove(&self.paths, &worktree.path);
        let pr_checkout_unlinked_at = PrCheckoutStore::update_if_changed_at(&self.paths, |links| {
            links.remove(&worktree.path)
        })
        .ok()
        .map(|(_, at)| at);
        self.repos[repo_index].worktrees.remove(index);

        let branch_delete_error = match branch_to_delete {
            Some(branch) => provider.delete_branch(&branch).err().map(|error| {
                let reason =
                    redact_host_paths_error(&[&worktree.repo_path, &worktree.path], error.0.trim());
                format!(
                    "Archived {}, but could not delete {kind} “{}”: {reason}",
                    display_worktree_name(&worktree),
                    display_branch_name(&branch.name, &path_secrets),
                )
            }),
            None => stale_notice,
        };
        Ok(ArchivedWorktree {
            branch_delete_error,
            issue_link_error,
            removed_issue_link,
            unlinked_at,
            pr_checkout_unlinked_at,
            leftover,
        })
    }

    /// Ask the VCS again which worktrees a repository has, and look again
    /// whether it is colocated: that can be turned on and off.
    pub fn refresh_worktrees(&mut self, repo_id: &str) -> Vec<Worktree> {
        let Some(index) = self.repos.iter().position(|entry| entry.repo.id == repo_id) else {
            return Vec::new();
        };
        let repo = &mut self.repos[index].repo;
        repo.is_colocated = is_colocated(repo.vcs_type, &repo.path);
        let entry = &self.repos[index];
        if let Ok(worktrees) = self.list_worktrees(&entry.repo, entry.provider.as_ref()) {
            self.repos[index].worktrees = worktrees;
        }
        self.repos[index].worktrees.clone()
    }

    /// Ask the VCS which worktrees a repository currently has on disk without
    /// mutating the manager's cached list.
    pub fn current_worktrees(&self, repo_id: &str) -> Vec<Worktree> {
        let Some(entry) = self.repos.iter().find(|entry| entry.repo.id == repo_id) else {
            return Vec::new();
        };
        self.list_worktrees(&entry.repo, entry.provider.as_ref())
            .unwrap_or_else(|_| entry.worktrees.clone())
    }

    /// Where a new worktree named `name` of `repo_id` will be created on disk.
    pub fn planned_worktree_path(&self, repo_id: &str, name: &str) -> Option<String> {
        let entry = self.entry(repo_id)?;
        Some(self.worktree_root(&entry.repo.path).join(name).to_string_lossy().into_owned())
    }

    /// Remove a newly created local worktree whose launch was never recorded,
    /// without running the repository's archive script (its prepare script
    /// never ran either). Does nothing if `path` is not a non-default worktree
    /// of `repo_id`, or if it has been replaced by a worktree on another
    /// branch/bookmark or with user edits.
    pub fn discard_unprepared_worktree(
        &mut self,
        repo_id: &str,
        path: &str,
        expected_branch: &str,
    ) -> Result<bool, VcsError> {
        if !self.is_worktree_at(repo_id, path) {
            return Ok(false);
        }
        let refreshed = self.refresh_worktrees(repo_id);
        let target = Path::new(path);
        let target_canon = target.canonicalize().unwrap_or_else(|_| target.to_path_buf());
        let Some(wt) = refreshed.into_iter().find(|wt| {
            wt.path == path
                || Path::new(&wt.path).canonicalize().map(|p| p == target_canon).unwrap_or(false)
        }) else {
            return Ok(false);
        };
        if wt.name == "default" {
            return Ok(false);
        }
        let Some(entry) = self.entry(repo_id) else {
            return Ok(false);
        };
        let provider = entry.provider.clone();
        let wt_path = Path::new(&wt.path);
        let branch_policy = match provider.vcs_type() {
            VcsType::Git => {
                // Only remove if this worktree is still on the exact branch
                // pickup created; a replacement worktree on another branch
                // must never be touched.
                let Some(current) = provider.deletable_branch(wt_path) else {
                    return Ok(false);
                };
                if current != expected_branch {
                    return Ok(false);
                }
                let at = provider.branch_target(&current)?.unwrap_or_default();
                ArchiveBranch::Expected(BranchAt { name: current, at })
            }
            VcsType::Jj => {
                let current = provider.deletable_branch(wt_path);
                if let Some(name) = &current
                    && name != expected_branch
                {
                    return Ok(false);
                }
                if provider.has_changes_in_no_commit(wt_path)? {
                    return Ok(false);
                }
                match current {
                    Some(name) => {
                        let at = provider.branch_target(&name)?.unwrap_or_default();
                        ArchiveBranch::Expected(BranchAt { name, at })
                    }
                    None => ArchiveBranch::Keep,
                }
            }
        };
        self.commit_archive_worktree_with_policy(
            &wt.id,
            branch_policy,
            Removal::Forced,
            None,
            false,
        )?;
        Ok(true)
    }

    /// Whether a worktree of a repository is at `path` itself, and not a link
    /// or something else that was put there since it was made.
    pub fn is_worktree_at(&self, repo_id: &str, path: &str) -> bool {
        let path = Path::new(path);
        path.symlink_metadata().is_ok_and(|found| found.is_dir())
            && self.entry(repo_id).is_some_and(|entry| entry.provider.is_worktree_at(path))
    }

    /// Refresh every repository and return the ones whose set of worktrees
    /// changed, to pick up worktrees added, removed or given a title outside
    /// Tempest.
    pub fn check_for_worktree_changes(&mut self) -> Vec<(String, Vec<Worktree>)> {
        let ids = |worktrees: &[Worktree]| {
            let mut ids: Vec<(String, Option<String>)> =
                worktrees.iter().map(|ws| (ws.id.clone(), ws.title.clone())).collect();
            ids.sort();
            ids
        };
        let repo_ids: Vec<String> = self.repos.iter().map(|entry| entry.repo.id.clone()).collect();
        repo_ids
            .into_iter()
            .filter_map(|repo_id| {
                let before = ids(&self.worktrees(&repo_id));
                let after = self.refresh_worktrees(&repo_id);
                (ids(&after) != before).then_some((repo_id, after))
            })
            .collect()
    }

    // --- Repository settings ---

    pub fn repo_settings(&self, repo_path: &str) -> RepoSettings {
        self.repo_settings.get(repo_path)
    }

    pub fn save_repo_settings(
        &mut self,
        repo_path: &str,
        settings: &RepoSettings,
    ) -> std::io::Result<()> {
        let mut updated = self.repo_settings.clone();
        updated.set(repo_path, settings);
        updated.save(&self.paths)?;
        self.repo_settings = updated;
        Ok(())
    }

    // --- Remotes and links ---

    /// `owner/repo` for each remote of a repository. Cached once found.
    pub fn remote_repos(&mut self, repo_path: &str) -> Vec<String> {
        if let Some(cached) = self.remote_repos_cache.get(repo_path) {
            return cached.clone();
        }
        let git = Tool::new("git", self.config.git_path.clone(), self.resolver.clone());
        let Ok(output) = git.output(&["remote", "-v"], Path::new(repo_path)) else {
            return Vec::new();
        };
        let slugs = parse_remote_slugs(&output.stdout);
        self.remote_repos_cache.insert(repo_path.to_owned(), slugs.clone());
        slugs
    }

    /// The address of a Git repository's `origin` (or of its only
    /// remote), which is what another machine would clone it from.
    pub fn origin_url(&self, repo_path: &str) -> Option<String> {
        self.read_origin_url(repo_path).ok().flatten()
    }

    /// [`Self::origin_url`], or why git could not tell.
    pub fn read_origin_url(&self, repo_path: &str) -> Result<Option<String>, String> {
        let git = Tool::new("git", self.config.git_path.clone(), self.resolver.clone());
        read_origin_url(&git, repo_path)
    }

    fn provider_for_worktree(&self, worktree_path: &str) -> Option<(&Worktree, &RepoEntry)> {
        let worktree = self.find_worktree_by_path(worktree_path)?;
        let entry = self.repos.iter().find(|entry| entry.repo.path == worktree.repo_path)?;
        Some((worktree, entry))
    }

    /// The worktree's current branch or bookmark, asked of the VCS now.
    pub fn branch_name(&self, worktree_path: &str) -> Option<String> {
        let (worktree, entry) = self.provider_for_worktree(worktree_path)?;
        entry.provider.bookmark_name(Path::new(&worktree.path)).ok()?
    }

    /// One worktree, to ask its VCS about without the manager's lock.
    pub fn sidebar_target(&self, worktree_path: &str) -> Option<SidebarTarget> {
        let (worktree, entry) = self.provider_for_worktree(worktree_path)?;
        let provider = entry.provider.clone();
        Some(SidebarTarget { worktree_path: worktree.path.clone(), provider })
    }

    /// The branch (Git) or local bookmark (Jujutsu) that may be deleted when
    /// archiving `worktree_path`, and where it is now, or `None` if there is
    /// none or it is protected.
    pub fn deletable_branch(&self, worktree_path: &str) -> Option<BranchAt> {
        let (worktree, entry) = self.provider_for_worktree(worktree_path)?;
        if worktree.name == "default" {
            return None;
        }
        let name = entry.provider.deletable_branch(Path::new(&worktree.path))?;
        let at = entry.provider.branch_target(&name).ok()??;
        Some(BranchAt { name, at })
    }

    /// The repository path and branch of a worktree that is on a branch.
    pub fn worktree_vcs_info(&self, worktree_path: &str) -> Option<(String, String)> {
        let (_, entry) = self.provider_for_worktree(worktree_path)?;
        Some((entry.repo.path.clone(), self.branch_name(worktree_path)?))
    }

    /// The GitHub page for a worktree: its branch if that has been pushed,
    /// otherwise the repository.
    pub fn repo_github_url(&mut self, worktree_path: &str) -> Result<String, VcsError> {
        let (worktree, entry) = self
            .provider_for_worktree(worktree_path)
            .ok_or_else(|| VcsError::new("Worktree not found."))?;
        let repo_path = worktree.repo_path.clone();
        let provider = entry.provider.clone();
        let slugs = self.remote_repos(&repo_path);
        let slug =
            slugs.first().ok_or_else(|| VcsError::new("No remote repository configured."))?;
        let base = format!("https://github.com/{slug}");
        Ok(match self.branch_name(worktree_path) {
            Some(branch) if provider.is_branch_pushed(&branch) => {
                format!("{base}/tree/{}", encode_uri_component(&branch))
            }
            _ => base,
        })
    }

    pub fn vcs_type(&self, repo_path: &str) -> Result<VcsType, VcsError> {
        detect_vcs_type(Path::new(repo_path)).map_err(|error| VcsError::new(error.to_string()))
    }

    // --- Sidebar ---

    /// Every worktree with its provider, for gathering sidebar details
    /// without holding on to the manager.
    pub fn sidebar_targets(&self) -> Vec<SidebarTarget> {
        self.repos
            .iter()
            .flat_map(|entry| {
                entry.worktrees.iter().map(|worktree| SidebarTarget {
                    worktree_path: worktree.path.clone(),
                    provider: entry.provider.clone(),
                })
            })
            .collect()
    }
}

/// Format a branch or bookmark name for a single-line notice: hides standalone
/// tokens, address credentials, and bare passwords identified from the
/// worktree or repository path without treating ordinary `@` branch names
/// (such as `release@nightly`) as host path sign-ins.
fn display_branch_name(name: &str, known_secrets: &[String]) -> String {
    let hidden = without_secrets_in_plain_path(name);
    let hidden = if known_secrets.is_empty() {
        hidden
    } else {
        without_secrets_in_plain_output_with_known(&hidden, known_secrets)
    };
    if crate::issue::one_line(&hidden) == hidden { hidden } else { format!("{hidden:?}") }
}

/// Format a worktree's path for a single-line notice: credentials hidden,
/// and quoted/escaped if it contains a line break, control character, or
/// leading/trailing space.
fn display_worktree_path(path: &str) -> String {
    let hidden = redact_path_preserving_breaks(path);
    if crate::issue::one_line(&hidden) == hidden { hidden } else { format!("{hidden:?}") }
}

/// Format a worktree's name for a single-line notice, also hiding any
/// credential hidden in `worktree.path` (for instance when an address scheme
/// starts in the parent directory, or a standalone token or scheme-less sign-in
/// appears in the worktree's name).
pub fn display_worktree_name(worktree: &Worktree) -> String {
    let path = Path::new(&worktree.path);
    let path_hidden = redact_path_preserving_breaks(&worktree.path);
    let hidden = if path_hidden != worktree.path {
        let same_leaf =
            path.file_name().and_then(|leaf| leaf.to_str()) == Some(worktree.name.as_str());
        if same_leaf {
            let parent_hidden = path
                .parent()
                .map(|parent| redact_path_preserving_breaks(&parent.display().to_string()))
                .unwrap_or_default();
            Path::new(&path_hidden)
                .strip_prefix(&parent_hidden)
                .ok()
                .and_then(|rel| rel.to_str())
                .filter(|rel| !rel.is_empty())
                .map(redact_path_preserving_breaks)
                .unwrap_or_else(|| "…".to_owned())
        } else if !worktree.name.is_empty()
            && worktree.path.contains(&worktree.name)
            && !path_hidden.contains(&worktree.name)
        {
            "…".to_owned()
        } else {
            redact_path_preserving_breaks(&worktree.name)
        }
    } else {
        redact_path_preserving_breaks(&worktree.name)
    };
    if crate::issue::one_line(&hidden) == hidden { hidden } else { format!("{hidden:?}") }
}

fn holds_others_message(worktree: &Worktree, inside: &[String]) -> String {
    format!(
        "Kept {}: it holds other worktrees ({}).",
        display_worktree_name(worktree),
        inside.join(", ")
    )
}

/// Percent-encode as JavaScript's `encodeURIComponent` does.
fn encode_uri_component(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => (byte as char).to_string(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::test_support::*;

    #[test]
    fn a_worktree_holds_those_in_its_directory_only() {
        assert!(holds("/r", "/r/.claude/worktrees/x"));
        assert!(!holds("/r", "/r"));
        assert!(!holds("/r/feature", "/r/feature-two"), "a sibling with a longer name");
        assert!(!holds("/r/.claude/worktrees/x", "/r"));
    }
    use serde_json::json;

    #[test]
    fn ids_and_slugs_match_tempest2() {
        // sha256("/Users/me/code/app") begins with these 16 hex digits.
        assert_eq!(stable_id("/Users/me/code/app").len(), 16);
        assert_eq!(stable_id("abc"), "ba7816bf8f01cfea");
        assert_eq!(repo_slug("/Users/me/code/app"), "code-app");
        assert_eq!(repo_slug("/app"), "app");
        assert_eq!(repo_slug("/a/b/c/"), "b-c");
    }

    #[test]
    fn remote_slugs() {
        let output = "origin\tgit@github.com:Owner/Repo.git (fetch)\n\
                      origin\tgit@github.com:Owner/Repo.git (push)\n\
                      fork\thttps://github.com/Me/Repo.git (fetch)\n\
                      plain\thttps://github.com/Other/Thing (fetch)\n\
                      ssh\tssh://git@github.com/Org/Tool.git (fetch)\n\
                      local\t/srv/git/thing.git (fetch)\n";
        assert_eq!(
            parse_remote_slugs(output),
            ["Owner/Repo", "Me/Repo", "Other/Thing", "Org/Tool", "git/thing"]
        );
        assert!(parse_remote_slugs("").is_empty());
    }

    #[test]
    fn uri_component_encoding() {
        assert_eq!(encode_uri_component("feature/add thing#1"), "feature%2Fadd%20thing%231");
        assert_eq!(encode_uri_component("plain-name_1.0"), "plain-name_1.0");
    }

    struct Fixture {
        _guard: tempfile::TempDir,
        root: PathBuf,
        paths: Paths,
    }

    impl Fixture {
        fn new() -> Self {
            let (guard, root) = scratch();
            let paths = Paths::new(root.join("config"));
            let config = json!({ "worktreeRoot": root.join("worktrees") });
            std::fs::create_dir_all(paths.root()).unwrap();
            std::fs::write(paths.config_file(), config.to_string()).unwrap();
            Self { _guard: guard, root, paths }
        }
        fn manager(&self) -> WorktreeManager {
            WorktreeManager::load(self.paths.clone(), resolver(), &|_| false)
        }
    }

    fn names(worktrees: &[Worktree]) -> Vec<&str> {
        worktrees.iter().map(|ws| ws.name.as_str()).collect()
    }

    #[test]
    fn repositories_are_added_persisted_and_removed() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_path = repo_path.to_str().unwrap();
        let mut manager = fixture.manager();

        let repo = manager.add_repo(&format!("{repo_path}/")).unwrap();
        assert_eq!(
            (repo.name.as_str(), repo.vcs_type, repo.is_expanded),
            ("app", VcsType::Git, true)
        );
        assert_eq!(repo.id, stable_id(repo_path));
        assert_eq!(manager.add_repo(repo_path).unwrap(), repo, "adding twice is harmless");
        assert_eq!(manager.repos().len(), 1);
        assert_eq!(names(&manager.worktrees(&repo.id)), ["default"]);
        assert!(
            manager
                .add_repo(fixture.root.to_str().unwrap())
                .unwrap_err()
                .0
                .starts_with("Not a repository")
        );

        // A second launch finds it again, folded if the session says so.
        let reloaded =
            WorktreeManager::load(fixture.paths.clone(), resolver(), &|id| id == repo.id);
        assert_eq!(reloaded.repos().len(), 1);
        assert!(!reloaded.repos()[0].is_expanded);

        manager.remove_repo(&repo.id).unwrap();
        assert!(fixture.manager().repos().is_empty());
    }

    #[test]
    fn a_repository_that_could_not_be_saved_is_saved_when_added_again() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_path = repo_path.to_str().unwrap();
        let mut manager = fixture.manager();
        // A folder where the list goes: it cannot be written.
        let list = fixture.paths.repos_file();
        std::fs::create_dir_all(list.join("in the way")).unwrap();
        assert!(manager.add_repo(repo_path).is_err());
        assert!(manager.repos().is_empty());

        std::fs::remove_dir_all(&list).unwrap();
        let repo = manager.add_repo(repo_path).unwrap();
        assert_eq!(manager.repos().len(), 1);
        assert_eq!(fixture.manager().repos()[0].id, repo.id, "it is there at the next launch");
    }

    #[test]
    fn worktree_lifecycle_with_scripts() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_path = repo_path.to_str().unwrap().to_owned();
        let mut manager = fixture.manager();
        let repo = manager.add_repo(&repo_path).unwrap();

        let settings = RepoSettings {
            prepare_script: "echo prepared > prepared.txt".into(),
            archive_script: "test ! -e keep-me".into(),
            ..Default::default()
        };
        manager.save_repo_settings(&repo_path, &settings).unwrap();

        let created = manager.create_worktree(&repo.id, "feature", None, false).unwrap();
        assert_eq!(created.prepare_error, None);
        let worktree = created.worktree;
        let expected = fixture.root.join("worktrees").join(repo_slug(&repo_path)).join("feature");
        assert_eq!(Path::new(&worktree.path), expected);
        assert!(expected.join("prepared.txt").exists());
        assert_eq!(names(&manager.worktrees(&repo.id)), ["default", "feature"]);
        assert_eq!(manager.branch_name(&worktree.path).as_deref(), Some("feature"));
        assert_eq!(
            manager.worktree_vcs_info(&worktree.path),
            Some((repo_path.clone(), "feature".into()))
        );
        assert!(manager.create_worktree("nope", "x", None, false).is_err());

        // Sidebar details are gathered from targets, outside the manager.
        let target = manager
            .sidebar_targets()
            .into_iter()
            .find(|target| target.worktree_path == worktree.path)
            .unwrap();
        let info = target.info().unwrap();
        assert_eq!(info.bookmark_name.as_deref(), Some("feature"));
        // The untracked file the prepare script wrote does not count.
        assert_eq!(info.diff_stats, Some(DiffStats::default()));
        assert_eq!(info.branch_health, Some(BranchHealth::Ok));

        // Rename: validation, then the move.
        let rename = |manager: &mut WorktreeManager, id: &str, name: &str| {
            manager.rename_worktree(id, name).map_err(|error| error.0)
        };
        let default_id = manager.worktrees(&repo.id)[0].id.clone();
        assert_eq!(
            rename(&mut manager, &worktree.id, "has space").unwrap_err(),
            "Name contains invalid characters"
        );
        assert_eq!(
            rename(&mut manager, &worktree.id, "feature").unwrap_err(),
            "New name is the same as the current name"
        );
        assert_eq!(
            rename(&mut manager, &default_id, "other").unwrap_err(),
            "Cannot rename the default worktree"
        );
        assert_eq!(rename(&mut manager, "missing", "other").unwrap_err(), "Worktree not found");
        let previews = fixture.paths.webpage_previews_dir();
        std::fs::create_dir_all(previews.join(&worktree.id)).unwrap();

        // A title changes what it is called and nothing else, and one given
        // from outside (an agent's tool) is noticed on the next check.
        let titled = |manager: &WorktreeManager| -> Vec<Option<String>> {
            manager.worktrees(&repo.id).into_iter().map(|ws| ws.title).collect()
        };
        assert_eq!(
            manager.set_worktree_title(&worktree.id, Some(" Login  bug "), TitleSource::Agent),
            Ok(TitleOutcome::Set { title: Some("Login bug".into()), changed: true })
        );
        assert_eq!(titled(&manager), [None, Some("Login bug".into())]);
        assert_eq!(manager.worktrees(&repo.id)[1].label(), "Login bug");
        assert!(manager.check_for_worktree_changes().is_empty());
        worktree_titles::set(&fixture.paths, &worktree.path, Some("Sign-in"), TitleSource::User)
            .unwrap();
        let changes = manager.check_for_worktree_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].1[1].title.as_deref(), Some("Sign-in"));
        assert_eq!(
            manager.set_worktree_title(&worktree.id, Some("Agent's idea"), TitleSource::Agent),
            Ok(TitleOutcome::KeptUsers("Sign-in".into()))
        );
        assert!(manager.set_worktree_title("missing", None, TitleSource::User).is_err());

        let renamed = manager.rename_worktree(&worktree.id, "better").unwrap();
        assert_eq!(renamed.worktree.title.as_deref(), Some("Sign-in"), "the title moves with it");
        assert_eq!(renamed.title_error, None);
        assert_eq!(
            worktree_titles::load(&fixture.paths).keys().collect::<Vec<_>>(),
            [&renamed.new_path]
        );
        assert_eq!(renamed.old_path, worktree.path);
        assert_eq!(renamed.worktree.id, stable_id(&renamed.new_path));
        assert!(Path::new(&renamed.new_path).join("prepared.txt").exists());
        assert!(
            previews.join(&renamed.worktree.id).exists() && !previews.join(&worktree.id).exists()
        );
        assert_eq!(names(&manager.worktrees(&repo.id)), ["default", "better"]);

        // A failing archive script stops the archive.
        let keep = Path::new(&renamed.new_path).join("keep-me");
        std::fs::write(&keep, "").unwrap();
        let error = manager.archive_worktree(&renamed.worktree.id, false).unwrap_err();
        assert!(error.0.starts_with("Archive script failed (exit 1)"), "{error}");
        assert!(keep.exists());
        std::fs::remove_file(&keep).unwrap();
        let archived = manager.archive_worktree(&renamed.worktree.id, false).unwrap();
        assert!(archived.unlinked_at.is_some());
        assert!(archived.pr_checkout_unlinked_at.is_some());
        assert_eq!(
            archived,
            ArchivedWorktree {
                branch_delete_error: None,
                issue_link_error: None,
                removed_issue_link: None,
                unlinked_at: archived.unlinked_at,
                pr_checkout_unlinked_at: archived.pr_checkout_unlinked_at,
                leftover: None,
            }
        );
        assert!(!Path::new(&renamed.new_path).exists());
        assert!(!previews.join(&renamed.worktree.id).exists());
        assert!(worktree_titles::load(&fixture.paths).is_empty(), "and goes with it");
        assert_eq!(names(&manager.worktrees(&repo.id)), ["default"]);
    }

    /// A manager on a new repository whose archive script is `script`, and a
    /// worktree of it.
    fn to_archive(
        fixture: &Fixture,
        repo_path: &Path,
        script: &str,
    ) -> (WorktreeManager, Worktree) {
        let mut manager = fixture.manager();
        let repo_path = repo_path.to_str().unwrap();
        let repo = manager.add_repo(repo_path).unwrap();
        let settings = RepoSettings { archive_script: script.into(), ..Default::default() };
        manager.save_repo_settings(repo_path, &settings).unwrap();
        let worktree = manager.create_worktree(&repo.id, "done", None, false).unwrap().worktree;
        (manager, worktree)
    }

    #[test]
    fn what_turns_up_while_the_archive_script_runs_is_not_deleted_unasked() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, "echo hello > handoff.txt");
        let handoff = Path::new(&worktree.path).join("handoff.txt");
        let would_lose = |why, script_ran| Err(NotArchived::WouldLoseWork { why, script_ran });

        assert!(!manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());
        let done = manager.deletable_branch(&worktree.path).unwrap();
        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            Some(&done),
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        assert_eq!(kept, would_lose(UNCOMMITTED_CHANGES, true));
        assert_eq!(std::fs::read_to_string(&handoff).unwrap(), "hello\n");
        assert_eq!(names(&manager.worktrees(&stable_id(&worktree.repo_path))), ["default", "done"]);
        assert_eq!(deletable(&manager, &worktree).as_deref(), Some("done"));

        // What only the caller knows of stops it just as late.
        let written = handoff.clone();
        let ask = UnsavedWork::KeepIf(Box::new(move |_| written.exists().then_some("it is not")));
        std::fs::remove_file(&handoff).unwrap();
        let kept =
            manager.archive_worktree_deleting_branch(&worktree.id, None, &ask, ArchiveScript::Run);
        assert_eq!(kept, would_lose("it is not", true));
        let content = UnsavedWork::KeepIf(Box::new(|_| None));
        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &content,
            ArchiveScript::Run,
        );
        assert_eq!(kept, would_lose(UNCOMMITTED_CHANGES, true), "git's changes always count");

        // Going on after that, the script is not run again.
        std::fs::write(&handoff, "looked at\n").unwrap();
        let on = ArchiveScript::Skip;
        let kept =
            manager.archive_worktree_deleting_branch(&worktree.id, None, &UnsavedWork::Keep, on);
        assert_eq!(kept, would_lose(UNCOMMITTED_CHANGES, true));
        assert_eq!(std::fs::read_to_string(&handoff).unwrap(), "looked at\n");
        std::fs::remove_file(&handoff).unwrap();
        manager
            .archive_worktree_deleting_branch(&worktree.id, None, &UnsavedWork::Keep, on)
            .unwrap();
        assert!(!Path::new(&worktree.path).exists());
    }

    /// The branch that may be deleted with a worktree.
    fn deletable(manager: &WorktreeManager, worktree: &Worktree) -> Option<String> {
        manager.deletable_branch(&worktree.path).map(|branch| branch.name)
    }

    #[test]
    fn a_branch_with_a_commit_made_after_the_check_is_kept() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let commit = "git commit -q --allow-empty -m";
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, &format!("{commit} script"));
        let repo_id = stable_id(&worktree.repo_path);
        let last = |branch: &str| {
            let out = std::process::Command::new("git")
                .args(["log", "-1", "--format=%s", branch, "--"])
                .current_dir(&repo_path)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };

        // The check passes, and only then something else commits.
        let seen = manager.deletable_branch(&worktree.path).unwrap();
        let work = UnsavedWork::KeepIf(Box::new(move |path| {
            sh(path, &format!("{commit} late"));
            None
        }));
        let archived = manager
            .archive_worktree_deleting_branch(&worktree.id, Some(&seen), &work, ArchiveScript::Run)
            .unwrap();
        assert!(!Path::new(&worktree.path).exists());
        let notice = archived.branch_delete_error.expect("the user is told");
        assert!(notice.contains("“done”") && notice.contains("may have new commits"), "{notice}");
        assert_eq!(last("done"), "late");

        // What the check did see goes, also when the script made it.
        let checked = manager.create_worktree(&repo_id, "checked", None, false).unwrap().worktree;
        let seen = manager.deletable_branch(&checked.path).unwrap();
        let work = UnsavedWork::KeepIf(Box::new(|_| None));
        let archived = manager
            .archive_worktree_deleting_branch(&checked.id, Some(&seen), &work, ArchiveScript::Run)
            .unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!git_branch_exists(&repo_path, "checked"));

        // From a dialog, it is what the branch had when the dialog looked.
        let asked = manager.create_worktree(&repo_id, "asked", None, false).unwrap().worktree;
        let seen = manager.deletable_branch(&asked.path).unwrap();
        let archived = manager
            .archive_worktree_deleting_branch(
                &asked.id,
                Some(&seen),
                &UnsavedWork::Discard { changes: true, submodules: true },
                ArchiveScript::Run,
            )
            .unwrap();
        assert!(archived.branch_delete_error.is_some());
        assert_eq!(last("asked"), "script");
    }

    #[test]
    fn a_worktree_with_nothing_to_lose_is_archived_without_asking() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        // One that removes the directory itself leaves nothing to look at.
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, "rm -rf \"$PWD\"");
        manager
            .archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
            .unwrap();
        assert_eq!(names(&manager.worktrees(&stable_id(&worktree.repo_path))), ["default"]);

        // Without a script, what is found was there before.
        let settings = RepoSettings::default();
        manager.save_repo_settings(&worktree.repo_path, &settings).unwrap();
        let repo_id = stable_id(&worktree.repo_path);
        let mut make = |name: &str| manager.create_worktree(&repo_id, name, None, false).unwrap();
        let (clean, changed) = (make("clean").worktree, make("changed").worktree);
        std::fs::write(Path::new(&changed.path).join("new.txt"), "new").unwrap();
        let mut archive = |id: &str| {
            manager.archive_worktree_deleting_branch(
                id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
        };
        archive(&clean.id).unwrap();
        assert!(!Path::new(&clean.path).exists());
        let kept = NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: false };
        assert_eq!(archive(&changed.id), Err(kept));
        assert!(Path::new(&changed.path).join("new.txt").exists());
    }

    #[test]
    fn a_worktree_with_submodules_is_archived_unless_one_has_changes() {
        let fixture = Fixture::new();
        let library = git_repo(&fixture.root, "library");
        let repo_path = git_repo(&fixture.root, "app");
        let allow = "git -c protocol.file.allow=always submodule --quiet";
        sh(
            &repo_path,
            &format!(
                "{allow} add '{}' lib && git config -f .gitmodules submodule.lib.ignore all \
                 && git add .gitmodules && git commit -q -m lib",
                library.display()
            ),
        );
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, "");
        let path = Path::new(&worktree.path);
        sh(path, &format!("{allow} update --init"));

        // "Keep this one" says what is stashed in one, of which `git status` says
        // nothing. The rest it leaves to Git, which keeps one with submodules.
        sh(&path.join("lib"), "echo stashed > file.txt && git add . && git stash -q");
        let identity = crate::fan_out::WorktreeIdentity::capture(path).unwrap();
        assert!(!manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());
        let mut keep_this_one = || {
            let id = &worktree.id;
            manager.commit_archive_worktree_checked(id, None, false, false, &identity, false)
        };
        let kept = NotArchived::WouldLoseWork { why: SUBMODULE_COMMITS, script_ran: false };
        assert_eq!(keep_this_one(), Err(kept));
        sh(&path.join("lib"), "git stash drop -q");
        let refused = keep_this_one().map_err(VcsError::from).unwrap_err();
        assert!(refused.0.contains("submodules"), "{refused:?}");

        let mut archive = || {
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
        };

        // `git status` says nothing of it: the repository has it ignored.
        std::fs::write(path.join("lib/new.txt"), "new").unwrap();
        let kept = NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: false };
        assert_eq!(archive(), Err(kept));
        assert!(path.join("lib/new.txt").exists());

        // Nor of a commit on a branch of its own, or a stash.
        std::fs::remove_file(path.join("lib/new.txt")).unwrap();
        let kept = NotArchived::WouldLoseWork { why: SUBMODULE_COMMITS, script_ran: false };
        let lib = path.join("lib");
        for (make, drop) in [
            (
                "git checkout -q -b own && git commit -q --allow-empty -m own && git checkout -q -",
                "git branch -q -D own",
            ),
            ("echo more >> file.txt && git stash -q", "git stash drop -q"),
            // A tag of the user's own is no copy, nor is what was fetched from here.
            (
                "git checkout -q -b own && git commit -q --allow-empty -m own && git tag own \
                 && git checkout -q - && git branch -q -D own",
                "git tag -d own > /dev/null",
            ),
            (
                "git checkout -q -b own && git commit -q --allow-empty -m own \
                 && git fetch -q . own:other && git checkout -q -",
                "git branch -q -D own other",
            ),
        ] {
            sh(&lib, make);
            sh(path, "test -z \"$(git status --porcelain --ignore-submodules=none)\"");
            assert_eq!(archive(), Err(kept.clone()), "{make}");
            assert!(lib.join(".git").exists());
            sh(&lib, drop);
        }

        // Agreeing to lose uncommitted changes is not agreeing to lose commits.
        sh(&lib, "git checkout -q -b own && git commit -q --allow-empty -m own");
        std::fs::write(path.join("lib/new.txt"), "new").unwrap();
        let mut discard = |changes, submodules| {
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Discard { changes, submodules },
                ArchiveScript::Run,
            )
        };
        assert_eq!(discard(true, false), Err(kept.clone()));
        let changed = NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: false };
        assert_eq!(discard(false, true), Err(changed));
        std::fs::remove_file(path.join("lib/new.txt")).unwrap();
        sh(&lib, "git checkout -q - && git branch -q -D own");

        // A repository can be committed without `.gitmodules` listing it.
        sh(path, "git clone -q lib unlisted && git add unlisted 2> /dev/null");
        sh(path, "git commit -q -m unlisted");

        // It is still found when the submodule's directory is gone.
        sh(&lib, "git checkout -q -b own && git commit -q --allow-empty -m own");
        std::fs::rename(&lib, path.join("moved")).unwrap();
        let only_there = |provider: &dyn VcsProvider| provider.has_commits_only_in_submodules(path);
        let provider = manager.provider_for_worktree(&worktree.path).unwrap().1.provider.clone();
        assert_eq!(only_there(provider.as_ref()), Ok(true));
        std::fs::rename(path.join("moved"), &lib).unwrap();
        sh(&lib, "git checkout -q - && git branch -q -D own");
        std::fs::rename(&lib, path.join("moved")).unwrap();
        assert_eq!(only_there(provider.as_ref()), Ok(false));
        std::fs::rename(path.join("moved"), &lib).unwrap();

        // Git removes no worktree with a submodule in it unless forced.
        let mut archive = || {
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
        };
        archive().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_stash_in_a_repository_that_is_ignored_keeps_a_clean_worktree() {
        let fixture = Fixture::new();
        let library = git_repo(&fixture.root, "library");
        let repo_path = git_repo(&fixture.root, "app");
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, "");
        let path = Path::new(&worktree.path);
        // A submodule, until a commit took it out.
        let make = format!(
            "git clone -q '{}' vendor/own && git add vendor 2> /dev/null && git commit -q -m own \
             && git rm -q --cached vendor/own && echo vendor/ > .gitignore && git add .gitignore \
             && git commit -q -m out",
            library.display()
        );
        sh(path, &make);
        let own = path.join("vendor/own");
        sh(&own, "echo stashed > file.txt && git stash -q");

        // Git itself would delete it, and unforced: it is no submodule any more.
        assert!(!manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());
        let kept = NotArchived::WouldLoseWork { why: SUBMODULE_COMMITS, script_ran: false };
        for work in [
            UnsavedWork::Keep,
            UnsavedWork::KeepIf(Box::new(|_| None)),
            UnsavedWork::Discard { changes: false, submodules: false },
            UnsavedWork::Discard { changes: true, submodules: false },
        ] {
            let archived = manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &work,
                ArchiveScript::Run,
            );
            assert_eq!(archived, Err(kept.clone()));
        }
        let identity = crate::fan_out::WorktreeIdentity::capture(path).unwrap();
        let mut keep_this_one = |lose_commits| {
            let id = &worktree.id;
            manager.commit_archive_worktree_checked(id, None, false, lose_commits, &identity, false)
        };
        assert_eq!(keep_this_one(false), Err(kept));
        // Agreeing to lose it is not agreeing to lose changes, however late.
        let changed = NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: false };
        std::fs::write(path.join("draft.txt"), "draft").unwrap();
        assert_eq!(keep_this_one(true), Err(changed));
        let provider = manager.provider_for_worktree(&worktree.path).unwrap().1.provider.clone();
        let late = provider.archive_clean_worktree(&worktree.name, path, true).unwrap_err();
        assert_eq!(late.0, crate::vcs::DIRTY_WORKTREE_ERROR);
        std::fs::remove_file(path.join("draft.txt")).unwrap();
        assert!(own.join(".git").exists());

        let told = UnsavedWork::Discard { changes: false, submodules: true };
        manager
            .archive_worktree_deleting_branch(&worktree.id, None, &told, ArchiveScript::Run)
            .unwrap();
        assert!(!path.exists());

        // One with nothing of its own goes without a question.
        let repo_id = stable_id(&worktree.repo_path);
        let other = manager.create_worktree(&repo_id, "other", None, false).unwrap().worktree;
        sh(Path::new(&other.path), &make);
        let keep = UnsavedWork::Keep;
        manager
            .archive_worktree_deleting_branch(&other.id, None, &keep, ArchiveScript::Run)
            .unwrap();
        assert!(!Path::new(&other.path).exists());

        // An uncommitted edit in an ignored repository keeps the worktree even
        // during automatic archiving, and agreeing to lose only a stash does
        // not discard the edit.
        let edited = manager.create_worktree(&repo_id, "edited", None, false).unwrap().worktree;
        let edited_path = Path::new(&edited.path);
        sh(edited_path, &make);
        let edited_own = edited_path.join("vendor/own");
        sh(&edited_own, "echo stashed > file.txt && git stash -q");
        std::fs::write(edited_own.join("file.txt"), "edited\n").unwrap();
        assert!(!manager.worktree_has_uncommitted_changes(&edited.id).unwrap());

        for (work, expected) in [
            (UnsavedWork::Keep, UNCOMMITTED_CHANGES),
            (UnsavedWork::KeepIf(Box::new(|_| None)), UNCOMMITTED_CHANGES),
            (UnsavedWork::Discard { changes: false, submodules: true }, UNCOMMITTED_CHANGES),
            (UnsavedWork::Discard { changes: true, submodules: false }, SUBMODULE_COMMITS),
        ] {
            let archived = manager.archive_worktree_deleting_branch(
                &edited.id,
                None,
                &work,
                ArchiveScript::Run,
            );
            assert_eq!(
                archived,
                Err(NotArchived::WouldLoseWork { why: expected, script_ran: false })
            );
        }
        assert!(edited_own.join("file.txt").exists());
        manager
            .archive_worktree_deleting_branch(
                &edited.id,
                None,
                &UnsavedWork::Discard { changes: true, submodules: true },
                ArchiveScript::Run,
            )
            .unwrap();
        assert!(!edited_path.exists());
    }

    #[test]
    fn archiving_keeps_edits_to_assume_unchanged_and_skip_worktree_files() {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let fixture = Fixture::new();
            let repo_path = git_repo(&fixture.root, "app");
            sh(
                &repo_path,
                "printf 'orig\\n' > settings.ini && git add settings.ini && git commit -q -m ini",
            );
            // An archive script that edits a marked file stops removal after running.
            let (mut manager, worktree) =
                to_archive(&fixture, &repo_path, "printf 'written by script\\n' > settings.ini");
            let path = Path::new(&worktree.path);
            sh(path, &format!("git update-index {flag} settings.ini"));
            assert!(!manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());

            let kept = manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            );
            assert_eq!(
                kept,
                Err(NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: true }),
                "{flag}: edit made during archive script must keep worktree"
            );
            assert!(manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());
            assert_eq!(
                std::fs::read_to_string(path.join("settings.ini")).unwrap(),
                "written by script\n"
            );

            // Agreeing to discard changes deletes the worktree without re-running the script.
            manager
                .archive_worktree_deleting_branch(
                    &worktree.id,
                    None,
                    &UnsavedWork::Discard { changes: true, submodules: false },
                    ArchiveScript::Skip,
                )
                .unwrap();
            assert!(!path.exists());
        }
    }

    #[test]
    fn a_worktree_git_removes_only_in_part_is_archived() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, "");
        let path = Path::new(&worktree.path);
        // A file in a directory that may not be written to cannot be deleted.
        sh(path, "mkdir stuck && echo x > stuck/file && git add . && git commit -q -m stuck");
        sh(path, "chmod 555 stuck");
        let provider = manager.provider_for_worktree(&worktree.path).unwrap().1.provider.clone();
        let at = provider.branch_target("done").unwrap().unwrap();
        let archived = manager.archive_worktree_deleting_branch(
            &worktree.id,
            Some(&BranchAt { name: "done".to_owned(), at }),
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        sh(path, "chmod 755 stuck");
        let archived = archived.unwrap();
        let leftover = archived.leftover.expect("the user is told");
        assert!(leftover.contains(&worktree.path), "{leftover}");
        assert_eq!(archived.branch_delete_error, None);
        assert!(path.join("stuck/file").exists());
        let repo_id = stable_id(&worktree.repo_path);
        assert_eq!(names(&manager.worktrees(&repo_id)), ["default"]);
        assert_eq!(names(&manager.refresh_worktrees(&repo_id)), ["default"]);

        // One that could not be removed at all is still there, and kept.
        let locked = manager.create_worktree(&repo_id, "locked", None, false).unwrap().worktree;
        sh(Path::new(&locked.path), "git worktree lock .");
        let kept = manager.archive_worktree_deleting_branch(
            &locked.id,
            None,
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        assert!(matches!(kept, Err(NotArchived::Failed { script_ran: false, .. })), "{kept:?}");
        assert_eq!(names(&manager.worktrees(&repo_id)), ["default", "locked"]);
    }

    #[test]
    fn a_failed_archive_tells_whether_its_script_ran() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let runs = fixture.root.join("script-runs");
        let script = format!("echo ran >> '{}'", runs.display());
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, &script);
        let path = Path::new(&worktree.path);
        let count = || std::fs::read_to_string(&runs).unwrap_or_default().lines().count();

        // Script succeeds, then removal fails because the worktree is locked.
        sh(path, "git worktree lock .");
        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        assert!(matches!(kept, Err(NotArchived::Failed { script_ran: true, .. })), "{kept:?}");
        assert_eq!(count(), 1);
        assert!(path.exists());

        // Checked removal reports the same when the script ran in Phase 1.
        let identity = crate::fan_out::WorktreeIdentity::capture(path).unwrap();
        let kept = manager.commit_archive_worktree_checked(
            &worktree.id,
            None,
            false,
            false,
            &identity,
            true,
        );
        assert!(matches!(kept, Err(NotArchived::Failed { script_ran: true, .. })), "{kept:?}");

        // Unlocking and going on with `Skip` removes it without running the script again.
        sh(path, "git worktree unlock .");
        manager
            .archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Skip,
            )
            .unwrap();
        assert!(!path.exists());
        assert_eq!(count(), 1);

        // If the archive script itself fails, `script_ran` is false so retrying runs it again.
        let repo_id = stable_id(&worktree.repo_path);
        let failing = manager.create_worktree(&repo_id, "failing", None, false).unwrap().worktree;
        let bad = RepoSettings { archive_script: "exit 1".into(), ..Default::default() };
        manager.save_repo_settings(&failing.repo_path, &bad).unwrap();
        let kept = manager.archive_worktree_deleting_branch(
            &failing.id,
            None,
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        assert!(matches!(kept, Err(NotArchived::Failed { script_ran: false, .. })), "{kept:?}");
        let identity = crate::fan_out::WorktreeIdentity::capture(Path::new(&failing.path)).unwrap();
        let kept =
            manager.prepare_archive_worktree_checked(&failing.id, &identity, ArchiveScript::Run);
        assert!(matches!(kept, Err(NotArchived::Failed { script_ran: false, .. })), "{kept:?}");
    }

    #[test]
    fn a_jj_worktree_that_is_the_pull_request_is_archived_unless_more_turns_up() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init . && echo one > file.txt && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        // Larger than Jujutsu takes in by itself, so no commit has it.
        let script = "head -c 2000000 /dev/zero > large.bin";
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, script);
        let path = Path::new(&worktree.path);
        std::fs::write(path.join("work.txt"), "in the pull request\n").unwrap();
        assert!(manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());
        let in_the_pull_request = UnsavedWork::KeepIf(Box::new(|_| None));

        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &in_the_pull_request,
            ArchiveScript::Run,
        );
        let late = NotArchived::WouldLoseWork { why: UNCOMMITTED_CHANGES, script_ran: true };
        assert_eq!(kept, Err(late));
        assert!(path.join("large.bin").exists());
        // It is found before the next attempt as well.
        let would_lose = |manager: &WorktreeManager| {
            let target = manager.sidebar_target(&worktree.path).unwrap();
            target.work_to_lose(&(Box::new(|_: &Path| None) as WouldLose)).unwrap()
        };
        assert_eq!(would_lose(&manager), Some(UNCOMMITTED_CHANGES));

        manager.save_repo_settings(&worktree.repo_path, &RepoSettings::default()).unwrap();
        std::fs::remove_file(path.join("large.bin")).unwrap();
        assert_eq!(would_lose(&manager), None);
        sh(path, "jj --quiet bookmark create topic -r @");
        let topic = manager.deletable_branch(&worktree.path).unwrap();
        // An edit makes the bookmark's commit anew, but does not move it.
        std::fs::write(path.join("work.txt"), "edited\n").unwrap();
        let archived = manager
            .archive_worktree_deleting_branch(
                &worktree.id,
                Some(&topic),
                &in_the_pull_request,
                ArchiveScript::Run,
            )
            .unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!jj_local_bookmarks(&repo_path).contains(&"topic".to_owned()));
        assert!(!path.exists());
    }

    /// Why a worktree is kept that holds the one at `inner`.
    fn holds_another(worktree: &Worktree, inner: &str) -> NotArchived {
        NotArchived::HoldsOthers {
            why: format!("Kept {}: it holds other worktrees ({inner:?}).", worktree.name),
            script_ran: true,
        }
    }

    #[test]
    fn a_worktree_made_inside_while_the_archive_script_runs_is_not_deleted_with_it() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        std::fs::write(repo_path.join(".gitignore"), ".claude/\n").unwrap();
        sh(&repo_path, "git add .gitignore && git commit -q -m ignore");
        let script = "git worktree add -q .claude/worktrees/child \
                      && echo work > .claude/worktrees/child/work.txt";
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, script);
        let path = Path::new(&worktree.path);
        let work = path.join(".claude/worktrees/child/work.txt");
        let kept = holds_another(&worktree, ".claude/worktrees/child");
        let (run, skip) = (ArchiveScript::Run, ArchiveScript::Skip);
        let done = manager.deletable_branch(&worktree.path).unwrap();

        // Git says nothing of it: it is in a folder that is ignored.
        let mut archive = |work: &UnsavedWork, script| {
            manager.archive_worktree_deleting_branch(&worktree.id, Some(&done), work, script)
        };
        assert_eq!(archive(&UnsavedWork::Keep, run), Err(kept.clone()));
        assert!(!manager.worktree_has_uncommitted_changes(&worktree.id).unwrap());
        assert_eq!(std::fs::read_to_string(&work).unwrap(), "work\n");
        // Agreeing to lose changes is not agreeing to lose a worktree.
        let mut archive = |work: &UnsavedWork, script| {
            manager.archive_worktree_deleting_branch(&worktree.id, Some(&done), work, script)
        };
        assert_eq!(
            archive(&UnsavedWork::Discard { changes: true, submodules: true }, skip),
            Err(kept.clone())
        );
        let nothing_lost = UnsavedWork::KeepIf(Box::new(|_| None));
        assert_eq!(archive(&nothing_lost, skip), Err(kept.clone()));
        let identity = crate::fan_out::WorktreeIdentity::capture(path).unwrap();
        let checked = manager.prepare_archive_worktree_checked(&worktree.id, &identity, skip);
        assert_eq!(checked, Err(kept.clone()));
        let checked = manager.commit_archive_worktree_checked(
            &worktree.id,
            None,
            true,
            true,
            &identity,
            true,
        );
        assert_eq!(checked, Err(kept));
        assert!(work.exists());
        assert_eq!(manager.deletable_branch(&worktree.path), Some(done));

        // Git still lists one whose folder is gone. Nothing of it can be lost.
        std::fs::remove_dir_all(path.join(".claude/worktrees/child")).unwrap();
        manager
            .archive_worktree_deleting_branch(&worktree.id, None, &UnsavedWork::Keep, skip)
            .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_worktree_made_inside_is_named_and_not_taken_for_changes() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let library = git_repo(&fixture.root, "library");
        // Not ignored, so `git status` calls the folder it is in untracked. Its
        // name has a line break in it, which is not to be one in what is said.
        let script = format!(
            "git -C '{}' worktree add -q --detach \"$PWD/deps/library\n2\"",
            library.display()
        );
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, &script);
        manager.add_repo(library.to_str().unwrap()).unwrap();

        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        let NotArchived::HoldsOthers { why, script_ran: true } = kept.unwrap_err() else {
            panic!("it is not taken for changes");
        };
        assert_eq!(why, r#"Kept done: it holds other worktrees ("deps/library\n2")."#);
        assert!(Path::new(&worktree.path).join("deps/library\n2").exists());
        // One that fails, as this one does now that the folder is there, is not
        // taken for one that ran, whatever it says.
        let says = "echo Kept done: it holds other worktrees; exit 1";
        let settings = RepoSettings { archive_script: says.into(), ..Default::default() };
        manager.save_repo_settings(&worktree.repo_path, &settings).unwrap();
        let identity =
            crate::fan_out::WorktreeIdentity::capture(Path::new(&worktree.path)).unwrap();
        let failed =
            manager.prepare_archive_worktree_checked(&worktree.id, &identity, ArchiveScript::Run);
        assert!(matches!(failed, Err(NotArchived::Failed { script_ran: false, .. })), "{failed:?}");

        manager.save_repo_settings(&worktree.repo_path, &RepoSettings::default()).unwrap();
        let kept = manager.archive_worktree(&worktree.id, false).unwrap_err();
        assert_eq!(kept.0, why);
        assert!(Path::new(&worktree.path).join("deps/library\n2").exists());
        // Not told from one named "done" if it were shown as it is.
        let spaced = Worktree { name: "done ".into(), ..worktree };
        let Err(NotArchived::HoldsOthers { why, script_ran: false }) =
            manager.refuse_if_it_holds_others(&spaced, false)
        else {
            panic!("it is still there");
        };
        assert!(why.starts_with(r#"Kept "done ": it holds"#), "{why}");
        // A folder can be named like an address with a sign-in in it.
        let add = r"git worktree add -q --detach";
        let folder = r"https:\/\/user:example-password@host/child";
        sh(&library, &format!("{add} '{}/{folder}'", spaced.path));
        let Err(NotArchived::HoldsOthers { why, script_ran: false }) =
            manager.refuse_if_it_holds_others(&spaced, false)
        else {
            panic!("both are there");
        };
        assert!(why.contains("@host/child") && !why.contains("example-password"), "{why}");

        // The address scheme can start in the outer worktree's own path.
        let outer = fixture.root.join("https:/forge.test/project");
        sh(&repo_path, &format!("git worktree add -q --detach '{}'", outer.display()));
        let nested = outer.join("deps/library?token=demo");
        sh(&library, &format!("git worktree add -q --detach '{}'", nested.display()));
        let outer_wt = Worktree {
            path: outer.to_string_lossy().into_owned(),
            name: "project".into(),
            ..spaced
        };
        let Err(NotArchived::HoldsOthers { why, script_ran: false }) =
            manager.refuse_if_it_holds_others(&outer_wt, false)
        else {
            panic!("nested worktree under scheme-prefixed outer path is there");
        };
        assert!(why.contains("deps/library?…") && !why.contains("demo"), "{why}");
    }

    #[test]
    fn a_jj_workspace_made_inside_while_the_archive_script_runs_is_not_deleted_with_it() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init . && echo .claude/ > .gitignore && jj --quiet describe -m first && jj --quiet new",
        );
        if !jj_records_roots(&repo_path) {
            eprintln!("skipped: jj is too old to say where workspaces are");
            return;
        }
        let script = "mkdir -p .claude/worktrees \
                      && jj --quiet workspace add .claude/worktrees/child --name child \
                      && echo work > .claude/worktrees/child/work.txt";
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, script);
        let path = Path::new(&worktree.path);
        let mut archive = |script| {
            manager.archive_worktree_deleting_branch(&worktree.id, None, &UnsavedWork::Keep, script)
        };

        let kept = Err(holds_another(&worktree, ".claude/worktrees/child"));
        assert_eq!(archive(ArchiveScript::Run), kept);
        assert!(path.join(".claude/worktrees/child/work.txt").exists());

        // Jujutsu no longer knows of it, so it is a folder that is ignored.
        sh(&repo_path, "jj --quiet workspace forget child");
        archive(ArchiveScript::Skip).unwrap();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuse_if_it_holds_others_asks_own_repo_last() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let app = git_repo(&fixture.root, "app");
        std::fs::write(app.join(".gitignore"), ".claude/\n").unwrap();
        sh(&app, "git add .gitignore && git commit -q -m ignore");
        let other = git_repo(&fixture.root, "other");

        let shim = fixture.root.join("git-order-shim");
        let order_log = fixture.root.join("order.log");
        let log_enabled = fixture.root.join("log-enabled");
        let armed = fixture.root.join("armed");
        let worktree_file = fixture.root.join("target-wt");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$3 $4\" = 'worktree list' ] && [ -e '{log_enabled}' ]; then\n\
               printf '%s\\n' \"$PWD\" >> '{order_log}'\n\
               if [ \"$PWD\" = '{other}' ] && [ -e '{armed}' ]; then\n\
                 rm -f '{armed}'\n\
                 wt=$(cat '{worktree_file}')\n\
                 git -C '{app}' worktree add -q --detach \"$wt/.claude/worktrees/child\"\n\
                 echo work > \"$wt/.claude/worktrees/child/work.txt\"\n\
               fi\n\
             fi\n\
             exec git \"$@\"\n",
            log_enabled = log_enabled.display(),
            armed = armed.display(),
            order_log = order_log.display(),
            other = other.display(),
            worktree_file = worktree_file.display(),
            app = app.display(),
        );
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = json!({
            "worktreeRoot": fixture.root.join("worktrees"),
            "gitPath": shim.display().to_string(),
        });
        std::fs::write(fixture.paths.config_file(), config.to_string()).unwrap();

        let mut manager = fixture.manager();
        // Add `app` first so naive iteration order asks `app` before `other`.
        let app_repo = manager.add_repo(app.to_str().unwrap()).unwrap();
        manager.add_repo(other.to_str().unwrap()).unwrap();
        let worktree = manager.create_worktree(&app_repo.id, "done", None, false).unwrap().worktree;
        let wt_path = Path::new(&worktree.path);
        std::fs::write(&worktree_file, &worktree.path).unwrap();
        std::fs::write(&log_enabled, "").unwrap();
        std::fs::write(&armed, "").unwrap();

        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        assert_eq!(
            kept,
            Err(NotArchived::HoldsOthers {
                why: r#"Kept done: it holds other worktrees (".claude/worktrees/child")."#
                    .to_owned(),
                script_ran: false,
            })
        );
        assert_eq!(
            std::fs::read_to_string(wt_path.join(".claude/worktrees/child/work.txt")).unwrap(),
            "work\n"
        );
        let asked: Vec<String> =
            std::fs::read_to_string(&order_log).unwrap().lines().map(str::to_owned).collect();
        assert_eq!(asked, vec![other.display().to_string(), app.display().to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_worktree_made_inside_while_archiving_a_git_worktree_is_not_deleted() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        git_repo(&fixture.root, "library");
        let app = git_repo(&fixture.root, "app");
        std::fs::write(app.join(".gitignore"), ".claude/\n").unwrap();
        sh(&app, "git add .gitignore && git commit -q -m ignore");

        let shim = fixture.root.join("git-race-shim");
        let mode_file = fixture.root.join("mode");
        let seen_unforced = fixture.root.join("seen-unforced");
        let worktree_file = fixture.root.join("target-wt");
        let script = format!(
            "#!/bin/sh\n\
             mode=$(cat '{mode_file}' 2>/dev/null || true)\n\
             wt=$(cat '{worktree_file}' 2>/dev/null || true)\n\
             make_child() {{\n\
               git -C '{app}' worktree add -q --detach \"$wt/.claude/worktrees/child\"\n\
               if [ \"$1\" = dirty ]; then\n\
                 echo work > \"$wt/.claude/worktrees/child/work.txt\"\n\
               fi\n\
             }}\n\
             case \"$mode\" in\n\
               on_unforced_clean)\n\
                 if [ \"$3 $4 $5\" = 'worktree remove --' ]; then\n\
                   rm -f '{mode_file}'\n\
                   make_child clean\n\
                 fi\n\
                 ;;\n\
               on_unforced_dirty)\n\
                 if [ \"$3 $4 $5\" = 'worktree remove --' ]; then\n\
                   rm -f '{mode_file}'\n\
                   make_child dirty\n\
                 fi\n\
                 ;;\n\
               on_second_submodule_scan)\n\
                 if [ \"$3 $4 $5\" = 'worktree remove --' ]; then\n\
                   : > '{seen_unforced}'\n\
                 elif [ -e '{seen_unforced}' ] && [ \"$7 $8\" = 'ls-files --stage' ]; then\n\
                   rm -f '{seen_unforced}' '{mode_file}'\n\
                   make_child dirty\n\
                 fi\n\
                 ;;\n\
               on_pre_unforced_scan)\n\
                 if [ \"$7 $8\" = 'ls-files --others' ]; then\n\
                   rm -f '{mode_file}'\n\
                   make_child clean\n\
                 fi\n\
                 ;;\n\
             esac\n\
             exec git \"$@\"\n",
            mode_file = mode_file.display(),
            worktree_file = worktree_file.display(),
            app = app.display(),
            seen_unforced = seen_unforced.display(),
        );
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = json!({
            "worktreeRoot": fixture.root.join("worktrees"),
            "gitPath": shim.display().to_string(),
        });
        std::fs::write(fixture.paths.config_file(), config.to_string()).unwrap();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(app.to_str().unwrap()).unwrap();
        let worktree = manager.create_worktree(&repo.id, "done", None, false).unwrap().worktree;
        let wt_path = Path::new(&worktree.path);
        std::fs::write(&worktree_file, &worktree.path).unwrap();

        // 1. Plain worktree (no submodules): nested worktree created during
        // `refuse_if_it_would_lose` before `git worktree remove --`.
        let expected = Err(NotArchived::HoldsOthers {
            why: r#"Kept done: it holds other worktrees (".claude/worktrees/child")."#.to_owned(),
            script_ran: false,
        });
        std::fs::write(&mode_file, "on_pre_unforced_scan").unwrap();
        assert_eq!(
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            ),
            expected
        );
        assert!(wt_path.join(".claude/worktrees/child/.git").exists());
        sh(
            &app,
            &format!(
                "git worktree remove -f '{}'",
                wt_path.join(".claude/worktrees/child").display()
            ),
        );

        // Same gap on `commit_archive_worktree_checked` (`Removal::Unforced`).
        let identity = crate::fan_out::WorktreeIdentity::capture(wt_path).unwrap();
        std::fs::write(&mode_file, "on_pre_unforced_scan").unwrap();
        assert_eq!(
            manager.commit_archive_worktree_checked(
                &worktree.id,
                None,
                false,
                false,
                &identity,
                false,
            ),
            expected
        );
        assert!(wt_path.join(".claude/worktrees/child/.git").exists());
        sh(
            &app,
            &format!(
                "git worktree remove -f '{}'",
                wt_path.join(".claude/worktrees/child").display()
            ),
        );

        // 2. Worktree with a submodule: Git refuses unforced removal, so
        // `archive_clean_worktree` falls back to re-scanning and `--force`.
        sh(
            wt_path,
            &format!(
                "git clone -q '{}' lib && git add lib 2>/dev/null && git commit -q -m lib",
                fixture.root.join("library").display()
            ),
        );

        for mode in ["on_unforced_clean", "on_unforced_dirty", "on_second_submodule_scan"] {
            let _ = std::fs::remove_file(&seen_unforced);
            std::fs::write(&mode_file, mode).unwrap();
            let kept = manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            );
            assert_eq!(kept, expected, "mode {mode}");
            assert!(wt_path.join(".claude/worktrees/child/.git").exists(), "mode {mode}");
            if mode != "on_unforced_clean" {
                assert_eq!(
                    std::fs::read_to_string(wt_path.join(".claude/worktrees/child/work.txt"))
                        .unwrap(),
                    "work\n",
                    "mode {mode}"
                );
            }
            sh(
                &app,
                &format!(
                    "git worktree remove -f '{}'",
                    wt_path.join(".claude/worktrees/child").display()
                ),
            );
        }

        // With nothing nested, archiving still removes the worktree with its submodule.
        let _ = std::fs::remove_file(&mode_file);
        manager
            .archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
            .unwrap();
        assert!(!wt_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_jj_workspace_made_inside_just_before_removal_is_not_deleted() {
        use std::os::unix::fs::PermissionsExt;

        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init . && echo .claude/ > .gitignore && jj --quiet describe -m first && jj --quiet new",
        );
        if !jj_records_roots(&repo_path) {
            eprintln!("skipped: jj is too old to say where workspaces are");
            return;
        }

        let shim = fixture.root.join("jj-race-shim");
        let mode_file = fixture.root.join("mode");
        let seen_first_list = fixture.root.join("seen-first-list");
        let worktree_file = fixture.root.join("target-wt");
        let script = format!(
            "#!/bin/sh\n\
             mode=$(cat '{mode_file}' 2>/dev/null || true)\n\
             wt=$(cat '{worktree_file}' 2>/dev/null || true)\n\
             make_child() {{\n\
               mkdir -p \"$wt/.claude/worktrees\"\n\
               jj --quiet -R '{repo}' workspace add \"$wt/.claude/worktrees/child\" --name child\n\
               echo work > \"$wt/.claude/worktrees/child/work.txt\"\n\
             }}\n\
             if [ \"$mode\" = on_dirty_check ] && [ \"$1 $2\" = 'file list' ]; then\n\
               if [ -e '{seen_first_list}' ]; then\n\
                 rm -f '{seen_first_list}' '{mode_file}'\n\
                 make_child\n\
               else\n\
                 : > '{seen_first_list}'\n\
               fi\n\
             fi\n\
             if [ \"$mode\" = on_forget ] && [ \"$1 $2\" = 'workspace forget' ]; then\n\
               rm -f '{mode_file}'\n\
               jj \"$@\" || exit $?\n\
               make_child\n\
               exit 0\n\
             fi\n\
             exec jj \"$@\"\n",
            mode_file = mode_file.display(),
            worktree_file = worktree_file.display(),
            repo = repo_path.display(),
            seen_first_list = seen_first_list.display(),
        );
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = json!({
            "worktreeRoot": fixture.root.join("worktrees"),
            "jjPath": shim.display().to_string(),
        });
        std::fs::write(fixture.paths.config_file(), config.to_string()).unwrap();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let worktree = manager.create_worktree(&repo.id, "done", None, false).unwrap().worktree;
        let wt_path = Path::new(&worktree.path);
        std::fs::write(&worktree_file, &worktree.path).unwrap();

        // 1. Nested workspace created during `has_uncommitted_changes` before
        // `jj workspace forget`: outer workspace is kept and still registered.
        std::fs::write(&mode_file, "on_dirty_check").unwrap();
        let kept = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &UnsavedWork::Keep,
            ArchiveScript::Run,
        );
        assert_eq!(
            kept,
            Err(NotArchived::HoldsOthers {
                why: r#"Kept done: it holds other worktrees (".claude/worktrees/child")."#
                    .to_owned(),
                script_ran: false,
            })
        );
        assert_eq!(
            std::fs::read_to_string(wt_path.join(".claude/worktrees/child/work.txt")).unwrap(),
            "work\n"
        );
        assert!(manager.current_worktrees(&repo.id).iter().any(|it| it.name == "done"));

        // Clean up the child before testing the post-forget window.
        sh(&repo_path, "jj --quiet workspace forget child");
        std::fs::remove_dir_all(wt_path.join(".claude")).unwrap();

        // 2. Nested workspace created during `jj workspace forget`, right
        // before `remove_dir_all`: the outer workspace is forgotten, but its
        // folder is NOT deleted and `leftover` explains why.
        std::fs::write(&mode_file, "on_forget").unwrap();
        let archived = manager
            .archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(wt_path.join(".claude/worktrees/child/work.txt")).unwrap(),
            "work\n"
        );
        let leftover = archived.leftover.expect("the user is told the folder was kept");
        assert!(leftover.contains(&worktree.path), "{leftover}");
        assert!(
            leftover.contains(r#"it holds other worktrees (".claude/worktrees/child")"#),
            "{leftover}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn leftover_notice_redacts_outer_name_and_path_and_stays_one_line() {
        use std::os::unix::fs::PermissionsExt;

        // Scheme in the parent directory hides credentials in both name and path.
        let cred_wt = Worktree {
            id: "id".into(),
            name: "build:demo-pass@forge.test".into(),
            path: "/tmp/https:/build:demo-pass@forge.test".into(),
            repo_path: "/tmp/repo".into(),
            title: None,
        };
        let shown_name = display_worktree_name(&cred_wt);
        let shown_path = display_worktree_path(&cred_wt.path);
        assert!(!shown_name.contains("demo-pass"), "{shown_name}");
        assert!(!shown_path.contains("demo-pass"), "{shown_path}");
        let msg = holds_others_message(&cred_wt, &[r#""child""#.to_owned()]);
        assert!(!msg.contains("demo-pass"), "{msg}");

        // Redacting a query string in a parent directory must not substitute
        // the parent directory's name for the worktree's own name.
        let query_parent_wt = Worktree {
            id: "id2".into(),
            name: "feature".into(),
            path: "/tmp/https:/forge.test/repo?token=x/feature".into(),
            repo_path: "/tmp/repo".into(),
            title: None,
        };
        assert_eq!(display_worktree_name(&query_parent_wt), "…");

        // Redacting credentials in an earlier parent component keeps the leaf name.
        let cred_parent_wt = Worktree {
            id: "id3".into(),
            name: "feature".into(),
            path: "/tmp/https:/build:demo-pass@forge.test/feature".into(),
            repo_path: "/tmp/repo".into(),
            title: None,
        };
        assert_eq!(display_worktree_name(&cred_parent_wt), "feature");

        // A newline in the outer path is quoted and escaped so it cannot split UI warnings.
        let nl_path = display_worktree_path("/tmp/review\ncopies/done");
        assert!(!nl_path.contains('\n'), "{nl_path}");
        assert_eq!(nl_path, r#""/tmp/review\ncopies/done""#);

        // Standalone tokens and scheme-less sign-ins in worktree names and paths
        // are hidden by `display_worktree_name` and `display_worktree_path`.
        let token = "ghp_0123456789abcdef0123456789abcdef0123";
        let token_wt = Worktree {
            id: "id4".into(),
            name: token.into(),
            path: format!("/tmp/worktrees/{token}"),
            repo_path: "/tmp/repo".into(),
            title: None,
        };
        assert_eq!(display_worktree_name(&token_wt), "…");
        assert_eq!(display_worktree_path(&token_wt.path), "/tmp/worktrees/…");
        assert_eq!(
            display_worktree_path(&format!("/srv/worktrees/{token}/topic")),
            "/srv/worktrees/…/topic"
        );
        let signed_wt = Worktree {
            id: "id5".into(),
            name: "alice:orchid-7429@forge.test".into(),
            path: "/tmp/worktrees/alice:orchid-7429@forge.test".into(),
            repo_path: "/tmp/repo".into(),
            title: None,
        };
        let shown_signed_name = display_worktree_name(&signed_wt);
        assert!(
            !shown_signed_name.contains("alice") && !shown_signed_name.contains("orchid-7429"),
            "{shown_signed_name}"
        );

        // End-to-end Jujutsu post-forget leftover notices (both `Some(inside)` and
        // `None` on a transient listing error) keep credentials hidden and stay on one line.
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init . && echo .claude/ > .gitignore && jj --quiet describe -m first && jj --quiet new",
        );
        if !jj_records_roots(&repo_path) {
            eprintln!("skipped: jj is too old to say where workspaces are");
            return;
        }

        let shim = fixture.root.join("jj-leftover-shim");
        let mode_file = fixture.root.join("mode");
        let fail_next_list = fixture.root.join("fail-next-list");
        let worktree_file = fixture.root.join("target-wt");
        let script = format!(
            "#!/bin/sh\n\
             mode=$(cat '{mode_file}' 2>/dev/null || true)\n\
             wt=$(cat '{worktree_file}' 2>/dev/null || true)\n\
             if [ \"$mode\" = fail_after_forget ]; then\n\
               if [ \"$1 $2\" = 'workspace forget' ]; then\n\
                 : > '{fail_next_list}'\n\
               elif [ -e '{fail_next_list}' ] && [ \"$3 $4\" = 'workspace list' ]; then\n\
                 rm -f '{fail_next_list}' '{mode_file}'\n\
                 echo 'transient listing error' >&2\n\
                 exit 1\n\
               fi\n\
             elif [ \"$mode\" = child_after_forget ] && [ \"$1 $2\" = 'workspace forget' ]; then\n\
               rm -f '{mode_file}'\n\
               jj \"$@\" || exit $?\n\
               mkdir -p \"$wt/.claude/worktrees\"\n\
               jj --quiet -R '{repo}' workspace add \"$wt/.claude/worktrees/child\" --name child\n\
               exit 0\n\
             fi\n\
             exec jj \"$@\"\n",
            mode_file = mode_file.display(),
            fail_next_list = fail_next_list.display(),
            worktree_file = worktree_file.display(),
            repo = repo_path.display(),
        );
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Worktree root with both a credential-bearing URL prefix and a newline.
        let wt_root =
            fixture.root.join("https:").join("build:demo-pass@forge.test").join("review\ncopies");
        let config = json!({
            "worktreeRoot": wt_root,
            "jjPath": shim.display().to_string(),
        });
        std::fs::write(fixture.paths.config_file(), config.to_string()).unwrap();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();

        // Case 1: nested workspace appears during `jj workspace forget` on a
        // workspace whose name carries credentials (created outside Tempest)
        // under a root with a credential-bearing URL prefix and a newline.
        let wt1_name = "user:secret-pass@forge.test";
        let wt1_path = manager.planned_worktree_path(&repo.id, wt1_name).unwrap();
        std::fs::create_dir_all(Path::new(&wt1_path).parent().unwrap()).unwrap();
        sh(&repo_path, &format!("jj --quiet workspace add '{wt1_path}' --name '{wt1_name}'"));
        let wt1 =
            manager.refresh_worktrees(&repo.id).into_iter().find(|wt| wt.name == wt1_name).unwrap();
        std::fs::write(&worktree_file, &wt1.path).unwrap();
        std::fs::write(&mode_file, "child_after_forget").unwrap();
        let archived1 = manager
            .archive_worktree_deleting_branch(&wt1.id, None, &UnsavedWork::Keep, ArchiveScript::Run)
            .unwrap();
        let leftover1 = archived1.leftover.expect("leftover notice for kept folder");
        assert!(!leftover1.contains("demo-pass"), "{leftover1}");
        assert!(!leftover1.contains("secret-pass"), "{leftover1}");
        assert!(!leftover1.contains('\n'), "{leftover1}");
        assert!(
            leftover1.contains(r#"it holds other worktrees (".claude/worktrees/child")"#),
            "{leftover1}"
        );
        sh(&repo_path, "jj --quiet workspace forget child");

        // Case 2: transient listing error after `jj workspace forget`.
        let wt2 = manager.create_worktree(&repo.id, "done2", None, false).unwrap().worktree;
        std::fs::write(&worktree_file, &wt2.path).unwrap();
        std::fs::write(&mode_file, "fail_after_forget").unwrap();
        let archived2 = manager
            .archive_worktree_deleting_branch(&wt2.id, None, &UnsavedWork::Keep, ArchiveScript::Run)
            .unwrap();
        let leftover2 = archived2.leftover.expect("leftover notice on listing failure");
        assert!(!leftover2.contains("demo-pass"), "{leftover2}");
        assert!(!leftover2.contains('\n'), "{leftover2}");
        assert!(Path::new(&wt2.path).exists());
    }

    #[test]
    fn a_git_worktree_inside_a_colocated_jj_workspace_is_not_deleted_with_it() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let make_colocated = |name: &str| {
            let repo = git_repo(&fixture.root, name);
            std::fs::write(repo.join(".gitignore"), ".claude/\n").unwrap();
            sh(&repo, "git add .gitignore && git commit -q -m ignore");
            std::fs::create_dir_all(repo.join(".jj/repo")).unwrap();
            repo
        };

        // Minimal `jj` stand-in backed by a per-repo workspace list file so
        // this test runs even on machines without `jj` installed.
        let jj_shim = fixture.root.join("fake-jj.sh");
        std::fs::write(
            &jj_shim,
            r#"#!/bin/sh
set -e
repo_root="$PWD"
while [ "$repo_root" != "/" ] && [ ! -e "$repo_root/.jj" ]; do
    repo_root=$(dirname "$repo_root")
done
if [ -f "$repo_root/.jj/repo" ]; then
    store=$(cat "$repo_root/.jj/repo")
    case "$store" in
        /*) repo_store="$store" ;;
        *) repo_store="$repo_root/.jj/$store" ;;
    esac
    main_root=$(dirname "$(dirname "$repo_store")")
else
    main_root="$repo_root"
fi
ws_file="$main_root/.jj/workspaces"
case " $* " in
    *" workspace list "*)
        case " $* " in
            *"root"*)
                exit 0
                ;;
            *)
                cat "$ws_file"
                exit 0
                ;;
        esac
        ;;
    *" workspace add "*)
        while [ $# -gt 0 ]; do
            case "$1" in
                add) shift; target="$1"; shift ;;
                --name) shift; name="$1"; shift ;;
                *) shift ;;
            esac
        done
        mkdir -p "$target/.jj"
        printf '%s\n' "$main_root/.jj/repo" > "$target/.jj/repo"
        if [ -f "$main_root/.gitignore" ]; then
            cp "$main_root/.gitignore" "$target/.gitignore"
        fi
        printf '%s\n' "$name" >> "$ws_file"
        exit 0
        ;;
    *" workspace forget "*)
        while [ $# -gt 0 ]; do
            case "$1" in
                forget) shift; name="$1"; shift ;;
                *) shift ;;
            esac
        done
        grep -Fvx -- "$name" "$ws_file" > "$ws_file.tmp" || true
        mv "$ws_file.tmp" "$ws_file"
        exit 0
        ;;
    *" diff "*)
        exit 0
        ;;
    *" file list "*)
        printf '.gitignore\n'
        exit 0
        ;;
    *" log "*)
        exit 0
        ;;
esac
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&jj_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let write_config = |git_path: Option<&Path>| {
            let mut cfg = json!({
                "worktreeRoot": fixture.root.join("worktrees"),
                "jjPath": jj_shim,
            });
            if let Some(git) = git_path {
                cfg["gitPath"] = json!(git);
            }
            std::fs::write(fixture.paths.config_file(), cfg.to_string()).unwrap();
        };
        write_config(None);

        let repo_path = make_colocated("jj-app");
        std::fs::write(repo_path.join(".jj/workspaces"), "default\n").unwrap();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        assert_eq!(repo.vcs_type, VcsType::Jj);
        assert!(repo.is_colocated);

        let worktree = manager.create_worktree(&repo.id, "done", None, false).unwrap().worktree;
        let ws_path = PathBuf::from(&worktree.path);
        let child = ws_path.join(".claude/worktrees/child");
        let work = child.join("work.txt");

        // 1. A Git worktree already inside the Jujutsu workspace before
        // archiving begins keeps the workspace across every archive path.
        sh(
            &repo_path,
            &format!(
                "git worktree add -q --detach '{}' && echo work > '{}'",
                child.display(),
                work.display()
            ),
        );
        let kept_no_script = NotArchived::HoldsOthers {
            why: "Kept done: it holds other worktrees (\".claude/worktrees/child\").".into(),
            script_ran: false,
        };
        assert_eq!(
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            ),
            Err(kept_no_script.clone())
        );
        assert_eq!(
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Discard { changes: true, submodules: true },
                ArchiveScript::Run,
            ),
            Err(kept_no_script.clone())
        );
        let nothing_lost = UnsavedWork::KeepIf(Box::new(|_| None));
        assert_eq!(
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &nothing_lost,
                ArchiveScript::Run,
            ),
            Err(kept_no_script.clone())
        );
        let identity = crate::fan_out::WorktreeIdentity::capture(&ws_path).unwrap();
        assert_eq!(
            manager.prepare_archive_worktree_checked(&worktree.id, &identity, ArchiveScript::Run),
            Err(kept_no_script.clone())
        );
        assert_eq!(
            manager.commit_archive_worktree_checked(
                &worktree.id,
                None,
                true,
                true,
                &identity,
                false
            ),
            Err(kept_no_script.clone())
        );
        assert_eq!(
            manager.archive_worktree(&worktree.id, false).unwrap_err().0,
            "Kept done: it holds other worktrees (\".claude/worktrees/child\")."
        );
        assert_eq!(std::fs::read_to_string(&work).unwrap(), "work\n");

        // `all_repo_worktree_paths` (used when removing a repository from
        // Tempest) keeps returning only Jujutsu's workspace paths, not Git
        // worktrees that may be opened separately.
        let repo_paths = manager.all_repo_worktree_paths(&repo.id);
        assert!(repo_paths.contains(&worktree.path));
        assert!(!repo_paths.iter().any(|p| p == &child.to_string_lossy()));

        // 2. A Git worktree created while the archive script runs is kept too.
        sh(&repo_path, &format!("git worktree remove --force '{}'", child.display()));
        let script = format!(
            "git -C '{}' worktree add -q --detach \"$PWD/.claude/worktrees/child\" \
             && echo script-work > .claude/worktrees/child/work.txt",
            repo_path.display()
        );
        manager
            .save_repo_settings(
                &worktree.repo_path,
                &RepoSettings { archive_script: script, ..Default::default() },
            )
            .unwrap();
        assert_eq!(
            manager.archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            ),
            Err(holds_another(&worktree, ".claude/worktrees/child"))
        );
        assert_eq!(std::fs::read_to_string(&work).unwrap(), "script-work\n");

        // 3. When Git fails on the target colocated repository, archiving fails
        // closed rather than deleting the workspace with the Git worktree inside.
        let failing_git = fixture.root.join("failing-git.sh");
        std::fs::write(
            &failing_git,
            "#!/bin/sh\necho 'fatal: simulated git failure' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&failing_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = manager.config().clone();
        cfg.git_path = Some(failing_git.to_string_lossy().into_owned());
        manager.save_config(cfg).unwrap();
        let failed = manager.archive_worktree_deleting_branch(
            &worktree.id,
            None,
            &UnsavedWork::Discard { changes: true, submodules: true },
            ArchiveScript::Skip,
        );
        assert!(
            matches!(failed, Err(NotArchived::Failed { script_ran: true, .. })),
            "expected fail-closed error when git fails on target colocated repo, got: {failed:?}"
        );
        assert!(work.exists());

        // Restore working git, remove the nested Git worktree, and verify the
        // workspace now archives cleanly.
        let mut cfg = manager.config().clone();
        cfg.git_path = None;
        manager.save_config(cfg).unwrap();
        sh(&repo_path, &format!("git worktree remove --force '{}'", child.display()));
        manager
            .archive_worktree_deleting_branch(
                &worktree.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Skip,
            )
            .unwrap();
        assert!(!ws_path.exists());

        // 4. Another open colocated Jujutsu repository holding a Git worktree
        // inside a different repo's workspace also prevents archiving it.
        let other_repo_path = git_repo(&fixture.root, "plain-app");
        std::fs::write(other_repo_path.join(".gitignore"), ".claude/\n").unwrap();
        sh(&other_repo_path, "git add .gitignore && git commit -q -m ignore");
        let other_repo = manager.add_repo(other_repo_path.to_str().unwrap()).unwrap();
        let other_wt =
            manager.create_worktree(&other_repo.id, "outer", None, false).unwrap().worktree;
        let foreign_child = Path::new(&other_wt.path).join(".claude/worktrees/from-jj");
        sh(&repo_path, &format!("git worktree add -q --detach '{}'", foreign_child.display()));
        assert_eq!(
            manager.archive_worktree_deleting_branch(
                &other_wt.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            ),
            Err(NotArchived::HoldsOthers {
                why: "Kept outer: it holds other worktrees (\".claude/worktrees/from-jj\").".into(),
                script_ran: false,
            })
        );
        assert!(foreign_child.exists());
        sh(&repo_path, &format!("git worktree remove --force '{}'", foreign_child.display()));

        // 5. A failing Git check on an unrelated open colocated Jujutsu
        // repository does not block archiving another repository's clean
        // workspace, and a non-colocated Jujutsu repository never invokes Git.
        let selective_git = fixture.root.join("selective-git.sh");
        let real_git = resolver().resolve("git", None).unwrap();
        std::fs::write(
            &selective_git,
            format!(
                "#!/bin/sh\nif [ \"$PWD\" = '{}' ]; then\n  echo 'fatal: broken other repo' >&2\n  exit 1\nfi\nexec '{}' \"$@\"\n",
                repo_path.display(),
                real_git.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&selective_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = manager.config().clone();
        cfg.git_path = Some(selective_git.to_string_lossy().into_owned());
        manager.save_config(cfg).unwrap();
        manager
            .archive_worktree_deleting_branch(
                &other_wt.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
            .unwrap();
        assert!(!Path::new(&other_wt.path).exists());

        // Non-colocated Jujutsu repo (no `.git`) archives even with failing git.
        let non_coloc = fixture.root.join("jj-only");
        std::fs::create_dir_all(non_coloc.join(".jj/repo")).unwrap();
        std::fs::write(non_coloc.join(".gitignore"), ".claude/\n").unwrap();
        std::fs::write(non_coloc.join(".jj/workspaces"), "default\n").unwrap();
        let mut cfg = manager.config().clone();
        cfg.git_path = Some(failing_git.to_string_lossy().into_owned());
        manager.save_config(cfg).unwrap();
        let non_coloc_repo = manager.add_repo(non_coloc.to_str().unwrap()).unwrap();
        assert!(!non_coloc_repo.is_colocated);
        let non_coloc_wt =
            manager.create_worktree(&non_coloc_repo.id, "solo", None, false).unwrap().worktree;
        manager
            .archive_worktree_deleting_branch(
                &non_coloc_wt.id,
                None,
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
            .unwrap();
        assert!(!Path::new(&non_coloc_wt.path).exists());
    }

    #[test]
    fn a_git_worktree_made_inside_a_real_jj_workspace_is_not_deleted_with_it() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-coloc");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init --colocate . && echo .claude/ > .gitignore && jj --quiet describe -m first && jj --quiet new",
        );
        let script = format!(
            "git -C '{}' worktree add -q --detach \"$PWD/.claude/worktrees/child\" \
             && echo work > .claude/worktrees/child/work.txt",
            repo_path.display()
        );
        let (mut manager, worktree) = to_archive(&fixture, &repo_path, &script);
        let path = Path::new(&worktree.path);
        let child = path.join(".claude/worktrees/child");
        let work = child.join("work.txt");
        let mut archive = |script| {
            manager.archive_worktree_deleting_branch(&worktree.id, None, &UnsavedWork::Keep, script)
        };

        let kept = Err(holds_another(&worktree, ".claude/worktrees/child"));
        assert_eq!(archive(ArchiveScript::Run), kept);
        assert_eq!(std::fs::read_to_string(&work).unwrap(), "work\n");

        // Once the Git worktree is gone, archiving succeeds.
        sh(&repo_path, &format!("git worktree remove --force '{}'", child.display()));
        archive(ArchiveScript::Skip).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_failing_prepare_script_still_leaves_the_worktree() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_path = repo_path.to_str().unwrap();
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path).unwrap();
        let script = "echo broken: https://build:s3cret@forge.test/app.git >&2; exit 7";
        let settings = RepoSettings { prepare_script: script.into(), ..Default::default() };
        manager.save_repo_settings(repo_path, &settings).unwrap();

        let created = manager.create_worktree(&repo.id, "w", None, false).unwrap();
        // Agents are told too, so not of a sign-in it named.
        assert_eq!(
            created.prepare_error.as_deref(),
            Some("Prepare script failed (exit 7):\nbroken: https://…@forge.test/app.git")
        );
        assert!(Path::new(&created.worktree.path).exists());

        // One it wrote partly to stderr and partly to stdout, or as JSON has it.
        let script = r#"printf 'no https://build:' >&2; echo s3cret@forge.test/app.git
            printf '%s\n' '{"a\/b":1}' '{"url":"https:\/\/build:s3cret@forge.test\/app.git"}' >&2
            exit 7"#;
        let failed = script_failure("Archive", &run_script(script, &fixture.root));
        assert_eq!(
            failed,
            "Archive script failed (exit 7):\nno https://…@forge.test/app.git\n\
             {\"a\\/b\":1}\n{\"url\":\"https://…@forge.test/app.git\"}"
        );
        // What is not an address stays as it is, and so does one with nothing to hide.
        for (said, shown) in [
            (r"'s/a\/b/c/' for https:\/\/me:x@a.test\/b", r"'s/a\/b/c/' for https://…@a.test/b"),
            (r"'s/a\/b/c/' for https:\/\/a.test\/b", r"'s/a\/b/c/' for https:\/\/a.test\/b"),
            (r"https:\\/\\/me:x@a.test", "https://…@a.test"),
            // As on a host, nor is its query shown, or what looks like a token in it.
            ("no https://a.test/b?access_token=s3cret", "no https://a.test/b?…"),
            (r"no https:\/\/a.test\/b?access_token=s3cret", "no https://a.test/b?…"),
            ("no https://a.test/a1b2c3d4e5f6a7b8c9d0/b", "no https://a.test/…/b"),
        ] {
            assert_eq!(without_secrets_in_output(said), shown);
        }

        // Non-address secrets printed by prepare or archive scripts (verbose
        // HTTP headers, `set -x` / `env` assignments, provider tokens) are
        // hidden too, while the failure reason stays visible.
        let script = r#"
            echo "> Authorization: Bearer demo-token-12345" >&2
            echo "+ export NPM_TOKEN=demo-token-12345" >&2
            echo "error: 403 Forbidden from https://registry.example/pkg (ghp_0123456789abcdef0123456789abcdef0123)" >&2
            exit 7
        "#;
        let failed = script_failure("Prepare", &run_script(script, &fixture.root));
        assert_eq!(
            failed,
            "Prepare script failed (exit 7):\n\
             > Authorization: Bearer …\n\
             + export NPM_TOKEN=…\n\
             error: 403 Forbidden from https://registry.example/pkg (…)"
        );
        let archive_failed = script_failure("Archive", &run_script(script, &fixture.root));
        assert_eq!(
            archive_failed,
            "Archive script failed (exit 7):\n\
             > Authorization: Bearer …\n\
             + export NPM_TOKEN=…\n\
             error: 403 Forbidden from https://registry.example/pkg (…)"
        );

        // Internal browser capability tokens are removed from the script's environment.
        let cmd = script_command("env", &fixture.root);
        let removed: Vec<&OsStr> =
            cmd.get_envs().filter_map(|(k, v)| v.is_none().then_some(k)).collect();
        assert!(removed.contains(&OsStr::new("TEMPEST_BROWSER_TOKEN")));
        assert!(removed.contains(&OsStr::new("TEMPEST_BROWSER_CLI_TOKEN")));
    }

    #[test]
    fn worktrees_made_outside_tempest_are_noticed() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        assert!(manager.check_for_worktree_changes().is_empty());

        let outside = fixture.root.join("elsewhere");
        sh(&repo_path, &format!("git worktree add -q {} -b outside", outside.display()));
        let changes = manager.check_for_worktree_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, repo.id);
        assert_eq!(names(&changes[0].1), ["default", "elsewhere"]);
        assert!(manager.check_for_worktree_changes().is_empty());
    }

    #[test]
    fn what_was_put_in_a_worktrees_place_is_not_taken_for_it() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let add = |name: &str| {
            let path = fixture.root.join(name);
            sh(&repo_path, &format!("git worktree add -q -b {name} '{}'", path.display()));
            path
        };
        let (path, sibling) = (add("one"), add("two"));
        let is_there = || manager.is_worktree_at(&repo.id, path.to_str().unwrap());
        assert!(is_there());

        std::fs::rename(&path, fixture.root.join("moved")).unwrap();
        assert!(!is_there(), "nothing is there");
        std::os::unix::fs::symlink(&sibling, &path).unwrap();
        assert!(!is_there(), "a link to another worktree");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(!is_there(), "a plain folder");
        std::fs::remove_dir(&path).unwrap();
        let another = git_repo(&fixture.root, "another");
        std::fs::rename(another, &path).unwrap();
        assert!(!is_there(), "another repository");
    }

    #[test]
    fn a_new_worktree_does_not_take_the_title_of_one_removed_outside_tempest() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let created = manager.create_worktree(&repo.id, "review", None, false).unwrap().worktree;
        manager.set_worktree_title(&created.id, Some("Old review"), TitleSource::User).unwrap();
        sh(&repo_path, &format!("git worktree remove {}", created.path));
        sh(&repo_path, "git branch -D review");
        manager.check_for_worktree_changes();

        let again = manager.create_worktree(&repo.id, "review", None, false).unwrap().worktree;
        assert_eq!(again.path, created.path);
        assert_eq!(again.title, None);
        assert!(worktree_titles::load(&fixture.paths).is_empty());
    }

    #[test]
    fn github_links() {
        let fixture = Fixture::new();
        git_repo(&fixture.root, "upstream");
        let target = fixture.root.join("app");
        sh(&fixture.root, "git clone -q upstream app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(target.to_str().unwrap()).unwrap();

        sh(&target, "git remote set-url origin git@github.com:Owner/App.git");
        assert_eq!(manager.remote_repos(&repo.path), ["Owner/App"]);
        // main exists on the remote-tracking side from the clone.
        assert_eq!(
            manager.repo_github_url(&repo.path).unwrap(),
            "https://github.com/Owner/App/tree/main"
        );
        let created = manager.create_worktree(&repo.id, "topic-one", None, false).unwrap();
        // A name is one plain directory name, whoever asks.
        for bad in ["topic/one", "../escape", "/abs", "-flag", "a b", "", "."] {
            let refused = manager.create_worktree(&repo.id, bad, None, false).unwrap_err();
            assert_eq!(refused.0, "Name contains invalid characters", "{bad:?}");
        }
        let refused =
            manager.create_worktree(&repo.id, "fine", Some("--detach"), true).unwrap_err();
        assert_eq!(refused.0, "That is not a branch's name");
        assert_eq!(
            manager.repo_github_url(&created.worktree.path).unwrap(),
            "https://github.com/Owner/App",
            "an unpushed branch links to the repository"
        );
        assert_eq!(manager.repo_github_url("/nowhere").unwrap_err().0, "Worktree not found.");
    }

    fn git_branch_exists(repo: &Path, branch: &str) -> bool {
        Command::new("git")
            .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
            .current_dir(repo)
            .status()
            .unwrap()
            .success()
    }

    fn jj_local_bookmarks(repo: &Path) -> Vec<String> {
        let output = Command::new("jj")
            .args(["bookmark", "list", "-T", r#"name ++ "\n""#])
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "jj bookmark list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn archiving_deletes_or_keeps_branch_as_requested_and_survives_delete_failure() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_str = repo_path.to_str().unwrap();
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_str).unwrap();

        // When delete_branch is true, even a branch with unmerged commits is deleted after removal.
        let ws_delete = manager.create_worktree(&repo.id, "delete-me", None, false).unwrap();
        sh(
            Path::new(&ws_delete.worktree.path),
            "echo work > work.txt && git add . && git commit -q -m unmerged",
        );
        assert_eq!(deletable(&manager, &ws_delete.worktree).as_deref(), Some("delete-me"));
        let archived = manager.archive_worktree(&ws_delete.worktree.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!Path::new(&ws_delete.worktree.path).exists());
        assert!(!git_branch_exists(&repo_path, "delete-me"));

        // When delete_branch is false, the worktree is removed and the branch is kept.
        let ws_keep = manager.create_worktree(&repo.id, "keep-me", None, false).unwrap();
        let archived = manager.archive_worktree(&ws_keep.worktree.id, false).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!Path::new(&ws_keep.worktree.path).exists());
        assert!(git_branch_exists(&repo_path, "keep-me"));

        // When branch deletion fails (here, another worktree also has the branch checked out),
        // the archive still succeeds and reports the deletion error.
        let ws_first =
            manager.create_worktree(&repo.id, "shared-a", Some("shared"), false).unwrap();
        let ws_second = manager.create_worktree(&repo.id, "shared-b", None, false).unwrap();
        sh(Path::new(&ws_second.worktree.path), "git checkout -q --ignore-other-worktrees shared");
        let archived = manager.archive_worktree(&ws_first.worktree.id, true).unwrap();
        assert!(!Path::new(&ws_first.worktree.path).exists(), "worktree was removed");
        assert!(
            !manager.worktrees(&repo.id).iter().any(|ws| ws.id == ws_first.worktree.id),
            "worktree was dropped from the manager"
        );
        assert!(git_branch_exists(&repo_path, "shared"), "branch stayed because delete failed");
        let error = archived.branch_delete_error.expect("branch deletion failure is reported");
        assert!(error.contains("shared"), "{error}");
        let _ = manager.archive_worktree(&ws_second.worktree.id, false).unwrap();

        // Switching branches after confirmation (e.g. from another terminal or archive script)
        // preserves both branches and reports why the confirmed one was kept.
        let ws_switched =
            manager.create_worktree(&repo.id, "switch-ws", Some("branch-a"), false).unwrap();
        let branch_a = manager.deletable_branch(&ws_switched.worktree.path).unwrap();
        sh(Path::new(&ws_switched.worktree.path), "git checkout -q -b branch-b");
        let archived = manager
            .archive_worktree_deleting_branch(
                &ws_switched.worktree.id,
                Some(&branch_a),
                &UnsavedWork::Keep,
                ArchiveScript::Run,
            )
            .unwrap();
        assert!(!Path::new(&ws_switched.worktree.path).exists());
        assert!(git_branch_exists(&repo_path, "branch-a"), "confirmed branch was kept");
        assert!(git_branch_exists(&repo_path, "branch-b"), "switched-to branch was never deleted");
        let notice = archived.branch_delete_error.expect("stale ref mismatch is reported");
        assert!(notice.contains("branch-a"), "{notice}");

        // Failing archive script with delete_branch=true leaves worktree, previews, and branch intact.
        let ws_script_fail = manager.create_worktree(&repo.id, "script-fail", None, false).unwrap();
        let previews = fixture.paths.webpage_previews_dir();
        std::fs::create_dir_all(previews.join(&ws_script_fail.worktree.id)).unwrap();
        manager
            .save_repo_settings(
                repo_str,
                &RepoSettings { archive_script: "exit 1".into(), ..Default::default() },
            )
            .unwrap();
        assert!(manager.archive_worktree(&ws_script_fail.worktree.id, true).is_err());
        assert!(Path::new(&ws_script_fail.worktree.path).exists());
        assert!(previews.join(&ws_script_fail.worktree.id).exists());
        assert!(manager.worktrees(&repo.id).iter().any(|ws| ws.id == ws_script_fail.worktree.id));
        assert!(git_branch_exists(&repo_path, "script-fail"));
        manager.save_repo_settings(repo_str, &RepoSettings::default()).unwrap();

        // Locked Git worktree fails removal and leaves worktree, previews, worktree, and branch intact.
        let ws_locked = manager.create_worktree(&repo.id, "locked-ws", None, false).unwrap();
        std::fs::create_dir_all(previews.join(&ws_locked.worktree.id)).unwrap();
        sh(&repo_path, &format!("git worktree lock {}", ws_locked.worktree.path));
        assert!(manager.archive_worktree(&ws_locked.worktree.id, true).is_err());
        assert!(Path::new(&ws_locked.worktree.path).exists());
        assert!(previews.join(&ws_locked.worktree.id).exists());
        assert!(manager.worktrees(&repo.id).iter().any(|ws| ws.id == ws_locked.worktree.id));
        assert!(git_branch_exists(&repo_path, "locked-ws"));
        sh(&repo_path, &format!("git worktree unlock {}", ws_locked.worktree.path));
        let _ = manager.archive_worktree(&ws_locked.worktree.id, true).unwrap();
        let _ = manager.archive_worktree(&ws_script_fail.worktree.id, true).unwrap();

        // Default branch protection: archiving a worktree on `main` never deletes `main`.
        sh(&repo_path, "git checkout -q -b other-main");
        let ws_on_main = manager.create_worktree(&repo.id, "on-main", Some("main"), true).unwrap();
        assert_eq!(manager.deletable_branch(&ws_on_main.worktree.path), None);
        let archived = manager.archive_worktree(&ws_on_main.worktree.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!Path::new(&ws_on_main.worktree.path).exists());
        assert!(git_branch_exists(&repo_path, "main"), "default branch is never deleted");
    }

    #[test]
    fn jj_worktree_starts_from_unpushed_commits_and_copies_ignored_files() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        // Nothing here is immutable, as in a repository with unpushed commits.
        sh(
            &repo_path,
            "jj --quiet git init . && printf '.env\\n' > .gitignore && printf '.env\\n' > .worktreeinclude && echo one > file.txt && jj --quiet describe -m unpushed && jj --quiet new && echo TOKEN=hello > .env",
        );
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();

        let created = manager.create_worktree(&repo.id, "feature", None, false).unwrap();
        assert!(Path::new(&created.worktree.path).join("file.txt").exists());
        let report = created.include_report.as_ref().expect("include report present");
        assert_eq!(report.copied, [".env"], "{report:?}");
    }

    #[test]
    fn archiving_jj_worktree_forgets_bookmark_when_requested() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init . && echo one > file.txt && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();

        // Worktree without a bookmark: nothing to delete, archiving succeeds.
        let plain = manager.create_worktree(&repo.id, "plain", None, false).unwrap();
        assert_eq!(manager.deletable_branch(&plain.worktree.path), None);
        let archived = manager.archive_worktree(&plain.worktree.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);

        // Worktree with a bookmark: forgotten when requested, kept when not.
        let forget_ws = manager.create_worktree(&repo.id, "forget-me", None, false).unwrap();
        sh(Path::new(&forget_ws.worktree.path), "jj --quiet bookmark create topic-a -r @");
        assert_eq!(deletable(&manager, &forget_ws.worktree).as_deref(), Some("topic-a"));
        let archived = manager.archive_worktree(&forget_ws.worktree.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!jj_local_bookmarks(&repo_path).contains(&"topic-a".to_owned()));

        let keep_ws = manager.create_worktree(&repo.id, "keep-me", None, false).unwrap();
        sh(Path::new(&keep_ws.worktree.path), "jj --quiet bookmark create topic-b -r @");
        let archived = manager.archive_worktree(&keep_ws.worktree.id, false).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(jj_local_bookmarks(&repo_path).contains(&"topic-b".to_owned()));
    }

    #[test]
    fn worktreeinclude_copies_before_prepare_script_and_respects_disable_settings() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        std::fs::write(repo_path.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(repo_path.join(".worktreeinclude"), ".env\n").unwrap();
        sh(&repo_path, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        std::fs::write(repo_path.join(".env"), "TOKEN=hello\n").unwrap();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        // Prepare script verifies `.env` is already copied before it runs.
        manager
            .save_repo_settings(
                &repo.path,
                &RepoSettings {
                    prepare_script: "grep -q TOKEN=hello .env && echo ok > prepared.txt".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let created = manager.create_worktree(&repo.id, "with-include", None, false).unwrap();
        assert_eq!(created.prepare_error, None);
        let report = created.include_report.as_ref().expect("include report present");
        assert_eq!(report.copied, [".env"]);
        assert!(Path::new(&created.worktree.path).join("prepared.txt").exists());
        assert_eq!(created.notice().as_deref(), Some("Copied 1 file from .worktreeinclude"));

        // Per-repository disable stops copying.
        manager
            .save_repo_settings(
                &repo.path,
                &RepoSettings { disable_worktree_include: Some(true), ..Default::default() },
            )
            .unwrap();
        let repo_off = manager.create_worktree(&repo.id, "repo-off", None, false).unwrap();
        assert_eq!(repo_off.include_report, None);
        assert!(!Path::new(&repo_off.worktree.path).join(".env").exists());

        // Re-enable repo, disable globally.
        manager.save_repo_settings(&repo.path, &RepoSettings::default()).unwrap();
        let mut config = manager.config().clone();
        config.worktree_include_disabled = Some(true);
        manager.save_config(config).unwrap();
        let global_off = manager.create_worktree(&repo.id, "global-off", None, false).unwrap();
        assert_eq!(global_off.include_report, None);
        assert!(!Path::new(&global_off.worktree.path).join(".env").exists());
    }

    #[test]
    fn create_worktree_from_linear_issue_uses_its_identifier_and_branch() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();

        let detail = crate::issue::IssueDetail {
            source: crate::issue::IssueSource::Linear,
            repo_slug: String::new(),
            number: 9,
            title: "New session from Linear Ticket".into(),
            body: String::new(),
            url: "https://linear.app/acme/issue/TEM-9/new-session".into(),
            state: "Todo".into(),
            author: "Matt".into(),
            labels: vec![],
            identifier: Some("TEM-9".into()),
            branch_name: Some("matt/tem-9-new-session-from-linear-ticket".into()),
            comments: Vec::new(),
            comments_truncated: false,
        };
        let created = manager.create_worktree_from_issue(&repo.id, None, None, &detail).unwrap();
        assert_eq!(created.worktree.name, "tem-9-new-session-from-linear-ticket");
        assert_eq!(
            manager.branch_name(&created.worktree.path).as_deref(),
            Some("matt/tem-9-new-session-from-linear-ticket")
        );
        let links = crate::issue::IssueLinkStore::load(&fixture.paths);
        let linked = links.get(&created.worktree.path).expect("link saved");
        assert_eq!(linked.label(), "TEM-9");
        assert_eq!(linked.source, crate::issue::IssueSource::Linear);
    }

    #[test]
    fn create_worktree_from_issue_persists_migrates_and_cleans_issue_link() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();

        let detail = crate::issue::IssueDetail {
            source: crate::issue::IssueSource::Github,
            repo_slug: "owner/repo".into(),
            number: 42,
            title: "Fix login timeout!".into(),
            body: "Details here.".into(),
            url: "https://github.com/owner/repo/issues/42".into(),
            state: "OPEN".into(),
            author: "alice".into(),
            labels: vec![],
            identifier: None,
            branch_name: None,
            comments: Vec::new(),
            comments_truncated: false,
        };
        let created = manager.create_worktree_from_issue(&repo.id, None, None, &detail).unwrap();
        assert_eq!(created.worktree.name, "issue-42-fix-login-timeout");
        assert_eq!(
            manager.branch_name(&created.worktree.path).as_deref(),
            Some("issue-42-fix-login-timeout")
        );
        let links = crate::issue::IssueLinkStore::load(&fixture.paths);
        assert_eq!(links.get(&created.worktree.path), Some(&detail.to_linked()));
        assert!(created.linked_at.is_some());

        // Renaming moves the issue link with the worktree.
        let renamed = manager.rename_worktree(&created.worktree.id, "issue-42-renamed").unwrap();
        let links = crate::issue::IssueLinkStore::load(&fixture.paths);
        assert_eq!(links.get(&created.worktree.path), None);
        assert_eq!(links.get(&renamed.new_path), Some(&detail.to_linked()));
        assert_eq!(renamed.moved_issue_link, Some(detail.to_linked()));
        assert!(renamed.link_moved_at > created.linked_at);

        // Archiving removes the issue link, and tells when: before the branch is
        // deleted, which takes a while here.
        let hook = repo_path.join(".git/hooks/reference-transaction");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = "#!/bin/sh\n[ \"$1\" != prepared ] || ! grep -q refs/heads/ || sleep 0.2\n";
        std::fs::write(&hook, script).unwrap();
        sh(&repo_path, "chmod +x .git/hooks/reference-transaction");
        let archived = manager.archive_worktree(&renamed.worktree.id, true).unwrap();
        let since = archived.unlinked_at.expect("it has no link any more").elapsed();
        assert!(since >= std::time::Duration::from_millis(200), "{since:?}");
        std::fs::remove_file(&hook).unwrap();
        let links = crate::issue::IssueLinkStore::load(&fixture.paths);
        assert_eq!(links.get(&renamed.new_path), None);

        // Persistence failures on rename and archive surface a non-fatal warning
        // while keeping the worktree operation successful.
        let created2 = manager
            .create_worktree_from_issue(&repo.id, Some("issue-42-b"), Some("issue-42-b"), &detail)
            .unwrap();
        std::fs::write(fixture.paths.issue_links_file(), "{corrupt").unwrap();
        let renamed2 = manager.rename_worktree(&created2.worktree.id, "issue-42-b2").unwrap();
        assert!(
            renamed2.issue_link_error.as_deref().is_some_and(|e| e.contains("corrupt")),
            "rename must surface issue-link persistence failure: {:?}",
            renamed2.issue_link_error
        );
        assert_eq!(renamed2.link_moved_at, None);
        let archived2 = manager.archive_worktree(&renamed2.worktree.id, true).unwrap();
        assert!(
            archived2.issue_link_error.as_deref().is_some_and(|e| e.contains("corrupt")),
            "archive must surface issue-link persistence failure: {:?}",
            archived2.issue_link_error
        );
        assert_eq!(archived2.unlinked_at, None);
    }

    fn git_rev_parse(repo: &Path, rev: &str) -> String {
        let output =
            Command::new("git").args(["rev-parse", rev]).current_dir(repo).output().unwrap();
        assert!(
            output.status.success(),
            "git rev-parse {rev} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn create_worktree_from_issue_creates_exact_jj_bookmark_at_working_copy() {
        if !has("jj") {
            return;
        }
        let fixture = Fixture::new();
        let repo_path = fixture.root.join("jj-app");
        std::fs::create_dir_all(&repo_path).unwrap();
        sh(
            &repo_path,
            "jj --quiet git init . && echo one > file.txt && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();

        let detail = crate::issue::IssueDetail {
            source: crate::issue::IssueSource::Github,
            repo_slug: "owner/jj-app".into(),
            number: 17,
            title: "Fix bookmark order".into(),
            body: String::new(),
            url: "https://github.com/owner/jj-app/issues/17".into(),
            state: "OPEN".into(),
            author: "alice".into(),
            labels: vec![],
            identifier: None,
            branch_name: None,
            comments: Vec::new(),
            comments_truncated: false,
        };
        let created = manager.create_worktree_from_issue(&repo.id, None, None, &detail).unwrap();
        assert!(created.warnings.is_empty(), "unexpected warnings: {:?}", created.warnings);
        let bookmarks = jj_local_bookmarks(&repo_path);
        assert!(
            bookmarks.contains(&"issue-17-fix-bookmark-order".to_owned()),
            "expected issue bookmark in {bookmarks:?}"
        );
        assert!(!bookmarks.contains(&"-r".to_owned()), "must not create bogus '-r' bookmark");
        assert!(!bookmarks.contains(&"@".to_owned()), "must not create bogus '@' bookmark");
        // Verify the bookmark actually sits on the new workspace's `@`.
        assert_eq!(
            manager.branch_name(&created.worktree.path).as_deref(),
            Some("issue-17-fix-bookmark-order")
        );
    }

    #[test]
    fn a_repository_is_known_by_the_address_git_fetches_from() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo = repo_path.display().to_string();
        let manager = fixture.manager();
        assert_eq!(manager.origin_url(&repo), None);
        sh(&repo_path, "git remote add origin git@a.test:team/app.git");
        sh(&repo_path, "git remote set-url --add origin git@b.test:mirror/app.git");
        assert_eq!(manager.origin_url(&repo).as_deref(), Some("git@a.test:team/app.git"));

        // That git could not tell is not the same as having none.
        assert_eq!(manager.read_origin_url(&repo), Ok(manager.origin_url(&repo)));
        let config = repo_path.join(".git/config");
        let good = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{good}[remote")).unwrap();
        let error = manager.read_origin_url(&repo).unwrap_err();
        assert!(error.contains("bad config"), "{error}");
        assert_eq!(manager.origin_url(&repo), None);
        assert!(manager.read_origin_url("/nonexistent/app").is_err());
    }

    #[test]
    fn pr_checkout_never_clobbers_divergent_local_branch_verifies_oid_and_blocks_fork_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let bare = fixture.root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        sh(&bare, "git init --bare -q");

        let repo_path = git_repo(&fixture.root, "app");
        sh(&repo_path, &format!("git remote add origin '{}'", bare.display()));
        sh(&repo_path, "git push -q -u origin main");

        // Create a PR commit on refs/pull/7/head (including a `.githooks/post-checkout`
        // hook that would touch `hook_sentinel` if hooks were not disabled) and a
        // different commit on `refs/heads/feat`.
        let hook_sentinel = fixture.root.join("post-checkout-hook-ran");
        sh(&repo_path, "git config core.hooksPath .githooks");
        sh(&repo_path, "git checkout -q -b feat");
        std::fs::write(repo_path.join("feat.txt"), "base-repo-branch\n").unwrap();
        sh(&repo_path, "git add feat.txt && git commit -q -m 'base feat'");
        sh(&repo_path, "git push -q origin feat");
        let base_feat_oid = git_rev_parse(&repo_path, "HEAD");

        std::fs::create_dir_all(repo_path.join(".githooks")).unwrap();
        let hook_path = repo_path.join(".githooks/post-checkout");
        std::fs::write(&hook_path, format!("#!/bin/sh\ntouch '{}'\n", hook_sentinel.display()))
            .unwrap();
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(repo_path.join("pr.txt"), "from-pr-7\n").unwrap();
        sh(&repo_path, "git add .githooks/post-checkout pr.txt && git commit -q -m 'pr 7'");
        let pr_oid = git_rev_parse(&repo_path, "HEAD");
        sh(&repo_path, "git push -q origin HEAD:refs/pull/7/head");
        sh(&repo_path, "git checkout -q main && git branch -D feat");

        // Point origin at GitHub URL and use a git shim for fetch -> local bare.
        sh(&repo_path, "git remote set-url origin https://github.com/owner/app.git");
        let git_shim = fixture.root.join("git-shim");
        std::fs::write(
            &git_shim,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  exec git -c 'url.{}/.insteadOf=https://github.com/owner/app.git' \"$@\"\nfi\nexec git \"$@\"\n",
                bare.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gh_mock = fixture.root.join("gh-mock");
        let write_gh = |json: &str| {
            std::fs::write(&gh_mock, format!("#!/bin/sh\nprintf '%s\\n' '{json}'\n")).unwrap();
            std::fs::set_permissions(&gh_mock, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        let mut manager = fixture.manager();
        let mut cfg = manager.config().clone();
        cfg.git_path = Some(git_shim.to_string_lossy().into_owned());
        cfg.gh_path = Some(gh_mock.to_string_lossy().into_owned());
        manager.save_config(cfg).unwrap();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let tools = crate::pr::Tools::new(manager.config(), manager.resolver());

        // 1. Fork PR (`isCrossRepository: true`) where `refs/pull/99/head` does
        //    not exist must NOT fall back to `refs/heads/feat` on base remote.
        write_gh(&format!(
            r#"{{"title":"Fork PR","headRefName":"feat","headRefOid":"{base_feat_oid}","url":"https://github.com/owner/app/pull/99","isCrossRepository":true}}"#
        ));
        let err = crate::pr::review::fetch_review_branch(&tools, &repo_path, None, 99)
            .expect_err("fork PR must refuse fallback to base-repo headRefName");
        assert!(err.contains("refs/pull/99/head"), "unexpected error: {err}");

        // 2. OID mismatch must be refused.
        write_gh(&format!(
            r#"{{"title":"Mismatch","headRefName":"feat","headRefOid":"{base_feat_oid}","url":"https://github.com/owner/app/pull/7","isCrossRepository":false}}"#
        ));
        let err = crate::pr::review::fetch_review_branch(&tools, &repo_path, None, 7)
            .expect_err("OID mismatch must be refused");
        assert!(err.contains("does not match"), "unexpected error: {err}");

        // 3. Valid PR #7 fetches into private ref, leaving local branches untouched.
        write_gh(&format!(
            r#"{{"title":"Real PR 7","headRefName":"feat","headRefOid":"{pr_oid}","url":"https://github.com/owner/app/pull/7","isCrossRepository":true}}"#
        ));
        // Create a divergent local `tempest/pr-7` branch first.
        sh(&repo_path, "git branch tempest/pr-7 main");
        let main_oid = git_rev_parse(&repo_path, "main");

        let review = crate::pr::review::fetch_review_branch(&tools, &repo_path, None, 7).unwrap();
        assert_eq!(review.head_oid, pr_oid);
        assert_eq!(
            git_rev_parse(&repo_path, "refs/heads/tempest/pr-7"),
            main_oid,
            "fetching PR must never overwrite local tempest/pr-7"
        );
        // Attempting to create worktree refuses to overwrite divergent local branch.
        let err = manager
            .create_worktree_from_pr(&repo.id, None, &review, CreateWorktreeOptions::default())
            .expect_err("divergent local branch must be refused");
        assert!(err.0.contains("different commit"), "unexpected error: {}", err.0);
        assert_eq!(
            git_rev_parse(&repo_path, "refs/heads/tempest/pr-7"),
            main_oid,
            "local tempest/pr-7 must stay untouched"
        );

        // 4. Delete divergent branch; invalid worktree name fails BEFORE creating branch.
        sh(&repo_path, "git branch -D tempest/pr-7");
        assert!(
            manager
                .create_worktree_from_pr(
                    &repo.id,
                    Some("bad/name"),
                    &review,
                    CreateWorktreeOptions::default(),
                )
                .is_err()
        );
        assert!(
            std::process::Command::new("git")
                .args(["show-ref", "--verify", "--quiet", "refs/heads/tempest/pr-7"])
                .current_dir(&repo_path)
                .status()
                .unwrap()
                .code()
                != Some(0),
            "failed create must not leave refs/heads/tempest/pr-7 behind"
        );

        // 5. Advance the private fetch ref after `fetch_review_branch` returns
        //    and verify creation still uses the verified `head_oid`, disables
        //    worktree-relative `core.hooksPath`, and skips prepare when `Skip`.
        sh(&repo_path, &format!("git update-ref '{}' '{main_oid}'", review.start_point));
        let sentinel = fixture.root.join("prepare-sentinel");
        manager
            .save_repo_settings(
                &repo.path,
                &RepoSettings {
                    prepare_script: format!("touch '{}'", sentinel.display()),
                    ..Default::default()
                },
            )
            .unwrap();
        let created = manager
            .create_worktree_from_pr(
                &repo.id,
                None,
                &review,
                CreateWorktreeOptions { prepare: PreparePolicy::Skip },
            )
            .unwrap();
        assert!(created.prepare_skipped);
        assert!(!sentinel.exists(), "prepare script must NOT run when PreparePolicy::Skip");
        assert!(
            !hook_sentinel.exists(),
            "worktree-relative core.hooksPath post-checkout hook must NOT run on PR checkout"
        );
        assert!(Path::new(&created.worktree.path).join("pr.txt").exists());
        assert_eq!(
            git_rev_parse(Path::new(&created.worktree.path), "HEAD"),
            pr_oid,
            "worktree must start at verified head_oid even if private ref moved"
        );

        // 6. PreparePolicy::RunIfExact refuses to run if repo settings changed after approval.
        manager.archive_worktree(&created.worktree.id, true).unwrap();
        let created_mismatch = manager
            .create_worktree_from_pr(
                &repo.id,
                None,
                &review,
                CreateWorktreeOptions { prepare: PreparePolicy::RunIfExact(String::new()) },
            )
            .unwrap();
        assert!(created_mismatch.prepare_skipped);
        assert!(
            !sentinel.exists(),
            "RunIfExact must not run a prepare script added/changed after approval"
        );
        assert!(
            created_mismatch.warnings.iter().any(|w| w.contains("changed")),
            "expected changed-script warning, got {:?}",
            created_mismatch.warnings
        );

        // 7. Dash-prefixed remote mapped to an explicit slug fetches safely via `--`.
        sh(&repo_path, "git remote add -- -dashremote https://github.com/dashorg/dashrepo.git");
        let git_shim2 = fixture.root.join("git-shim-dash");
        std::fs::write(
            &git_shim2,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  exec git -c 'url.{}/.insteadOf=https://github.com/dashorg/dashrepo.git' \"$@\"\nfi\nexec git \"$@\"\n",
                bare.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git_shim2, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg2 = manager.config().clone();
        cfg2.git_path = Some(git_shim2.to_string_lossy().into_owned());
        let tools_dash = crate::pr::Tools::new(&cfg2, manager.resolver());
        let dash_review = crate::pr::review::fetch_review_branch(
            &tools_dash,
            &repo_path,
            Some("dashorg/dashrepo"),
            7,
        )
        .unwrap();
        assert_eq!(dash_review.head_oid, pr_oid);
    }

    #[test]
    fn pr_checkout_works_in_non_colocated_jj_repo() {
        use std::os::unix::fs::PermissionsExt;
        if !has("jj") {
            return;
        }
        let fixture = Fixture::new();
        let bare = fixture.root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        sh(&bare, "git init --bare -q");

        let seed = git_repo(&fixture.root, "seed");
        sh(&seed, &format!("git remote add origin '{}'", bare.display()));
        sh(&seed, "git push -q -u origin main");
        // Also push an unrelated remote branch named `tempest/pr-8` on `origin`
        // to prove PR checkout never overwrites real remote tracking refs.
        let main_oid = git_rev_parse(&seed, "main");
        sh(&seed, "git push -q origin main:refs/heads/tempest/pr-8");
        sh(&seed, "git checkout -q -b pr-branch");
        std::fs::write(seed.join("jj-pr.txt"), "hello-jj-pr\n").unwrap();
        sh(&seed, "git add jj-pr.txt && git commit -q -m 'jj pr commit'");
        let pr_oid = git_rev_parse(&seed, "HEAD");
        sh(&seed, "git push -q origin HEAD:refs/pull/8/head");

        let jj_path = fixture.root.join("jj-noncolocated");
        sh(
            &fixture.root,
            &format!(
                "jj --quiet git clone --no-colocate '{}' '{}'",
                bare.display(),
                jj_path.display()
            ),
        );
        assert!(!jj_path.join(".git").exists(), "must be non-colocated jj");
        sh(&jj_path, "jj --quiet git remote set-url origin https://github.com/owner/jj-app.git");

        let git_shim = fixture.root.join("git-shim-jj");
        std::fs::write(
            &git_shim,
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"fetch\" ]; then\n    exec git -c 'url.{}/.insteadOf=https://github.com/owner/jj-app.git' \"$@\"\n  fi\ndone\nexec git \"$@\"\n",
                bare.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gh_mock = fixture.root.join("gh-mock-jj");
        std::fs::write(
            &gh_mock,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '{{\"title\":\"JJ PR 8\",\"headRefName\":\"pr-branch\",\"headRefOid\":\"{pr_oid}\",\"url\":\"https://github.com/owner/jj-app/pull/8\",\"isCrossRepository\":false}}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh_mock, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut manager = fixture.manager();
        let mut cfg = manager.config().clone();
        cfg.git_path = Some(git_shim.to_string_lossy().into_owned());
        cfg.gh_path = Some(gh_mock.to_string_lossy().into_owned());
        manager.save_config(cfg).unwrap();
        let repo = manager.add_repo(jj_path.to_str().unwrap()).unwrap();
        let tools = crate::pr::Tools::new(manager.config(), manager.resolver());

        let review = crate::pr::review::fetch_review_branch(&tools, &jj_path, None, 8).unwrap();
        assert_eq!(review.head_oid, pr_oid);
        let created = manager
            .create_worktree_from_pr(&repo.id, None, &review, CreateWorktreeOptions::default())
            .unwrap();
        assert!(
            Path::new(&created.worktree.path).join("jj-pr.txt").exists(),
            "non-colocated jj PR workspace must check out the PR commit"
        );
        // Verify `tempest/pr-8@origin` still points at `main_oid` (untouched!)
        // and no synthetic `__tempest_pr__` remote bookmark remains.
        let origin_pr8 = String::from_utf8(
            Command::new("jj")
                .args([
                    "--no-pager",
                    "--color=never",
                    "log",
                    "-r",
                    "tempest/pr-8@origin",
                    "--no-graph",
                    "-T",
                    "commit_id",
                ])
                .current_dir(&jj_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(
            origin_pr8.trim(),
            main_oid,
            "existing origin remote branch tempest/pr-8 must not be overwritten"
        );
        let all_bookmarks = String::from_utf8(
            Command::new("jj")
                .args(["--no-pager", "--color=never", "bookmark", "list", "--all"])
                .current_dir(&jj_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(
            !all_bookmarks.contains("__tempest_pr__"),
            "synthetic __tempest_pr__ ref should be cleaned up: {all_bookmarks}"
        );
    }

    #[test]
    fn preexisting_empty_destination_skips_worktreeinclude() {
        let fixture = Fixture::new();
        let repo_dir = git_repo(&fixture.root, "app");
        std::fs::write(repo_dir.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(repo_dir.join(".worktreeinclude"), ".env\n").unwrap();
        sh(&repo_dir, "git add .gitignore .worktreeinclude && git commit -q -m setup");
        std::fs::write(repo_dir.join(".env"), "SECRET=1\n").unwrap();
        let head_oid = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo_dir)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_dir.to_str().unwrap()).unwrap();
        let wt_parent = Path::new(&manager.config().worktree_root).join(repo_slug(&repo.path));

        // 1. Ordinary creation into a pre-existing empty directory succeeds,
        //    but skips `.worktreeinclude` and explains why because the
        //    destination inode could not be reserved exclusively beforehand.
        let preexisting = wt_parent.join("preexisting-wt");
        std::fs::create_dir_all(&preexisting).unwrap();
        let created = manager.create_worktree(&repo.id, "preexisting-wt", None, false).unwrap();
        assert!(!Path::new(&created.worktree.path).join(".env").exists());
        let report = created.include_report.as_ref().expect("should report skipped includes");
        assert!(report.copied.is_empty());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.path == WORKTREE_INCLUDE_FILE && s.reason.contains("already existed")),
            "unexpected skipped: {:?}",
            report.skipped
        );

        // 2. PR checkout into a pre-existing empty directory likewise skips
        //    `.worktreeinclude` and reports why.
        let pr_preexisting = wt_parent.join("pr-preexisting");
        std::fs::create_dir_all(&pr_preexisting).unwrap();
        let review = crate::pr::review::ReviewBranch {
            worktree_name: "pr-preexisting".to_owned(),
            branch: "tempest/pr-99".to_owned(),
            start_point: head_oid.clone(),
            head_oid,
            repo_slug: "owner/app".to_owned(),
            number: 99,
            title: "Preexisting PR".to_owned(),
            state: Some(crate::pr::review::DetailState::Open),
            url: "https://github.com/owner/app/pull/99".to_owned(),
        };
        let pr_created = manager
            .create_worktree_from_pr(&repo.id, None, &review, CreateWorktreeOptions::default())
            .unwrap();
        assert!(!Path::new(&pr_created.worktree.path).join(".env").exists());
        let pr_report = pr_created.include_report.as_ref().expect("should report skipped includes");
        assert!(pr_report.copied.is_empty());
        assert!(
            pr_report
                .skipped
                .iter()
                .any(|s| s.path == WORKTREE_INCLUDE_FILE && s.reason.contains("already existed")),
            "unexpected PR skipped: {:?}",
            pr_report.skipped
        );
    }

    #[test]
    fn ordered_worktrees_supports_manual_created_and_last_modified() {
        let wt = |name: &str, path: &str| Worktree {
            id: stable_id(path),
            name: name.to_owned(),
            path: path.to_owned(),
            repo_path: "/repo".to_owned(),
            title: None,
        };
        let list = vec![
            wt("default", "/repo"),
            wt("alpha", "/wt/alpha"),
            wt("beta", "/wt/beta"),
            wt("gamma", "/wt/gamma"),
        ];
        let stamps = |path: &str| match path {
            "/repo" => (Some(1000), Some(2000)),
            "/wt/alpha" => (Some(3000), Some(3000)),
            "/wt/beta" => (Some(2000), Some(5000)),
            "/wt/gamma" => (None, None),
            _ => (None, None),
        };
        fn names(ordered: Vec<&Worktree>) -> Vec<&str> {
            ordered.into_iter().map(|w| w.name.as_str()).collect()
        }

        // Manual with no saved order keeps original VCS order.
        assert_eq!(
            names(ordered_worktrees(&list, WorktreeOrder::Manual, &[], stamps)),
            ["default", "alpha", "beta", "gamma"]
        );

        // Manual with partial saved order puts saved items first, new ones after in VCS order,
        // and ignores stale paths.
        let manual = vec!["/wt/beta".into(), "/stale/gone".into(), "/repo".into()];
        assert_eq!(
            names(ordered_worktrees(&list, WorktreeOrder::Manual, &manual, stamps)),
            ["beta", "default", "alpha", "gamma"]
        );

        // Creation date: newest first, unknown last.
        assert_eq!(
            names(ordered_worktrees(&list, WorktreeOrder::Created, &manual, stamps)),
            ["alpha", "beta", "default", "gamma"]
        );

        // Last modified: most recently modified first, unknown last.
        assert_eq!(
            names(ordered_worktrees(&list, WorktreeOrder::LastModified, &manual, stamps)),
            ["beta", "alpha", "default", "gamma"]
        );
    }

    #[test]
    fn reorder_worktree_paths_handles_before_after_and_noops() {
        let cur: Vec<String> = vec!["a".into(), "b".into(), "c".into()];
        // Drag c before a -> [c, a, b]
        assert_eq!(
            reorder_worktree_paths(&cur, "c", "a", false),
            Some(vec!["c".into(), "a".into(), "b".into()])
        );
        // Drag a after c -> [b, c, a]
        assert_eq!(
            reorder_worktree_paths(&cur, "a", "c", true),
            Some(vec!["b".into(), "c".into(), "a".into()])
        );
        // Drag a after b -> [b, a, c]
        assert_eq!(
            reorder_worktree_paths(&cur, "a", "b", true),
            Some(vec!["b".into(), "a".into(), "c".into()])
        );
        // No-ops: onto self, a before b (already there), b after a (already there), missing path.
        assert_eq!(reorder_worktree_paths(&cur, "a", "a", false), None);
        assert_eq!(reorder_worktree_paths(&cur, "a", "b", false), None);
        assert_eq!(reorder_worktree_paths(&cur, "b", "a", true), None);
        assert_eq!(reorder_worktree_paths(&cur, "x", "a", false), None);
        assert_eq!(reorder_worktree_paths(&cur, "a", "x", true), None);
    }

    #[test]
    fn failed_save_repo_settings_does_not_dirty_store_for_later_saves() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut manager = WorktreeManager::load(paths.clone(), PathResolver::default(), &|_| false);

        let initial_a = RepoSettings {
            prepare_script: "echo initial".into(),
            linear: Some(crate::config::LinearRepoConfig {
                auto_pickup: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        manager.save_repo_settings("/repo/a", &initial_a).unwrap();

        // Force the next save of repo A to fail by replacing `repo-settings.json` with a directory.
        let settings_file = paths.repo_settings_file();
        std::fs::remove_file(&settings_file).unwrap();
        std::fs::create_dir(&settings_file).unwrap();

        let failed_a = RepoSettings {
            prepare_script: "echo failed".into(),
            linear: Some(crate::config::LinearRepoConfig {
                auto_pickup: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(manager.save_repo_settings("/repo/a", &failed_a).is_err());
        assert_eq!(
            manager.repo_settings("/repo/a"),
            initial_a,
            "failed save must not mutate the manager's in-memory settings"
        );

        // Restore writable storage and save an unrelated repository B.
        std::fs::remove_dir(&settings_file).unwrap();
        let settings_b = RepoSettings { prepare_script: "echo b".into(), ..Default::default() };
        manager.save_repo_settings("/repo/b", &settings_b).unwrap();

        // Reloading from disk must still have repo A's original settings, not the failed save.
        let reloaded = crate::config::RepoSettingsStore::load(&paths);
        assert_eq!(reloaded.get("/repo/a"), initial_a);
        assert_eq!(reloaded.get("/repo/b"), settings_b);
    }

    #[test]
    fn pr_checkout_store_persists_migrates_cleans_and_fails_closed() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let head_oid = git_rev_parse(&repo_path, "HEAD");

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let review = crate::pr::review::ReviewBranch {
            worktree_name: "pr-58-indicator".to_owned(),
            branch: "tempest/pr-upstream-58".to_owned(),
            start_point: head_oid.clone(),
            head_oid: head_oid.clone(),
            repo_slug: "org/upstream".to_owned(),
            number: 58,
            title: "Indicator".to_owned(),
            state: None,
            url: "https://github.com/org/upstream/pull/58".to_owned(),
        };

        let created = manager
            .create_worktree_from_pr(
                &repo.id,
                Some("custom-review"),
                &review,
                CreateWorktreeOptions::default(),
            )
            .unwrap();
        assert_eq!(review.state, None);
        let store = PrCheckoutStore::load(&fixture.paths);
        let link = store.get(&created.worktree.path).expect("PR checkout link persisted");
        assert_eq!(link.repo_slug, "org/upstream");
        assert_eq!(link.number, 58);
        assert_eq!(link.url, "https://github.com/org/upstream/pull/58");
        assert_eq!(link.branch.as_deref(), Some("tempest/pr-upstream-58"));
        assert_eq!(link.head_oid, head_oid);
        assert_eq!(created.pr_checkout.as_ref(), Some(link));
        assert!(created.pr_checkout_at.is_some());

        let renamed = manager.rename_worktree(&created.worktree.id, "renamed-review").unwrap();
        let store = PrCheckoutStore::load(&fixture.paths);
        assert_eq!(store.get(&created.worktree.path), None);
        assert_eq!(
            store.get(&renamed.worktree.path).map(|l| (l.repo_slug.as_str(), l.number)),
            Some(("org/upstream", 58))
        );
        assert_eq!(renamed.moved_pr_checkout.as_ref(), Some(link));
        assert!(renamed.pr_checkout_moved_at > created.pr_checkout_at);

        // Archiving removes the PR checkout link before branch deletion, which
        // can take a while.
        let hook = repo_path.join(".git/hooks/reference-transaction");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = "#!/bin/sh\n[ \"$1\" != prepared ] || ! grep -q refs/heads/ || sleep 0.2\n";
        std::fs::write(&hook, script).unwrap();
        sh(&repo_path, "chmod +x .git/hooks/reference-transaction");
        let archived = manager.archive_worktree(&renamed.worktree.id, true).unwrap();
        let since = archived.pr_checkout_unlinked_at.expect("PR checkout link removed").elapsed();
        assert!(since >= std::time::Duration::from_millis(200), "{since:?}");
        std::fs::remove_file(&hook).unwrap();
        let store = PrCheckoutStore::load(&fixture.paths);
        assert_eq!(store.get(&renamed.worktree.path), None);

        // Corrupt JSON must fail closed on update instead of overwriting, and
        // create/rename/archive report no PR checkout timestamp when it fails.
        std::fs::write(fixture.paths.pr_checkouts_file(), "{corrupt").unwrap();
        let err = PrCheckoutStore::update(&fixture.paths, |s| {
            s.set(
                "/wt/x",
                PrCheckoutLink {
                    repo_slug: "o/r".into(),
                    number: 1,
                    url: "https://github.com/o/r/pull/1".into(),
                    branch: Some("tempest/pr-1".into()),
                    head_oid: "0123456789abcdef0123".into(),
                },
            );
        });
        assert!(err.is_err());
        assert_eq!(std::fs::read_to_string(fixture.paths.pr_checkouts_file()).unwrap(), "{corrupt");

        let created2 = manager
            .create_worktree_from_pr(
                &repo.id,
                Some("corrupt-review"),
                &review,
                CreateWorktreeOptions::default(),
            )
            .unwrap();
        assert_eq!(created2.pr_checkout, None);
        assert_eq!(created2.pr_checkout_at, None);
        let renamed2 = manager.rename_worktree(&created2.worktree.id, "corrupt-renamed").unwrap();
        assert_eq!(renamed2.moved_pr_checkout, None);
        assert_eq!(renamed2.pr_checkout_moved_at, None);
        let archived2 = manager.archive_worktree(&renamed2.worktree.id, false).unwrap();
        assert_eq!(archived2.pr_checkout_unlinked_at, None);
    }

    #[test]
    fn all_repo_worktree_paths_includes_offline_git_worktrees() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let created = manager.create_worktree(&repo.id, "offline-wt", None, false).unwrap();
        let offline_path = created.worktree.path.clone();

        // Simulate an unmounted/offline volume where the linked worktree
        // directory disappears without running `git worktree prune`.
        std::fs::remove_dir_all(&offline_path).unwrap();
        let listed = manager.refresh_worktrees(&repo.id);
        assert!(
            !listed.iter().any(|wt| wt.path == offline_path),
            "missing worktree should be omitted from active worktree list"
        );

        let all_paths = manager.all_repo_worktree_paths(&repo.id);
        assert!(
            all_paths.contains(&offline_path),
            "all_repo_worktree_paths should still include offline linked worktree: {all_paths:?}"
        );
    }

    #[test]
    fn a_worktree_whose_path_is_not_utf8_does_not_pass_for_another() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        // A Mac's disk takes no such name, so a stand-in for git lists them:
        // byte FF, then the character that is put in place of such a byte, and
        // the same for two whose folders are missing.
        let real = fixture.root.join("wt-\u{fffd}");
        std::fs::create_dir(&real).unwrap();
        let git = fixture.root.join("listing-git");
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in *' worktree list '*) ;; *) exec git \"$@\" ;; esac\n\
             printf 'worktree %s\\0\\0' '{app}'\n\
             printf 'worktree {root}/wt-\\377\\0\\0worktree {root}/wt-\\357\\277\\275\\0\\0'\n\
             printf 'worktree {root}/off-\\377\\0\\0worktree {root}/off\\0\\0'\n",
            app = repo_path.display(),
            root = fixture.root.display(),
        );
        std::fs::write(&git, script).unwrap();
        std::fs::set_permissions(&git, PermissionsExt::from_mode(0o755)).unwrap();
        let config = json!({ "worktreeRoot": fixture.root.join("worktrees"), "gitPath": git });
        std::fs::write(fixture.paths.config_file(), config.to_string()).unwrap();

        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        let listed: Vec<String> =
            manager.worktrees(&repo.id).into_iter().map(|worktree| worktree.path).collect();
        let [app, real, off] = [repo_path, real, fixture.root.join("off")]
            .map(|path| path.to_str().unwrap().to_owned());
        assert_eq!(listed, [app.clone(), real.clone()]);
        assert_eq!(manager.all_repo_worktree_paths(&repo.id), [app, real, off]);
    }

    #[test]
    fn a_bookmark_is_looked_for_on_the_remote_a_host_would_clone() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let repo = git_repo(&fixture.root, "app");
        sh(&repo, "jj --quiet git init --colocate .");
        let tools = crate::pr::Tools::new(&AppConfig::default(), &resolver());
        let start = |bookmark: &str| {
            let start = StartOnHost::of_bookmark(&tools, repo.to_str().unwrap(), bookmark);
            (start.branch, start.is_on_remote, start.is_pushed)
        };
        let of =
            |branch: &str, on_remote: bool, pushed: bool| (branch.to_owned(), on_remote, pushed);
        assert_eq!(start("topic"), of("topic", false, false), "no remote");
        // The only remote, whatever it is called.
        sh(&repo, "git remote add upstream git@a.test:team/app.git");
        sh(&repo, "git update-ref refs/remotes/upstream/topic HEAD");
        assert_eq!(start("topic"), of("topic", true, true), "only the remote has it");
        assert_eq!(start("topic@upstream"), of("topic", true, true));
        assert_eq!(start("mine"), of("mine", false, false));

        // It is here too, and then gets a commit in another workspace, which
        // git's own branch does not follow.
        sh(&repo, "jj --quiet bookmark set topic -r 'topic@upstream'");
        assert_eq!(start("topic"), of("topic", true, true));
        sh(&repo, "jj --quiet workspace add ../elsewhere");
        let elsewhere = repo.parent().unwrap().join("elsewhere");
        let user = "--config=user.name=t --config=user.email=t@example.com";
        sh(&elsewhere, &format!("jj --quiet {user} new topic -m more"));
        sh(&elsewhere, &format!("jj --quiet {user} bookmark set topic -r @"));
        assert_eq!(start("topic"), of("topic", true, false), "it has more here");
        assert_eq!(start("topic@upstream"), of("topic", true, true), "what was pushed is meant");

        // One of a remote that hosts do not clone.
        sh(&repo, "git remote add origin git@a.test:me/app.git");
        assert_eq!(start("topic@upstream"), of("topic@upstream", false, false));
        assert_eq!(start("topic"), of("topic", false, false));
    }

    #[test]
    fn add_repo_on_jj_repo_includes_default_worktree() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new();
        let mut manager = fixture.manager();

        for (dir_name, init_cmd) in [
            ("jj-colocated", "jj --quiet git init --colocate ."),
            ("jj-noncolocated", "jj --quiet git init --no-colocate ."),
        ] {
            let repo_dir = fixture.root.join(dir_name);
            std::fs::create_dir_all(&repo_dir).unwrap();
            sh(&repo_dir, init_cmd);

            let repo_path = repo_dir.to_str().unwrap();
            let repo = manager.add_repo(repo_path).unwrap();
            assert_eq!(repo.vcs_type, VcsType::Jj);
            // Only one that git can read has a remote for a host to clone.
            let colocated = dir_name == "jj-colocated";
            assert_eq!(repo.can_have_host_worktrees(), colocated, "{dir_name}");
            sh(&repo_dir, "jj --quiet git remote add origin git@a.test:team/app.git");
            assert_eq!(manager.origin_url(repo_path).is_some(), colocated, "{dir_name}");

            let initial = manager.worktrees(&repo.id);
            let initial_summary: Vec<(&str, &str)> =
                initial.iter().map(|w| (w.name.as_str(), w.path.as_str())).collect();
            assert_eq!(
                initial_summary,
                [("default", repo_path)],
                "{dir_name}: newly added jj repository must include its default worktree"
            );

            let created = manager.create_worktree(&repo.id, "feature", None, false).unwrap();
            assert!(Path::new(&created.worktree.path).join(".jj").exists(), "{dir_name}");
            let refreshed = manager.refresh_worktrees(&repo.id);
            let names: Vec<&str> = refreshed.iter().map(|w| w.name.as_str()).collect();
            assert!(
                names.contains(&"default") && names.contains(&created.worktree.name.as_str()),
                "{dir_name}: refreshed jj worktrees should include both default and new workspace: {names:?}"
            );

            // Turned on or off since it was added.
            let turn = if colocated { "disable" } else { "enable" };
            sh(&repo_dir, &format!("jj --quiet git colocation {turn}"));
            manager.refresh_worktrees(&repo.id);
            assert_eq!(manager.repos().last().unwrap().can_have_host_worktrees(), !colocated);
        }
    }

    #[test]
    fn archive_and_create_worktree_errors_hide_git_sign_ins() {
        let fixture = Fixture::new();
        let repo_dir = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_dir.to_str().unwrap()).unwrap();
        let wt = manager.create_worktree(&repo.id, "feature", None, false).unwrap();

        // An archive script sets `core.bare` to an address with a sign-in;
        // the next Git command fails naming that value, and the error shown
        // to the user must hide the sign-in.
        manager
            .save_repo_settings(
                &repo.path,
                &RepoSettings {
                    archive_script: "git config core.bare 'https://build:s3cret@forge.test/repo'"
                        .into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let archive_err =
            manager.archive_worktree_checked(&wt.worktree.id, None, false, None).unwrap_err();
        assert!(
            !archive_err.0.contains("s3cret"),
            "archive error leaked password: {}",
            archive_err.0
        );
        assert!(archive_err.0.contains("https://…@forge.test/repo"), "{}", archive_err.0);

        // `create_worktree_at` (used by fan-out) also hides the sign-in when
        // `git worktree add` fails with the broken config value.
        let base_commit = "1111111111111111111111111111111111111111";
        let create_err = manager
            .create_worktree_at(&repo.id, "contestant-1", "contestant-1", base_commit)
            .unwrap_err();
        assert!(!create_err.0.contains("s3cret"), "create_worktree_at leaked: {}", create_err.0);
        assert!(create_err.0.contains("https://…@forge.test/repo"), "{}", create_err.0);
    }

    #[cfg(unix)]
    #[test]
    fn prepare_worktree_exclusive_stops_earlier_cut_off_script_before_rerunning() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("config"));
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let started = dir.path().join("started");
        let after = dir.path().join("after");

        // Start a long-running prepare script on another thread (simulating a
        // script that kept running after Tempest quit).
        let paths_bg = paths.clone();
        let wt_bg = wt.clone();
        let started_bg = started.clone();
        let after_bg = after.clone();
        let first = std::thread::spawn(move || {
            let script = format!(
                "touch '{}' && sleep 60 && touch '{}'",
                started_bg.display(),
                after_bg.display()
            );
            prepare_worktree_exclusive(&paths_bg, &script, &wt_bg)
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "first script never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // A second prepare call stops the earlier process group before running.
        let ran = dir.path().join("second-ran");
        let res = prepare_worktree_exclusive(&paths, &format!("touch '{}'", ran.display()), &wt);
        assert_eq!(res, Ok(None));
        assert!(ran.exists(), "second script ran after stopping the first");
        let first_res = first.join().unwrap();
        assert!(first_res.is_ok());
        assert!(!after.exists(), "first script was stopped before finishing sleep 60");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_worktree_exclusive_does_not_signal_reused_unrelated_process_group() {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        use std::os::unix::io::AsRawFd;
        use std::os::unix::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("config"));
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();

        // Spawn an unrelated process in its own process group (does NOT hold the lock).
        let mut unrelated = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let unrelated_pgid = unrelated.id();

        // Hold the worktree prepare lock ourselves (simulating a detached
        // descendant in another process group), while recording the unrelated
        // PGID in the lock file (simulating PGID reuse after the original group exited).
        let locks_dir = paths.root().join("linear-prepare-locks");
        std::fs::create_dir_all(&locks_dir).unwrap();
        let key = hex::encode(Sha256::digest(wt.to_string_lossy().as_bytes()));
        let lock_path = locks_dir.join(format!("{key}.lock"));
        let mut held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        write!(held, "{unrelated_pgid}").unwrap();
        held.flush().unwrap();

        let err = prepare_worktree_exclusive(&paths, "true", &wt).unwrap_err();
        assert!(err.contains("could not be stopped"), "{err}");
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "unrelated process group must not be signalled"
        );

        let _ = unrelated.kill();
        let _ = unrelated.wait();
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn create_jj_bookmark_redacts_credentials_from_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_jj = dir.path().join("fake-jj");
        std::fs::write(
            &fake_jj,
            "#!/bin/sh\necho 'cannot open https://alice:sample-password@git.example/repo' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_jj, std::fs::Permissions::from_mode(0o755)).unwrap();

        let warning = create_jj_bookmark(
            Some(fake_jj.to_string_lossy().into_owned()),
            PathResolver::with_search_path(""),
            dir.path(),
            "tem-142",
        )
        .expect("non-zero exit produces a warning");
        assert!(!warning.contains("sample-password"), "credential leaked in warning: {warning}");
        assert!(warning.contains("git.example/repo"), "useful context kept: {warning}");
    }

    #[cfg(unix)]
    #[test]
    fn archive_notices_redact_standalone_credentials_in_names_and_paths() {
        let f = Fixture::new();
        let repo_path = git_repo(&f.root, "app");
        let token = "ghp_0123456789abcdef0123456789abcdef0123";
        let other_token = "ghp_fedcba9876543210fedcba9876543210fedc";
        let branch_token = "ghp_111122223333444455556666777788889999";

        // 1. Nested worktree named after a standalone credential is redacted
        //    in the holds-others refusal.
        let outer = f.root.join(token);
        let nested = outer.join(".claude/worktrees").join(other_token);
        sh(&repo_path, &format!("git worktree add -q -b outer '{}'", outer.display()));
        sh(&repo_path, &format!("git worktree add -q -b nested '{}'", nested.display()));

        let mut mgr = f.manager();
        let repo = mgr.add_repo(repo_path.to_str().unwrap()).unwrap();
        let outer_wt = mgr
            .worktrees(&repo.id)
            .into_iter()
            .find(|wt| Path::new(&wt.path) == outer)
            .expect("outer worktree listed");
        let why = mgr.archive_worktree(&outer_wt.id, false).unwrap_err().0;
        assert!(!why.contains(token), "outer token leaked: {why}");
        assert!(!why.contains(other_token), "nested token leaked: {why}");
        assert!(why.contains(".claude/worktrees/…"), "expected redacted relative path: {why}");

        // Clean up nested worktree so outer can be tested for identity/branch notices.
        let nested_wt = mgr
            .worktrees(&repo.id)
            .into_iter()
            .find(|wt| Path::new(&wt.path) == nested)
            .expect("nested worktree listed");
        mgr.archive_worktree(&nested_wt.id, true).unwrap();

        // 2. Directory-identity mismatch refusal hides the worktree's token name.
        let wrong_identity = crate::fan_out::WorktreeIdentity::capture(&repo_path).unwrap();
        let id_err = mgr
            .prepare_archive_worktree_checked(&outer_wt.id, &wrong_identity, ArchiveScript::Run)
            .unwrap_err();
        let id_msg = VcsError::from(id_err).0;
        assert!(!id_msg.contains(token), "identity error leaked token: {id_msg}");

        // 3. Branch-deletion error hides worktree token and branch token, and
        //    issue-link cleanup error hides both worktree name and path tokens.
        let wt3_path = f.root.join(format!("{token}-branch"));
        sh(&repo_path, &format!("git worktree add -q -b {branch_token} '{}'", wt3_path.display()));
        mgr.refresh_worktrees(&repo.id);
        let wt3 = mgr
            .worktrees(&repo.id)
            .into_iter()
            .find(|wt| Path::new(&wt.path) == wt3_path)
            .expect("wt3 listed");
        // Make the issue-links store path a directory so updating it fails.
        std::fs::create_dir_all(f.paths.issue_links_file()).unwrap();
        // Pass a mismatched expected commit so `provider.delete_branch` fails
        // with `BRANCH_MOVED_ERROR` and formats `branch_delete_error`.
        let archived = mgr
            .archive_worktree_checked(
                &wt3.id,
                Some(&BranchAt {
                    name: branch_token.into(),
                    at: "0123456789abcdef0123456789abcdef01234567".into(),
                }),
                false,
                None,
            )
            .unwrap();
        let branch_err = archived.branch_delete_error.expect("expected branch delete error");
        assert!(branch_err.contains("could not delete"), "{branch_err}");
        assert!(!branch_err.contains(token), "worktree token leaked: {branch_err}");
        assert!(!branch_err.contains(branch_token), "branch token leaked: {branch_err}");
        let link_err = archived.issue_link_error.expect("expected issue link error");
        assert!(!link_err.contains(token), "issue link error leaked token: {link_err}");

        // 4. Stale-branch notice hides both worktree and branch tokens.
        sh(&outer, "git checkout -q --detach");
        let archived = mgr
            .archive_worktree_checked(
                &outer_wt.id,
                Some(&BranchAt {
                    name: branch_token.into(),
                    at: "0123456789abcdef0123456789abcdef01234567".into(),
                }),
                true,
                None,
            )
            .unwrap();
        let stale_err = archived.branch_delete_error.expect("expected stale branch notice");
        assert!(stale_err.contains("no longer exclusively on it"), "{stale_err}");
        assert!(!stale_err.contains(token), "stale notice leaked worktree token: {stale_err}");
        assert!(!stale_err.contains(branch_token), "stale notice leaked branch token: {stale_err}");

        // 5. Ordinary `@` branch names (such as `release@nightly`) are preserved
        //    verbatim rather than treated as path sign-ins, while bare passwords
        //    identified by the worktree path are redacted in both stale-branch
        //    and branch-deletion notices.
        assert_eq!(display_branch_name("release@nightly", &[]), "release@nightly");
        assert_eq!(display_branch_name(branch_token, &[]), "…");

        let signed_parent = f.root.join("alice:orchid-7429@forge.test");
        std::fs::create_dir_all(&signed_parent).unwrap();
        let signed_stale = signed_parent.join("topic-stale");
        sh(&repo_path, &format!("git worktree add -q -b orchid-7429 '{}'", signed_stale.display()));
        sh(&signed_stale, "git checkout -q --detach");
        let signed_fail = signed_parent.join("topic-fail");
        sh(&repo_path, &format!("git worktree add -q '{}' orchid-7429", signed_fail.display()));
        mgr.refresh_worktrees(&repo.id);
        let stale_wt = mgr
            .worktrees(&repo.id)
            .into_iter()
            .find(|wt| Path::new(&wt.path) == signed_stale)
            .expect("signed stale worktree listed");
        let archived = mgr
            .archive_worktree_checked(
                &stale_wt.id,
                Some(&BranchAt {
                    name: "orchid-7429".into(),
                    at: "0123456789abcdef0123456789abcdef01234567".into(),
                }),
                true,
                None,
            )
            .unwrap();
        let stale_msg = archived.branch_delete_error.expect("expected stale notice");
        assert!(
            !stale_msg.contains("orchid-7429") && !stale_msg.contains("alice"),
            "password leaked in stale notice: {stale_msg}"
        );

        let fail_wt = mgr
            .worktrees(&repo.id)
            .into_iter()
            .find(|wt| Path::new(&wt.path) == signed_fail)
            .expect("signed fail worktree listed");
        let archived = mgr
            .archive_worktree_checked(
                &fail_wt.id,
                Some(&BranchAt {
                    name: "orchid-7429".into(),
                    at: "0123456789abcdef0123456789abcdef01234567".into(),
                }),
                true,
                None,
            )
            .unwrap();
        let fail_msg = archived.branch_delete_error.expect("expected branch delete error");
        assert!(
            !fail_msg.contains("orchid-7429") && !fail_msg.contains("alice"),
            "password leaked in branch delete error: {fail_msg}"
        );
    }
}
