//! Moving a local Git worktree's work to an SSH host and carrying its agent on there.
//!
//! Pure domain logic with no UI or herdr-core dependency:
//! - Preflight inspection of the local Git worktree and the linked checkout on the host
//! - Explicit-refspec, non-force Git push (with optional explicit WIP commit)
//! - Host worktree creation via [`crate::host_worktrees::create_worktree`] and HEAD verification
//! - Structured hand-off prompt generation for starting a fresh agent on the host
//! - Persistence of "moved to host" markers in `moved-worktrees.json`

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::agents::claude_project_dir_name;
use crate::config::{Paths, write_atomic};
use crate::host_helpers::validate_remote_session_id;
use crate::host_worktrees::{self, HostRunner, NETWORK, NewHostWorktree, QUICK, SLOW, same_remote};
use crate::hosts::{self, ListedHostWorktree};
use crate::worktree::is_valid_worktree_name;
use crate::worktree_include::WORKTREE_INCLUDE_FILE;

/// Maximum local transcript size inspected on this Mac for hand-off prompt extraction (50 MiB).
const MAX_LOCAL_TRANSCRIPT_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum characters kept for the last user prompt in a hand-off prompt.
const MAX_HANDOFF_PROMPT_CHARS: usize = 2_000;
/// Maximum characters kept for the last assistant summary in a hand-off prompt.
const MAX_HANDOFF_SUMMARY_CHARS: usize = 1_500;

/// Record persisted in `moved-worktrees.json` marking a local worktree as moved to a host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MovedWorktreeRecord {
    /// Local worktree path on this Mac.
    pub local_path: String,
    /// Host machine name (herdr-core machine name).
    pub machine: String,
    /// Absolute path of the worktree on the host.
    pub host_path: String,
    /// Branch that was moved.
    pub branch: String,
    /// Full 40-char commit SHA pushed and verified on the host.
    pub commit: String,
    /// Local remote name the branch was pushed to.
    pub remote: String,
    /// ISO-8601 timestamp when the move completed.
    pub moved_at: String,
    /// How the agent was carried on (`exact_resume`, `handoff`, or `none`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_carry: Option<String>,
}

impl MovedWorktreeRecord {
    /// The `ssh://<machine><host_path>` worktree path Tempest uses for the host folder.
    pub fn host_worktree_path(&self) -> Option<String> {
        hosts::host_path(&self.machine, &self.host_path)
    }
}

/// Persisted map of local worktrees that have been moved to SSH hosts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MovedWorktreesStore {
    pub records: BTreeMap<String, MovedWorktreeRecord>,
}

fn store_file(paths: &Paths) -> PathBuf {
    paths.root().join("moved-worktrees.json")
}

impl MovedWorktreesStore {
    pub fn load(paths: &Paths) -> Self {
        let mut store: Self = fs::read(store_file(paths))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        store.records.retain(|k, v| {
            !k.is_empty()
                && v.local_path == *k
                && hosts::host_path(&v.machine, &v.host_path).is_some()
        });
        store
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&store_file(paths), text.as_bytes())
    }

    pub fn get(&self, local_path: &str) -> Option<&MovedWorktreeRecord> {
        self.records.get(local_path)
    }

    pub fn set(&mut self, record: MovedWorktreeRecord) {
        self.records.insert(record.local_path.clone(), record);
    }

    pub fn remove(&mut self, local_path: &str) -> bool {
        self.records.remove(local_path).is_some()
    }

    /// Migrate a moved marker if the local worktree directory is renamed.
    pub fn rename_local(&mut self, old_path: &str, new_path: &str) -> bool {
        let Some(mut record) = self.records.remove(old_path) else {
            return false;
        };
        record.local_path = new_path.to_owned();
        self.records.insert(new_path.to_owned(), record);
        true
    }

    /// Remove markers pointing at a forgotten SSH host.
    pub fn remove_machine(&mut self, machine: &str) -> bool {
        let before = self.records.len();
        self.records.retain(|_, rec| rec.machine != machine);
        self.records.len() != before
    }
}

/// One dirty file in the local worktree reported by `git status --porcelain=v1 -z -uall`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyFile {
    /// Two-character porcelain status (e.g. `" M"`, `"A "`, `"??"`).
    pub status: String,
    pub path: String,
}

/// How the local branch compares to the remote branch before pushing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushSummary {
    /// The remote does not have `refs/remotes/<remote>/<branch>` yet.
    NewRemoteBranch,
    /// Local branch is `ahead` commits ahead of `<remote>/<branch>` (and 0 behind).
    Ahead(usize),
    /// Local branch matches `<remote>/<branch>`.
    UpToDate,
    /// Local branch has diverged from `<remote>/<branch>` (non-fast-forward push will be rejected).
    Diverged { ahead: usize, behind: usize },
}

/// What was inspected on this Mac for a local Git worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalMoveInspect {
    /// Local branch name (`refs/heads/<branch>`), or `None` for detached HEAD.
    pub branch: Option<String>,
    /// Repository default branch (`origin/HEAD`, `main`, or `master`).
    pub default_branch: String,
    /// Current `HEAD` commit SHA, or `None` for an unborn branch.
    pub head_commit: Option<String>,
    /// Uncommitted tracked and untracked (non-ignored) files.
    pub dirty_files: Vec<DirtyFile>,
    /// Configured remotes `(name, configured_url)`.
    pub remotes: Vec<(String, String)>,
    /// Branch's configured `branch.<branch>.remote`, if any.
    pub branch_remote: Option<String>,
    /// Whether `.worktreeinclude` exists in the repository root.
    pub has_worktree_include: bool,
    /// Up to 5 recent `git log --oneline` entries for the hand-off prompt.
    pub recent_commits: Vec<String>,
}

/// A remote shared between the local repository and the host's linked checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedRemote {
    pub local_name: String,
    pub host_name: String,
    pub normalized: String,
    pub local_url: String,
    /// Default branch on the shared remote (e.g. `main`), if `refs/remotes/<local_name>/HEAD` is set.
    pub remote_default_branch: Option<String>,
}

/// An existing worktree on the host that already has the target branch checked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingHostWorktree {
    pub path: String,
    pub branch: String,
    pub head_commit: Option<String>,
    pub uncommitted_count: usize,
}

/// What was inspected on the target SSH host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMoveInspect {
    pub shared_remote: Option<SharedRemote>,
    pub push_summary: Option<PushSummary>,
    pub existing_worktree: Option<ExistingHostWorktree>,
    /// Worktree directory name to create under `~/tempest/worktrees/<slug>/<name>`.
    pub worktree_name: String,
    /// Destination absolute path on the host.
    pub dest_path: String,
    /// Remote account `$HOME` on the host.
    pub remote_home: String,
    /// Host checkout's `origin` URL, if any.
    pub repo_origin: Option<String>,
}

/// Plain-English reasons a move cannot start yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveBlocker {
    NotGitRepository,
    HostOutOfReach { machine: String },
    RepoNotLinked { machine: String },
    DetachedHead,
    UnbornBranch,
    DefaultBranch { branch: String },
    NoSharedRemote { branch: String, machine: String },
    DirtyWorktree { count: usize },
    AgentBusy { summary: String, needs_permission: bool },
    MoveAlreadyInFlight,
    ExistingHostWorktreeConflict { path: String, reason: String },
}

impl MoveBlocker {
    pub fn message(&self) -> String {
        match self {
            Self::NotGitRepository => {
                "Only local Git worktrees can be moved to an SSH host in this version.".to_owned()
            }
            Self::HostOutOfReach { machine } => {
                format!("Host '{machine}' is out of reach. Reconnect to it before moving.")
            }
            Self::RepoNotLinked { machine } => format!(
                "This repository is not linked to a checkout on '{machine}'. Open or clone its checkout on '{machine}' first."
            ),
            Self::DetachedHead => {
                "This worktree has a detached HEAD. Check out a branch before moving it to a host."
                    .to_owned()
            }
            Self::UnbornBranch => {
                "This branch has no commits yet. Make an initial commit before moving it to a host."
                    .to_owned()
            }
            Self::DefaultBranch { branch } => format!(
                "The default branch ('{branch}') cannot be moved to a host. Switch to or create a feature branch first."
            ),
            Self::NoSharedRemote { branch, machine } => format!(
                "Branch '{branch}' has no Git remote shared with the checkout on '{machine}'."
            ),
            Self::DirtyWorktree { count } => format!(
                "This worktree has {count} uncommitted {}. Commit first, or check the option below to create a work-in-progress commit on this branch and push it.",
                if *count == 1 { "change" } else { "changes" }
            ),
            Self::AgentBusy { summary, needs_permission } => {
                if *needs_permission {
                    format!(
                        "{summary} is waiting at a permission prompt. Wait for it to finish rather than interrupting it."
                    )
                } else {
                    format!(
                        "{summary} is mid-turn. Wait for it to finish rather than interrupting it."
                    )
                }
            }
            Self::MoveAlreadyInFlight => {
                "This worktree is already being moved to an SSH host.".to_owned()
            }
            Self::ExistingHostWorktreeConflict { path, reason } => {
                format!("Existing host worktree at {path} cannot be reused: {reason}")
            }
        }
    }
}

/// Run local `git` with `GIT_TERMINAL_PROMPT=0` and `stdin=null`.
fn run_local_git(cwd: &Path, args: &[&str]) -> Result<(Option<i32>, Vec<u8>, String), String> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "color.ui=never"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    let out = cmd.output().map_err(|error| format!("Could not run git: {error}"))?;
    Ok((out.status.code(), out.stdout, String::from_utf8_lossy(&out.stderr).into_owned()))
}

fn run_local_git_ok(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let (code, stdout, stderr) = run_local_git(cwd, args)?;
    if code == Some(0) {
        return Ok(String::from_utf8_lossy(&stdout).into_owned());
    }
    let reason = if stderr.trim().is_empty() {
        String::from_utf8_lossy(&stdout).trim().to_owned()
    } else {
        stderr.trim().to_owned()
    };
    let sub = args.first().copied().unwrap_or_default();
    Err(if reason.is_empty() { format!("git {sub} failed") } else { reason })
}

fn local_ref_exists(cwd: &Path, full_ref: &str) -> Result<bool, String> {
    let (code, _, stderr) = run_local_git(cwd, &["show-ref", "--verify", "--quiet", full_ref])?;
    match code {
        Some(0) => Ok(true),
        Some(1) if stderr.trim().is_empty() => Ok(false),
        _ => Err(format!("git show-ref failed for {full_ref}: {}", stderr.trim())),
    }
}

fn is_valid_branch_ref(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.chars().any(|c| c.is_control() || " ~^:?*[\\".contains(c))
}

fn is_commit_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse `git status --porcelain=v1 -z -uall` bytes into [`DirtyFile`] entries.
pub fn parse_porcelain_z(raw: &[u8]) -> Vec<DirtyFile> {
    let mut files = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&entry[..2]).into_owned();
        // Skip the single space between XY and path.
        if entry[2] != b' ' {
            continue;
        }
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        // Renames/copies emit a second NUL-terminated path (the source path).
        let is_rename_or_copy = matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C');
        if is_rename_or_copy {
            let _ = parts.next();
        }
        if !path.is_empty() {
            files.push(DirtyFile { status, path });
        }
    }
    files
}

fn detect_remote_default_branch(cwd: &Path, remote: &str) -> Option<String> {
    let sym = format!("refs/remotes/{remote}/HEAD");
    let (code, stdout, _) = run_local_git(cwd, &["symbolic-ref", "-q", &sym]).ok()?;
    if code != Some(0) {
        return None;
    }
    let text = String::from_utf8_lossy(&stdout);
    let target = text.trim();
    let prefix = format!("refs/remotes/{remote}/");
    let branch = target.strip_prefix(&prefix).filter(|b| !b.is_empty())?;
    local_ref_exists(cwd, target).ok().filter(|exists| *exists)?;
    Some(branch.to_owned())
}

/// Detect the repository's default branch, matching `GitProvider::default_branch`.
pub fn detect_default_branch(local_repo: &Path) -> Result<String, String> {
    if let Some(branch) = detect_remote_default_branch(local_repo, "origin") {
        return Ok(branch);
    }
    if local_ref_exists(local_repo, "refs/heads/main")? {
        return Ok("main".to_owned());
    }
    if local_ref_exists(local_repo, "refs/heads/master")? {
        return Ok("master".to_owned());
    }
    // Fall back to whatever branch the main checkout currently has, else "main".
    let (code, stdout, _) = run_local_git(local_repo, &["symbolic-ref", "-q", "HEAD"])?;
    if code == Some(0) {
        let text = String::from_utf8_lossy(&stdout);
        if let Some(branch) = text.trim().strip_prefix("refs/heads/").filter(|b| !b.is_empty()) {
            return Ok(branch.to_owned());
        }
    }
    Ok("main".to_owned())
}

fn local_remotes(cwd: &Path) -> Result<Vec<(String, String)>, String> {
    let names = run_local_git_ok(cwd, &["remote"])?;
    let mut out = Vec::new();
    for name in names.lines().map(str::trim).filter(|n| !n.is_empty()) {
        // Read configured URL (not insteadOf-rewritten) so both machines compare the same address.
        let (code, stdout, _) =
            run_local_git(cwd, &["config", "--get", &format!("remote.{name}.url")])?;
        if code == Some(0) {
            let url =
                String::from_utf8_lossy(&stdout).lines().next().unwrap_or("").trim().to_owned();
            if !url.is_empty() {
                out.push((name.to_owned(), url));
            }
        }
    }
    Ok(out)
}

/// Inspect a local Git worktree before moving it to a host.
pub fn inspect_local(local_worktree: &Path, local_repo: &Path) -> Result<LocalMoveInspect, String> {
    let (code, stdout, stderr) = run_local_git(local_worktree, &["symbolic-ref", "-q", "HEAD"])?;
    let branch = match code {
        Some(0) => {
            let text = std::str::from_utf8(&stdout)
                .map_err(|_| "Branch name is not valid UTF-8".to_owned())?;
            text.trim().strip_prefix("refs/heads/").filter(|b| !b.is_empty()).map(str::to_owned)
        }
        Some(1) if stderr.trim().is_empty() => None,
        _ => return Err(format!("Could not read current branch: {}", stderr.trim())),
    };

    let default_branch = detect_default_branch(local_repo)?;

    let (head_code, head_out, _) =
        run_local_git(local_worktree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let head_commit = if head_code == Some(0) {
        let sha = String::from_utf8_lossy(&head_out).trim().to_owned();
        is_commit_sha(&sha).then_some(sha)
    } else {
        None
    };

    let (st_code, st_out, st_err) =
        run_local_git(local_worktree, &["status", "--porcelain=v1", "-z", "-uall"])?;
    if st_code != Some(0) {
        return Err(format!("Could not check git status: {}", st_err.trim()));
    }
    let dirty_files = parse_porcelain_z(&st_out);

    let remotes = local_remotes(local_worktree)?;
    let branch_remote = branch.as_deref().and_then(|b| {
        let (c, out, _) =
            run_local_git(local_worktree, &["config", "--get", &format!("branch.{b}.remote")])
                .ok()?;
        (c == Some(0))
            .then(|| String::from_utf8_lossy(&out).trim().to_owned())
            .filter(|r| !r.is_empty())
    });

    let recent_commits = if head_commit.is_some() {
        run_local_git_ok(local_worktree, &["log", "-n", "5", "--oneline"])
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let has_worktree_include = local_repo.join(WORKTREE_INCLUDE_FILE).is_file();

    Ok(LocalMoveInspect {
        branch,
        default_branch,
        head_commit,
        dirty_files,
        remotes,
        branch_remote,
        has_worktree_include,
        recent_commits,
    })
}

/// Compare local `HEAD` against `refs/remotes/<local_remote>/<branch>` to summarize what will push.
pub fn compute_push_summary(
    local_worktree: &Path,
    local_remote: &str,
    branch: &str,
) -> PushSummary {
    let remote_ref = format!("refs/remotes/{local_remote}/{branch}");
    if !local_ref_exists(local_worktree, &remote_ref).unwrap_or(false) {
        return PushSummary::NewRemoteBranch;
    }
    let range = format!("{remote_ref}...HEAD");
    let Ok(out) =
        run_local_git_ok(local_worktree, &["rev-list", "--left-right", "--count", &range])
    else {
        return PushSummary::NewRemoteBranch;
    };
    let mut parts = out.split_whitespace();
    let behind = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let ahead = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    match (ahead, behind) {
        (0, 0) => PushSummary::UpToDate,
        (a, 0) => PushSummary::Ahead(a),
        (a, b) => PushSummary::Diverged { ahead: a, behind: b },
    }
}

fn host_remotes(runner: &dyn HostRunner, host_repo: &str) -> Result<Vec<(String, String)>, String> {
    let names = runner.run(&["git", "remote"], Some(host_repo), QUICK)?;
    if !names.succeeded() {
        return Err(format!("Could not list remotes on host: {}", names.reason()));
    }
    let mut out = Vec::new();
    for name in names.stdout.lines().map(str::trim).filter(|n| !n.is_empty()) {
        let cfg = runner.run(
            &["git", "config", "--get", &format!("remote.{name}.url")],
            Some(host_repo),
            QUICK,
        )?;
        if cfg.succeeded() {
            let url = cfg.stdout.lines().next().unwrap_or("").trim().to_owned();
            if !url.is_empty() {
                out.push((name.to_owned(), url));
            }
        }
    }
    Ok(out)
}

/// Find a remote shared between `local_remotes` and `host_remotes`.
/// Prefers `branch_remote` if shared, then `origin`, then the first shared remote.
pub fn find_shared_remote(
    local_worktree: &Path,
    local_remotes: &[(String, String)],
    branch_remote: Option<&str>,
    host_remotes: &[(String, String)],
) -> Option<SharedRemote> {
    let mut ordered_local: Vec<&(String, String)> = Vec::with_capacity(local_remotes.len());
    if let Some(pref) = branch_remote
        && let Some(item) = local_remotes.iter().find(|(n, _)| n == pref)
    {
        ordered_local.push(item);
    }
    if let Some(origin) = local_remotes.iter().find(|(n, _)| n == "origin")
        && !ordered_local.iter().any(|(n, _)| n == "origin")
    {
        ordered_local.push(origin);
    }
    for item in local_remotes {
        if !ordered_local.iter().any(|(n, _)| n == &item.0) {
            ordered_local.push(item);
        }
    }

    for (local_name, local_url) in ordered_local {
        let Some(norm) = host_worktrees::normalize_remote_url(local_url) else {
            continue;
        };
        // Prefer host's `origin` on ties, otherwise first matching host remote.
        let host_match = host_remotes
            .iter()
            .find(|(hn, hu)| hn == "origin" && same_remote(local_url, hu))
            .or_else(|| host_remotes.iter().find(|(_, hu)| same_remote(local_url, hu)));
        if let Some((host_name, _)) = host_match {
            let remote_default_branch = detect_remote_default_branch(local_worktree, local_name);
            return Some(SharedRemote {
                local_name: local_name.clone(),
                host_name: host_name.clone(),
                normalized: norm,
                local_url: local_url.clone(),
                remote_default_branch,
            });
        }
    }
    None
}

/// Sanitize a worktree name for creation on the host, picking a free `-2`, `-3` suffix if
/// another branch already occupies that destination path.
fn pick_host_worktree_name(
    home: &str,
    host_repo: &str,
    preferred: &str,
    listed: &[ListedHostWorktree],
) -> (String, String) {
    let base: String = preferred
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    let base = if is_valid_worktree_name(&base) { base } else { "moved-worktree".to_owned() };
    let mut candidate = base.clone();
    let mut n = 2u32;
    loop {
        let dest = host_worktrees::worktree_dest(home, host_repo, &candidate);
        if !listed.iter().any(|w| w.path == dest) {
            return (candidate, dest);
        }
        candidate = format!("{base}-{n}");
        n += 1;
    }
}

/// Inspect the target host checkout to resolve the shared remote, destination path,
/// and whether a host worktree already exists on the target branch.
pub fn inspect_host(
    runner: &dyn HostRunner,
    host_repo: &str,
    local_worktree: &Path,
    local_worktree_name: &str,
    local: &LocalMoveInspect,
) -> Result<HostMoveInspect, String> {
    let probe =
        host_worktrees::probe_repo(runner, host_repo)?.filter(|p| p.main == host_repo).ok_or_else(
            || format!("{host_repo} is not a Git repository's main checkout on the host"),
        )?;
    let h_remotes = host_remotes(runner, host_repo)?;
    let shared_remote = find_shared_remote(
        local_worktree,
        &local.remotes,
        local.branch_remote.as_deref(),
        &h_remotes,
    );
    let push_summary = match (&shared_remote, &local.branch) {
        (Some(shared), Some(branch)) => {
            Some(compute_push_summary(local_worktree, &shared.local_name, branch))
        }
        _ => None,
    };
    let home = host_worktrees::home_dir(runner)?;
    let listed = host_worktrees::list_worktrees(runner, host_repo)?;
    let existing_worktree = if let Some(branch) = local.branch.as_deref() {
        if let Some(found) = listed.iter().find(|w| w.branch.as_deref() == Some(branch)) {
            let head_out = runner.run(
                &["git", "rev-parse", "--verify", "HEAD^{commit}"],
                Some(&found.path),
                QUICK,
            )?;
            let head_commit = if head_out.succeeded() {
                let sha = head_out.stdout.trim().to_owned();
                is_commit_sha(&sha).then_some(sha)
            } else {
                None
            };
            let uncommitted_count = host_worktrees::uncommitted_count(runner, &found.path)?;
            Some(ExistingHostWorktree {
                path: found.path.clone(),
                branch: branch.to_owned(),
                head_commit,
                uncommitted_count,
            })
        } else {
            None
        }
    } else {
        None
    };

    let (worktree_name, dest_path) = if let Some(existing) = &existing_worktree {
        let name = existing
            .path
            .rsplit('/')
            .find(|p| !p.is_empty())
            .unwrap_or(local_worktree_name)
            .to_owned();
        (name, existing.path.clone())
    } else {
        pick_host_worktree_name(&home, host_repo, local_worktree_name, &listed)
    };

    Ok(HostMoveInspect {
        shared_remote,
        push_summary,
        existing_worktree,
        worktree_name,
        dest_path,
        remote_home: home,
        repo_origin: probe.origin,
    })
}

/// Inputs for [`evaluate_blockers`].
pub struct PreflightCheck<'a> {
    pub machine: &'a str,
    pub host_connected: bool,
    pub host_repo_linked: bool,
    pub in_flight: bool,
    pub local: &'a LocalMoveInspect,
    pub host: Option<&'a HostMoveInspect>,
    pub commit_wip: bool,
    pub busy_agent: Option<(String, bool)>,
}

/// Evaluate all preflight blockers for moving a local worktree to a host.
pub fn evaluate_blockers(check: PreflightCheck<'_>) -> Vec<MoveBlocker> {
    let PreflightCheck {
        machine,
        host_connected,
        host_repo_linked,
        in_flight,
        local,
        host,
        commit_wip,
        busy_agent,
    } = check;
    let mut blockers = Vec::new();
    if in_flight {
        blockers.push(MoveBlocker::MoveAlreadyInFlight);
    }
    if !host_connected {
        blockers.push(MoveBlocker::HostOutOfReach { machine: machine.to_owned() });
    }
    if !host_repo_linked {
        blockers.push(MoveBlocker::RepoNotLinked { machine: machine.to_owned() });
    }
    match local.branch.as_deref() {
        None => blockers.push(MoveBlocker::DetachedHead),
        Some(branch) => {
            if local.head_commit.is_none() {
                blockers.push(MoveBlocker::UnbornBranch);
            }
            let remote_default = host
                .and_then(|h| h.shared_remote.as_ref())
                .and_then(|s| s.remote_default_branch.as_deref());
            if branch == local.default_branch || remote_default == Some(branch) {
                blockers.push(MoveBlocker::DefaultBranch { branch: branch.to_owned() });
            }
            if let Some(host_info) = host {
                if host_info.shared_remote.is_none() {
                    blockers.push(MoveBlocker::NoSharedRemote {
                        branch: branch.to_owned(),
                        machine: machine.to_owned(),
                    });
                }
                if let Some(existing) = &host_info.existing_worktree
                    && existing.uncommitted_count > 0
                {
                    blockers.push(MoveBlocker::ExistingHostWorktreeConflict {
                        path: existing.path.clone(),
                        reason: format!(
                            "it has {} uncommitted {}",
                            existing.uncommitted_count,
                            if existing.uncommitted_count == 1 { "change" } else { "changes" }
                        ),
                    });
                }
            }
        }
    }
    if !local.dirty_files.is_empty() && !commit_wip {
        blockers.push(MoveBlocker::DirtyWorktree { count: local.dirty_files.len() });
    }
    if let Some((summary, needs_permission)) = busy_agent {
        blockers.push(MoveBlocker::AgentBusy { summary, needs_permission });
    }
    blockers
}

/// Result of the local commit (optional WIP) + explicit-refspec push step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalPushResult {
    pub branch: String,
    pub commit: String,
    pub remote: String,
    pub created_wip_commit: bool,
}

/// Detailed error from a move step, explicitly reporting what was and was not done
/// so the user can retry/resume or cleanly abandon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveStepError {
    pub message: String,
    pub created_wip_commit: bool,
    pub pushed_branch: Option<(String, String, String)>, // (remote, branch, commit)
    pub created_host_worktree: Option<String>,
}

impl MoveStepError {
    pub fn describe(&self) -> String {
        let mut lines = vec![self.message.clone()];
        let mut done = Vec::new();
        if self.created_wip_commit {
            done.push("Created a work-in-progress commit locally on this branch.".to_owned());
        }
        if let Some((remote, branch, commit)) = &self.pushed_branch {
            let short = &commit[..commit.len().min(8)];
            done.push(format!(
                "Pushed '{branch}' ({short}) to '{remote}' (it remains on the remote)."
            ));
        }
        if let Some(wt) = &self.created_host_worktree {
            done.push(format!("Created host worktree at {wt}."));
        }
        if !done.is_empty() {
            lines.push(String::new());
            lines.push("Completed before the error:".to_owned());
            for item in done {
                lines.push(format!("• {item}"));
            }
        }
        lines.push("Your local worktree and local agent were left untouched.".to_owned());
        lines.join("\n")
    }
}

/// Step 2: Re-verify branch safety, optionally create an explicit WIP commit, and push
/// using an explicit refspec (`refs/heads/<branch>:refs/heads/<branch>`) with
/// `push.default=nothing` and NEVER `--force`.
pub fn prepare_and_push_local(
    local_worktree: &Path,
    local_repo: &Path,
    expected_branch: &str,
    local_remote: &str,
    remote_default_branch: Option<&str>,
    machine: &str,
    commit_wip: bool,
) -> Result<LocalPushResult, Box<MoveStepError>> {
    let fail = |message: String, wip: bool| {
        Box::new(MoveStepError {
            message,
            created_wip_commit: wip,
            pushed_branch: None,
            created_host_worktree: None,
        })
    };

    if !is_valid_branch_ref(expected_branch) {
        return Err(fail(format!("'{expected_branch}' is not a valid branch name."), false));
    }

    let current = inspect_local(local_worktree, local_repo).map_err(|e| fail(e, false))?;
    if current.branch.as_deref() != Some(expected_branch) {
        return Err(fail(
            format!(
                "Worktree branch changed before pushing (expected '{expected_branch}', found {}).",
                current.branch.as_deref().unwrap_or("detached HEAD")
            ),
            false,
        ));
    }
    if expected_branch == current.default_branch || remote_default_branch == Some(expected_branch) {
        return Err(fail(format!("Refusing to push default branch '{expected_branch}'."), false));
    }
    if current.head_commit.is_none() {
        return Err(fail("Refusing to push an unborn branch with no commits.".to_owned(), false));
    }

    let mut created_wip_commit = false;
    if !current.dirty_files.is_empty() {
        if !commit_wip {
            return Err(fail(
                format!(
                    "Worktree has {} uncommitted changes. Commit them first or choose the WIP commit option.",
                    current.dirty_files.len()
                ),
                false,
            ));
        }
        run_local_git_ok(local_worktree, &["add", "-A"])
            .map_err(|e| fail(format!("Failed to stage uncommitted changes: {e}"), false))?;
        let msg = format!("WIP: move worktree to {machine}");
        run_local_git_ok(local_worktree, &["commit", "-m", &msg])
            .map_err(|e| fail(format!("Failed to create work-in-progress commit: {e}"), false))?;
        created_wip_commit = true;

        // Verify the tree is now clean.
        let (_, st_out, _) =
            run_local_git(local_worktree, &["status", "--porcelain=v1", "-z", "-uall"])
                .map_err(|e| fail(e, true))?;
        if !parse_porcelain_z(&st_out).is_empty() {
            return Err(fail(
                "Uncommitted changes remain after creating the WIP commit.".to_owned(),
                true,
            ));
        }
    }

    let commit = run_local_git_ok(local_worktree, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|e| fail(format!("Could not resolve HEAD commit: {e}"), created_wip_commit))?
        .trim()
        .to_owned();
    if !is_commit_sha(&commit) {
        return Err(fail(format!("Unexpected HEAD commit SHA: '{commit}'"), created_wip_commit));
    }

    // Explicit refspec, push.default=nothing, never force-push.
    let refspec = format!("refs/heads/{expected_branch}:refs/heads/{expected_branch}");
    run_local_git_ok(
        local_worktree,
        &["-c", "push.default=nothing", "push", "--", local_remote, &refspec],
    )
    .map_err(|e| {
        fail(
            format!("Git push of '{expected_branch}' to '{local_remote}' failed:\n{e}"),
            created_wip_commit,
        )
    })?;

    Ok(LocalPushResult {
        branch: expected_branch.to_owned(),
        commit,
        remote: local_remote.to_owned(),
        created_wip_commit,
    })
}

/// Outcome of Step 3: creating (or reusing) the host worktree and verifying its HEAD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostWorktreeSetup {
    pub host_worktree_path: String,
    pub created_new: bool,
    pub head_commit: String,
    pub warnings: Vec<String>,
    pub prepare_error: Option<String>,
    pub listed: Vec<ListedHostWorktree>,
}

fn host_rev_parse_commit(
    runner: &dyn HostRunner,
    cwd: &str,
    rev: &str,
) -> Result<Option<String>, String> {
    let out =
        runner.run(&["git", "rev-parse", "--verify", "--end-of-options", rev], Some(cwd), QUICK)?;
    if !out.succeeded() {
        return Ok(None);
    }
    let sha = out.stdout.trim().to_owned();
    Ok(is_commit_sha(&sha).then_some(sha))
}

fn host_is_ancestor(
    runner: &dyn HostRunner,
    cwd: &str,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, String> {
    let out = runner.run(
        &["git", "merge-base", "--is-ancestor", ancestor, descendant],
        Some(cwd),
        QUICK,
    )?;
    Ok(out.code == Some(0))
}

/// Step 3: Fetch on the host, create the worktree via [`host_worktrees::create_worktree`]
/// (or reuse a clean existing worktree for the same branch on retry), verify HEAD ==
/// `push.commit`, and run the repository prepare script.
pub fn setup_host_worktree(
    runner: &dyn HostRunner,
    host_repo: &str,
    host_remote: &str,
    worktree_name: &str,
    push: &LocalPushResult,
    prepare_script: Option<&str>,
) -> Result<HostWorktreeSetup, Box<MoveStepError>> {
    let make_err = |message: String, created_wt: Option<String>| {
        Box::new(MoveStepError {
            message,
            created_wip_commit: push.created_wip_commit,
            pushed_branch: Some((push.remote.clone(), push.branch.clone(), push.commit.clone())),
            created_host_worktree: created_wt,
        })
    };

    // 1. Fetch the shared remote on the host so the pushed commit is present there.
    let fetched = runner
        .run(&["git", "fetch", "--prune", "--", host_remote], Some(host_repo), NETWORK)
        .map_err(|e| {
            make_err(format!("Could not reach host to fetch '{host_remote}': {e}"), None)
        })?;
    if !fetched.succeeded() {
        return Err(make_err(
            format!("Host failed to fetch '{host_remote}':\n{}", fetched.reason()),
            None,
        ));
    }

    // 2. Confirm the remote tracking ref on the host matches the pushed commit.
    let remote_ref = format!("refs/remotes/{host_remote}/{}", push.branch);
    let remote_sha = host_rev_parse_commit(runner, host_repo, &format!("{remote_ref}^{{commit}}"))
        .map_err(|e| make_err(format!("Could not read fetched ref on host: {e}"), None))?;
    if remote_sha.as_deref() != Some(push.commit.as_str()) {
        return Err(make_err(
            format!(
                "Host fetched '{host_remote}/{}' at {}, which does not match pushed commit {}.",
                push.branch,
                remote_sha.as_deref().unwrap_or("<missing>"),
                push.commit
            ),
            None,
        ));
    }

    // 3. Check if a worktree on the host already has this branch checked out (resuming a retry).
    let listed_before = host_worktrees::list_worktrees(runner, host_repo)
        .map_err(|e| make_err(format!("Could not list worktrees on host: {e}"), None))?;

    let (host_worktree_path, created_new, warnings) = if let Some(existing) =
        listed_before.iter().find(|w| w.branch.as_deref() == Some(&push.branch))
    {
        let dirty = host_worktrees::uncommitted_count(runner, &existing.path)
            .map_err(|e| make_err(format!("Could not check existing host worktree: {e}"), None))?;
        if dirty > 0 {
            return Err(make_err(
                format!(
                    "Host worktree {} already has '{}' checked out with {dirty} uncommitted changes.",
                    existing.path, push.branch
                ),
                None,
            ));
        }
        let current_head =
            host_rev_parse_commit(runner, &existing.path, "HEAD^{commit}").map_err(|e| {
                make_err(format!("Could not inspect existing host worktree HEAD: {e}"), None)
            })?;
        if current_head.as_deref() != Some(push.commit.as_str()) {
            let can_ff = current_head
                .as_deref()
                .map(|sha| host_is_ancestor(runner, &existing.path, sha, &push.commit))
                .transpose()
                .map_err(|e| make_err(e, None))?
                .unwrap_or(false);
            if !can_ff {
                return Err(make_err(
                    format!(
                        "Host worktree {} on '{}' is at {}, which diverged from pushed commit {}.",
                        existing.path,
                        push.branch,
                        current_head.as_deref().unwrap_or("<none>"),
                        push.commit
                    ),
                    None,
                ));
            }
            let ff = runner
                .run(&["git", "merge", "--ff-only", "--", &push.commit], Some(&existing.path), SLOW)
                .map_err(|e| {
                    make_err(format!("Could not fast-forward host worktree: {e}"), None)
                })?;
            if !ff.succeeded() {
                return Err(make_err(
                    format!(
                        "Could not fast-forward host worktree {}: {}",
                        existing.path,
                        ff.reason()
                    ),
                    None,
                ));
            }
        }
        (existing.path.clone(), false, Vec::new())
    } else {
        // If an unattached local branch with this name exists on the host, ensure it
        // fast-forwards cleanly to the pushed commit (never discard unpushed host commits).
        let local_ref = format!("refs/heads/{}", push.branch);
        let existing_local =
            host_rev_parse_commit(runner, host_repo, &format!("{local_ref}^{{commit}}"))
                .map_err(|e| make_err(format!("Could not inspect host branch: {e}"), None))?;
        if let Some(local_sha) = existing_local {
            if local_sha != push.commit {
                let is_anc = host_is_ancestor(runner, host_repo, &local_sha, &push.commit)
                    .map_err(|e| make_err(e, None))?;
                if !is_anc {
                    return Err(make_err(
                        format!(
                            "Branch '{}' already exists on the host at {} with commits not in pushed commit {}.",
                            push.branch, local_sha, push.commit
                        ),
                        None,
                    ));
                }
                let moved = runner
                    .run(
                        &["git", "branch", "-f", "--", &push.branch, &push.commit],
                        Some(host_repo),
                        QUICK,
                    )
                    .map_err(|e| make_err(format!("Could not update host branch: {e}"), None))?;
                if !moved.succeeded() {
                    return Err(make_err(
                        format!(
                            "Could not fast-forward host branch '{}': {}",
                            push.branch,
                            moved.reason()
                        ),
                        None,
                    ));
                }
            }
        } else if host_remote != "origin" {
            // `create_worktree` fetches `origin` and runs `git worktree add <dest> <branch>`.
            // Pre-create the tracking branch pointing at `<host_remote>/<branch>` so non-origin
            // shared remotes resolve unambiguously inside `create_worktree`.
            let created_branch = runner
                .run(
                    &["git", "branch", "--track", "--", &push.branch, &remote_ref],
                    Some(host_repo),
                    QUICK,
                )
                .map_err(|e| {
                    make_err(format!("Could not create tracking branch on host: {e}"), None)
                })?;
            if !created_branch.succeeded() {
                return Err(make_err(
                    format!(
                        "Could not create tracking branch '{}' on host: {}",
                        push.branch,
                        created_branch.reason()
                    ),
                    None,
                ));
            }
        }

        let created = host_worktrees::create_worktree(
            runner,
            &NewHostWorktree {
                repo: host_repo,
                name: worktree_name,
                branch: Some(&push.branch),
                use_existing_branch: true,
            },
        )
        .map_err(|e| make_err(format!("Could not create worktree on host:\n{e}"), None))?;
        (created.path, true, created.warnings)
    };

    // 4. Verify the host worktree's HEAD equals the pushed commit BEFORE running anything else.
    let host_head =
        host_rev_parse_commit(runner, &host_worktree_path, "HEAD^{commit}").map_err(|e| {
            make_err(
                format!("Could not verify HEAD in host worktree {host_worktree_path}: {e}"),
                created_new.then(|| host_worktree_path.clone()),
            )
        })?;
    if host_head.as_deref() != Some(push.commit.as_str()) {
        return Err(make_err(
            format!(
                "Host worktree HEAD ({}) does not match pushed commit ({}). Stopped before starting the agent.",
                host_head.as_deref().unwrap_or("<missing>"),
                push.commit
            ),
            created_new.then(|| host_worktree_path.clone()),
        ));
    }

    // 5. Run the repository's prepare script on a newly created worktree.
    let prepare_error = if created_new {
        match prepare_script.filter(|s| !s.trim().is_empty()) {
            Some(script) => {
                match host_worktrees::run_prepare_script(runner, script, &host_worktree_path) {
                    Ok(failed) => failed,
                    Err(error) => Some(format!("The prepare script could not be run: {error}")),
                }
            }
            None => None,
        }
    } else {
        None
    };

    let listed = host_worktrees::list_worktrees(runner, host_repo)
        .map_err(|e| {
            make_err(
                format!("Worktree was created at {host_worktree_path}, but listing host worktrees failed: {e}"),
                created_new.then(|| host_worktree_path.clone()),
            )
        })?;

    Ok(HostWorktreeSetup {
        host_worktree_path,
        created_new,
        head_commit: push.commit.clone(),
        warnings,
        prepare_error,
        listed,
    })
}

/// Cleanly remove a host worktree created during a failed or abandoned move.
pub fn abandon_host_worktree(
    runner: &dyn HostRunner,
    host_repo: &str,
    host_worktree_path: &str,
) -> Result<(), String> {
    host_worktrees::remove_worktree(runner, host_repo, host_worktree_path, true, None).map(|_| ())
}

// --- Local transcript lookup (read-only on this Mac for hand-off context) ---

fn verify_local_transcript(expected_root: &Path, candidate: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(expected_root).ok()?;
    let meta = fs::symlink_metadata(candidate).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_LOCAL_TRANSCRIPT_BYTES {
        return None;
    }
    let canon = fs::canonicalize(candidate).ok()?;
    canon.starts_with(&root).then_some(canon)
}

/// Locate a local Claude session transcript under `claude_dir/projects` for hand-off context.
pub fn find_local_claude_transcript(
    claude_dir: &Path,
    worktree_path: &str,
    session_id: &str,
) -> Option<PathBuf> {
    let id = validate_remote_session_id("claude", session_id)?;
    let projects = claude_dir.join("projects");
    let filename = format!("{id}.jsonl");
    let direct = projects.join(claude_project_dir_name(worktree_path)).join(&filename);
    if let Some(found) = verify_local_transcript(&projects, &direct) {
        return Some(found);
    }
    let entries = fs::read_dir(&projects).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join(&filename);
        if let Some(found) = verify_local_transcript(&projects, &candidate) {
            return Some(found);
        }
    }
    None
}

/// Validate a local Pi session transcript file under `pi_sessions_dir` for hand-off context.
pub fn validate_local_pi_transcript(
    pi_sessions_dir: &Path,
    transcript_path: &Path,
) -> Option<PathBuf> {
    let name = transcript_path.file_name()?.to_str()?;
    let safe = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.contains("..")
        && name.ends_with(".jsonl")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    safe.then(|| verify_local_transcript(pi_sessions_dir, transcript_path)).flatten()
}

// --- Hand-off prompt construction ---

/// Context Tempest knows when building a hand-off prompt for a fresh agent on the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HandoffContext {
    pub repo_name: String,
    pub machine: String,
    pub branch: String,
    pub commit: String,
    pub remote: String,
    pub created_wip_commit: bool,
    pub previous_agent_kind: Option<String>,
    pub last_user_request: Option<String>,
    pub last_assistant_summary: Option<String>,
    pub recent_commits: Vec<String>,
}

fn truncate_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Build the hand-off prompt Tempest sends to a fresh agent on the host when exact session
/// resume is not used.
pub fn build_handoff_prompt(ctx: &HandoffContext) -> String {
    let short_sha = &ctx.commit[..ctx.commit.len().min(10)];
    let mut sections = vec![format!(
        "This worktree was moved from the user's Mac to the SSH host '{}' to continue work here.",
        ctx.machine
    )];

    let mut state_lines = vec![
        format!("- Repository: {}", ctx.repo_name),
        format!("- Branch: {}", ctx.branch),
        format!("- Checked-out commit: {} (pushed to '{}')", short_sha, ctx.remote),
    ];
    if ctx.created_wip_commit {
        state_lines.push(
            "- Note: HEAD is a work-in-progress commit created during the move to capture uncommitted changes from the Mac."
                .to_owned(),
        );
    }
    if let Some(kind) = &ctx.previous_agent_kind {
        state_lines.push(format!("- Continuing from a local {kind} session."));
    }
    sections.push(format!("Current state:\n{}", state_lines.join("\n")));

    if let Some(req) = ctx.last_user_request.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!(
            "Last user request from the Mac session:\n{}",
            truncate_chars(req, MAX_HANDOFF_PROMPT_CHARS)
        ));
    }

    if let Some(summary) =
        ctx.last_assistant_summary.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        sections.push(format!(
            "Where the previous agent left off:\n{}",
            truncate_chars(summary, MAX_HANDOFF_SUMMARY_CHARS)
        ));
    }

    if !ctx.recent_commits.is_empty() {
        let commits = ctx
            .recent_commits
            .iter()
            .take(5)
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("Recent commits on this branch:\n{commits}"));
    }

    sections.push(
        "Inspect `git status` and `git log -n 5` to orient yourself, then pick up where things left off."
            .to_owned(),
    );
    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Local test runner with an isolated `HOME` (just like `host_worktrees::tests::Scratch`).
    struct Scratch {
        home: String,
        fail_next: std::cell::RefCell<Option<String>>,
    }

    impl Scratch {
        fn new(home: String) -> Self {
            Self { home, fail_next: std::cell::RefCell::new(None) }
        }
    }

    impl HostRunner for Scratch {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            _within: Duration,
        ) -> Result<host_worktrees::RunOutput, String> {
            if let Some(err) = self.fail_next.borrow_mut().take() {
                return Err(err);
            }
            let (program, arguments) = argv.split_first().ok_or("Nothing to run")?;
            let mut command = Command::new(program);
            command
                .args(arguments)
                .env("HOME", &self.home)
                .env("GIT_CONFIG_GLOBAL", format!("{}/.gitconfig", self.home))
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null());
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let out = command.output().map_err(|error| error.to_string())?;
            Ok(host_worktrees::RunOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            })
        }
    }

    fn run_sh(cwd: &Path, script: &str, home: Option<&Path>) {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .current_dir(cwd)
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdin(Stdio::null());
        if let Some(home) = home {
            cmd.env("HOME", home);
            cmd.env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"));
        } else {
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "script failed: {script}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        bare: PathBuf,
        local_repo: PathBuf,
        local_wt: PathBuf,
        host_home: PathBuf,
        host_repo: PathBuf,
        runner: Scratch,
    }

    fn make_fixture(branch: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let bare = root.join("remote.git");
        let local_repo = root.join("local-repo");
        let local_wt = root.join("worktrees").join(branch);
        let host_home = root.join("host-home");
        fs::create_dir_all(&local_repo).unwrap();
        fs::create_dir_all(&host_home).unwrap();
        fs::create_dir_all(root.join("worktrees")).unwrap();

        let shared_url = "git@example.test:team/app.git";
        // Seed bare remote with `main` and a `.gitignore` ignoring `.env`.
        run_sh(
            &local_repo,
            "git init -q -b main && printf '.env\\n' > .gitignore && echo base > README.md \
             && git add .gitignore README.md && git commit -q -m initial",
            None,
        );
        run_sh(
            &root,
            &format!("git clone -q --bare {} {}", local_repo.display(), bare.display()),
            None,
        );
        // Point local_repo's `origin` at shared_url with repo-local insteadOf -> bare.
        run_sh(
            &local_repo,
            &format!(
                "git remote add origin {shared_url} \
                 && git config url.{}/.insteadOf {shared_url} \
                 && git fetch -q origin \
                 && git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main",
                bare.display()
            ),
            None,
        );
        // Configure host_home/.gitconfig insteadOf -> bare, and clone on host.
        fs::write(
            host_home.join(".gitconfig"),
            format!("[url \"{}/\"]\n\tinsteadOf = {shared_url}\n", bare.display()),
        )
        .unwrap();
        let host_repo = host_home.join("tempest/repos/app");
        fs::create_dir_all(host_repo.parent().unwrap()).unwrap();
        run_sh(
            &host_home,
            &format!("git clone -q {shared_url} {}", host_repo.display()),
            Some(&host_home),
        );

        // Create local feature worktree (or use local_repo when testing default branch).
        let actual_wt = if branch == "main" {
            local_repo.clone()
        } else {
            run_sh(
                &local_repo,
                &format!("git worktree add -q -b {branch} {}", local_wt.display()),
                None,
            );
            run_sh(
                &local_wt,
                "echo feature > feat.txt && git add feat.txt && git commit -q -m 'add feature'",
                None,
            );
            local_wt
        };

        let runner = Scratch::new(host_home.to_string_lossy().into_owned());
        Fixture { _dir: dir, bare, local_repo, local_wt: actual_wt, host_home, host_repo, runner }
    }

    #[test]
    fn default_branch_is_refused_in_preflight_and_push() {
        let fx = make_fixture("main");
        let local = inspect_local(&fx.local_wt, &fx.local_repo).unwrap();
        let host = inspect_host(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            &fx.local_wt,
            "local-repo",
            &local,
        )
        .unwrap();
        let blockers = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local,
            host: Some(&host),
            commit_wip: false,
            busy_agent: None,
        });
        assert!(
            blockers
                .iter()
                .any(|b| matches!(b, MoveBlocker::DefaultBranch { branch } if branch == "main"))
        );

        let err = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "main",
            "origin",
            Some("main"),
            "box",
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("default branch"));
        assert!(err.pushed_branch.is_none());
    }

    #[test]
    fn dirty_tree_refused_unless_wip_opted_in_and_ignored_env_never_committed() {
        let fx = make_fixture("feat-dirty");
        // Write a tracked modification, an untracked file, and a gitignored secret `.env`.
        fs::write(fx.local_wt.join("feat.txt"), "edited\n").unwrap();
        fs::write(fx.local_wt.join("new.txt"), "untracked\n").unwrap();
        fs::write(fx.local_wt.join(".env"), "SECRET=do-not-leak\n").unwrap();

        let local = inspect_local(&fx.local_wt, &fx.local_repo).unwrap();
        assert_eq!(local.dirty_files.len(), 2);
        assert!(local.dirty_files.iter().all(|f| f.path != ".env"));

        let host = inspect_host(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            &fx.local_wt,
            "feat-dirty",
            &local,
        )
        .unwrap();
        // Without commit_wip -> blocked.
        let blockers = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local,
            host: Some(&host),
            commit_wip: false,
            busy_agent: None,
        });
        assert!(blockers.iter().any(|b| matches!(b, MoveBlocker::DirtyWorktree { count: 2 })));
        let err = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "feat-dirty",
            "origin",
            Some("main"),
            "box",
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("uncommitted"));
        assert!(!err.created_wip_commit);
        assert!(err.pushed_branch.is_none());

        // With explicit commit_wip -> commits tracked + untracked (NOT .env), pushes, creates host wt.
        let blockers_wip = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local,
            host: Some(&host),
            commit_wip: true,
            busy_agent: None,
        });
        assert!(blockers_wip.is_empty(), "{blockers_wip:?}");

        let pushed = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "feat-dirty",
            "origin",
            Some("main"),
            "box",
            true,
        )
        .unwrap();
        assert!(pushed.created_wip_commit);

        let setup = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            &host.worktree_name,
            &pushed,
            Some("echo prepared > .prepared-marker"),
        )
        .unwrap();
        assert!(setup.created_new);
        assert_eq!(setup.head_commit, pushed.commit);
        assert!(setup.prepare_error.is_none());
        let host_wt = PathBuf::from(&setup.host_worktree_path);
        assert_eq!(fs::read_to_string(host_wt.join("feat.txt")).unwrap(), "edited\n");
        assert_eq!(fs::read_to_string(host_wt.join("new.txt")).unwrap(), "untracked\n");
        assert!(host_wt.join(".prepared-marker").exists());
        // Ignored secret file MUST NOT exist on the host!
        assert!(!host_wt.join(".env").exists());
    }

    #[test]
    fn push_default_tracking_to_main_never_pushes_to_main() {
        let fx = make_fixture("feat-track");
        // Configure the hazardous `push.default = tracking` with upstream set to origin/main!
        run_sh(
            &fx.local_wt,
            "git config push.default tracking \
             && git config branch.feat-track.remote origin \
             && git config branch.feat-track.merge refs/heads/main",
            None,
        );
        let main_before = run_local_git_ok(&fx.bare, &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();

        let pushed = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "feat-track",
            "origin",
            Some("main"),
            "box",
            false,
        )
        .unwrap();

        let main_after = run_local_git_ok(&fx.bare, &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();
        let feat_after = run_local_git_ok(&fx.bare, &["rev-parse", "refs/heads/feat-track"])
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(main_before, main_after, "main must never move");
        assert_eq!(feat_after, pushed.commit);
    }

    #[test]
    fn non_fast_forward_push_is_rejected_never_forced() {
        let fx = make_fixture("feat-rej");
        // Push an unrelated commit to refs/heads/feat-rej on the bare remote first.
        let other = fx.host_home.join("other-clone");
        run_sh(
            &fx.host_home,
            &format!(
                "git clone -q git@example.test:team/app.git {} \
                 && cd {} && git checkout -q -b feat-rej \
                 && echo conflict > conflict.txt && git add conflict.txt \
                 && git commit -q -m remote-commit && git push -q origin feat-rej:feat-rej",
                other.display(),
                other.display()
            ),
            Some(&fx.host_home),
        );

        let err = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "feat-rej",
            "origin",
            Some("main"),
            "box",
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("Git push"));
        assert!(err.pushed_branch.is_none());
    }

    #[test]
    fn host_unreachable_mid_move_and_resume_then_abandon() {
        let fx = make_fixture("feat-resume");
        let pushed = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "feat-resume",
            "origin",
            Some("main"),
            "box",
            false,
        )
        .unwrap();

        // Simulate host dropping right as fetch starts.
        *fx.runner.fail_next.borrow_mut() = Some("box is out of reach".to_owned());
        let err = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-resume",
            &pushed,
            None,
        )
        .unwrap_err();
        assert!(err.pushed_branch.is_some());
        assert!(err.created_host_worktree.is_none());
        let described = err.describe();
        assert!(described.contains("remains on the remote"), "{described}");
        assert!(described.contains("left untouched"), "{described}");

        // Retry once host is back: succeeds!
        let setup1 = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-resume",
            &pushed,
            None,
        )
        .unwrap();
        assert!(setup1.created_new);
        assert_eq!(setup1.head_commit, pushed.commit);

        // Resuming again reuses the existing clean host worktree at the same HEAD.
        let setup2 = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-resume",
            &pushed,
            None,
        )
        .unwrap();
        assert!(!setup2.created_new);
        assert_eq!(setup2.host_worktree_path, setup1.host_worktree_path);

        // Abandoning removes the host worktree cleanly while keeping local worktree intact.
        abandon_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            &setup1.host_worktree_path,
        )
        .unwrap();
        assert!(!Path::new(&setup1.host_worktree_path).exists());
        assert!(fx.local_wt.join("feat.txt").exists());
    }

    #[test]
    fn host_head_mismatch_is_detected_before_going_on() {
        let fx = make_fixture("feat-mismatch");
        let pushed = prepare_and_push_local(
            &fx.local_wt,
            &fx.local_repo,
            "feat-mismatch",
            "origin",
            Some("main"),
            "box",
            false,
        )
        .unwrap();

        // Forge a mismatched expected commit SHA (e.g. main's commit) to exercise HEAD check.
        let main_sha = run_local_git_ok(&fx.bare, &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();
        let fake_push = LocalPushResult { commit: main_sha, ..pushed.clone() };
        let err = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-mismatch",
            &fake_push,
            None,
        )
        .unwrap_err();
        assert!(err.message.contains("does not match pushed commit"), "{}", err.message);
    }

    #[test]
    fn no_shared_remote_refused_including_local_path_remotes() {
        let fx = make_fixture("feat-noremote");
        run_sh(&fx.local_repo, "git remote set-url origin /tmp/local-only.git", None);
        let local = inspect_local(&fx.local_wt, &fx.local_repo).unwrap();
        let host = inspect_host(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            &fx.local_wt,
            "feat-noremote",
            &local,
        )
        .unwrap();
        assert!(host.shared_remote.is_none());
        let blockers = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local,
            host: Some(&host),
            commit_wip: false,
            busy_agent: None,
        });
        assert!(blockers.iter().any(|b| matches!(b, MoveBlocker::NoSharedRemote { .. })));
    }

    #[test]
    fn moved_worktrees_store_roundtrips_renames_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let mut store = MovedWorktreesStore::default();
        store.set(MovedWorktreeRecord {
            local_path: "/local/wt".into(),
            machine: "box".into(),
            host_path: "/srv/wt".into(),
            branch: "feat".into(),
            commit: "a".repeat(40),
            remote: "origin".into(),
            moved_at: "2026-12-05T00:00:00Z".into(),
            agent_carry: Some("handoff".into()),
        });
        store.save(&paths).unwrap();
        let mut loaded = MovedWorktreesStore::load(&paths);
        assert_eq!(loaded, store);
        assert_eq!(
            loaded.get("/local/wt").unwrap().host_worktree_path().as_deref(),
            Some("ssh://box/srv/wt")
        );
        assert!(loaded.rename_local("/local/wt", "/local/wt2"));
        assert!(loaded.get("/local/wt").is_none());
        assert_eq!(loaded.get("/local/wt2").unwrap().local_path, "/local/wt2");
        assert!(loaded.remove_machine("box"));
        assert!(loaded.records.is_empty());
    }

    #[test]
    fn handoff_prompt_includes_branch_commit_request_and_status() {
        let prompt = build_handoff_prompt(&HandoffContext {
            repo_name: "app".into(),
            machine: "box".into(),
            branch: "feat-x".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            remote: "origin".into(),
            created_wip_commit: true,
            previous_agent_kind: Some("codex".into()),
            last_user_request: Some("Fix the retry backoff".into()),
            last_assistant_summary: Some("Added exponential backoff tests".into()),
            recent_commits: vec!["0123456 WIP: move worktree to box".into()],
        });
        assert!(prompt.contains("moved from the user's Mac to the SSH host 'box'"));
        assert!(prompt.contains("Branch: feat-x"));
        assert!(prompt.contains("0123456789"));
        assert!(prompt.contains("work-in-progress commit"));
        assert!(prompt.contains("Fix the retry backoff"));
        assert!(prompt.contains("Added exponential backoff tests"));
    }
}
