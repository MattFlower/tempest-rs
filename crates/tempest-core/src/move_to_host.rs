//! Moving a local Git worktree's work to an SSH host and carrying its agent on there.
//!
//! Pure domain logic with no UI or herdr-core dependency:
//! - Preflight inspection of the local Git worktree and the linked checkout on the host
//! - Effective push/fetch remote matching (respecting `pushurl`, `insteadOf`, `pushInsteadOf`,
//!   case-sensitive repository paths, non-default ports, and pinning against chained rewrites)
//! - Live advertised remote `HEAD` resolution (fail-closed default-branch protection)
//! - Isolated-index WIP tree construction (`GIT_INDEX_FILE` + literal byte-preserving paths +
//!   exact `tree_oid` binding + atomic `commit-tree` / `update-ref`), refusing force-staged
//!   ignored files while preserving the user's index
//! - Explicit-refspec, non-force, `--no-follow-tags` Git push bound to the approved destination
//! - Host worktree creation via [`crate::host_worktrees::create_worktree`] (claiming existing
//!   branches through `git worktree add` before fast-forwarding with `--no-overwrite-ignore`),
//!   prepare-script gating, post-prepare branch & HEAD verification, and identity-checked
//!   non-force abandonment
//! - Opt-in `0600` transcript transfer over `machine.exec` stdin (with ancestor symlink refusal
//!   and SHA-256 verification) for agents with proved cross-machine exact resume (Claude Code
//!   and Pi), and structured hand-off prompt generation for all other cases
//! - Persistence of "moved to host" markers in `moved-worktrees.json`

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::agents::claude_project_dir_name;
use crate::config::{Paths, write_atomic};
use crate::host_helpers::validate_remote_session_id;
use crate::host_worktrees::{
    self, HostRemoval, HostRunner, NETWORK, NewHostWorktree, QUICK, SLOW, Source,
};
use crate::hosts::{self, HostListing, ListedHostWorktree};
use crate::url_utils::percent_decode;
use crate::worktree::is_valid_worktree_name;
use crate::worktree_include::WORKTREE_INCLUDE_FILE;

/// Maximum local/transferred transcript size (50 MiB).
pub const MAX_TRANSCRIPT_BYTES: u64 = 50 * 1024 * 1024;
/// Raw bytes streamed per `machine.exec` stdin chunk (4 MiB, well below herdr-core's 8 MiB cap).
const UPLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024;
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
    /// Full commit SHA (40-char SHA-1 or 64-char SHA-256) pushed and verified on the host.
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

    pub fn save(&self, paths: &Paths) -> io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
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
/// Preserves raw byte paths so non-UTF-8 filenames and literal pathspec metacharacters
/// are handled without lossy conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyFile {
    /// Two-character porcelain status (e.g. `" M"`, `"A "`, `"??"`).
    pub status: String,
    /// Display path for UI presentation.
    pub path: String,
    /// Exact raw path bytes from `git status -z`.
    pub raw_path: Vec<u8>,
    /// Exact raw source path bytes for staged renames/copies.
    pub raw_orig_path: Option<Vec<u8>>,
}

/// Exact reviewed snapshot of uncommitted files in the local worktree, cryptographically
/// bound to an isolated-index Git tree OID (`tree_oid`) so WIP publication can NEVER commit
/// unreviewed edits or concurrently staged files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtySnapshot {
    pub files: Vec<DirtyFile>,
    /// Hex SHA-256 digest of porcelain status, staged index entries, and worktree file contents.
    pub fingerprint: String,
    /// Hex SHA-256 digest of the worktree's real `.git/index` bytes at snapshot time so WIP
    /// finalization never overwrites independently staged index changes.
    pub index_sha256: Option<String>,
    /// Exact Git tree object ID computed in an isolated temporary index from these reviewed files.
    pub tree_oid: Option<String>,
    /// Dirty or force-staged paths that match `.gitignore` / exclude rules (e.g. `git add -f .env`).
    /// WIP publication is refused whenever this list is non-empty.
    pub dirty_ignored_paths: Vec<String>,
}

/// A configured local remote and ALL of its effective push destinations (after resolving
/// `remote.<name>.pushurl`, `url.<base>.insteadOf`, and `url.<base>.pushInsteadOf`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalRemote {
    pub name: String,
    pub push_urls: Vec<String>,
}

/// How the local branch compares to the remote branch before pushing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushSummary {
    /// The remote does not have `refs/heads/<branch>` yet.
    NewRemoteBranch,
    /// Local branch is `ahead` commits ahead of the remote branch (and 0 behind).
    Ahead(usize),
    /// Local branch matches the remote branch.
    UpToDate,
    /// Local branch has diverged from the remote branch (non-fast-forward push will be rejected).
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
    /// Reviewed snapshot of uncommitted tracked and untracked (non-ignored) files.
    pub dirty_snapshot: DirtySnapshot,
    /// Configured local remotes with their effective push destinations.
    pub remotes: Vec<LocalRemote>,
    /// Branch's configured `branch.<branch>.remote`, if any.
    pub branch_remote: Option<String>,
    /// Whether `.worktreeinclude` exists in the repository root.
    pub has_worktree_include: bool,
    /// Up to 5 recent `git log --oneline` entries for the hand-off prompt.
    pub recent_commits: Vec<String>,
}

/// A remote shared between the local repository's effective push destination(s) and
/// the host's effective fetch destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedRemote {
    pub local_name: String,
    pub host_name: String,
    /// Strict normalized endpoint (`host[:nondefault_port]/CaseSensitivePath`).
    pub normalized: String,
    /// Exact approved effective push URL verified for `local_name`.
    pub approved_push_url: String,
    /// Live advertised default branch from `git ls-remote --symref <approved_push_url> HEAD`.
    pub remote_default_branch: Option<String>,
    /// Why live advertised remote `HEAD` could not be resolved (blocks fail-closed).
    pub remote_default_error: Option<String>,
}

/// An existing worktree on the host that already has the target branch checked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingHostWorktree {
    pub path: String,
    pub branch: String,
    pub head_commit: Option<String>,
    pub uncommitted_count: usize,
}

/// Identity of a host worktree created during an attempted move, used to verify
/// abandonment safely without ever force-deleting unrelated, advanced, or modified contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedHostWorktree {
    pub host_repo: String,
    pub path: String,
    pub branch: String,
    pub expected_head: String,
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
    /// Host user's `$HOME` observed during preflight (disclosed and re-verified on upload).
    pub remote_home: String,
    /// Host checkout's `origin` URL, if any.
    pub repo_origin: Option<String>,
    /// Reason `python3` 3.6+ is unavailable on this host (if any); when `Some`, exact
    /// transcript resume is greyed out in the Move dialog with this explanation.
    pub python3_unavailable_reason: Option<String>,
    /// Resolved `omlx-cli` / `omlx` path on this host, if installed.
    pub omlx_cli_path: Option<String>,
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
    RemoteDefaultBranchUnknown { remote: String, reason: String },
    NoSharedRemote { branch: String, machine: String },
    DirtyWorktree { count: usize },
    TrackedOrStagedIgnoredFiles { paths: Vec<String> },
    AgentBusy { summary: String, needs_permission: bool },
    MoveAlreadyInFlight,
    ExistingHostWorktreeConflict { path: String, reason: String },
    OmlxUnavailableOnHost { machine: String, agent_name: String },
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
            Self::RemoteDefaultBranchUnknown { remote, reason } => format!(
                "Could not verify the default branch on remote '{remote}' ({reason}). Moving is blocked so the server's default branch cannot be pushed by mistake."
            ),
            Self::NoSharedRemote { branch, machine } => format!(
                "Branch '{branch}' has no Git remote whose effective push destination matches the checkout on '{machine}'."
            ),
            Self::DirtyWorktree { count } => format!(
                "This worktree has {count} uncommitted {}. Commit first, or check the option below to create a work-in-progress commit on this branch and push it.",
                if *count == 1 { "change" } else { "changes" }
            ),
            Self::TrackedOrStagedIgnoredFiles { paths } => format!(
                "Ignored paths are staged or modified in Git ({}). Unstage or handle them before using the WIP commit option so ignored files such as .env are never committed automatically.",
                paths.join(", ")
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
            Self::OmlxUnavailableOnHost { machine, agent_name } => format!(
                "oMLX was not found on '{machine}'. Check the option above to continue without oMLX (using {machine}'s ordinary {agent_name} provider), or choose another host."
            ),
        }
    }
}

/// Strictly normalize a network Git remote URL for push/fetch endpoint comparison:
/// - Rejects local filesystem paths and `file://` URLs
/// - Lowercases DNS hostnames while **preserving case-sensitive repository paths**
/// - Distinguishes non-default ports (stripping only scheme default ports: ssh 22, https 443,
///   http 80, git 9418)
pub fn normalize_remote_endpoint(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control) {
        return None;
    }
    let (host_key, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if scheme == "file" || scheme.is_empty() {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
            let (host, port) = split_host_port(hostport)?;
            let default_port = match scheme.as_str() {
                "ssh" | "git+ssh" | "ssh+git" => Some("22"),
                "https" => Some("443"),
                "http" => Some("80"),
                "git" => Some("9418"),
                _ => None,
            };
            let host_lower = host.to_ascii_lowercase();
            let key = match port {
                Some(p) if Some(p) != default_port => format!("{host_lower}:{p}"),
                _ => host_lower,
            };
            (key, path)
        }
        None => {
            // SCP form: `[user@]host:path` (default SSH port 22). Reject local paths & drive letters.
            let (authority, path) = url.split_once(':')?;
            if authority.contains('/') || authority.len() < 2 {
                return None;
            }
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            if host.is_empty() || host.contains('/') {
                return None;
            }
            (host.to_ascii_lowercase(), path)
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    if host_key.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("{host_key}/{path}"))
}

/// Whether two remotes' addresses lead to the same repository on the same
/// server. Stricter than [`host_worktrees::same_remote`]: another port can be
/// another server, and paths that differ in case, or start in the homes of
/// different users, other repositories.
pub fn same_endpoint(a: &str, b: &str) -> bool {
    let leads_to = |url| Some((normalize_remote_endpoint(url)?, home_started_from(url)));
    leads_to(a).is_some_and(|a| leads_to(b) == Some(a))
}

/// Whose home on the server the path of an ssh address starts from, if it does:
/// `alice` for `alice@host:app.git`, and nobody's name where it gives none. None
/// for `git` too: that is how forges are reached, where the path says it all.
fn home_started_from(url: &str) -> Option<&str> {
    let url = url.trim();
    // `~` alone is the home of who asks, `~team` that of `team`.
    let first_is_home = |path: &str| path.split('/').next() == Some("~");
    let (authority, from_home) = match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            let from_home = first_is_home(&percent_decode(path));
            (authority, from_home && crate::redact::is_over_ssh(scheme))
        }
        None => {
            let (authority, path) = url.split_once(':')?;
            (authority, first_is_home(path) || !path.starts_with(['/', '~']))
        }
    };
    let sign_in = authority.rsplit_once('@').map_or("", |(sign_in, _)| sign_in);
    let user = sign_in.split_once(':').map_or(sign_in, |(user, _)| user);
    (from_home && user != "git").then_some(user)
}

fn split_host_port(hostport: &str) -> Option<(&str, Option<&str>)> {
    if hostport.is_empty() {
        return None;
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        let bracketed = &hostport[..addr.len() + 2];
        if tail.is_empty() {
            return Some((bracketed, None));
        }
        let port = tail.strip_prefix(':')?;
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some((bracketed, Some(port)));
    }
    if let Some((host, port)) = hostport.rsplit_once(':')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        if host.is_empty() {
            return None;
        }
        return Some((host, Some(port)));
    }
    Some((hostport, None))
}

fn raw_bytes_to_path(raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(OsStr::from_bytes(raw))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(raw).into_owned())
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
    let out = cmd.output().map_err(|error| {
        format!(
            "Could not run git: {}",
            crate::redact::without_secrets_in_output(&error.to_string())
        )
    })?;
    Ok((
        out.status.code(),
        out.stdout,
        crate::redact::without_secrets_in_output(&String::from_utf8_lossy(&out.stderr)),
    ))
}

fn run_local_git_os<I, S>(
    cwd: &Path,
    args: I,
    index_override: Option<&Path>,
) -> Result<(Option<i32>, Vec<u8>, String), String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    cmd.args(["-c", "color.ui=never"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    if let Some(idx) = index_override {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    let out = cmd.output().map_err(|error| {
        format!(
            "Could not run git: {}",
            crate::redact::without_secrets_in_output(&error.to_string())
        )
    })?;
    Ok((
        out.status.code(),
        out.stdout,
        crate::redact::without_secrets_in_output(&String::from_utf8_lossy(&out.stderr)),
    ))
}

fn run_local_git_ok(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let (code, stdout, stderr) = run_local_git(cwd, args)?;
    if code == Some(0) {
        return Ok(String::from_utf8_lossy(&stdout).into_owned());
    }
    let reason = if stderr.trim().is_empty() {
        crate::redact::without_secrets_in_output(&String::from_utf8_lossy(&stdout))
            .trim()
            .to_owned()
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

/// Accept both SHA-1 (40 hex chars) and SHA-256 (64 hex chars) Git object IDs.
fn is_commit_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse `git status --porcelain=v1 -z -uall` bytes into [`DirtyFile`] entries,
/// keeping exact raw path bytes intact.
pub fn parse_porcelain_z(raw: &[u8]) -> Vec<DirtyFile> {
    let mut files = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let status = String::from_utf8_lossy(&entry[..2]).into_owned();
        let raw_path = entry[3..].to_vec();
        let path = String::from_utf8_lossy(&raw_path).into_owned();
        let is_rename_or_copy = matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C');
        let raw_orig_path = if is_rename_or_copy {
            parts.next().filter(|p| !p.is_empty()).map(|p| p.to_vec())
        } else {
            None
        };
        if !raw_path.is_empty() {
            files.push(DirtyFile { status, path, raw_path, raw_orig_path });
        }
    }
    files
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Resolve the absolute path to the worktree's real Git index file.
fn real_git_index_path(local_worktree: &Path) -> Result<PathBuf, String> {
    let real_index_str = run_local_git_ok(local_worktree, &["rev-parse", "--git-path", "index"])?;
    let real_index_rel = PathBuf::from(real_index_str.trim());
    Ok(if real_index_rel.is_absolute() {
        real_index_rel
    } else {
        local_worktree.join(real_index_rel)
    })
}

/// SHA-256 digest of a file's exact bytes (or `None` if the file does not exist).
fn file_sha256(path: &Path) -> Result<Option<String>, String> {
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Could not read {}: {e}", path.display())),
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) => return Err(format!("Could not hash {}: {e}", path.display())),
        }
    }
    Ok(Some(hex_encode(&hasher.finalize())))
}

/// Guard removing our temporary isolated index file (or Git `index.lock`) on drop unless disarmed.
struct TempIndexGuard {
    path: PathBuf,
    armed: bool,
}
impl TempIndexGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Build the exact candidate Git tree for `files` inside an isolated temporary `GIT_INDEX_FILE`
/// (copying the worktree's current index so the user's real index is never modified).
/// Uses `git update-index` with literal raw byte paths — never invokes Git pathspec magic and
/// preserves already-staged renames (`git mv`) cleanly.
fn build_isolated_wip_tree(local_worktree: &Path, files: &[DirtyFile]) -> Result<String, String> {
    let real_index = real_git_index_path(local_worktree)?;
    let tmp_name = format!("tempest-wip-index-{}.idx", uuid::Uuid::new_v4());
    let tmp_path = std::env::temp_dir().join(tmp_name);
    let _guard = TempIndexGuard::new(tmp_path.clone());

    if real_index.is_file() {
        fs::copy(&real_index, &tmp_path)
            .map_err(|e| format!("Could not copy Git index for isolated WIP verification: {e}"))?;
    } else {
        let (c, _, err) = run_local_git_os(local_worktree, ["read-tree", "HEAD"], Some(&tmp_path))?;
        if c != Some(0) {
            return Err(format!("Could not seed isolated index from HEAD: {}", err.trim()));
        }
    }

    for file in files {
        let wt_status = file.status.as_bytes().get(1).copied().unwrap_or(b' ');
        // Already fully staged in the index (e.g. `R  new\0old`, `A  staged`, `D  gone`):
        // the copied index already holds the exact staged entry.
        if wt_status == b' ' {
            continue;
        }
        let rel_os = raw_bytes_to_path(&file.raw_path);
        let full = local_worktree.join(&rel_os);
        let exists = fs::symlink_metadata(&full).is_ok();
        if wt_status == b'D' || !exists {
            let (c, _, err) = run_local_git_os(
                local_worktree,
                [
                    OsStr::new("update-index"),
                    OsStr::new("--force-remove"),
                    OsStr::new("--"),
                    rel_os.as_os_str(),
                ],
                Some(&tmp_path),
            )?;
            if c != Some(0) {
                return Err(format!(
                    "Could not stage removal of '{}' in isolated index: {}",
                    file.path,
                    err.trim()
                ));
            }
        } else {
            let (c, _, err) = run_local_git_os(
                local_worktree,
                [
                    OsStr::new("update-index"),
                    OsStr::new("--add"),
                    OsStr::new("--replace"),
                    OsStr::new("--"),
                    rel_os.as_os_str(),
                ],
                Some(&tmp_path),
            )?;
            if c != Some(0) {
                return Err(format!(
                    "Could not stage '{}' in isolated index: {}",
                    file.path,
                    err.trim()
                ));
            }
        }
    }

    let (wt_code, wt_out, wt_err) =
        run_local_git_os(local_worktree, ["write-tree"], Some(&tmp_path))?;
    if wt_code != Some(0) {
        return Err(format!("Could not write isolated WIP tree: {}", wt_err.trim()));
    }
    let tree_oid = String::from_utf8_lossy(&wt_out).trim().to_owned();
    if !is_commit_sha(&tree_oid) {
        return Err(format!("Unexpected isolated tree OID: '{tree_oid}'"));
    }
    Ok(tree_oid)
}

/// Capture an exact fingerprinted snapshot of dirty files, build the candidate WIP tree in an
/// isolated index, and detect any dirty or force-staged paths matching `.gitignore` / exclude rules.
pub fn capture_dirty_snapshot(local_worktree: &Path) -> Result<DirtySnapshot, String> {
    let (st_code, st_out, st_err) =
        run_local_git(local_worktree, &["status", "--porcelain=v1", "-z", "-uall"])?;
    if st_code != Some(0) {
        return Err(format!("Could not check git status: {}", st_err.trim()));
    }
    let files = parse_porcelain_z(&st_out);

    if files.is_empty() {
        return Ok(DirtySnapshot::default());
    }

    // Detect any already-tracked or force-staged ignored files that are part of the dirty/staged set.
    // Fail closed if `git ls-files` fails so ignored secrets can never slip into a WIP tree.
    let (ig_code, ig_out, ig_err) =
        run_local_git(local_worktree, &["ls-files", "-i", "--exclude-standard", "--cached", "-z"])?;
    if ig_code != Some(0) {
        return Err(format!("Could not check gitignored files in index: {}", ig_err.trim()));
    }
    let cached_ignored: Vec<Vec<u8>> =
        ig_out.split(|&b| b == 0).filter(|b| !b.is_empty()).map(|b| b.to_vec()).collect();
    let mut dirty_ignored_paths = Vec::new();
    for file in &files {
        if cached_ignored.iter().any(|p| p == &file.raw_path) {
            dirty_ignored_paths.push(file.path.clone());
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(b"porcelain\0");
    hasher.update(&st_out);
    hasher.update(b"\0cached\0");
    if let Ok((Some(0), cached_out, _)) =
        run_local_git(local_worktree, &["diff", "--cached", "--raw", "-z"])
    {
        hasher.update(&cached_out);
    }
    for file in &files {
        hasher.update(b"\0file\0");
        hasher.update(file.status.as_bytes());
        hasher.update(b"\0");
        hasher.update(&file.raw_path);
        hasher.update(b"\0");
        let full = local_worktree.join(raw_bytes_to_path(&file.raw_path));
        match fs::symlink_metadata(&full) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    hasher.update(b"L");
                    if let Ok(target) = fs::read_link(&full) {
                        hasher.update(target.to_string_lossy().as_bytes());
                    }
                } else if meta.file_type().is_file() {
                    hasher.update(b"F");
                    hasher.update(meta.len().to_le_bytes());
                    if let Ok(mut f) = fs::File::open(&full) {
                        let mut buf = [0u8; 16 * 1024];
                        loop {
                            match f.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => hasher.update(&buf[..n]),
                            }
                        }
                    }
                } else if meta.file_type().is_dir() {
                    hasher.update(b"D");
                } else {
                    hasher.update(b"O");
                }
            }
            Err(_) => hasher.update(b"M"),
        }
    }

    let real_index = real_git_index_path(local_worktree)?;
    let index_sha256 = file_sha256(&real_index)?;
    let tree_oid = if dirty_ignored_paths.is_empty() {
        Some(build_isolated_wip_tree(local_worktree, &files)?)
    } else {
        None
    };

    Ok(DirtySnapshot {
        files,
        fingerprint: hex_encode(&hasher.finalize()),
        index_sha256,
        tree_oid,
        dirty_ignored_paths,
    })
}

fn detect_local_remote_head_branch(cwd: &Path, remote: &str) -> Option<String> {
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

/// Detect the repository's local default branch, matching `GitProvider::default_branch`.
pub fn detect_default_branch(local_repo: &Path) -> Result<String, String> {
    if let Some(branch) = detect_local_remote_head_branch(local_repo, "origin") {
        return Ok(branch);
    }
    if local_ref_exists(local_repo, "refs/heads/main")? {
        return Ok("main".to_owned());
    }
    if local_ref_exists(local_repo, "refs/heads/master")? {
        return Ok("master".to_owned());
    }
    let (code, stdout, _) = run_local_git(local_repo, &["symbolic-ref", "-q", "HEAD"])?;
    if code == Some(0) {
        let text = String::from_utf8_lossy(&stdout);
        if let Some(branch) = text.trim().strip_prefix("refs/heads/").filter(|b| !b.is_empty()) {
            return Ok(branch.to_owned());
        }
    }
    Ok("main".to_owned())
}

/// Query every effective push destination for `remote_name` (`pushurl`, `insteadOf`,
/// and `pushInsteadOf` all resolved by Git itself).
fn local_effective_push_urls(cwd: &Path, remote_name: &str) -> Result<Vec<String>, String> {
    let (code, stdout, stderr) =
        run_local_git(cwd, &["remote", "get-url", "--push", "--all", "--", remote_name])?;
    if code != Some(0) {
        return Err(format!(
            "Could not resolve effective push URL for remote '{remote_name}': {}",
            stderr.trim()
        ));
    }
    let text = std::str::from_utf8(&stdout)
        .map_err(|_| format!("Remote '{remote_name}' push URL is not valid UTF-8"))?;
    Ok(text.lines().map(str::trim).filter(|u| !u.is_empty()).map(str::to_owned).collect())
}

fn local_remotes(cwd: &Path) -> Result<Vec<LocalRemote>, String> {
    let names = run_local_git_ok(cwd, &["remote"])?;
    let mut out = Vec::new();
    for name in names.lines().map(str::trim).filter(|n| !n.is_empty()) {
        if let Ok(push_urls) = local_effective_push_urls(cwd, name)
            && !push_urls.is_empty()
        {
            out.push(LocalRemote { name: name.to_owned(), push_urls });
        }
    }
    Ok(out)
}

/// Identity `-c` overrides preventing chained `url.*.insteadOf` / `url.*.pushInsteadOf`
/// rules from rewriting an already-resolved URL a second time when passed to `git ls-remote`
/// or `git push`.
fn pinned_url_overrides(approved_url: &str) -> (String, String) {
    (
        format!("url.{approved_url}.insteadOf={approved_url}"),
        format!("url.{approved_url}.pushInsteadOf={approved_url}"),
    )
}

/// Verify that invoking Git with `pinned_url_overrides(approved_url)` resolves `approved_url`
/// to itself (no exact-length `insteadOf`/`pushInsteadOf` rule hijacking it).
fn verify_pinned_push_url(cwd: &Path, approved_url: &str) -> Result<(), String> {
    if approved_url.is_empty() || approved_url.starts_with('-') {
        return Err("Invalid push destination URL".to_owned());
    }
    let (instead, push_instead) = pinned_url_overrides(approved_url);
    let resolved = run_local_git_ok(
        cwd,
        &["-c", &instead, "-c", &push_instead, "ls-remote", "--get-url", "--", approved_url],
    )?;
    if resolved.trim() != approved_url {
        return Err(format!(
            "Git URL rewrite rules would redirect approved push destination '{approved_url}' to '{}'; refusing to push.",
            resolved.trim()
        ));
    }
    // Also reject any exact-length `url.<other>.pushInsteadOf = <approved_url>` rule, since
    // Git breaks equal-length ties in favour of the earlier config rule.
    if let Ok((Some(0), stdout, _)) =
        run_local_git(cwd, &["config", "--get-regexp", r"^url\..*\.(push)?insteadOf$"])
    {
        for line in String::from_utf8_lossy(&stdout).lines() {
            if let Some((key, val)) = line.split_once(' ')
                && val.trim() == approved_url
                && let Some(base) = key.strip_prefix("url.").and_then(|rest| {
                    rest.strip_suffix(".insteadOf")
                        .or_else(|| rest.strip_suffix(".insteadof"))
                        .or_else(|| rest.strip_suffix(".pushInsteadOf"))
                        .or_else(|| rest.strip_suffix(".pushinsteadof"))
                })
                && base != approved_url
            {
                return Err(format!(
                    "Exact-length Git URL rewrite rule '{key}' would redirect '{approved_url}' to '{base}'; refusing to push."
                ));
            }
        }
    }
    Ok(())
}

/// Query the live remote server for its advertised default branch (`HEAD` symref) and,
/// optionally, the live tip commit of `refs/heads/<branch>`, pinned against chained URL
/// rewrites. Fails closed if `HEAD` cannot be resolved to `refs/heads/<default>`.
pub fn resolve_remote_head_and_branch(
    local_worktree: &Path,
    push_url: &str,
    branch: Option<&str>,
) -> Result<(String, Option<String>), String> {
    verify_pinned_push_url(local_worktree, push_url)?;
    let (instead, push_instead) = pinned_url_overrides(push_url);
    let branch_ref = branch.map(|b| format!("refs/heads/{b}"));
    let mut args =
        vec!["-c", &instead, "-c", &push_instead, "ls-remote", "--symref", "--", push_url, "HEAD"];
    if let Some(ref br) = branch_ref {
        args.push(br);
    }
    let out = run_local_git_ok(local_worktree, &args)
        .map_err(|e| format!("git ls-remote failed: {e}"))?;

    let mut remote_default: Option<String> = None;
    let mut remote_branch_sha: Option<String> = None;
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("ref: ") {
            let mut parts = rest.split('\t');
            let target = parts.next().map(str::trim).unwrap_or("");
            let sym = parts.next().map(str::trim).unwrap_or("");
            if sym == "HEAD"
                && let Some(def) = target.strip_prefix("refs/heads/").filter(|s| !s.is_empty())
            {
                remote_default = Some(def.to_owned());
            }
        } else if let Some(ref br) = branch_ref
            && let Some((sha, refname)) = line.split_once('\t')
            && refname.trim() == br
            && is_commit_sha(sha.trim())
        {
            remote_branch_sha = Some(sha.trim().to_owned());
        }
    }

    let default = remote_default
        .ok_or_else(|| "remote did not advertise a symbolic HEAD branch".to_owned())?;
    Ok((default, remote_branch_sha))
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

    let dirty_snapshot = capture_dirty_snapshot(local_worktree)?;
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
        dirty_snapshot,
        remotes,
        branch_remote,
        has_worktree_include,
        recent_commits,
    })
}

/// Compare local `HEAD` against the remote branch tip (preferring live `remote_branch_sha`
/// when present in the local object store, else `refs/remotes/<local_remote>/<branch>`).
pub fn compute_push_summary(
    local_worktree: &Path,
    local_remote: &str,
    branch: &str,
    live_remote_sha: Option<&str>,
) -> PushSummary {
    let base_ref = if let Some(sha) = live_remote_sha {
        if let Ok((Some(0), _, _)) =
            run_local_git(local_worktree, &["cat-file", "-e", &format!("{sha}^{{commit}}")])
        {
            sha.to_owned()
        } else {
            return PushSummary::Diverged { ahead: 1, behind: 1 };
        }
    } else {
        let remote_ref = format!("refs/remotes/{local_remote}/{branch}");
        if !local_ref_exists(local_worktree, &remote_ref).unwrap_or(false) {
            return PushSummary::NewRemoteBranch;
        }
        remote_ref
    };

    let range = format!("{base_ref}...HEAD");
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
    names.require_complete_utf8("git remote")?;
    let mut out = Vec::new();
    for name in names.stdout.lines().map(str::trim).filter(|n| !n.is_empty()) {
        let cfg = runner.run(&["git", "remote", "get-url", "--", name], Some(host_repo), QUICK)?;
        if cfg.succeeded() {
            cfg.require_complete_utf8("git remote get-url")?;
            let url = cfg.stdout.lines().next().unwrap_or("").trim().to_owned();
            if !url.is_empty() {
                out.push((name.to_owned(), url));
            }
        }
    }
    Ok(out)
}

/// Find a remote where EVERY effective local push destination matches the host's effective
/// fetch destination (strict case-sensitive path + non-default port equality).
/// Prefers `branch_remote` if shared, then `origin`, then the first shared remote.
pub fn find_shared_remote(
    local_remotes: &[LocalRemote],
    branch_remote: Option<&str>,
    host_remotes: &[(String, String)],
) -> Option<SharedRemote> {
    let mut ordered_local: Vec<&LocalRemote> = Vec::with_capacity(local_remotes.len());
    if let Some(pref) = branch_remote
        && let Some(item) = local_remotes.iter().find(|r| r.name == pref)
    {
        ordered_local.push(item);
    }
    if let Some(origin) = local_remotes.iter().find(|r| r.name == "origin")
        && !ordered_local.iter().any(|r| r.name == "origin")
    {
        ordered_local.push(origin);
    }
    for item in local_remotes {
        if !ordered_local.iter().any(|r| r.name == item.name) {
            ordered_local.push(item);
        }
    }

    let normalized_host: Vec<(&str, String)> = host_remotes
        .iter()
        .filter_map(|(hn, hu)| Some((hn.as_str(), normalize_remote_endpoint(hu)?)))
        .collect();

    for local in ordered_local {
        if local.push_urls.is_empty() {
            continue;
        }
        let mut norm_iter = local.push_urls.iter().map(|u| normalize_remote_endpoint(u));
        let Some(Some(first_norm)) = norm_iter.next() else {
            continue;
        };
        if !norm_iter.all(|n| n.as_deref() == Some(first_norm.as_str())) {
            continue;
        }
        let host_match = normalized_host
            .iter()
            .find(|(hn, hnorm)| *hn == "origin" && *hnorm == first_norm)
            .or_else(|| normalized_host.iter().find(|(_, hnorm)| *hnorm == first_norm));
        if let Some((host_name, _)) = host_match {
            return Some(SharedRemote {
                local_name: local.name.clone(),
                host_name: (*host_name).to_owned(),
                normalized: first_norm,
                approved_push_url: local.push_urls[0].clone(),
                remote_default_branch: None,
                remote_default_error: None,
            });
        }
    }
    None
}

/// The worktree of a listing of `host_repo` that has `branch` out. `Err` when git
/// lists one, but the host does not say whether it is another repository's by now.
fn worktree_on_branch<'a>(
    runner: &dyn HostRunner,
    host_repo: &str,
    listed: &'a mut HostListing,
    branch: &str,
) -> Result<Option<&'a ListedHostWorktree>, String> {
    let on_branch = |w: &&ListedHostWorktree| w.branch.as_deref() == Some(branch);
    if listed.worktrees.iter().find(on_branch).is_none() {
        let unsure = listed.unsure.iter().filter(on_branch);
        let unsure: Vec<String> = unsure.map(|w| w.path.clone()).collect();
        for path in unsure {
            host_worktrees::ask_whose(runner, host_repo, listed, &path)?;
        }
    }
    Ok(listed.worktrees.iter().find(on_branch))
}

/// Sanitize a worktree name for creation on the host, picking a free `-2`, `-3` suffix if
/// another branch already occupies that destination path, or anything else is there.
fn pick_host_worktree_name(
    runner: &dyn HostRunner,
    home: &str,
    host_repo: &str,
    preferred: &str,
    listed: &[ListedHostWorktree],
) -> Result<(String, String), String> {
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
        // One of another repository there is not listed for this one.
        if !listed.iter().any(|w| w.path == dest) && host_worktrees::is_free(runner, &dest)? {
            return Ok((candidate, dest));
        }
        candidate = format!("{base}-{n}");
        n += 1;
    }
}

/// Inspect the target host checkout to resolve the shared remote, live advertised default
/// branch, destination path, and whether a host worktree already exists on the target branch.
pub fn inspect_host(
    runner: &dyn HostRunner,
    host_repo: &str,
    local_worktree: &Path,
    local_worktree_name: &str,
    local: &LocalMoveInspect,
) -> Result<HostMoveInspect, String> {
    let probe = host_worktrees::probe_main_checkout(runner, host_repo)?;
    let h_remotes = host_remotes(runner, host_repo)?;
    let mut shared_remote =
        find_shared_remote(&local.remotes, local.branch_remote.as_deref(), &h_remotes);

    let mut live_remote_sha: Option<String> = None;
    if let Some(shared) = shared_remote.as_mut() {
        match resolve_remote_head_and_branch(
            local_worktree,
            &shared.approved_push_url,
            local.branch.as_deref(),
        ) {
            Ok((def, br_sha)) => {
                shared.remote_default_branch = Some(def);
                shared.remote_default_error = None;
                live_remote_sha = br_sha;
            }
            Err(err) => {
                shared.remote_default_branch = None;
                shared.remote_default_error = Some(err);
            }
        }
    }

    let push_summary = match (&shared_remote, &local.branch) {
        (Some(shared), Some(branch)) => {
            if shared.remote_default_branch.is_some() {
                if live_remote_sha.is_none() {
                    Some(PushSummary::NewRemoteBranch)
                } else {
                    Some(compute_push_summary(
                        local_worktree,
                        &shared.local_name,
                        branch,
                        live_remote_sha.as_deref(),
                    ))
                }
            } else {
                Some(compute_push_summary(local_worktree, &shared.local_name, branch, None))
            }
        }
        _ => None,
    };

    let home = canonical_host_home(runner)?;
    let mut listed = host_worktrees::list_worktrees(runner, host_repo)?;
    let existing_worktree = if let Some(branch) = local.branch.as_deref() {
        if let Some(found) = worktree_on_branch(runner, host_repo, &mut listed, branch)? {
            let head_commit = host_rev_parse_commit(runner, &found.path, "HEAD^{commit}")?;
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
        // Git lists it, so none is made there although its folder may be gone.
        let known = [listed.worktrees.as_slice(), &listed.unsure].concat();
        pick_host_worktree_name(runner, &home, host_repo, local_worktree_name, &known)?
    };

    let python3_unavailable_reason = probe_host_python3(runner);
    let omlx_cli_path = probe_host_omlx(runner);

    Ok(HostMoveInspect {
        shared_remote,
        push_summary,
        existing_worktree,
        worktree_name,
        dest_path,
        remote_home: home,
        repo_origin: probe.origin,
        python3_unavailable_reason,
        omlx_cli_path,
    })
}

/// Probe whether `omlx-cli` (or `omlx`) is installed on the target host using
/// the remote login shell so custom `PATH` entries match host agent launches.
pub fn probe_host_omlx(runner: &dyn HostRunner) -> Option<String> {
    let argv_owned = crate::hosts::remote_omlx_probe_argv();
    let argv: Vec<&str> = argv_owned.iter().map(String::as_str).collect();
    let out = runner.run(&argv, None, QUICK).ok()?;
    if !out.succeeded() {
        return None;
    }
    crate::hosts::parse_remote_omlx_probe_output(&out.stdout)
}

/// Blocker returned when moving an oMLX agent session to a host where oMLX was
/// not found and the user has not explicitly opted in to continue without oMLX.
pub fn evaluate_omlx_blocker(
    machine: &str,
    host: Option<&HostMoveInspect>,
    agent_uses_omlx: bool,
    agent_name: Option<&str>,
    continue_without_omlx: bool,
) -> Option<MoveBlocker> {
    if !agent_uses_omlx || continue_without_omlx {
        return None;
    }
    let host = host?;
    if host.omlx_cli_path.is_some() {
        return None;
    }
    Some(MoveBlocker::OmlxUnavailableOnHost {
        machine: machine.to_owned(),
        agent_name: agent_name.unwrap_or("agent").to_owned(),
    })
}

/// Probe whether `python3` >= 3.6 is available on the host for the FD-bound transcript transfer
/// and pre-launch probe helpers. Returns `None` when usable, or a plain-English reason when
/// missing or too old so Move preflight can grey out exact resume instead of failing mid-move.
pub fn probe_host_python3(runner: &dyn HostRunner) -> Option<String> {
    const CHECK_PY: &str = "import sys; sys.stdout.write('%d.%d' % sys.version_info[:2]); sys.exit(0 if sys.version_info >= (3, 6) else 2)";
    match runner.run(&["python3", "-c", CHECK_PY], None, QUICK) {
        Ok(out) if out.succeeded() => None,
        Ok(out) if out.code == Some(2) => {
            let ver = out.stdout.trim();
            Some(if ver.is_empty() {
                "python3 on this host is older than the 3.6 minimum required for exact transcript transfer."
                    .to_owned()
            } else {
                format!(
                    "python3 {ver} on this host is older than the 3.6 minimum required for exact transcript transfer."
                )
            })
        }
        Ok(out) => Some(format!("python3 3.6+ is not available on this host ({}).", out.reason())),
        Err(err) => Some(format!("Could not verify python3 3.6+ on this host: {err}")),
    }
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
                match &host_info.shared_remote {
                    None => blockers.push(MoveBlocker::NoSharedRemote {
                        branch: branch.to_owned(),
                        machine: machine.to_owned(),
                    }),
                    Some(shared) if shared.remote_default_branch.is_none() => {
                        blockers.push(MoveBlocker::RemoteDefaultBranchUnknown {
                            remote: shared.local_name.clone(),
                            reason: shared
                                .remote_default_error
                                .clone()
                                .unwrap_or_else(|| "advertised HEAD not found".to_owned()),
                        });
                    }
                    Some(_) => {}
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
    if !local.dirty_snapshot.dirty_ignored_paths.is_empty() {
        blockers.push(MoveBlocker::TrackedOrStagedIgnoredFiles {
            paths: local.dirty_snapshot.dirty_ignored_paths.clone(),
        });
    } else if !local.dirty_snapshot.files.is_empty() && !commit_wip {
        blockers.push(MoveBlocker::DirtyWorktree { count: local.dirty_snapshot.files.len() });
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

/// Partial or uncertain remote transcript artifact recorded when an upload or its cleanup
/// is interrupted (e.g., mid-transfer SSH disconnect or timeout), so recovery can safely
/// remove ONLY our own caller-reserved temporary staging file without ever deleting an
/// uncertain final transcript (which might have predated this move).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTranscriptArtifact {
    pub remote_home: String,
    pub rel_dir: String,
    pub filename: String,
    pub full_path: String,
    /// Caller-reserved temporary staged filename inside `rel_dir` if cleanup could not be confirmed.
    pub staged_temp_name: Option<String>,
    /// True when the connection dropped or timed out during finalization so `full_path` may already exist.
    pub final_uncertain: bool,
    /// SHA-256 of the rewritten transcript we attempted to publish.
    pub expected_sha256: String,
}

/// Detailed error from a move step, explicitly reporting what was and was not done
/// so the user can retry/resume or cleanly abandon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveStepError {
    pub message: String,
    pub created_wip_commit: bool,
    pub pushed_branch: Option<(String, String, String)>, // (remote, branch, commit)
    pub created_host_worktree: Option<CreatedHostWorktree>,
    /// True when the worktree on the host did not finish its prepare script cleanly,
    /// so a subsequent retry knows to re-run prepare on reuse.
    pub prepare_incomplete: bool,
    /// True when local uncommitted files drifted after preflight (UI should refresh preflight).
    pub wip_drifted: bool,
    /// True when the approved transcript source or destination drifted (UI should clear consent
    /// and refresh preflight).
    pub transcript_drifted: bool,
    /// Remote transcript path if an opt-in transcript copy completed before a later error.
    pub copied_transcript: Option<String>,
    /// Partial temp file or uncertain finalization left on the host after a transport failure.
    pub transcript_artifact: Option<RemoteTranscriptArtifact>,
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
            done.push(format!("Created host worktree at {}.", wt.path));
        }
        if let Some(tx) = &self.copied_transcript {
            done.push(format!("Copied transcript (0600) to {tx}."));
        }
        if let Some(art) = &self.transcript_artifact {
            if art.final_uncertain {
                if let Some(tmp) = &art.staged_temp_name {
                    done.push(format!(
                        "Transcript finalization at {} was interrupted and may already have landed on the host; any final file will not be deleted automatically, and the leftover temporary file ({tmp}) will be cleaned up on retry or Abandon.",
                        art.full_path
                    ));
                } else {
                    done.push(format!(
                        "Transcript finalization at {} was interrupted and may already have landed on the host (it will not be deleted automatically; retrying with exact resume verifies it safely).",
                        art.full_path
                    ));
                }
            } else if let Some(tmp) = &art.staged_temp_name {
                done.push(format!(
                    "A partial temporary transcript ({tmp}) may remain on the host after disconnect (retry or Abandon will clean it up)."
                ));
            }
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

/// Parameters for Step 2 ([`prepare_and_push_local`]).
pub struct LocalPushParams<'a> {
    pub local_worktree: &'a Path,
    pub local_repo: &'a Path,
    pub expected_branch: &'a str,
    pub shared_remote: &'a SharedRemote,
    pub machine: &'a str,
    pub approved_wip: Option<&'a DirtySnapshot>,
}

/// Step 2: Re-verify branch safety, effective push URL (pinned against chained rewrites),
/// live advertised remote default branch, and reviewed WIP snapshot (constructing and verifying
/// the exact approved tree in an isolated temporary index, refusing force-staged ignored files
/// while preserving the user's index, committing ONLY the verified `tree_oid` via `commit-tree`
/// and atomic `update-ref`), then push `<commit>:refs/heads/<branch>` with `push.default=nothing`,
/// `push.followTags=false`, `--no-follow-tags`, and NEVER `--force`.
pub fn prepare_and_push_local(
    params: LocalPushParams<'_>,
) -> Result<LocalPushResult, Box<MoveStepError>> {
    prepare_and_push_local_inner(params, None)
}

fn prepare_and_push_local_inner(
    params: LocalPushParams<'_>,
    after_verify_hook: Option<&dyn Fn()>,
) -> Result<LocalPushResult, Box<MoveStepError>> {
    let LocalPushParams {
        local_worktree,
        local_repo,
        expected_branch,
        shared_remote,
        machine,
        approved_wip,
    } = params;

    let fail = |message: String, wip: bool, drifted: bool| {
        Box::new(MoveStepError {
            message,
            created_wip_commit: wip,
            pushed_branch: None,
            created_host_worktree: None,
            prepare_incomplete: false,
            wip_drifted: drifted,
            transcript_drifted: false,
            copied_transcript: None,
            transcript_artifact: None,
        })
    };

    if !is_valid_branch_ref(expected_branch) {
        return Err(fail(format!("'{expected_branch}' is not a valid branch name."), false, false));
    }

    // 1. Re-verify effective push destination(s) and pin against chained insteadOf rewrites.
    let live_push_urls = local_effective_push_urls(local_worktree, &shared_remote.local_name)
        .map_err(|e| fail(e, false, false))?;
    if live_push_urls.is_empty()
        || !live_push_urls.iter().all(|u| {
            normalize_remote_endpoint(u).as_deref() == Some(shared_remote.normalized.as_str())
        })
        || !live_push_urls.iter().any(|u| u == &shared_remote.approved_push_url)
    {
        return Err(fail(
            format!(
                "Push destination for remote '{}' changed after preflight; refresh and try again.",
                shared_remote.local_name
            ),
            false,
            false,
        ));
    }
    verify_pinned_push_url(local_worktree, &shared_remote.approved_push_url)
        .map_err(|e| fail(e, false, false))?;

    // 2. Re-verify live advertised default branch on the exact pinned push destination.
    let (live_remote_default, _) =
        resolve_remote_head_and_branch(local_worktree, &shared_remote.approved_push_url, None)
            .map_err(|e| {
                fail(
                    format!(
                        "Could not verify the default branch on '{}' before pushing ({e}). Refused to push.",
                        shared_remote.local_name
                    ),
                    false,
                    false,
                )
            })?;

    let current = inspect_local(local_worktree, local_repo).map_err(|e| fail(e, false, false))?;
    if current.branch.as_deref() != Some(expected_branch) {
        return Err(fail(
            format!(
                "Worktree branch changed before pushing (expected '{expected_branch}', found {}).",
                current.branch.as_deref().unwrap_or("detached HEAD")
            ),
            false,
            false,
        ));
    }
    if expected_branch == current.default_branch || expected_branch == live_remote_default {
        return Err(fail(
            format!("Refusing to push default branch '{expected_branch}'."),
            false,
            false,
        ));
    }
    let Some(parent_head) = current.head_commit.clone() else {
        return Err(fail(
            "Refusing to push an unborn branch with no commits.".to_owned(),
            false,
            false,
        ));
    };

    // 3. Handle uncommitted changes strictly via isolated-index verified tree + atomic ref advance.
    let mut created_wip_commit = false;
    let commit = if !current.dirty_snapshot.files.is_empty() {
        // Never allow force-staged or modified ignored paths (such as `git add -f .env`) into
        // a WIP commit; preserve the user's index untouched and tell them which paths to fix.
        if !current.dirty_snapshot.dirty_ignored_paths.is_empty() {
            return Err(fail(
                MoveBlocker::TrackedOrStagedIgnoredFiles {
                    paths: current.dirty_snapshot.dirty_ignored_paths.clone(),
                }
                .message(),
                false,
                true,
            ));
        }
        let Some(approved) = approved_wip else {
            return Err(fail(
                format!(
                    "Worktree has {} uncommitted changes. Commit them first or choose the WIP commit option.",
                    current.dirty_snapshot.files.len()
                ),
                false,
                true,
            ));
        };
        let Some(approved_tree) = approved.tree_oid.as_deref() else {
            return Err(fail(
                "Reviewed WIP tree is missing; refresh preflight and confirm again.".to_owned(),
                false,
                true,
            ));
        };
        if current.dirty_snapshot.files != approved.files
            || current.dirty_snapshot.fingerprint != approved.fingerprint
            || current.dirty_snapshot.tree_oid.as_deref() != Some(approved_tree)
        {
            return Err(fail(
                "Uncommitted files changed after preflight. Review the updated file list and confirm again."
                    .to_owned(),
                false,
                true,
            ));
        }

        // Test seam: exercises concurrent edits / index staging AFTER verification and BEFORE locking/commit.
        if let Some(hook) = after_verify_hook {
            hook();
        }

        // Acquire Git's standard `index.lock` BEFORE advancing the branch or replacing `.git/index`
        // so another `git add` / `git checkout` cannot race with us and no independently staged
        // work can ever be overwritten.
        let real_index = real_git_index_path(local_worktree).map_err(|e| fail(e, false, false))?;
        let mut lock_os = real_index.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        let mut lock_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|e| {
                fail(
                    format!(
                        "Another Git operation holds {} ({e}); wait for it to finish and try again.",
                        lock_path.display()
                    ),
                    false,
                    true,
                )
            })?;
        let mut lock_guard = TempIndexGuard::new(lock_path.clone());

        // Under `index.lock`, re-verify checked-out branch, HEAD, exact `.git/index` bytes,
        // and dirty snapshot so ANY concurrent staging, edit, or branch switch refuses cleanly
        // without touching HEAD or the user's index!
        let locked_branch = run_local_git(local_worktree, &["symbolic-ref", "-q", "HEAD"])
            .map_err(|e| fail(e, false, false))?;
        let locked_branch_name = (locked_branch.0 == Some(0))
            .then(|| {
                String::from_utf8_lossy(&locked_branch.1)
                    .trim()
                    .strip_prefix("refs/heads/")
                    .map(str::to_owned)
            })
            .flatten();
        if locked_branch_name.as_deref() != Some(expected_branch) {
            return Err(fail(
                format!(
                    "Worktree branch changed before committing (expected '{expected_branch}', found {}).",
                    locked_branch_name.as_deref().unwrap_or("detached HEAD")
                ),
                false,
                true,
            ));
        }
        let locked_head =
            run_local_git_ok(local_worktree, &["rev-parse", "--verify", "HEAD^{commit}"])
                .map_err(|e| fail(e, false, false))?;
        if locked_head.trim() != parent_head {
            return Err(fail(
                "Worktree HEAD changed before creating the WIP commit; review and try again."
                    .to_owned(),
                false,
                true,
            ));
        }
        let locked_index_sha = file_sha256(&real_index).map_err(|e| fail(e, false, false))?;
        if locked_index_sha != approved.index_sha256 {
            return Err(fail(
                "Git index changed after preflight (another change was staged); your index was left untouched. Review and confirm again."
                    .to_owned(),
                false,
                true,
            ));
        }
        let locked_snap =
            capture_dirty_snapshot(local_worktree).map_err(|e| fail(e, false, false))?;
        if locked_snap.files != approved.files
            || locked_snap.fingerprint != approved.fingerprint
            || locked_snap.tree_oid.as_deref() != Some(approved_tree)
        {
            return Err(fail(
                "Uncommitted files changed while preparing the WIP commit; your index and HEAD were left untouched. Review and confirm again."
                    .to_owned(),
                false,
                true,
            ));
        }

        // Create the commit object strictly from `approved_tree` and prepare the replacement
        // index bytes in a separate scratch file BEFORE touching the branch ref.
        let msg = format!("WIP: move worktree to {machine}");
        let new_commit = run_local_git_ok(
            local_worktree,
            &["commit-tree", approved_tree, "-p", &parent_head, "-m", &msg],
        )
        .map_err(|e| fail(format!("Failed to create work-in-progress commit: {e}"), false, false))?
        .trim()
        .to_owned();
        if !is_commit_sha(&new_commit) {
            return Err(fail(format!("Unexpected WIP commit SHA: '{new_commit}'"), false, false));
        }
        let tmp_new_idx =
            std::env::temp_dir().join(format!("tempest-new-index-{}.idx", uuid::Uuid::new_v4()));
        let _tmp_new_guard = TempIndexGuard::new(tmp_new_idx.clone());
        let (rt_code, _, rt_err) =
            run_local_git_os(local_worktree, ["read-tree", &new_commit], Some(&tmp_new_idx))
                .map_err(|e| fail(e, false, false))?;
        if rt_code != Some(0) {
            return Err(fail(
                format!("Failed to prepare updated index for WIP commit: {}", rt_err.trim()),
                false,
                false,
            ));
        }
        let new_index_bytes = fs::read(&tmp_new_idx)
            .map_err(|e| fail(format!("Could not read prepared index: {e}"), false, false))?;
        lock_file
            .write_all(&new_index_bytes)
            .and_then(|()| lock_file.sync_all())
            .map_err(|e| fail(format!("Could not write locked index: {e}"), false, false))?;
        drop(lock_file);

        // Conditionally advance refs/heads/<branch> ONLY if it is still at `parent_head`.
        let branch_ref = format!("refs/heads/{expected_branch}");
        run_local_git_ok(
            local_worktree,
            &["update-ref", "-m", &msg, "--", &branch_ref, &new_commit, &parent_head],
        )
        .map_err(|e| {
            fail(
                format!("Branch '{expected_branch}' changed while creating the WIP commit ({e})."),
                false,
                true,
            )
        })?;
        created_wip_commit = true;

        // Atomically commit `index.lock` -> `index` (Git's own lockfile protocol).
        fs::rename(&lock_path, &real_index).map_err(|e| {
            fail(format!("Failed to finalize Git index after WIP commit: {e}"), true, false)
        })?;
        lock_guard.disarm();

        // Detect if anything changed on disk concurrently after commit.
        let after = capture_dirty_snapshot(local_worktree).map_err(|e| fail(e, true, false))?;
        if !after.files.is_empty() {
            return Err(fail(
                "Uncommitted changes appeared after creating the WIP commit (the WIP commit contains ONLY the files you reviewed; new edits were NOT included). Review them before retrying."
                    .to_owned(),
                true,
                true,
            ));
        }
        new_commit
    } else {
        parent_head
    };

    // Push the exact verified commit SHA with pinned URL overrides, push.default=nothing,
    // push.followTags=false, --no-follow-tags, and NEVER --force.
    let (instead, push_instead) = pinned_url_overrides(&shared_remote.approved_push_url);
    let refspec = format!("{commit}:refs/heads/{expected_branch}");
    run_local_git_ok(
        local_worktree,
        &[
            "-c",
            "push.default=nothing",
            "-c",
            "push.followTags=false",
            "-c",
            &instead,
            "-c",
            &push_instead,
            "push",
            "--no-follow-tags",
            "--",
            &shared_remote.approved_push_url,
            &refspec,
        ],
    )
    .map_err(|e| {
        fail(
            format!(
                "Git push of '{expected_branch}' to '{}' failed:\n{e}",
                shared_remote.local_name
            ),
            created_wip_commit,
            false,
        )
    })?;

    Ok(LocalPushResult {
        branch: expected_branch.to_owned(),
        commit,
        remote: shared_remote.local_name.clone(),
        created_wip_commit,
    })
}

/// Outcome of Step 3: creating (or reusing) the host worktree, running prepare (gating handover),
/// and verifying branch and HEAD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostWorktreeSetup {
    pub host_worktree_path: String,
    pub created_new: bool,
    pub head_commit: String,
    /// Stable `(dev:ino)` identity of `host_repo`'s canonical `git-common-dir` captured during
    /// setup so delayed hand-off fallback detects a replaced primary checkout even on the same
    /// path, branch, and commit SHA.
    pub host_common_dir_id: Option<String>,
    pub warnings: Vec<String>,
    pub listed: HostListing,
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
    out.require_complete_utf8("git rev-parse")?;
    let sha = out.stdout.trim().to_owned();
    Ok(is_commit_sha(&sha).then_some(sha))
}

fn host_current_branch(runner: &dyn HostRunner, cwd: &str) -> Result<Option<String>, String> {
    let out = runner.run(&["git", "symbolic-ref", "-q", "HEAD"], Some(cwd), QUICK)?;
    if !out.succeeded() {
        return Ok(None);
    }
    out.require_complete_utf8("git symbolic-ref")?;
    Ok(out.stdout.trim().strip_prefix("refs/heads/").filter(|s| !s.is_empty()).map(str::to_owned))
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

fn fast_forward_owned_host_worktree(
    runner: &dyn HostRunner,
    wt_path: &str,
    branch: &str,
    target_commit: &str,
) -> Result<(), String> {
    let current_head = host_rev_parse_commit(runner, wt_path, "HEAD^{commit}")
        .map_err(|e| format!("Could not inspect host worktree HEAD: {e}"))?;
    if current_head.as_deref() == Some(target_commit) {
        return Ok(());
    }
    let can_ff = current_head
        .as_deref()
        .map(|sha| host_is_ancestor(runner, wt_path, sha, target_commit))
        .transpose()?
        .unwrap_or(false);
    if !can_ff {
        return Err(format!(
            "Host worktree {wt_path} on '{branch}' is at {}, which diverged from pushed commit {target_commit}.",
            current_head.as_deref().unwrap_or("<none>"),
        ));
    }
    // `--no-overwrite-ignore` prevents fast-forward merge from overwriting host-only ignored files.
    let ff = runner
        .run(
            &["git", "merge", "--ff-only", "--no-overwrite-ignore", "--", target_commit],
            Some(wt_path),
            SLOW,
        )
        .map_err(|e| format!("Could not fast-forward host worktree: {e}"))?;
    if !ff.succeeded() {
        return Err(format!("Could not fast-forward host worktree {wt_path}: {}", ff.reason()));
    }
    Ok(())
}

/// Step 3: Fetch on the host, create the worktree via [`host_worktrees::create_worktree`]
/// (claiming any existing local branch through `git worktree add` FIRST so Git's checked-out
/// branch protection is never bypassed, then fast-forwarding inside the owned checkout with
/// `--no-overwrite-ignore`), run the repository prepare script (gating handover on success),
/// and verify that both the checked-out branch and `HEAD` equal `push.branch` / `push.commit`.
pub fn setup_host_worktree(
    runner: &dyn HostRunner,
    host_repo: &str,
    host_remote: &str,
    worktree_name: &str,
    push: &LocalPushResult,
    prepare_script: Option<&str>,
    run_prepare_on_reuse: bool,
) -> Result<HostWorktreeSetup, Box<MoveStepError>> {
    let make_err = |message: String, created_wt: Option<CreatedHostWorktree>, prep_inc: bool| {
        Box::new(MoveStepError {
            message,
            created_wip_commit: push.created_wip_commit,
            pushed_branch: Some((push.remote.clone(), push.branch.clone(), push.commit.clone())),
            created_host_worktree: created_wt,
            prepare_incomplete: prep_inc,
            wip_drifted: false,
            transcript_drifted: false,
            copied_transcript: None,
            transcript_artifact: None,
        })
    };

    // 1. Fetch the shared remote on the host so the pushed commit is present there.
    let fetched = runner
        .run(&["git", "fetch", "--prune", "--", host_remote], Some(host_repo), NETWORK)
        .map_err(|e| {
            let e = crate::host_worktrees::without_secrets(&e);
            make_err(format!("Could not reach host to fetch '{host_remote}': {e}"), None, false)
        })?;
    if !fetched.succeeded() {
        let source = Source::Remote(host_remote);
        let why = crate::host_worktrees::failed_with(runner, host_repo, source, &fetched);
        return Err(make_err(format!("Host failed to fetch '{host_remote}':\n{why}"), None, false));
    }

    // 2. Confirm the remote tracking ref on the host matches the pushed commit.
    let remote_ref = format!("refs/remotes/{host_remote}/{}", push.branch);
    let remote_sha = host_rev_parse_commit(runner, host_repo, &format!("{remote_ref}^{{commit}}"))
        .map_err(|e| make_err(format!("Could not read fetched ref on host: {e}"), None, false))?;
    if remote_sha.as_deref() != Some(push.commit.as_str()) {
        return Err(make_err(
            format!(
                "Host fetched '{host_remote}/{}' at {}, which does not match pushed commit {}.",
                push.branch,
                remote_sha.as_deref().unwrap_or("<missing>"),
                push.commit
            ),
            None,
            false,
        ));
    }

    // 3. Check if a worktree on the host already has this branch checked out (resuming a retry).
    let mut listed_before = host_worktrees::list_worktrees(runner, host_repo)
        .map_err(|e| make_err(format!("Could not list worktrees on host: {e}"), None, false))?;

    let (host_worktree_path, created_new, warnings) = if let Some(existing) =
        worktree_on_branch(runner, host_repo, &mut listed_before, &push.branch)
            .map_err(|e| make_err(e, None, false))?
    {
        let dirty = host_worktrees::uncommitted_count(runner, &existing.path).map_err(|e| {
            make_err(format!("Could not check existing host worktree: {e}"), None, false)
        })?;
        if dirty > 0 {
            return Err(make_err(
                format!(
                    "Host worktree {} already has '{}' checked out with {dirty} uncommitted changes.",
                    existing.path, push.branch
                ),
                None,
                false,
            ));
        }
        fast_forward_owned_host_worktree(runner, &existing.path, &push.branch, &push.commit)
            .map_err(|e| make_err(e, None, false))?;
        (existing.path.clone(), false, Vec::new())
    } else {
        // If an unattached local branch exists on the host, check it has not diverged, then
        // claim it via `git worktree add` FIRST (preserving Git's checked-out-worktree lock!)
        // and fast-forward INSIDE the newly owned checkout rather than moving the ref externally.
        let local_ref = format!("refs/heads/{}", push.branch);
        let existing_local =
            host_rev_parse_commit(runner, host_repo, &format!("{local_ref}^{{commit}}")).map_err(
                |e| make_err(format!("Could not inspect host branch: {e}"), None, false),
            )?;
        if let Some(local_sha) = &existing_local {
            if local_sha != &push.commit {
                let is_anc = host_is_ancestor(runner, host_repo, local_sha, &push.commit)
                    .map_err(|e| make_err(e, None, false))?;
                if !is_anc {
                    return Err(make_err(
                        format!(
                            "Branch '{}' already exists on the host at {} with commits not in pushed commit {}.",
                            push.branch, local_sha, push.commit
                        ),
                        None,
                        false,
                    ));
                }
            }
        } else if host_remote != "origin" {
            let created_branch = runner
                .run(
                    &["git", "branch", "--track", "--", &push.branch, &remote_ref],
                    Some(host_repo),
                    QUICK,
                )
                .map_err(|e| {
                    make_err(format!("Could not create tracking branch on host: {e}"), None, false)
                })?;
            if !created_branch.succeeded() {
                return Err(make_err(
                    format!(
                        "Could not create tracking branch '{}' on host: {}",
                        push.branch,
                        created_branch.reason()
                    ),
                    None,
                    false,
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
                start_from: None,
            },
        )
        .map_err(|e| make_err(format!("Could not create worktree on host:\n{e}"), None, false))?;

        // Now that this checkout exclusively owns the branch, fast-forward it if it started behind.
        if let Err(e) =
            fast_forward_owned_host_worktree(runner, &created.path, &push.branch, &push.commit)
        {
            // Only record Abandon identity if we can confirm the original HEAD SHA; an unknown
            // HEAD is ineligible for automatic removal.
            let created_opt = host_rev_parse_commit(runner, &created.path, "HEAD^{commit}")
                .ok()
                .flatten()
                .filter(|sha| is_commit_sha(sha))
                .map(|head_now| CreatedHostWorktree {
                    host_repo: host_repo.to_owned(),
                    path: created.path,
                    branch: push.branch.clone(),
                    expected_head: head_now,
                });
            return Err(make_err(e, created_opt, true));
        }

        (created.path, true, created.warnings)
    };

    let created_identity = |wt_path: &str| {
        created_new.then(|| CreatedHostWorktree {
            host_repo: host_repo.to_owned(),
            path: wt_path.to_owned(),
            branch: push.branch.clone(),
            expected_head: push.commit.clone(),
        })
    };

    // 4. Verify checked-out branch AND HEAD BEFORE running the prepare script.
    verify_host_branch_and_head(runner, &host_worktree_path, &push.branch, &push.commit)
        .map_err(|msg| make_err(msg, created_identity(&host_worktree_path), true))?;

    // 5. Run the repository's prepare script on a newly created worktree (or on retry after
    //    an earlier incomplete prepare). Failure gates handover so the local agent is never stopped.
    let should_run_prepare = created_new || run_prepare_on_reuse;
    if should_run_prepare && let Some(script) = prepare_script.filter(|s| !s.trim().is_empty()) {
        match host_worktrees::run_prepare_script(runner, script, &host_worktree_path) {
            Ok(None) => {}
            Ok(Some(prep_err)) => {
                return Err(make_err(
                    format!(
                        "Prepare script failed on the host ({prep_err}). Stopped before starting the host agent."
                    ),
                    created_identity(&host_worktree_path),
                    true,
                ));
            }
            Err(error) => {
                return Err(make_err(
                    format!(
                        "The prepare script could not be run on the host ({error}). Stopped before starting the host agent."
                    ),
                    created_identity(&host_worktree_path),
                    true,
                ));
            }
        }

        // Re-verify checked-out branch AND HEAD AFTER prepare completes.
        verify_host_branch_and_head(runner, &host_worktree_path, &push.branch, &push.commit)
            .map_err(|msg| {
                make_err(
                    format!("After running the prepare script: {msg}"),
                    created_identity(&host_worktree_path),
                    false,
                )
            })?;
    }

    let mut listed = host_worktrees::list_worktrees(runner, host_repo).map_err(|e| {
        make_err(
            format!("Worktree was created at {host_worktree_path}, but listing host worktrees failed: {e}"),
            created_identity(&host_worktree_path),
            false,
        )
    })?;

    listed.is_known(&host_worktree_path);

    let host_common_dir_id = host_git_common_dir_identity(runner, host_repo).ok();

    Ok(HostWorktreeSetup {
        host_worktree_path,
        created_new,
        head_commit: push.commit.clone(),
        host_common_dir_id,
        warnings,
        listed,
    })
}

fn verify_host_branch_and_head(
    runner: &dyn HostRunner,
    host_worktree_path: &str,
    expected_branch: &str,
    expected_commit: &str,
) -> Result<(), String> {
    let actual_branch = host_current_branch(runner, host_worktree_path).map_err(|e| {
        format!("Could not verify branch in host worktree {host_worktree_path}: {e}")
    })?;
    if actual_branch.as_deref() != Some(expected_branch) {
        return Err(format!(
            "Host worktree branch ({}) does not match expected branch ('{expected_branch}'). Stopped before starting the agent.",
            actual_branch.as_deref().unwrap_or("<detached>")
        ));
    }
    let host_head = host_rev_parse_commit(runner, host_worktree_path, "HEAD^{commit}")
        .map_err(|e| format!("Could not verify HEAD in host worktree {host_worktree_path}: {e}"))?;
    if host_head.as_deref() != Some(expected_commit) {
        return Err(format!(
            "Host worktree HEAD ({}) does not match pushed commit ({expected_commit}). Stopped before starting the agent.",
            host_head.as_deref().unwrap_or("<missing>")
        ));
    }
    Ok(())
}

fn host_canonical_dir(runner: &dyn HostRunner, dir: &str) -> Result<String, String> {
    let out = runner.run(&["/bin/sh", "-c", "cd -P -- \"$1\" && pwd -P", "_", dir], None, QUICK)?;
    if !out.succeeded() {
        return Err(format!("Could not resolve directory {dir}: {}", out.reason()));
    }
    out.require_complete_utf8("pwd -P")?;
    let resolved = out.stdout.trim().trim_end_matches('/').to_owned();
    if !is_safe_remote_abs_path(&resolved) {
        return Err(format!("Unexpected canonical directory '{resolved}' for {dir}"));
    }
    Ok(resolved)
}

/// Prints the folder git names for the flag `$1`, links resolved. Git is not asked
/// for a full path: one before 2.31 prints that option back, and does not fail.
/// What it gives leads there from where this is run, unless `CDPATH` has `cd` look
/// elsewhere first. A flag it does not know it prints back too, as one before 2.5
/// does with `--git-common-dir`, and a folder can be called that.
const GIT_DIR_SCRIPT: &str = "\
p=$(git rev-parse \"$1\") || exit
if [ \"$p\" = \"$1\" ]; then echo 'the Git there is too old' >&2; exit 1; fi
CDPATH= cd -P -- \"$p\" && pwd -P";

/// The folder git names for `flag` in `dir`, links resolved.
fn host_canonical_git_dir(
    runner: &dyn HostRunner,
    dir: &str,
    flag: &str,
) -> Result<String, String> {
    let out = runner.run(&["/bin/sh", "-c", GIT_DIR_SCRIPT, "_", flag], Some(dir), QUICK)?;
    if !out.succeeded() {
        return Err(format!("Could not resolve git {flag} in {dir}: {}", out.reason()));
    }
    out.require_complete_utf8(flag)?;
    let resolved = out.stdout.trim().trim_end_matches('/').to_owned();
    if !is_safe_remote_abs_path(&resolved) {
        return Err(format!("Unexpected git {flag} path '{resolved}' in {dir}"));
    }
    Ok(resolved)
}

fn host_dir_identity(runner: &dyn HostRunner, dir: &str) -> Result<String, String> {
    let out = runner.run(
        &[
            "python3",
            "-c",
            "import os, sys; st = os.stat(os.path.realpath(sys.argv[1])); sys.stdout.write('%d:%d' % (st.st_dev, st.st_ino))",
            dir,
        ],
        None,
        QUICK,
    )?;
    if !out.succeeded() {
        return Err(format!("Could not inspect directory identity for {dir}: {}", out.reason()));
    }
    out.require_complete_utf8("dir identity")?;
    let id = out.stdout.trim().to_owned();
    let Some((d, i)) = id.split_once(':') else {
        return Err(format!("Unexpected directory identity '{id}' for {dir}"));
    };
    if d.parse::<u64>().is_err() || i.parse::<u64>().is_err() {
        return Err(format!("Unexpected directory identity '{id}' for {dir}"));
    }
    Ok(id)
}

/// Resolve a stable `(dev:ino)` identity string for `host_repo`'s canonical `git-common-dir`
/// so delayed fallback verification can detect a replaced primary checkout even when
/// `host_repo == host_worktree_path` on the same branch and commit SHA.
pub fn host_git_common_dir_identity(
    runner: &dyn HostRunner,
    host_repo: &str,
) -> Result<String, String> {
    let common = host_canonical_git_dir(runner, host_repo, "--git-common-dir")?;
    host_dir_identity(runner, &common)
}

/// Verify before dispatching a delayed explicit hand-off fallback that the live directory at
/// `host_worktree_path` STILL belongs to the exact original `host_repo` (matching stable
/// `expected_common_dir_id` `(dev:ino)`, canonical `git-common-dir`, top-level worktree root,
/// and linked worktree `gitdir` registration including relative-path backlinks) AND is still on
/// `expected_branch` at `expected_commit`.
pub fn verify_host_worktree_for_fallback(
    runner: &dyn HostRunner,
    host_repo: &str,
    host_worktree_path: &str,
    expected_common_dir_id: &str,
    expected_branch: &str,
    expected_commit: &str,
) -> Result<(), String> {
    if expected_common_dir_id.is_empty() {
        return Err(
            "Original host repository identity is unknown; refusing to start hand-off fallback."
                .to_owned(),
        );
    }
    let listed = host_worktrees::list_worktrees(runner, host_repo).map_err(|e| {
        format!("Could not verify host worktrees for {host_repo} before hand-off fallback: {e}")
    })?;
    // Whose it is by now is looked at below, whether or not the host told in time.
    let mut registered = listed.worktrees.iter().chain(&listed.unsure);
    if !registered.any(|w| w.path == host_worktree_path) {
        return Err(format!(
            "Host worktree {host_worktree_path} is no longer a registered checkout of {host_repo}; refusing to start hand-off fallback."
        ));
    }
    let repo_common = host_canonical_git_dir(runner, host_repo, "--git-common-dir")?;
    let canon_wt = host_canonical_dir(runner, host_worktree_path)?;
    let live_toplevel = host_canonical_git_dir(runner, host_worktree_path, "--show-toplevel")?;
    if live_toplevel != canon_wt {
        return Err(format!(
            "Directory {host_worktree_path} is no longer the root of its Git worktree; refusing to start hand-off fallback."
        ));
    }
    let live_common = host_canonical_git_dir(runner, host_worktree_path, "--git-common-dir")?;
    if live_common != repo_common {
        return Err(format!(
            "Directory {host_worktree_path} now belongs to a different Git repository than {host_repo}; refusing to start hand-off fallback."
        ));
    }
    let live_common_id = host_dir_identity(runner, &live_common)?;
    if live_common_id != expected_common_dir_id {
        return Err(format!(
            "Repository at {host_repo} was replaced since the original move; refusing to start hand-off fallback."
        ));
    }
    let live_git_dir = host_canonical_git_dir(runner, host_worktree_path, "--git-dir")?;
    if live_git_dir != repo_common {
        let worktrees_prefix = format!("{repo_common}/worktrees/");
        if !live_git_dir.starts_with(&worktrees_prefix) {
            return Err(format!(
                "Worktree gitdir for {host_worktree_path} is not registered under {host_repo}; refusing to start hand-off fallback."
            ));
        }
        let gitdir_file = format!("{live_git_dir}/gitdir");
        // Run with `cwd = Some(&live_git_dir)` so relative `gitdir` backlinks
        // (from `git worktree add --relative-paths` / `worktree.useRelativePaths`)
        // resolve against the administrative worktree directory rather than `$HOME`.
        let gd_out = runner.run(
            &[
                "/bin/sh",
                "-c",
                "target=$(cat -- \"$1\") && d=$(dirname -- \"$target\") && cd -P -- \"$d\" && pwd -P",
                "_",
                &gitdir_file,
            ],
            Some(&live_git_dir),
            QUICK,
        )?;
        if !gd_out.succeeded() {
            return Err(format!(
                "Could not verify worktree registration for {host_worktree_path}: {}",
                gd_out.reason()
            ));
        }
        gd_out.require_complete_utf8("worktree gitdir")?;
        let registered_root = gd_out.stdout.trim().trim_end_matches('/');
        if registered_root != canon_wt {
            return Err(format!(
                "Worktree registration at {host_worktree_path} no longer matches {host_repo}; refusing to start hand-off fallback."
            ));
        }
    }
    verify_host_branch_and_head(runner, host_worktree_path, expected_branch, expected_commit)
}

/// Safely remove a host worktree created during a failed or abandoned move.
/// Verifies the worktree still belongs to `created.host_repo`, is on `created.branch`,
/// is STILL at `created.expected_head`, has ZERO tracked/untracked/ignored changes, and
/// invokes `git worktree remove` WITHOUT `--force`.
pub fn abandon_host_worktree(
    runner: &dyn HostRunner,
    created: &CreatedHostWorktree,
) -> Result<(), String> {
    let mut listed = host_worktrees::list_worktrees(runner, &created.host_repo)?;
    host_worktrees::ask_whose(runner, &created.host_repo, &mut listed, &created.path)?;
    let Some(entry) = listed.worktrees.iter().find(|w| w.path == created.path) else {
        return Err(format!(
            "{} is no longer a registered worktree of {}; refusing to delete it.",
            created.path, created.host_repo
        ));
    };
    if entry.branch.as_deref() != Some(created.branch.as_str()) {
        return Err(format!(
            "Host worktree {} is now on '{}' instead of '{}'; refusing to remove it.",
            created.path,
            entry.branch.as_deref().unwrap_or("<detached>"),
            created.branch
        ));
    }
    if !is_commit_sha(&created.expected_head) {
        return Err(format!(
            "Original commit for host worktree {} is unknown; refusing automatic removal.",
            created.path
        ));
    }
    let actual_head = host_rev_parse_commit(runner, &created.path, "HEAD^{commit}")?;
    if actual_head.as_deref() != Some(created.expected_head.as_str()) {
        return Err(format!(
            "Host worktree {} HEAD ({}) no longer matches original commit ({}); refusing to remove it.",
            created.path,
            actual_head.as_deref().unwrap_or("<missing>"),
            created.expected_head
        ));
    }
    let status = runner.run(
        &["git", "status", "--porcelain=v1", "--ignored=matching", "-uall"],
        Some(&created.path),
        QUICK,
    )?;
    if !status.succeeded() {
        return Err(format!("Could not inspect host worktree before removal: {}", status.reason()));
    }
    status.require_complete_utf8("git status")?;
    if !status.stdout.trim().is_empty() {
        return Err(format!(
            "Host worktree {} contains uncommitted, untracked, or ignored files; refusing to delete it automatically.",
            created.path
        ));
    }
    // Non-force removal only!
    host_worktrees::remove_worktree(
        runner,
        &created.host_repo,
        &created.path,
        HostRemoval::Unforced,
        None,
    )
    .map(|_| ())
}

// --- Transcript discovery, rewriting, and secure 0600 stdin upload (Claude and Pi) ---

/// Which agent kinds have proved, end-to-end exact resume across machines and folders.
///
/// Proved with real CLIs:
/// - **Claude Code**: copying `<session_id>.jsonl` to `~/.claude/projects/<encoded(host_cwd)>/<session_id>.jsonl`
///   with `0600` permissions and `cwd` updated resumes cleanly with `claude --resume <session_id>`.
/// - **Pi**: copying `<file>.jsonl` to `~/.pi/agent/sessions/--<encoded(host_cwd)>--/<file>.jsonl`
///   with `0600` permissions and rewriting the `"type":"session"` header's `"cwd"` resumes cleanly
///   with `pi --session <remote_path>`.
///
/// Not offered for exact resume (always hand-off prompt):
/// - **Codex**: rollout files have `session_meta`/`turn_context` `cwd` checks, SQLite thread indexes
///   (`state_5.sqlite`), and compressed `.jsonl.zst` variants; offline interactive resume stalled
///   without live API auth.
/// - **Antigravity**: conversations span SQLite databases with protobuf `file://` workspace URIs,
///   `.pb` state, and `brain/<id>` directories.
pub fn supports_exact_resume(kind: &str) -> bool {
    matches!(kind, "claude" | "pi")
}

/// Pi's session project directory name for a working directory:
/// strip leading `/` / `\` / `:`, replace `/`, `\`, `:` with `-`, and wrap in `--...--`.
pub fn pi_project_dir_name(worktree_path: &str) -> String {
    let trimmed = worktree_path.trim_start_matches(['/', '\\', ':']);
    let encoded: String =
        trimmed.chars().map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c }).collect();
    format!("--{encoded}--")
}

fn is_safe_transcript_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.contains("..")
        && name.ends_with(".jsonl")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_safe_path_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains(['/', '\\', '\0', '\n', '\r'])
        && !part.chars().any(char::is_control)
}

fn is_safe_remote_abs_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|p| p == "..")
}

/// Resolve the canonical (`pwd -P`) `$HOME` directory on the host so disclosed destination paths
/// match canonicalized worktree paths byte-for-byte even when `$HOME` traverses a symlink.
pub fn canonical_host_home(runner: &dyn HostRunner) -> Result<String, String> {
    let out = runner.run(&["/bin/sh", "-c", "cd -P -- \"$HOME\" && pwd -P"], None, QUICK)?;
    if !out.succeeded() {
        return Err(format!("Could not determine host home directory: {}", out.reason()));
    }
    out.require_complete_utf8("pwd -P")?;
    let home = out.stdout.trim().trim_end_matches('/').to_owned();
    if !is_safe_remote_abs_path(&home) {
        return Err(format!("Host returned an invalid home directory: '{home}'"));
    }
    Ok(home)
}

/// Verified snapshot of a local Claude or Pi transcript captured during preflight.
/// Holds the exact verified UTF-8 text read from the opened descriptor so preflight
/// excerpt parsing never reopens the pathname on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalTranscriptSnapshot {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub text: String,
}

/// Rewritten transcript payload ready for upload, with its post-rewrite SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedTranscript {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Error from preparing a local transcript for upload (distinguishing drift so the UI clears
/// stale consent and refreshes preflight).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptPrepError {
    Drifted(String),
    Failed(String),
}

impl TranscriptPrepError {
    pub fn message(&self) -> &str {
        match self {
            Self::Drifted(m) | Self::Failed(m) => m,
        }
    }

    pub fn is_drifted(&self) -> bool {
        matches!(self, Self::Drifted(_))
    }
}

/// Error from uploading a transcript to the host, preserving any partial temp file or uncertain
/// finalization artifact so recovery can safely inspect and clean up on reconnect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptUploadError {
    pub message: String,
    pub artifact: Option<Box<RemoteTranscriptArtifact>>,
}

/// Safely open and read a local regular transcript file without following symlinks and without
/// blocking on a substituted FIFO, verifying containment under `expected_root` and inode identity
/// against the opened descriptor.
fn read_verified_local_transcript(
    expected_root: &Path,
    candidate: &Path,
) -> Result<(PathBuf, Vec<u8>), String> {
    let root = fs::canonicalize(expected_root)
        .map_err(|e| format!("Could not resolve local transcript root: {e}"))?;
    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = open_opts
        .open(candidate)
        .map_err(|e| format!("Could not open local transcript (symlinks refused): {e}"))?;
    let fd_meta =
        file.metadata().map_err(|e| format!("Could not inspect opened local transcript: {e}"))?;
    if !fd_meta.file_type().is_file() {
        return Err("Local transcript is not a regular file.".to_owned());
    }
    if fd_meta.len() > MAX_TRANSCRIPT_BYTES {
        return Err(format!(
            "Local transcript exceeds the {} MiB transfer limit.",
            MAX_TRANSCRIPT_BYTES / (1024 * 1024)
        ));
    }
    let canon = fs::canonicalize(candidate)
        .map_err(|e| format!("Could not resolve local transcript path: {e}"))?;
    if !canon.starts_with(&root) {
        return Err("Local transcript is outside the agent's session directory.".to_owned());
    }
    #[cfg(unix)]
    {
        let path_meta = fs::symlink_metadata(&canon)
            .map_err(|e| format!("Could not verify local transcript identity: {e}"))?;
        if path_meta.dev() != fd_meta.dev() || path_meta.ino() != fd_meta.ino() {
            return Err("Local transcript changed on disk while opening; aborted.".to_owned());
        }
    }
    let mut raw = Vec::new();
    file.take(MAX_TRANSCRIPT_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("Could not read local transcript: {e}"))?;
    if raw.len() as u64 > MAX_TRANSCRIPT_BYTES {
        return Err("Local transcript grew past the transfer size limit.".to_owned());
    }
    Ok((canon, raw))
}

fn cwd_matches_local_worktree(
    cwd: &str,
    local_worktree: &str,
    local_canonical: Option<&str>,
) -> bool {
    if cwd == local_worktree || local_canonical == Some(cwd) {
        return true;
    }
    if let Some(lc) = local_canonical
        && let Ok(c) = fs::canonicalize(cwd)
        && c.to_str() == Some(lc)
    {
        return true;
    }
    false
}

/// Locate a local Claude session transcript strictly within this worktree's own project directory
/// under `claude_dir/projects` (never scanning unrelated project directories), verifying
/// `O_NOFOLLOW | O_NONBLOCK`, bounded size, and positive source-worktree `"cwd"` ownership.
pub fn find_local_claude_transcript(
    claude_dir: &Path,
    worktree_path: &str,
    session_id: &str,
) -> Option<LocalTranscriptSnapshot> {
    let id = validate_remote_session_id("claude", session_id)?;
    let projects = claude_dir.join("projects");
    let filename = format!("{id}.jsonl");
    let canon_wt = fs::canonicalize(worktree_path).ok().and_then(|p| p.to_str().map(str::to_owned));

    let mut candidates =
        vec![projects.join(claude_project_dir_name(worktree_path)).join(&filename)];
    if let Some(canon_str) = canon_wt.as_deref() {
        let direct_canon = projects.join(claude_project_dir_name(canon_str)).join(&filename);
        if direct_canon != candidates[0] {
            candidates.push(direct_canon);
        }
    }

    for candidate in candidates {
        let Ok((canon_path, raw)) = read_verified_local_transcript(&projects, &candidate) else {
            continue;
        };
        // Verify positive source ownership before ever offering exact resume.
        if rewrite_claude_transcript_cwd_with_limit(
            &raw,
            worktree_path,
            canon_wt.as_deref(),
            worktree_path,
            MAX_TRANSCRIPT_BYTES as usize,
        )
        .is_ok()
            && let Ok(text) = String::from_utf8(raw)
        {
            let bytes = text.len() as u64;
            let sha256 = sha256_hex(text.as_bytes());
            return Some(LocalTranscriptSnapshot { path: canon_path, bytes, sha256, text });
        }
    }
    None
}

/// Validate a local Pi session transcript file under `pi_sessions_dir`, verifying safe filename,
/// `O_NOFOLLOW | O_NONBLOCK`, bounded size, and positive `"type":"session"` header `"cwd"`
/// ownership matching `worktree_path`.
pub fn validate_local_pi_transcript(
    pi_sessions_dir: &Path,
    worktree_path: &str,
    transcript_path: &Path,
) -> Option<LocalTranscriptSnapshot> {
    let name = transcript_path.file_name()?.to_str()?;
    if !is_safe_transcript_filename(name) {
        return None;
    }
    let (canon_path, raw) =
        read_verified_local_transcript(pi_sessions_dir, transcript_path).ok()?;
    let canon_wt = fs::canonicalize(worktree_path).ok().and_then(|p| p.to_str().map(str::to_owned));
    if rewrite_pi_transcript_cwd_with_limit(
        &raw,
        worktree_path,
        canon_wt.as_deref(),
        worktree_path,
        MAX_TRANSCRIPT_BYTES as usize,
    )
    .is_err()
    {
        return None;
    }
    let text = String::from_utf8(raw).ok()?;
    let bytes = text.len() as u64;
    let sha256 = sha256_hex(text.as_bytes());
    Some(LocalTranscriptSnapshot { path: canon_path, bytes, sha256, text })
}

/// Validated remote destination for a Claude or Pi transcript upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTranscriptTarget {
    pub remote_home: String,
    pub rel_dir: String,
    pub filename: String,
    pub full_path: String,
}

/// Compute and validate the destination path on the host for a copied Claude or Pi transcript.
pub fn remote_transcript_target(
    kind: &str,
    remote_home: &str,
    host_worktree: &str,
    session_id: &str,
    local_transcript: &Path,
) -> Option<RemoteTranscriptTarget> {
    let home = remote_home.trim_end_matches('/');
    if !is_safe_remote_abs_path(home) || !is_safe_remote_abs_path(host_worktree) {
        return None;
    }
    match kind {
        "claude" => {
            let id = validate_remote_session_id("claude", session_id)?;
            let proj = claude_project_dir_name(host_worktree);
            if !is_safe_path_component(&proj) {
                return None;
            }
            let filename = format!("{id}.jsonl");
            if !is_safe_transcript_filename(&filename) {
                return None;
            }
            let rel_dir = format!(".claude/projects/{proj}");
            let full_path = format!("{home}/{rel_dir}/{filename}");
            Some(RemoteTranscriptTarget {
                remote_home: home.to_owned(),
                rel_dir,
                filename,
                full_path,
            })
        }
        "pi" => {
            let name = local_transcript.file_name()?.to_str()?;
            if !is_safe_transcript_filename(name) {
                return None;
            }
            let proj = pi_project_dir_name(host_worktree);
            if !is_safe_path_component(&proj) {
                return None;
            }
            let rel_dir = format!(".pi/agent/sessions/{proj}");
            let full_path = format!("{home}/{rel_dir}/{name}");
            let validated = validate_remote_session_id("pi", &full_path)?;
            Some(RemoteTranscriptTarget {
                remote_home: home.to_owned(),
                rel_dir,
                filename: name.to_owned(),
                full_path: validated,
            })
        }
        _ => None,
    }
}

/// Destination path string on the host for a copied Claude or Pi transcript.
pub fn remote_transcript_dest(
    kind: &str,
    remote_home: &str,
    host_worktree: &str,
    session_id: &str,
    local_transcript: &Path,
) -> Option<String> {
    remote_transcript_target(kind, remote_home, host_worktree, session_id, local_transcript)
        .map(|t| t.full_path)
}

fn push_bounded(
    out: &mut String,
    piece: &str,
    max_bytes: usize,
    label: &str,
) -> Result<(), String> {
    if out.len().saturating_add(piece.len()) > max_bytes {
        return Err(format!("Rewritten {label} transcript exceeds the transfer size limit."));
    }
    out.push_str(piece);
    Ok(())
}

/// Rewrite Claude JSONL records whose `"cwd"` matches the local worktree path to `host_worktree`,
/// enforcing the byte limit incrementally and requiring at least one matching source `"cwd"` record.
pub fn rewrite_claude_transcript_cwd(
    raw: &[u8],
    local_worktree: &str,
    local_canonical: Option<&str>,
    host_worktree: &str,
) -> Result<Vec<u8>, String> {
    rewrite_claude_transcript_cwd_with_limit(
        raw,
        local_worktree,
        local_canonical,
        host_worktree,
        MAX_TRANSCRIPT_BYTES as usize,
    )
}

fn rewrite_claude_transcript_cwd_with_limit(
    raw: &[u8],
    local_worktree: &str,
    local_canonical: Option<&str>,
    host_worktree: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let text =
        std::str::from_utf8(raw).map_err(|_| "Claude transcript is not valid UTF-8.".to_owned())?;
    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut matched_records = 0usize;
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if body.trim().is_empty() {
            push_bounded(&mut out, line, max_bytes, "Claude")?;
            continue;
        }
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body)
            && let Some(obj) = value.as_object_mut()
            && let Some(cwd) = obj.get("cwd").and_then(serde_json::Value::as_str)
            && cwd_matches_local_worktree(cwd, local_worktree, local_canonical)
        {
            matched_records += 1;
            obj.insert("cwd".to_owned(), serde_json::Value::String(host_worktree.to_owned()));
            let serialized = serde_json::to_string(&value)
                .map_err(|e| format!("Failed to serialize Claude transcript line: {e}"))?;
            push_bounded(&mut out, &serialized, max_bytes, "Claude")?;
            push_bounded(&mut out, nl, max_bytes, "Claude")?;
        } else {
            push_bounded(&mut out, line, max_bytes, "Claude")?;
        }
    }
    if matched_records == 0 {
        return Err(format!(
            "Claude transcript contains no records owned by '{local_worktree}'; refusing to copy."
        ));
    }
    Ok(out.into_bytes())
}

/// Rewrite Pi JSONL's first `"type": "session"` header line `"cwd"` to `host_worktree`,
/// requiring a non-empty string `"cwd"` matching `local_worktree` (or its canonical path)
/// and enforcing the byte limit incrementally.
pub fn rewrite_pi_transcript_cwd(
    raw: &[u8],
    local_worktree: &str,
    local_canonical: Option<&str>,
    host_worktree: &str,
) -> Result<Vec<u8>, String> {
    rewrite_pi_transcript_cwd_with_limit(
        raw,
        local_worktree,
        local_canonical,
        host_worktree,
        MAX_TRANSCRIPT_BYTES as usize,
    )
}

fn rewrite_pi_transcript_cwd_with_limit(
    raw: &[u8],
    local_worktree: &str,
    local_canonical: Option<&str>,
    host_worktree: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| "Pi session transcript is not valid UTF-8.".to_owned())?;
    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut rewrote_header = false;
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        if !rewrote_header && !body.trim().is_empty() {
            let mut value: serde_json::Value = serde_json::from_str(body).map_err(|_| {
                "Pi session file does not start with a valid JSON header.".to_owned()
            })?;
            let Some(obj) = value.as_object_mut() else {
                return Err("Pi session header is not a JSON object.".to_owned());
            };
            if obj.get("type").and_then(serde_json::Value::as_str) != Some("session") {
                return Err("Pi session file is missing its 'session' header.".to_owned());
            }
            let Some(cwd) = obj.get("cwd").and_then(serde_json::Value::as_str) else {
                return Err("Pi session header is missing a valid string 'cwd'; refusing to copy."
                    .to_owned());
            };
            if !cwd_matches_local_worktree(cwd, local_worktree, local_canonical) {
                return Err(format!(
                    "Pi session transcript belongs to '{cwd}', not '{local_worktree}'; refusing to copy."
                ));
            }
            obj.insert("cwd".to_owned(), serde_json::Value::String(host_worktree.to_owned()));
            let serialized = serde_json::to_string(&value)
                .map_err(|e| format!("Failed to serialize Pi session header: {e}"))?;
            push_bounded(&mut out, &serialized, max_bytes, "Pi")?;
            push_bounded(&mut out, nl, max_bytes, "Pi")?;
            rewrote_header = true;
        } else {
            push_bounded(&mut out, line, max_bytes, "Pi")?;
        }
    }
    if !rewrote_header {
        return Err("Pi session file is empty.".to_owned());
    }
    Ok(out.into_bytes())
}

/// Read a bounded local transcript file safely (`O_NOFOLLOW | O_NONBLOCK`, verified inside
/// `expected_root` with inode identity checked against the opened descriptor), optionally verify
/// its raw content digest matches the preflight-approved `expected_sha256`, and prepare rewritten
/// bytes for upload.
pub fn prepare_transcript_bytes(
    kind: &str,
    expected_root: &Path,
    local_transcript: &Path,
    local_worktree: &str,
    host_worktree: &str,
    expected_sha256: Option<&str>,
) -> Result<PreparedTranscript, TranscriptPrepError> {
    let (_canon, raw) = read_verified_local_transcript(expected_root, local_transcript)
        .map_err(TranscriptPrepError::Failed)?;
    if let Some(want_sha) = expected_sha256 {
        let actual_sha = sha256_hex(&raw);
        if actual_sha != want_sha {
            return Err(TranscriptPrepError::Drifted(
                "Local transcript changed on disk after preflight; review the updated size before opting in to copy it."
                    .to_owned(),
            ));
        }
    }
    let canon_wt =
        fs::canonicalize(local_worktree).ok().and_then(|p| p.to_str().map(str::to_owned));
    let bytes = match kind {
        "claude" => {
            rewrite_claude_transcript_cwd(&raw, local_worktree, canon_wt.as_deref(), host_worktree)
        }
        "pi" => rewrite_pi_transcript_cwd(&raw, local_worktree, canon_wt.as_deref(), host_worktree),
        _ => Err(format!("Exact transcript transfer is not supported for '{kind}'.")),
    }
    .map_err(TranscriptPrepError::Failed)?;
    let sha256 = sha256_hex(&bytes);
    Ok(PreparedTranscript { bytes, sha256 })
}

/// FD-bound Python 3 helper run on the remote host over `machine.exec`:
/// - Walks every path component under `remote_home` via `O_RDONLY | O_DIRECTORY | O_NOFOLLOW`
///   with `dir_fd` (refusing any ancestor symlink with exit 18).
/// - Opens every regular file with `O_NOFOLLOW | O_NONBLOCK` and verifies `S_ISREG` + `(dev, ino)`
///   on the opened FD before writing, hashing, linking, or removing.
/// - Streams transcript bytes strictly over `stdin` (never `argv`).
/// - Uses a caller-reserved `.tempest-tx-*` staging filename so recovery can always clean up
///   an interrupted single-shot or multi-chunk temp file without touching final transcripts.
/// - Publishes atomically via no-clobber `os.link(tmp, dest, src_dir_fd=leaf, dst_dir_fd=leaf)`
///   and verifies the published destination FD (`S_ISREG`, `(dev, ino) == (tmp_dev, tmp_ino)`,
///   `sha256 == want_sha`, `0600`) BEFORE unlinking `tmp` and reporting success; accepts an
///   existing regular non-symlink file ONLY if its SHA-256 matches `want_sha` (idempotent retry),
///   and refuses with exit 43 if a different file exists (never clobbering host-only turns).
const REMOTE_TRANSCRIPT_HELPER_PY: &str = r#"import errno, hashlib, os, stat, sys

def die(code, msg=""):
    if msg:
        sys.stderr.write(msg + "\n")
    sys.exit(code)

def valid_part(p):
    return bool(p) and p not in (".", "..") and "/" not in p and "\\" not in p and "\x00" not in p

def valid_tmp(p):
    return valid_part(p) and p.startswith(".tempest-tx-")

def open_dir_chain(home, rel, create):
    if not home.startswith("/") or home == "/":
        die(22, "invalid home")
    parts = rel.split("/")
    if not parts or not all(valid_part(p) for p in parts):
        die(22, "invalid rel_dir")
    try:
        cur = os.open(home, os.O_RDONLY | os.O_DIRECTORY)
    except OSError as e:
        die(18, str(e))
    for part in parts:
        flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
        nxt = None
        try:
            nxt = os.open(part, flags, dir_fd=cur)
        except FileNotFoundError:
            if not create:
                os.close(cur)
                return None
            try:
                os.mkdir(part, 0o700, dir_fd=cur)
            except FileExistsError:
                pass
            except OSError as e:
                os.close(cur)
                die(18, str(e))
            try:
                nxt = os.open(part, flags, dir_fd=cur)
            except OSError as e:
                os.close(cur)
                die(18, str(e))
        except OSError as e:
            os.close(cur)
            die(18, str(e))
        os.close(cur)
        cur = nxt
    return cur

def write_all_fd(fd, data):
    view = memoryview(data)
    total = 0
    while total < len(view):
        n = os.write(fd, view[total:])
        if n <= 0:
            die(1, "short write")
        total += n

def sha256_fd(fd):
    h = hashlib.sha256()
    while True:
        chunk = os.read(fd, 65536)
        if not chunk:
            break
        h.update(chunk)
    return h.hexdigest()

def parse_pair(s):
    a, b = s.split(":", 1)
    return int(a), int(b)

def safe_close(fd):
    try:
        os.close(fd)
    except OSError:
        pass

def safe_unlink_owned(leaf_fd, name, dev, ino):
    try:
        st = os.lstat(name, dir_fd=leaf_fd)
        if stat.S_ISREG(st.st_mode) and (st.st_dev, st.st_ino) == (dev, ino):
            os.unlink(name, dir_fd=leaf_fd)
        return True
    except FileNotFoundError:
        return True
    except OSError:
        return False

def publish_no_clobber(leaf_fd, tmp_name, tmp_dev, tmp_ino, filename, want_sha):
    try:
        st_tmp = os.lstat(tmp_name, dir_fd=leaf_fd)
    except OSError as e:
        die(18, str(e))
    if not stat.S_ISREG(st_tmp.st_mode) or (st_tmp.st_dev, st_tmp.st_ino) != (tmp_dev, tmp_ino):
        die(18, "staged temp file changed")
    try:
        os.link(tmp_name, filename, src_dir_fd=leaf_fd, dst_dir_fd=leaf_fd)
    except FileExistsError:
        unlinked = safe_unlink_owned(leaf_fd, tmp_name, tmp_dev, tmp_ino)
        try:
            efd = os.open(filename, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=leaf_fd)
        except OSError as e:
            die(18, str(e))
        try:
            est = os.fstat(efd)
            if not stat.S_ISREG(est.st_mode):
                die(18, "destination is not a regular file")
            got = sha256_fd(efd)
            if got == want_sha:
                os.fchmod(efd, 0o600)
                if not unlinked:
                    die(44, "existing identical transcript verified, but could not remove staged temp file")
                return
            die(43, "a different transcript already exists at destination")
        finally:
            safe_close(efd)
    except OSError as e:
        safe_unlink_owned(leaf_fd, tmp_name, tmp_dev, tmp_ino)
        die(18 if e.errno in (errno.ELOOP, errno.ENOTDIR, errno.EISDIR) else 1, str(e))

    # Verify the published destination inode AND content on an opened non-following FD
    # BEFORE unlinking our staged temp file or reporting success. Once `os.link` succeeds,
    # NEVER unlink `filename` by name (a concurrent writer could replace it atomically);
    # route ANY post-link verification mismatch, OSError, or staging-cleanup failure through
    # exit 44 (uncertain final) and never let cleanup/close mask an existing exit 44.
    try:
        dfd = os.open(filename, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=leaf_fd)
    except OSError as e:
        safe_unlink_owned(leaf_fd, tmp_name, tmp_dev, tmp_ino)
        die(44, str(e))
    verified = False
    try:
        try:
            dst = os.fstat(dfd)
            if not stat.S_ISREG(dst.st_mode) or (dst.st_dev, dst.st_ino) != (tmp_dev, tmp_ino):
                die(44, "published destination identity mismatch; destination state is uncertain")
            if sha256_fd(dfd) != want_sha:
                die(44, "published destination sha256 mismatch; destination state is uncertain")
            os.fchmod(dfd, 0o600)
            verified = True
        except OSError as e:
            die(44, str(e))
    finally:
        safe_close(dfd)
        unlinked = safe_unlink_owned(leaf_fd, tmp_name, tmp_dev, tmp_ino)
        if verified and not unlinked:
            die(44, "published transcript verified, but could not remove staged temp file")

cmd = sys.argv[1]
if cmd == "put-single":
    home, rel, tmp_name, filename, want_sha = sys.argv[2:7]
    if not valid_tmp(tmp_name) or not valid_part(filename):
        die(22, "invalid args")
    leaf = open_dir_chain(home, rel, True)
    owned_tmp = None
    try:
        os.fchmod(leaf, 0o700)
        try:
            dst_st = os.lstat(filename, dir_fd=leaf)
            if not stat.S_ISREG(dst_st.st_mode):
                die(18, "destination is not a regular file")
        except FileNotFoundError:
            pass
        tfd = os.open(tmp_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=leaf)
        h = hashlib.sha256()
        try:
            tst = os.fstat(tfd)
            owned_tmp = (tst.st_dev, tst.st_ino)
            while True:
                buf = sys.stdin.buffer.read(65536)
                if not buf:
                    break
                h.update(buf)
                write_all_fd(tfd, buf)
            os.fchmod(tfd, 0o600)
            os.fsync(tfd)
            tst = os.fstat(tfd)
            owned_tmp = (tst.st_dev, tst.st_ino)
        finally:
            safe_close(tfd)
        if h.hexdigest() != want_sha:
            safe_unlink_owned(leaf, tmp_name, owned_tmp[0], owned_tmp[1])
            owned_tmp = None
            die(41, "sha256 mismatch")
        publish_no_clobber(leaf, tmp_name, owned_tmp[0], owned_tmp[1], filename, want_sha)
        owned_tmp = None
    finally:
        if owned_tmp is not None:
            safe_unlink_owned(leaf, tmp_name, owned_tmp[0], owned_tmp[1])
        safe_close(leaf)

elif cmd == "init":
    home, rel, tmp_name, filename = sys.argv[2:6]
    if not valid_tmp(tmp_name) or not valid_part(filename):
        die(22, "invalid args")
    leaf = open_dir_chain(home, rel, True)
    try:
        os.fchmod(leaf, 0o700)
        lst = os.fstat(leaf)
        try:
            dst_st = os.lstat(filename, dir_fd=leaf)
            if not stat.S_ISREG(dst_st.st_mode):
                die(18, "destination is not a regular file")
        except FileNotFoundError:
            pass
        tfd = os.open(tmp_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=leaf)
        try:
            os.fchmod(tfd, 0o600)
            tst = os.fstat(tfd)
        finally:
            os.close(tfd)
        sys.stdout.write(f"{lst.st_dev}:{lst.st_ino}\n{tst.st_dev}:{tst.st_ino}\n")
    finally:
        os.close(leaf)

elif cmd == "append":
    home, rel, tmp_name, leaf_id, tmp_id, offset_s = sys.argv[2:8]
    if not valid_tmp(tmp_name):
        die(22, "invalid tmp_name")
    want_leaf = parse_pair(leaf_id)
    want_tmp = parse_pair(tmp_id)
    expected_offset = int(offset_s)
    leaf = open_dir_chain(home, rel, False)
    if leaf is None:
        die(18, "directory missing")
    try:
        lst = os.fstat(leaf)
        if (lst.st_dev, lst.st_ino) != want_leaf:
            die(18, "directory identity changed")
        try:
            tfd = os.open(tmp_name, os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=leaf)
        except OSError as e:
            die(18, str(e))
        try:
            tst = os.fstat(tfd)
            if not stat.S_ISREG(tst.st_mode) or (tst.st_dev, tst.st_ino) != want_tmp:
                die(18, "temp file identity changed")
            if tst.st_size != expected_offset:
                die(18, "temp file offset mismatch")
            os.lseek(tfd, expected_offset, os.SEEK_SET)
            while True:
                buf = sys.stdin.buffer.read(65536)
                if not buf:
                    break
                write_all_fd(tfd, buf)
        finally:
            os.close(tfd)
    finally:
        os.close(leaf)

elif cmd == "commit":
    home, rel, tmp_name, filename, leaf_id, tmp_id, want_sha = sys.argv[2:9]
    if not valid_tmp(tmp_name) or not valid_part(filename):
        die(22, "invalid args")
    want_leaf = parse_pair(leaf_id)
    want_tmp = parse_pair(tmp_id)
    leaf = open_dir_chain(home, rel, False)
    if leaf is None:
        die(18, "directory missing")
    try:
        lst = os.fstat(leaf)
        if (lst.st_dev, lst.st_ino) != want_leaf:
            die(18, "directory identity changed")
        try:
            tfd = os.open(tmp_name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=leaf)
        except OSError as e:
            die(18, str(e))
        try:
            tst = os.fstat(tfd)
            if not stat.S_ISREG(tst.st_mode) or (tst.st_dev, tst.st_ino) != want_tmp:
                die(18, "temp file identity changed")
            got = sha256_fd(tfd)
            if got != want_sha:
                safe_unlink_owned(leaf, tmp_name, want_tmp[0], want_tmp[1])
                die(41, "sha256 mismatch")
            os.fchmod(tfd, 0o600)
            os.fsync(tfd)
        finally:
            safe_close(tfd)
        publish_no_clobber(leaf, tmp_name, want_tmp[0], want_tmp[1], filename, want_sha)
    finally:
        safe_close(leaf)

elif cmd == "cleanup":
    home, rel, tmp_name = sys.argv[2:5]
    if not valid_tmp(tmp_name):
        die(22, "invalid tmp_name")
    leaf = open_dir_chain(home, rel, False)
    if leaf is None:
        sys.exit(0)
    try:
        try:
            st = os.lstat(tmp_name, dir_fd=leaf)
            if stat.S_ISREG(st.st_mode):
                try:
                    os.unlink(tmp_name, dir_fd=leaf)
                except FileNotFoundError:
                    pass
        except FileNotFoundError:
            pass
    finally:
        os.close(leaf)
else:
    die(22, "unknown cmd")
"#;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn validate_upload_target(target: &RemoteTranscriptTarget) -> Result<String, String> {
    if !is_safe_remote_abs_path(&target.remote_home)
        || target.rel_dir.is_empty()
        || !target.rel_dir.split('/').all(is_safe_path_component)
        || !is_safe_transcript_filename(&target.filename)
    {
        return Err("Invalid remote transcript destination.".to_owned());
    }
    let expected_full = format!("{}/{}/{}", target.remote_home, target.rel_dir, target.filename);
    if target.full_path != expected_full {
        return Err("Remote transcript destination path is inconsistent.".to_owned());
    }
    Ok(expected_full)
}

fn cleanup_temp_only(
    runner: &dyn HostRunner,
    target: &RemoteTranscriptTarget,
    tmp_name: &str,
) -> bool {
    runner
        .run(
            &[
                "python3",
                "-c",
                REMOTE_TRANSCRIPT_HELPER_PY,
                "cleanup",
                &target.remote_home,
                &target.rel_dir,
                tmp_name,
            ],
            None,
            QUICK,
        )
        .is_ok_and(|out| out.succeeded())
}

/// Safely clean up a recorded caller-reserved partial temporary staging file on the host using
/// FD-bound directory traversal. Never deletes an uncertain final transcript (which may have
/// predated this move and been matched by an idempotent retry before an acknowledgement dropped).
pub fn cleanup_remote_transcript_artifact(
    runner: &dyn HostRunner,
    artifact: &RemoteTranscriptArtifact,
) -> Result<(), String> {
    if !is_safe_remote_abs_path(&artifact.remote_home)
        || artifact.rel_dir.is_empty()
        || !artifact.rel_dir.split('/').all(is_safe_path_component)
        || !is_safe_transcript_filename(&artifact.filename)
    {
        return Err("Invalid remote transcript artifact metadata.".to_owned());
    }
    let Some(tmp_name) = artifact.staged_temp_name.as_deref() else {
        return Ok(());
    };
    if !tmp_name.starts_with(".tempest-tx-") || !is_safe_path_component(tmp_name) {
        return Err("Invalid remote temporary transcript filename.".to_owned());
    }
    let out = runner.run(
        &[
            "python3",
            "-c",
            REMOTE_TRANSCRIPT_HELPER_PY,
            "cleanup",
            &artifact.remote_home,
            &artifact.rel_dir,
            tmp_name,
        ],
        None,
        QUICK,
    )?;
    if out.succeeded() {
        Ok(())
    } else if out.code == Some(18) {
        Err(format!("Refused to clean up transcript through a symlink at {}.", artifact.full_path))
    } else {
        Err(format!("Could not clean up remote transcript artifact: {}", out.reason()))
    }
}

/// Upload `bytes` to `target` on the host over `machine.exec` stdin (never `argv`), bound to
/// verified directory/file descriptors (`O_DIRECTORY | O_NOFOLLOW`, `O_NOFOLLOW | O_NONBLOCK`,
/// `(dev, ino)` across chunks), enforcing `0700` dir / `0600` file, SHA-256 verification, and
/// atomic no-clobber publication (accepting an identical existing transcript as an idempotent
/// retry, refusing to overwrite a different existing transcript).
pub fn upload_transcript_to_host(
    runner: &dyn HostRunner,
    target: &RemoteTranscriptTarget,
    bytes: &[u8],
) -> Result<(), TranscriptUploadError> {
    upload_transcript_to_host_with_chunk_size(runner, target, bytes, UPLOAD_CHUNK_BYTES)
}

fn upload_transcript_to_host_with_chunk_size(
    runner: &dyn HostRunner,
    target: &RemoteTranscriptTarget,
    bytes: &[u8],
    chunk_size: usize,
) -> Result<(), TranscriptUploadError> {
    if bytes.len() as u64 > MAX_TRANSCRIPT_BYTES {
        return Err(TranscriptUploadError {
            message: "Transcript exceeds maximum transfer size.".to_owned(),
            artifact: None,
        });
    }
    let expected_full = validate_upload_target(target)
        .map_err(|message| TranscriptUploadError { message, artifact: None })?;
    let expected_sha = sha256_hex(bytes);
    // Reserve our own staging filename upfront so timeout/disconnect recovery on EITHER
    // single-shot or multi-chunk uploads knows the exact temp file to clean up.
    let tmp_name = format!(".tempest-tx-{}", uuid::Uuid::new_v4().simple());

    let make_artifact = |staged_temp_name: Option<String>, final_uncertain: bool| {
        Box::new(RemoteTranscriptArtifact {
            remote_home: target.remote_home.clone(),
            rel_dir: target.rel_dir.clone(),
            filename: target.filename.clone(),
            full_path: expected_full.clone(),
            staged_temp_name,
            final_uncertain,
            expected_sha256: expected_sha.clone(),
        })
    };

    // Single-shot FD-bound upload when the entire transcript fits in one stdin chunk.
    if bytes.len() <= chunk_size {
        let res = runner.run_with_stdin(
            &[
                "python3",
                "-c",
                REMOTE_TRANSCRIPT_HELPER_PY,
                "put-single",
                &target.remote_home,
                &target.rel_dir,
                &tmp_name,
                &target.filename,
                &expected_sha,
            ],
            None,
            bytes,
            QUICK,
        );
        return match res {
            Ok(out) if out.succeeded() => Ok(()),
            Ok(out) if out.code == Some(44) => {
                let cleaned_tmp = cleanup_temp_only(runner, target, &tmp_name);
                Err(TranscriptUploadError {
                    message: map_transcript_exit_error(out.code, &expected_full, &out.reason()),
                    artifact: Some(make_artifact((!cleaned_tmp).then_some(tmp_name), true)),
                })
            }
            Ok(out) if out.code.is_some() => {
                let cleaned = cleanup_temp_only(runner, target, &tmp_name);
                Err(TranscriptUploadError {
                    message: map_transcript_exit_error(out.code, &expected_full, &out.reason()),
                    artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
                })
            }
            Ok(out) => {
                // Timed out or killed by signal (`code == None`): remote helper may have
                // written a partial temp file or already published the final transcript.
                let cleaned_tmp = cleanup_temp_only(runner, target, &tmp_name);
                Err(TranscriptUploadError {
                    message: format!(
                        "Transcript transfer timed out or was interrupted while finalizing {expected_full}: {} (outcome on host is uncertain).",
                        out.reason()
                    ),
                    artifact: Some(make_artifact((!cleaned_tmp).then_some(tmp_name), true)),
                })
            }
            Err(err) => {
                let cleaned_tmp = cleanup_temp_only(runner, target, &tmp_name);
                Err(TranscriptUploadError {
                    message: format!(
                        "Connection dropped while transferring/finalizing transcript at {expected_full}: {err} (outcome on host is uncertain)."
                    ),
                    artifact: Some(make_artifact((!cleaned_tmp).then_some(tmp_name), true)),
                })
            }
        };
    }

    // Multi-chunk FD-bound upload: bind `(leaf_dev, leaf_ino)` and `(tmp_dev, tmp_ino)` across
    // every chunk and verify `offset` before each write.
    let init = match runner.run(
        &[
            "python3",
            "-c",
            REMOTE_TRANSCRIPT_HELPER_PY,
            "init",
            &target.remote_home,
            &target.rel_dir,
            &tmp_name,
            &target.filename,
        ],
        None,
        QUICK,
    ) {
        Ok(out) if out.succeeded() => out,
        Ok(out) => {
            let cleaned = cleanup_temp_only(runner, target, &tmp_name);
            let message = if out.code.is_some() {
                map_transcript_exit_error(out.code, &expected_full, &out.reason())
            } else {
                format!(
                    "Preparing transcript staging file on host timed out or was interrupted: {}",
                    out.reason()
                )
            };
            return Err(TranscriptUploadError {
                message,
                artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
            });
        }
        Err(err) => {
            let cleaned = cleanup_temp_only(runner, target, &tmp_name);
            return Err(TranscriptUploadError {
                message: format!("Could not prepare transcript directory on host: {err}"),
                artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
            });
        }
    };
    if let Err(message) = init.require_complete_utf8("transcript stage init") {
        let cleaned = cleanup_temp_only(runner, target, &tmp_name);
        return Err(TranscriptUploadError {
            message,
            artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
        });
    }
    let mut lines = init.stdout.lines();
    let (Some(leaf_id), Some(tmp_id)) = (lines.next(), lines.next()) else {
        let cleaned = cleanup_temp_only(runner, target, &tmp_name);
        return Err(TranscriptUploadError {
            message: "Host returned an unexpected transcript staging response.".to_owned(),
            artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
        });
    };

    let mut offset = 0usize;
    for chunk in bytes.chunks(chunk_size.max(1)) {
        let offset_s = offset.to_string();
        match runner.run_with_stdin(
            &[
                "python3",
                "-c",
                REMOTE_TRANSCRIPT_HELPER_PY,
                "append",
                &target.remote_home,
                &target.rel_dir,
                &tmp_name,
                leaf_id,
                tmp_id,
                &offset_s,
            ],
            None,
            chunk,
            QUICK,
        ) {
            Ok(out) if out.succeeded() => {
                offset += chunk.len();
            }
            Ok(out) => {
                let cleaned = cleanup_temp_only(runner, target, &tmp_name);
                return Err(TranscriptUploadError {
                    message: map_transcript_exit_error(out.code, &expected_full, &out.reason()),
                    artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
                });
            }
            Err(err) => {
                let cleaned = cleanup_temp_only(runner, target, &tmp_name);
                let tail = if cleaned {
                    "Partial temporary file on host was removed."
                } else {
                    "Could not remove the partial temporary transcript on host (will clean up on retry/abandon)."
                };
                return Err(TranscriptUploadError {
                    message: format!("Transcript upload interrupted: {err}. {tail}"),
                    artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
                });
            }
        }
    }

    let committed = runner.run(
        &[
            "python3",
            "-c",
            REMOTE_TRANSCRIPT_HELPER_PY,
            "commit",
            &target.remote_home,
            &target.rel_dir,
            &tmp_name,
            &target.filename,
            leaf_id,
            tmp_id,
            &expected_sha,
        ],
        None,
        QUICK,
    );
    match committed {
        Ok(out) if out.succeeded() => Ok(()),
        Ok(out) if out.code == Some(44) => {
            let cleaned_tmp = cleanup_temp_only(runner, target, &tmp_name);
            Err(TranscriptUploadError {
                message: map_transcript_exit_error(out.code, &expected_full, &out.reason()),
                artifact: Some(make_artifact((!cleaned_tmp).then_some(tmp_name), true)),
            })
        }
        Ok(out) if out.code.is_some() => {
            let cleaned = cleanup_temp_only(runner, target, &tmp_name);
            Err(TranscriptUploadError {
                message: map_transcript_exit_error(out.code, &expected_full, &out.reason()),
                artifact: (!cleaned).then(|| make_artifact(Some(tmp_name), false)),
            })
        }
        Ok(out) => {
            // Timed out or killed by signal during commit: the link may already have succeeded!
            let cleaned_tmp = cleanup_temp_only(runner, target, &tmp_name);
            Err(TranscriptUploadError {
                message: format!(
                    "Timed out or interrupted while finalizing transcript at {expected_full}: {} (the file may already exist on the host).",
                    out.reason()
                ),
                artifact: Some(make_artifact((!cleaned_tmp).then_some(tmp_name), true)),
            })
        }
        Err(err) => {
            // Transport dropped during commit: the link may already have succeeded on the host!
            let cleaned_tmp = cleanup_temp_only(runner, target, &tmp_name);
            Err(TranscriptUploadError {
                message: format!(
                    "Connection dropped while finalizing transcript at {expected_full}: {err} (the file may already exist on the host)."
                ),
                artifact: Some(make_artifact((!cleaned_tmp).then_some(tmp_name), true)),
            })
        }
    }
}

fn map_transcript_exit_error(code: Option<i32>, expected_full: &str, reason: &str) -> String {
    match code {
        Some(41) => "Uploaded transcript SHA-256 verification failed on host.".to_owned(),
        Some(43) => format!(
            "A different transcript already exists at {expected_full} on the host; refusing to overwrite existing host session history."
        ),
        Some(44) => format!(
            "Post-link verification failed for {expected_full}; destination state on host is uncertain."
        ),
        Some(18) => format!(
            "Refused to write transcript through a symlink, non-regular file, or changed directory at {expected_full}."
        ),
        _ => format!("Transcript transfer failed on host: {reason}"),
    }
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

/// Build the hand-off prompt Tempest sends to a fresh agent on the host.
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

    /// Local test runner with an isolated `HOME` and optional failure / truncation hooks.
    struct Scratch {
        home: String,
        fail_next: std::cell::RefCell<Option<String>>,
        truncate_next: std::cell::Cell<bool>,
    }

    impl Scratch {
        fn new(home: String) -> Self {
            Self {
                home,
                fail_next: std::cell::RefCell::new(None),
                truncate_next: std::cell::Cell::new(false),
            }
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
            let stdout_lossy = std::str::from_utf8(&out.stdout).is_err();
            let truncated = self.truncate_next.replace(false);
            Ok(host_worktrees::RunOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                truncated,
                stdout_lossy,
            })
        }

        fn run_with_stdin(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            stdin: &[u8],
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
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let mut child = command.spawn().map_err(|error| error.to_string())?;
            if let Some(mut pipe) = child.stdin.take() {
                pipe.write_all(stdin).map_err(|error| error.to_string())?;
            }
            let out = child.wait_with_output().map_err(|error| error.to_string())?;
            let stdout_lossy = std::str::from_utf8(&out.stdout).is_err();
            let truncated = self.truncate_next.replace(false);
            Ok(host_worktrees::RunOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                truncated,
                stdout_lossy,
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

    fn write_fake_ssh(dir: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-ssh.sh");
        fs::write(&script, "#!/bin/sh\nshift\nexec /bin/sh -c \"$1\"\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        bare: PathBuf,
        shared_url: String,
        local_repo: PathBuf,
        local_wt: PathBuf,
        host_home: PathBuf,
        host_repo: PathBuf,
        runner: Scratch,
    }

    struct FixtureTemplate {
        _dir: tempfile::TempDir,
        root: PathBuf,
        root_str: String,
        rewrite: Vec<PathBuf>,
    }

    fn find_paths_with_root(base: &Path, dir: &Path, needle: &[u8], out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let path = entry.path();
            if kind.is_dir() {
                find_paths_with_root(base, &path, needle, out);
            } else if kind.is_file()
                && let Ok(bytes) = fs::read(&path)
                && bytes.windows(needle.len()).any(|w| w == needle)
            {
                out.push(path.strip_prefix(base).unwrap().to_path_buf());
            }
        }
    }

    fn base_fixture_template() -> &'static FixtureTemplate {
        static TEMPLATE: std::sync::OnceLock<FixtureTemplate> = std::sync::OnceLock::new();
        TEMPLATE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let bare = root.join("remote.git");
            let local_repo = root.join("local-repo");
            let host_home = root.join("host-home");
            fs::create_dir_all(&local_repo).unwrap();
            fs::create_dir_all(&host_home).unwrap();
            fs::create_dir_all(root.join("worktrees")).unwrap();

            let shared_url = format!("ssh://git@example.test{}", bare.display());
            run_sh(
                &local_repo,
                "git init -q -b main && git config gc.auto 0 && git config maintenance.auto false \
                 && git config core.fsmonitor false && printf '.env\\n' > .gitignore \
                 && echo base > README.md && git add .gitignore README.md && git commit -q -m initial",
                None,
            );
            run_sh(
                &root,
                &format!("git clone -q --bare {} {}", local_repo.display(), bare.display()),
                None,
            );
            run_local_git_ok(&bare, &["config", "gc.auto", "0"]).unwrap();
            run_local_git_ok(&bare, &["config", "maintenance.auto", "false"]).unwrap();
            let fake_ssh = write_fake_ssh(&root);
            run_local_git_ok(&local_repo, &["config", "core.sshCommand", &fake_ssh]).unwrap();
            run_sh(
                &local_repo,
                &format!(
                    "git remote add origin {shared_url} \
                     && git fetch -q origin \
                     && git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main"
                ),
                None,
            );
            fs::write(host_home.join(".gitconfig"), format!("[core]\n\tsshCommand = {fake_ssh}\n"))
                .unwrap();
            let host_repo = host_home.join("tempest/repos/app");
            fs::create_dir_all(host_repo.parent().unwrap()).unwrap();
            run_sh(
                &host_home,
                &format!("git clone -q {shared_url} {}", host_repo.display()),
                Some(&host_home),
            );
            run_local_git_ok(&host_repo, &["config", "gc.auto", "0"]).unwrap();
            run_local_git_ok(&host_repo, &["config", "maintenance.auto", "false"]).unwrap();
            run_local_git_ok(&host_repo, &["config", "core.fsmonitor", "false"]).unwrap();

            let root_str = root.to_str().unwrap().to_owned();
            let mut rewrite = Vec::new();
            find_paths_with_root(&root, &root, root_str.as_bytes(), &mut rewrite);
            FixtureTemplate { _dir: dir, root, root_str, rewrite }
        })
    }

    fn copy_dir_all(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let kind = match entry.file_type() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                kind => kind.unwrap(),
            };
            let target = dst.join(entry.file_name());
            if kind.is_symlink() {
                if let Ok(link) = fs::read_link(entry.path()) {
                    #[cfg(unix)]
                    let _ = std::os::unix::fs::symlink(link, &target);
                }
            } else if kind.is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else {
                match fs::copy(entry.path(), target) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    copied => {
                        copied.unwrap();
                    }
                }
            }
        }
    }

    fn make_fixture(branch: &str) -> Fixture {
        let tpl = base_fixture_template();
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        copy_dir_all(&tpl.root, &root);
        let root_str = root.to_str().unwrap();
        for rel in &tpl.rewrite {
            let path = root.join(rel);
            let text = fs::read_to_string(&path).unwrap();
            fs::write(&path, text.replace(&tpl.root_str, root_str)).unwrap();
        }

        let bare = root.join("remote.git");
        let local_repo = root.join("local-repo");
        let local_wt = root.join("worktrees").join(branch);
        let host_home = root.join("host-home");
        let host_repo = host_home.join("tempest/repos/app");
        let shared_url = format!("ssh://git@example.test{}", bare.display());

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
        Fixture {
            _dir: dir,
            bare,
            shared_url,
            local_repo,
            local_wt: actual_wt,
            host_home,
            host_repo,
            runner,
        }
    }

    #[test]
    fn a_worktree_moves_to_a_clone_whose_path_goes_through_a_link() {
        let mut fx = make_fixture("feat-linked");
        // The clone was moved after it was saved, and a link left in its place.
        let moved = fx.host_home.join("moved");
        fs::rename(&fx.host_repo, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &fx.host_repo).unwrap();
        let (local, host, _) = inspect_shared(&fx, "feat-linked");
        assert_eq!(host.existing_worktree, None);
        assert!(host.dest_path.ends_with("/repos-app/feat-linked"), "{}", host.dest_path);

        // A link to one of its worktrees is not a clone to move to.
        let task = fx.host_home.join("task");
        run_sh(&moved, &format!("git worktree add -q -b task {}", task.display()), None);
        fx.host_repo = fx.host_home.join("link");
        std::os::unix::fs::symlink(&task, &fx.host_repo).unwrap();
        let linked = fx.host_repo.to_str().unwrap();
        let error =
            inspect_host(&fx.runner, linked, &fx.local_wt, "feat-linked", &local).unwrap_err();
        assert!(error.contains("not a Git repository's main checkout"), "{error}");
    }

    /// Another repository's worktree there is not listed for this one.
    #[test]
    fn a_worktree_moves_beside_what_is_already_in_its_folder_s_place() {
        let fx = make_fixture("feat-taken");
        let (_, host, _) = inspect_shared(&fx, "feat-taken");
        assert_eq!(host.worktree_name, "feat-taken");
        let there = &host.dest_path;
        run_sh(
            &fx.host_repo,
            &format!("git worktree add -q -b old {there} && rm -rf {there}"),
            None,
        );
        let other = fx.host_home.join("other");
        run_sh(
            &fx.host_home,
            &format!(
                "git clone -q {} other && git -C {} worktree add -q -b theirs {there}",
                fx.bare.display(),
                other.display()
            ),
            None,
        );
        let (_, host, _) = inspect_shared(&fx, "feat-taken");
        assert_eq!((host.worktree_name.as_str(), host.existing_worktree), ("feat-taken-2", None));

        // Names on the host that are not text do not matter to it.
        run_sh(
            &fx.host_repo,
            "git pack-refs --all && f=.git/packed-refs && sed 1d $f > $f.new \
             && printf '%s refs/heads/caf\\351\\n' $(git rev-parse HEAD) >> $f.new && mv $f.new $f",
            None,
        );
        let host_repo = fx.host_repo.to_str().unwrap();
        assert!(host_worktrees::taken_names(&fx.runner, host_repo).is_err());
        assert_eq!(inspect_shared(&fx, "feat-taken").1.worktree_name, "feat-taken-2");
    }

    fn inspect_shared(
        fx: &Fixture,
        name: &str,
    ) -> (LocalMoveInspect, HostMoveInspect, SharedRemote) {
        let local = inspect_local(&fx.local_wt, &fx.local_repo).unwrap();
        let host =
            inspect_host(&fx.runner, fx.host_repo.to_str().unwrap(), &fx.local_wt, name, &local)
                .unwrap();
        let shared = host.shared_remote.clone().expect("expected shared remote");
        (local, host, shared)
    }

    #[test]
    fn normalize_remote_endpoint_preserves_case_and_nondefault_ports() {
        assert_eq!(
            normalize_remote_endpoint("git@GitHub.com:Org/Repo.git"),
            Some("github.com/Org/Repo".to_owned())
        );
        assert_eq!(
            normalize_remote_endpoint("ssh://git@github.com:22/Org/Repo.git"),
            Some("github.com/Org/Repo".to_owned())
        );
        assert_eq!(
            normalize_remote_endpoint("https://github.com:443/Org/Repo"),
            Some("github.com/Org/Repo".to_owned())
        );
        assert_ne!(
            normalize_remote_endpoint("git@git.corp:Team/App.git"),
            normalize_remote_endpoint("git@git.corp:team/app.git")
        );
        assert_ne!(
            normalize_remote_endpoint("ssh://git@git.corp:2222/team/app.git"),
            normalize_remote_endpoint("ssh://git@git.corp/team/app.git")
        );
        assert_eq!(
            normalize_remote_endpoint("ssh://git@git.corp:2222/team/app.git"),
            Some("git.corp:2222/team/app".to_owned())
        );
        assert!(same_endpoint("git@git.corp:team/app.git", "https://git.corp/team/app"));
        assert!(!same_endpoint("git@git.corp:team/app.git", "https://git.corp/team/App"));
        assert!(!same_endpoint("/tmp/repo.git", "/tmp/repo.git"));
        // A path that starts in someone's home is another one in another's.
        for (a, b, same) in [
            ("alice@git.corp:app.git", "bob@git.corp:app.git", false),
            ("alice@git.corp:app.git", "git@git.corp:app.git", false),
            ("alice@git.corp:app.git", "git.corp:app.git", false),
            ("alice@git.corp:app.git", "https://git.corp/app", false),
            ("ssh://alice@git.corp/~/app", "ssh://bob@git.corp/~/app", false),
            ("ssh://alice@git.corp/%7E/app", "ssh://bob@git.corp/%7e/app", false),
            ("ssh://alice@git.corp/%7E/app", "ssh://bob@git.corp/%7E/app", false),
            ("ssh://alice:pw@git.corp/~/app", "ssh://alice@git.corp/~/app", true),
            // One that is named is the same whoever asks.
            ("ssh://alice@git.corp/~team/app", "ssh://bob@git.corp/~team/app", true),
            ("alice@git.corp:~team/app", "ssh://bob@git.corp/~team/app", true),
            ("alice@git.corp:app.git", "alice@GIT.corp:app", true),
            ("alice@git.corp:/srv/app.git", "bob@git.corp:/srv/app.git", true),
            ("ssh://alice@git.corp/srv/app", "ssh://bob@git.corp/srv/app", true),
            ("git@git.corp:app.git", "ssh://git@git.corp/app.git", true),
        ] {
            assert_eq!(same_endpoint(a, b), same, "{a} {b}");
            assert_eq!(same_endpoint(b, a), same, "{b} {a}");
        }
        assert_eq!(normalize_remote_endpoint("/tmp/repo.git"), None);
        assert_eq!(normalize_remote_endpoint("file:///tmp/repo.git"), None);
    }

    #[test]
    fn chained_instead_of_never_double_rewrites_and_follow_tags_never_pushes_tags() {
        let fx = make_fixture("feat-chain");
        let decoy_bare = fx.bare.parent().unwrap().join("decoy.git");
        run_sh(
            fx.bare.parent().unwrap(),
            &format!("git clone -q --bare {} {}", fx.bare.display(), decoy_bare.display()),
            None,
        );
        // Rule 1 rewrites https://alias.test/<bare> -> ssh://git@example.test<bare> (matches host).
        // Rule 2 would rewrite ssh://git@example.test -> ssh://git@decoy.test<decoy> if Git
        // re-evaluated `insteadOf` on the already-expanded URL!
        run_local_git_ok(
            &fx.local_repo,
            &["remote", "set-url", "origin", &format!("https://alias.test{}", fx.bare.display())],
        )
        .unwrap();
        run_local_git_ok(
            &fx.local_repo,
            &["config", "url.ssh://git@example.test.insteadOf", "https://alias.test"],
        )
        .unwrap();
        run_local_git_ok(
            &fx.local_repo,
            &[
                "config",
                &format!("url.ssh://git@decoy.test{}.insteadOf", decoy_bare.display()),
                &format!("ssh://git@example.test{}", fx.bare.parent().unwrap().display()),
            ],
        )
        .unwrap();
        // Also turn on push.followTags=true and create an annotated tag on the branch!
        run_local_git_ok(&fx.local_wt, &["config", "push.followTags", "true"]).unwrap();
        run_sh(&fx.local_wt, "git tag -a v1-private -m 'do not publish'", None);

        let (_, _, shared) = inspect_shared(&fx, "feat-chain");
        assert_eq!(shared.approved_push_url, fx.shared_url);

        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-chain",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

        // Real bare received the branch; decoy bare received NOTHING; tag was NOT pushed!
        let bare_tip = run_local_git_ok(&fx.bare, &["rev-parse", "refs/heads/feat-chain"])
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(bare_tip, pushed.commit);
        assert!(
            !local_ref_exists(&decoy_bare, "refs/heads/feat-chain").unwrap(),
            "chained insteadOf must NOT redirect push to decoy"
        );
        assert!(
            !local_ref_exists(&fx.bare, "refs/tags/v1-private").unwrap(),
            "push.followTags=true must NOT push tags"
        );
    }

    #[test]
    fn pushurl_and_push_instead_of_mismatches_are_refused() {
        let fx = make_fixture("feat-pushurl");
        run_sh(
            &fx.local_repo,
            "git remote set-url --push origin ssh://git@other.example/evil/repo.git",
            None,
        );
        let local = inspect_local(&fx.local_wt, &fx.local_repo).unwrap();
        let host = inspect_host(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            &fx.local_wt,
            "feat-pushurl",
            &local,
        )
        .unwrap();
        assert!(host.shared_remote.is_none());

        run_sh(
            &fx.local_repo,
            &format!(
                "git remote set-url --push origin {} \
                 && git remote set-url --push --add origin ssh://git@mirror.example/other.git",
                fx.shared_url
            ),
            None,
        );
        let local2 = inspect_local(&fx.local_wt, &fx.local_repo).unwrap();
        let host2 = inspect_host(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            &fx.local_wt,
            "feat-pushurl",
            &local2,
        )
        .unwrap();
        assert!(host2.shared_remote.is_none());
    }

    #[test]
    fn default_branch_refused_including_live_server_default_change_and_fail_closed() {
        let fx = make_fixture("main");
        let (local, host, shared) = inspect_shared(&fx, "local-repo");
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

        let err = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "main",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap_err();
        assert!(err.message.contains("default branch"));
        assert!(err.pushed_branch.is_none());

        let fx2 = make_fixture("develop");
        run_sh(
            &fx2.bare,
            "git branch develop main && git symbolic-ref HEAD refs/heads/develop",
            None,
        );
        let (local2, host2, shared2) = inspect_shared(&fx2, "develop");
        assert_eq!(shared2.remote_default_branch.as_deref(), Some("develop"));
        let blockers2 = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local2,
            host: Some(&host2),
            commit_wip: false,
            busy_agent: None,
        });
        assert!(
            blockers2
                .iter()
                .any(|b| matches!(b, MoveBlocker::DefaultBranch { branch } if branch == "develop")),
            "{blockers2:?}"
        );

        let fx3 = make_fixture("feat-unres");
        let main_sha = run_local_git_ok(&fx3.bare, &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();
        run_sh(&fx3.bare, &format!("printf '%s\\n' {main_sha} > HEAD"), None);
        let (local3, host3, shared3) = inspect_shared(&fx3, "feat-unres");
        assert!(shared3.remote_default_branch.is_none());
        let blockers3 = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local3,
            host: Some(&host3),
            commit_wip: false,
            busy_agent: None,
        });
        assert!(
            blockers3.iter().any(|b| matches!(b, MoveBlocker::RemoteDefaultBranchUnknown { .. })),
            "{blockers3:?}"
        );
    }

    #[test]
    fn wip_isolated_index_binds_exact_tree_handles_renames_metachars_and_refuses_force_staged_env()
    {
        let fx = make_fixture("feat-dirty");
        // Stage a git mv rename, add a literal metacharacter filename `[a]*.txt`, and write `.env`.
        run_sh(&fx.local_wt, "git mv feat.txt renamed.txt", None);
        fs::write(fx.local_wt.join("[a]*.txt"), "literal-glob\n").unwrap();
        fs::write(fx.local_wt.join(".env"), "SECRET=do-not-leak\n").unwrap();

        // 1. Force-staging `.env` MUST refuse WIP publication and preserve the user's index!
        run_sh(&fx.local_wt, "git add -f .env", None);
        let (local_ign, host_ign, shared_ign) = inspect_shared(&fx, "feat-dirty");
        assert!(local_ign.dirty_snapshot.dirty_ignored_paths.iter().any(|p| p == ".env"));
        let blockers_ign = evaluate_blockers(PreflightCheck {
            machine: "box",
            host_connected: true,
            host_repo_linked: true,
            in_flight: false,
            local: &local_ign,
            host: Some(&host_ign),
            commit_wip: true,
            busy_agent: None,
        });
        assert!(
            blockers_ign
                .iter()
                .any(|b| matches!(b, MoveBlocker::TrackedOrStagedIgnoredFiles { paths } if paths.contains(&".env".to_owned()))),
            "{blockers_ign:?}"
        );
        let err_ign = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-dirty",
            shared_remote: &shared_ign,
            machine: "box",
            approved_wip: Some(&local_ign.dirty_snapshot),
        })
        .unwrap_err();
        assert!(err_ign.message.contains(".env"), "{}", err_ign.message);
        assert!(!err_ign.created_wip_commit);
        // User's staged `.env` is preserved in the index untouched!
        let staged = run_local_git_ok(&fx.local_wt, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(staged.contains(".env"), "{staged}");
        // Unstage `.env` (keeping it on disk as untracked gitignored).
        run_sh(&fx.local_wt, "git rm --cached -q .env", None);

        // 2. Capture clean reviewed snapshot (staged rename + literal `[a]*.txt`; `.env` ignored).
        let (local, host, shared) = inspect_shared(&fx, "feat-dirty");
        assert!(local.dirty_snapshot.dirty_ignored_paths.is_empty());
        assert!(local.dirty_snapshot.tree_oid.is_some());

        // 3. Concurrent independent staging + subsequent worktree edit AFTER preflight and
        //    BEFORE acquiring `index.lock`: MUST refuse on drift WITHOUT moving HEAD or
        //    overwriting the user's independently staged version in `.git/index`!
        let head_before =
            run_local_git_ok(&fx.local_wt, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let wt_clone = fx.local_wt.clone();
        let hook_err = prepare_and_push_local_inner(
            LocalPushParams {
                local_worktree: &fx.local_wt,
                local_repo: &fx.local_repo,
                expected_branch: "feat-dirty",
                shared_remote: &shared,
                machine: "box",
                approved_wip: Some(&local.dirty_snapshot),
            },
            Some(&move || {
                fs::write(wt_clone.join("staged-only.txt"), "STAGED-V1\n").unwrap();
                let _ = run_local_git_ok(&wt_clone, &["add", "staged-only.txt"]);
                fs::write(wt_clone.join("staged-only.txt"), "WORKING-V2\n").unwrap();
            }),
        )
        .unwrap_err();
        assert!(hook_err.wip_drifted, "{}", hook_err.message);
        assert!(!hook_err.created_wip_commit, "must not advance HEAD on index drift");
        assert_eq!(
            run_local_git_ok(&fx.local_wt, &["rev-parse", "HEAD"]).unwrap().trim(),
            head_before
        );
        // Verify `git show :staged-only.txt` STILL holds STAGED-V1 while disk holds WORKING-V2!
        assert_eq!(
            run_local_git_ok(&fx.local_wt, &["show", ":staged-only.txt"]).unwrap(),
            "STAGED-V1\n"
        );
        assert_eq!(
            fs::read_to_string(fx.local_wt.join("staged-only.txt")).unwrap(),
            "WORKING-V2\n"
        );

        // Remove the injected file cleanly, re-inspect, and verify normal WIP push succeeds
        // end-to-end with the staged rename and literal `[a]*.txt`!
        run_sh(&fx.local_wt, "git rm --cached -f -q staged-only.txt", None);
        fs::remove_file(fx.local_wt.join("staged-only.txt")).unwrap();
        let (local2, host2, shared2) = inspect_shared(&fx, "feat-dirty");
        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-dirty",
            shared_remote: &shared2,
            machine: "box",
            approved_wip: Some(&local2.dirty_snapshot),
        })
        .unwrap();
        assert!(pushed.created_wip_commit);
        let _ = host;

        let setup = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            &host2.worktree_name,
            &pushed,
            Some("echo prepared > .prepared-marker"),
            false,
        )
        .unwrap();
        let host_wt = PathBuf::from(&setup.host_worktree_path);
        assert!(host_wt.join("renamed.txt").exists());
        assert_eq!(fs::read_to_string(host_wt.join("[a]*.txt")).unwrap(), "literal-glob\n");
        assert!(!host_wt.join(".env").exists());
    }

    #[test]
    fn push_default_tracking_to_main_never_pushes_to_main() {
        let fx = make_fixture("feat-track");
        run_sh(
            &fx.local_wt,
            "git config push.default tracking \
             && git config branch.feat-track.remote origin \
             && git config branch.feat-track.merge refs/heads/main",
            None,
        );
        let (_, _, shared) = inspect_shared(&fx, "feat-track");
        let main_before = run_local_git_ok(&fx.bare, &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();

        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-track",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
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
        let other = fx.host_home.join("other-clone");
        run_sh(
            &fx.host_home,
            &format!(
                "git clone -q {} {} \
                 && cd {} && git checkout -q -b feat-rej \
                 && echo conflict > conflict.txt && git add conflict.txt \
                 && git commit -q -m remote-commit && git push -q origin feat-rej:feat-rej",
                fx.shared_url,
                other.display(),
                other.display()
            ),
            Some(&fx.host_home),
        );
        let (_, _, shared) = inspect_shared(&fx, "feat-rej");
        let err = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-rej",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap_err();
        assert!(err.message.contains("Git push"));
        assert!(err.pushed_branch.is_none());
    }

    #[test]
    fn existing_host_checkout_does_not_overwrite_ignored_file() {
        let fx = make_fixture("feat-ignore");
        let (_, _, shared) = inspect_shared(&fx, "feat-ignore");
        let pushed1 = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-ignore",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();
        let setup1 = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-ignore",
            &pushed1,
            None,
            false,
        )
        .unwrap();

        let host_env = PathBuf::from(&setup1.host_worktree_path).join(".env");
        fs::write(&host_env, "HOST_SECRET=keep-me\n").unwrap();

        fs::write(fx.local_wt.join(".env"), "INCOMING_OVERWRITE=bad\n").unwrap();
        run_sh(&fx.local_wt, "git add -f .env && git commit -q -m 'track env'", None);
        let pushed2 = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-ignore",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

        let err = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-ignore",
            &pushed2,
            None,
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("fast-forward"), "{}", err.message);
        assert_eq!(fs::read_to_string(&host_env).unwrap(), "HOST_SECRET=keep-me\n");
    }

    #[test]
    fn prepare_failure_and_abandon_verify_expected_head_and_dirty_or_ignored_files() {
        let fx = make_fixture("feat-prep");
        let (_, _, shared) = inspect_shared(&fx, "feat-prep");
        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-prep",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

        let prep_err = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-prep",
            &pushed,
            Some("exit 42"),
            false,
        )
        .unwrap_err();
        assert!(prep_err.message.contains("Prepare script failed"), "{}", prep_err.message);
        assert!(prep_err.prepare_incomplete);
        let created = prep_err.created_host_worktree.clone().expect("created worktree metadata");

        // 0. Abandon fails closed if expected_head is empty/unknown.
        let mut unknown_head = created.clone();
        unknown_head.expected_head.clear();
        let unk_err = abandon_host_worktree(&fx.runner, &unknown_head).unwrap_err();
        assert!(unk_err.contains("unknown") && unk_err.contains("refusing"), "{unk_err}");

        // 1. Abandon refuses when an ignored user file exists.
        let host_env = PathBuf::from(&created.path).join(".env");
        fs::write(&host_env, "USER_DATA=1\n").unwrap();
        let ab_err = abandon_host_worktree(&fx.runner, &created).unwrap_err();
        assert!(ab_err.contains("refusing to delete"), "{ab_err}");
        fs::remove_file(&host_env).unwrap();

        // 2. Abandon refuses when a clean checkout on the SAME branch advanced to a new commit!
        run_sh(
            Path::new(&created.path),
            "echo extra > extra.txt && git add extra.txt && git commit -q -m 'host work'",
            Some(&fx.host_home),
        );
        let head_err = abandon_host_worktree(&fx.runner, &created).unwrap_err();
        assert!(head_err.contains("no longer matches original commit"), "{head_err}");
        // Reset back to expected_head so clean abandon succeeds.
        run_sh(
            Path::new(&created.path),
            &format!("git reset --hard -q {}", created.expected_head),
            Some(&fx.host_home),
        );

        // 3. Retry with prepare mutating HEAD -> refused before handover!
        let mut_err = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-prep",
            &pushed,
            Some("git checkout --detach HEAD"),
            true,
        )
        .unwrap_err();
        assert!(
            mut_err.message.contains("After running the prepare script"),
            "{}",
            mut_err.message
        );

        // 4. Abandon also refuses when worktree switched off `created.branch`.
        let wrong_br = abandon_host_worktree(&fx.runner, &created).unwrap_err();
        assert!(wrong_br.contains("refusing to remove"), "{wrong_br}");

        // Restore branch cleanly -> now abandon succeeds without `--force`.
        run_sh(Path::new(&created.path), "git checkout -q feat-prep", Some(&fx.host_home));
        abandon_host_worktree(&fx.runner, &created).unwrap();
        assert!(!Path::new(&created.path).exists());
    }

    #[test]
    fn setup_host_worktree_redacts_prepare_runner_errors() {
        struct FailPrepareRunner<'a> {
            inner: &'a dyn HostRunner,
            error: &'a str,
        }
        impl HostRunner for FailPrepareRunner<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if argv.first() == Some(&"/bin/sh")
                    && argv.get(1) == Some(&"-c")
                    && argv.get(2).is_some_and(|cmd| cmd.starts_with("exec 2>&1; "))
                {
                    return Err(self.error.to_owned());
                }
                self.inner.run(argv, cwd, within)
            }
        }

        let fx = make_fixture("feat-prep-err");
        let (_, _, shared) = inspect_shared(&fx, "feat-prep-err");
        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-prep-err",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

        let failing_runner = FailPrepareRunner {
            inner: &fx.runner,
            error: "transport failed: NPM_TOKEN=sample-value-98765",
        };
        let err = setup_host_worktree(
            &failing_runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-prep-err",
            &pushed,
            Some("echo hi"),
            false,
        )
        .unwrap_err();
        assert!(
            err.message.contains("transport failed: NPM_TOKEN=…"),
            "expected redacted runner error, got: {}",
            err.message
        );
        assert!(
            !err.message.contains("sample-value-98765"),
            "secret leaked in runner error: {}",
            err.message
        );
        assert!(err.prepare_incomplete);
    }

    #[test]
    fn unattached_host_branch_claimed_via_worktree_add_then_fast_forwarded() {
        let fx = make_fixture("feat-unattached");
        // Pre-create an unattached local branch `feat-unattached` on the host behind the pushed commit.
        run_sh(&fx.host_repo, "git branch feat-unattached main", Some(&fx.host_home));

        let (_, _, shared) = inspect_shared(&fx, "feat-unattached");
        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-unattached",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

        let setup = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-unattached",
            &pushed,
            None,
            false,
        )
        .unwrap();
        assert!(setup.created_new);
        assert_eq!(setup.head_commit, pushed.commit);
        assert_eq!(
            fs::read_to_string(PathBuf::from(&setup.host_worktree_path).join("feat.txt")).unwrap(),
            "feature\n"
        );
    }

    #[test]
    fn host_unreachable_mid_move_and_resume_then_abandon() {
        let fx = make_fixture("feat-resume");
        let (_, _, shared) = inspect_shared(&fx, "feat-resume");
        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-resume",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

        *fx.runner.fail_next.borrow_mut() = Some("box is out of reach".to_owned());
        let err = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-resume",
            &pushed,
            None,
            false,
        )
        .unwrap_err();
        assert!(err.pushed_branch.is_some());
        assert!(err.created_host_worktree.is_none());
        let described = err.describe();
        assert!(described.contains("remains on the remote"), "{described}");
        assert!(described.contains("left untouched"), "{described}");

        let setup1 = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-resume",
            &pushed,
            None,
            false,
        )
        .unwrap();
        assert!(setup1.created_new);
        assert_eq!(setup1.head_commit, pushed.commit);

        let setup2 = setup_host_worktree(
            &fx.runner,
            fx.host_repo.to_str().unwrap(),
            "origin",
            "feat-resume",
            &pushed,
            None,
            false,
        )
        .unwrap();
        assert!(!setup2.created_new);
        assert_eq!(setup2.host_worktree_path, setup1.host_worktree_path);

        let created = CreatedHostWorktree {
            host_repo: fx.host_repo.to_string_lossy().into_owned(),
            path: setup1.host_worktree_path.clone(),
            branch: "feat-resume".into(),
            expected_head: pushed.commit.clone(),
        };
        abandon_host_worktree(&fx.runner, &created).unwrap();
        assert!(!Path::new(&setup1.host_worktree_path).exists());
        assert!(fx.local_wt.join("feat.txt").exists());
    }

    #[test]
    fn host_head_mismatch_and_truncated_output_are_rejected() {
        let fx = make_fixture("feat-mismatch");
        let (_, _, shared) = inspect_shared(&fx, "feat-mismatch");
        let pushed = prepare_and_push_local(LocalPushParams {
            local_worktree: &fx.local_wt,
            local_repo: &fx.local_repo,
            expected_branch: "feat-mismatch",
            shared_remote: &shared,
            machine: "box",
            approved_wip: None,
        })
        .unwrap();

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
            false,
        )
        .unwrap_err();
        assert!(err.message.contains("does not match pushed commit"), "{}", err.message);

        fx.runner.truncate_next.set(true);
        let trunc_err =
            host_worktrees::list_worktrees(&fx.runner, fx.host_repo.to_str().unwrap()).unwrap_err();
        assert!(trunc_err.contains("truncated"), "{trunc_err}");
    }

    #[test]
    fn a_hand_off_is_checked_by_a_git_that_gives_no_full_paths() {
        let fx = make_fixture("feat-old-git");
        let old = host_worktrees::OldGit::new(&fx.runner, &fx.runner.home);
        let repo = fx.host_repo.to_string_lossy().into_owned();
        let worktree = fx.host_home.join("side").to_string_lossy().into_owned();
        run_local_git_ok(&fx.host_repo, &["worktree", "add", "-q", "-b", "side", &worktree])
            .unwrap();
        let commit = run_local_git_ok(&fx.host_repo, &["rev-parse", "HEAD"]).unwrap();

        let id = host_git_common_dir_identity(&old, &repo).unwrap();
        assert_eq!(host_git_common_dir_identity(&fx.runner, &repo), Ok(id.clone()));
        for (folder, branch) in [(&repo, "main"), (&worktree, "side")] {
            for flag in ["--show-toplevel", "--git-common-dir", "--git-dir"] {
                let named = host_canonical_git_dir(&old, folder, flag);
                assert_eq!(named, host_canonical_git_dir(&fx.runner, folder, flag));
            }
            let check = |id: &str| {
                verify_host_worktree_for_fallback(&old, &repo, folder, id, branch, commit.trim())
            };
            assert_eq!(check(&id), Ok(()), "{folder}");
            let error = check("1:1").unwrap_err();
            assert!(error.contains("was replaced"), "{error}");
        }

        // One that does not know what it is asked for names no folder, though
        // there is one that is called so.
        fs::create_dir(fx.host_repo.join("--git-common-dir")).unwrap();
        let older = host_worktrees::OldGit::without_worktrees(&fx.runner, &fx.runner.home);
        let error = host_git_common_dir_identity(&older, &repo).unwrap_err();
        assert!(error.contains("too old"), "{error}");
    }

    #[test]
    fn no_shared_remote_refused_and_sha256_commits_accepted() {
        assert!(is_commit_sha(&"a".repeat(40)));
        assert!(is_commit_sha(&"b".repeat(64)));
        assert!(!is_commit_sha(&"c".repeat(39)));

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

    #[test]
    fn claude_and_pi_transcript_rewrite_and_0600_stdin_upload() {
        let fx = make_fixture("feat-tx");
        let host_wt = "/srv/worktrees/app/feat-tx";
        let local_wt = fx.local_repo.to_string_lossy().into_owned();

        // Claude rewrite + bounded O_NOFOLLOW|O_NONBLOCK local read + stdin 0600 upload.
        let claude_root = fx._dir.path().join("local-home/.claude/projects");
        let claude_proj = claude_root.join(claude_project_dir_name(&local_wt));
        fs::create_dir_all(&claude_proj).unwrap();
        let claude_file = claude_proj.join("abc-123.jsonl");
        let claude_raw = format!(
            "{{\"type\":\"user\",\"cwd\":\"{local_wt}\",\"sessionId\":\"abc-123\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n\
             {{\"type\":\"assistant\",\"cwd\":\"/other\",\"sessionId\":\"abc-123\"}}\n"
        );
        fs::write(&claude_file, &claude_raw).unwrap();

        let snap =
            find_local_claude_transcript(claude_root.parent().unwrap(), &local_wt, "abc-123")
                .unwrap();
        assert_eq!(snap.bytes, claude_raw.len() as u64);

        // Unrelated Claude project directory MUST NOT be returned as a fallback.
        let other_proj = claude_root.join("-unrelated-project");
        fs::create_dir_all(&other_proj).unwrap();
        fs::write(
            other_proj.join("other-sid.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"/unrelated/project\",\"sessionId\":\"other-sid\"}\n",
        )
        .unwrap();
        assert!(
            find_local_claude_transcript(claude_root.parent().unwrap(), &local_wt, "other-sid")
                .is_none(),
            "Claude lookup must never fall back to another project's transcript"
        );

        // Claude transcript with zero records matching local_wt MUST be refused.
        let zero_match = claude_proj.join("zero-match.jsonl");
        fs::write(
            &zero_match,
            "{\"type\":\"user\",\"cwd\":\"/someone/else\",\"sessionId\":\"zero-match\"}\n",
        )
        .unwrap();
        assert!(
            find_local_claude_transcript(claude_root.parent().unwrap(), &local_wt, "zero-match")
                .is_none()
        );
        assert!(
            prepare_transcript_bytes("claude", &claude_root, &zero_match, &local_wt, host_wt, None)
                .is_err()
        );

        // Content SHA-256 drift between preflight and upload MUST return Drifted.
        let drift_err = prepare_transcript_bytes(
            "claude",
            &claude_root,
            &snap.path,
            &local_wt,
            host_wt,
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        )
        .unwrap_err();
        assert!(drift_err.is_drifted(), "{drift_err:?}");

        // Incremental byte limit prevents unbounded expansion.
        let exp_err = rewrite_claude_transcript_cwd_with_limit(
            claude_raw.as_bytes(),
            &local_wt,
            None,
            &format!("/{}", "a".repeat(200)),
            claude_raw.len() + 10,
        )
        .unwrap_err();
        assert!(exp_err.contains("transfer size limit"), "{exp_err}");

        let prepared = prepare_transcript_bytes(
            "claude",
            &claude_root,
            &snap.path,
            &local_wt,
            host_wt,
            Some(&snap.sha256),
        )
        .unwrap();
        let text = String::from_utf8(prepared.bytes.clone()).unwrap();
        assert!(text.contains(&format!("\"cwd\":\"{host_wt}\"")));
        assert!(text.contains("\"cwd\":\"/other\""));

        let target = remote_transcript_target(
            "claude",
            fx.host_home.to_str().unwrap(),
            host_wt,
            "abc-123",
            &snap.path,
        )
        .unwrap();
        upload_transcript_to_host(&fx.runner, &target, &prepared.bytes).unwrap();
        assert_eq!(fs::read(&target.full_path).unwrap(), prepared.bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&target.full_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(Path::new(&target.full_path).parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        // Idempotent retry with identical transcript bytes MUST succeed.
        upload_transcript_to_host(&fx.runner, &target, &prepared.bytes).unwrap();

        // Existing DIFFERENT transcript on host (e.g. host accumulated turns) MUST NOT be clobbered!
        let host_extra = format!("{text}{{\"type\":\"assistant\",\"text\":\"host-only turn\"}}\n");
        fs::write(&target.full_path, &host_extra).unwrap();
        let clobber_err =
            upload_transcript_to_host(&fx.runner, &target, &prepared.bytes).unwrap_err();
        assert!(clobber_err.message.contains("refusing to overwrite"), "{}", clobber_err.message);
        assert_eq!(fs::read_to_string(&target.full_path).unwrap(), host_extra);

        // Pi rewrite + required string cwd verification + 0600 stdin upload.
        let pi_root = fx._dir.path().join("local-home/.pi/agent/sessions");
        let pi_proj = pi_root.join(pi_project_dir_name(&local_wt));
        fs::create_dir_all(&pi_proj).unwrap();
        let pi_file = pi_proj.join("2026-12-05T10-00-00-000Z_sid-1.jsonl");
        let pi_raw = format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"sid-1\",\"cwd\":\"{local_wt}\"}}\n\
             {{\"type\":\"message\",\"id\":\"m1\",\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n"
        );
        fs::write(&pi_file, &pi_raw).unwrap();
        let pi_snap = validate_local_pi_transcript(&pi_root, &local_wt, &pi_file).unwrap();
        let pi_prepared = prepare_transcript_bytes(
            "pi",
            &pi_root,
            &pi_snap.path,
            &local_wt,
            host_wt,
            Some(&pi_snap.sha256),
        )
        .unwrap();
        let pi_text = String::from_utf8(pi_prepared.bytes.clone()).unwrap();
        assert!(pi_text.lines().next().unwrap().contains(&format!("\"cwd\":\"{host_wt}\"")));
        assert!(pi_text.contains("\"content\":\"hello\""));
        assert_eq!(pi_project_dir_name("/srv/my.repo_v2"), "--srv-my.repo_v2--");

        // Pi header cwd mismatch, missing cwd, and non-string cwd MUST all be refused!
        for bad_pi in [
            "{\"type\":\"session\",\"version\":3,\"id\":\"sid-2\",\"cwd\":\"/unrelated/wt\"}\n",
            "{\"type\":\"session\",\"version\":3,\"id\":\"sid-3\"}\n",
            "{\"type\":\"session\",\"version\":3,\"id\":\"sid-4\",\"cwd\":123}\n",
        ] {
            let err =
                rewrite_pi_transcript_cwd(bad_pi.as_bytes(), &local_wt, None, host_wt).unwrap_err();
            assert!(err.contains("refusing to copy"), "{bad_pi} -> {err}");
        }

        let pi_target = remote_transcript_target(
            "pi",
            fx.host_home.to_str().unwrap(),
            host_wt,
            "sid-1",
            &pi_snap.path,
        )
        .unwrap();
        upload_transcript_to_host(&fx.runner, &pi_target, &pi_prepared.bytes).unwrap();
        assert_eq!(fs::read(&pi_target.full_path).unwrap(), pi_prepared.bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&pi_target.full_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Exact resume support table.
        assert!(supports_exact_resume("claude"));
        assert!(supports_exact_resume("pi"));
        assert!(!supports_exact_resume("codex"));
        assert!(!supports_exact_resume("antigravity"));
    }

    #[cfg(unix)]
    #[test]
    fn transcript_transfer_refuses_symlinks_fifos_ancestor_swaps_and_tracks_uncertain_recovery() {
        use std::os::unix::fs::symlink;

        let fx = make_fixture("feat-sym");
        let host_wt = "/srv/worktrees/app/feat-sym";
        let local_wt = fx.local_repo.to_string_lossy().into_owned();

        // 1. Local symlink transcript refused by O_NOFOLLOW.
        let claude_root = fx._dir.path().join("local-home/.claude/projects");
        let proj = claude_root.join(claude_project_dir_name(&local_wt));
        fs::create_dir_all(&proj).unwrap();
        let outside_secret = fx._dir.path().join("secret.txt");
        fs::write(&outside_secret, "TOP_SECRET").unwrap();
        let link_tx = proj.join("sym-1.jsonl");
        symlink(&outside_secret, &link_tx).unwrap();
        assert!(
            prepare_transcript_bytes("claude", &claude_root, &link_tx, &local_wt, host_wt, None)
                .is_err()
        );

        // 2. Local substituted FIFO fails immediately via O_NONBLOCK without blocking!
        let fifo_tx = proj.join("fifo-1.jsonl");
        let mkfifo = Command::new("mkfifo").arg(&fifo_tx).status().unwrap();
        assert!(mkfifo.success());
        let fifo_err =
            prepare_transcript_bytes("claude", &claude_root, &fifo_tx, &local_wt, host_wt, None)
                .unwrap_err();
        assert!(fifo_err.message().contains("regular file"), "{fifo_err:?}");

        // 3. Remote ancestor symlink (`~/.claude/projects` -> outside dir) refused.
        let outside_dir = fx._dir.path().join("outside-host");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::create_dir_all(fx.host_home.join(".claude")).unwrap();
        symlink(&outside_dir, fx.host_home.join(".claude/projects")).unwrap();
        let target = remote_transcript_target(
            "claude",
            fx.host_home.to_str().unwrap(),
            host_wt,
            "sym-2",
            Path::new("sym-2.jsonl"),
        )
        .unwrap();
        let err =
            upload_transcript_to_host(&fx.runner, &target, b"{\"type\":\"user\"}\n").unwrap_err();
        assert!(err.message.contains("symlink"), "{}", err.message);
        assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());

        // 4. Remote destination file symlink refused without modifying target.
        fs::remove_file(fx.host_home.join(".claude/projects")).unwrap();
        let leaf_dir = Path::new(&target.full_path).parent().unwrap();
        fs::create_dir_all(leaf_dir).unwrap();
        let victim = fx._dir.path().join("victim.txt");
        fs::write(&victim, "KEEP_ME").unwrap();
        symlink(&victim, &target.full_path).unwrap();
        let err =
            upload_transcript_to_host(&fx.runner, &target, b"{\"type\":\"user\"}\n").unwrap_err();
        assert!(err.message.contains("symlink"), "{}", err.message);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "KEEP_ME");
        fs::remove_file(&target.full_path).unwrap();

        // 5. Multi-chunk FD-bound upload refuses ancestor symlink swap BETWEEN chunks
        //    without disclosing chunk bytes to the replacement directory!
        let payload = b"{\"type\":\"user\",\"content\":\"CHUNK_ONE_AND_CHUNK_TWO_SECRET\"}\n";
        let decoy_dir = fx._dir.path().join("decoy-projects");
        let decoy_leaf = decoy_dir.join(claude_project_dir_name(host_wt));
        fs::create_dir_all(&decoy_leaf).unwrap();
        struct SwapAncestorBeforeSecondChunk<'a> {
            inner: &'a Scratch,
            host_home: PathBuf,
            decoy_dir: PathBuf,
            decoy_leaf: PathBuf,
            append_calls: std::cell::Cell<usize>,
            swapped: std::cell::Cell<bool>,
        }
        impl HostRunner for SwapAncestorBeforeSecondChunk<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                self.inner.run(argv, cwd, within)
            }
            fn run_with_stdin(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                stdin: &[u8],
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                let n = self.append_calls.get();
                self.append_calls.set(n + 1);
                if n == 1 && !self.swapped.replace(true) {
                    // Replace `~/.claude/projects` with a symlink to `decoy_dir` containing
                    // a same-named regular file before chunk 2 is sent!
                    let tmp_name = argv[6];
                    fs::write(self.decoy_leaf.join(tmp_name), b"decoy").unwrap();
                    let projects = self.host_home.join(".claude/projects");
                    let moved_aside = self.host_home.join(".claude/projects.orig");
                    fs::rename(&projects, &moved_aside).unwrap();
                    symlink(&self.decoy_dir, &projects).unwrap();
                }
                self.inner.run_with_stdin(argv, cwd, stdin, within)
            }
        }
        let swapper = SwapAncestorBeforeSecondChunk {
            inner: &fx.runner,
            host_home: fx.host_home.clone(),
            decoy_dir: decoy_dir.clone(),
            decoy_leaf: decoy_leaf.clone(),
            append_calls: std::cell::Cell::new(0),
            swapped: std::cell::Cell::new(false),
        };
        let swap_err =
            upload_transcript_to_host_with_chunk_size(&swapper, &target, payload, 16).unwrap_err();
        assert!(swap_err.message.contains("symlink"), "{}", swap_err.message);
        // Decoy file MUST NOT have received chunk 2's secret bytes!
        for entry in fs::read_dir(&decoy_leaf).unwrap().flatten() {
            assert_eq!(fs::read(entry.path()).unwrap(), b"decoy");
        }
        // Restore original projects directory for step 6.
        fs::remove_file(fx.host_home.join(".claude/projects")).unwrap();
        fs::rename(
            fx.host_home.join(".claude/projects.orig"),
            fx.host_home.join(".claude/projects"),
        )
        .unwrap();
        for entry in fs::read_dir(leaf_dir).unwrap().flatten() {
            let _ = fs::remove_file(entry.path());
        }

        // 6. Disconnect during multi-chunk append where cleanup ALSO fails records partial temp
        //    artifact; `cleanup_remote_transcript_artifact` removes it safely on reconnect.
        struct DisconnectMidUpload<'a> {
            inner: &'a Scratch,
            disconnected: std::cell::Cell<bool>,
        }
        impl HostRunner for DisconnectMidUpload<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if self.disconnected.get() {
                    return Err("simulated SSH disconnect".to_owned());
                }
                self.inner.run(argv, cwd, within)
            }
            fn run_with_stdin(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                stdin: &[u8],
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if !self.disconnected.replace(true) {
                    // Let chunk 1 succeed, then fail chunk 2 + cleanup!
                    return self.inner.run_with_stdin(argv, cwd, stdin, within);
                }
                Err("simulated SSH disconnect".to_owned())
            }
        }
        let drop_mid =
            DisconnectMidUpload { inner: &fx.runner, disconnected: std::cell::Cell::new(false) };
        let mid_err =
            upload_transcript_to_host_with_chunk_size(&drop_mid, &target, payload, 16).unwrap_err();
        let art = mid_err.artifact.expect("must record uncleaned temp artifact");
        assert!(!art.final_uncertain);
        assert!(art.staged_temp_name.is_some());
        // Temp file is still on disk until recovery cleanup runs.
        assert_eq!(fs::read_dir(leaf_dir).unwrap().count(), 1);
        cleanup_remote_transcript_artifact(&fx.runner, &art).unwrap();
        assert_eq!(fs::read_dir(leaf_dir).unwrap().count(), 0);

        // 7. Lost ack on an idempotent upload against a PRE-EXISTING identical host file MUST
        //    record `final_uncertain = true`, and cleanup MUST NEVER delete the host's final file!
        fs::write(&target.full_path, payload).unwrap();
        struct DropAfterCommit<'a> {
            inner: &'a Scratch,
        }
        impl HostRunner for DropAfterCommit<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if argv.get(3) == Some(&"commit") {
                    // Simulate idempotent commit succeeding on host before the reply drops!
                    let _ = self.inner.run(argv, cwd, within)?;
                    return Err("SSH link dropped while reading commit reply".to_owned());
                }
                self.inner.run(argv, cwd, within)
            }
            fn run_with_stdin(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                stdin: &[u8],
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                self.inner.run_with_stdin(argv, cwd, stdin, within)
            }
        }
        let drop_commit = DropAfterCommit { inner: &fx.runner };
        let commit_err =
            upload_transcript_to_host_with_chunk_size(&drop_commit, &target, payload, 16)
                .unwrap_err();
        assert!(
            commit_err.message.contains("may already exist"),
            "must report uncertain finalization, got: {}",
            commit_err.message
        );
        let unc_art = commit_err.artifact.expect("must record uncertain final artifact");
        assert!(unc_art.final_uncertain);
        // Cleanup MUST preserve the pre-existing identical host transcript!
        cleanup_remote_transcript_artifact(&fx.runner, &unc_art).unwrap();
        assert_eq!(
            fs::read(&target.full_path).unwrap(),
            payload,
            "cleanup must never delete an uncertain final transcript that may have predated the move"
        );
        fs::remove_file(&target.full_path).unwrap();

        // 8. Single-shot `machine.exec` timeout arrives as `Ok(RunOutput { code: None })` —
        //    must treat as interrupted/uncertain, record caller-reserved `staged_temp_name` when
        //    immediate cleanup fails, and clean up that exact temp file on reconnect.
        struct TimeoutSingleShot<'a> {
            inner: &'a Scratch,
            leaf_dir: PathBuf,
        }
        impl HostRunner for TimeoutSingleShot<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if argv.get(3) == Some(&"cleanup") {
                    return Err("still disconnected during immediate cleanup".to_owned());
                }
                self.inner.run(argv, cwd, within)
            }
            fn run_with_stdin(
                &self,
                argv: &[&str],
                _cwd: Option<&str>,
                _stdin: &[u8],
                _within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                // Simulate helper having created the caller-reserved temp file before timing out.
                let tmp_name = argv[6];
                fs::write(self.leaf_dir.join(tmp_name), b"partial-single-shot").unwrap();
                Ok(host_worktrees::RunOutput {
                    code: None,
                    stdout: String::new(),
                    stderr: "timed out".to_owned(),
                    truncated: false,
                    stdout_lossy: false,
                })
            }
        }
        let timeout_runner =
            TimeoutSingleShot { inner: &fx.runner, leaf_dir: leaf_dir.to_path_buf() };
        let timeout_err =
            upload_transcript_to_host_with_chunk_size(&timeout_runner, &target, payload, 4096)
                .unwrap_err();
        assert!(
            timeout_err.message.contains("timed out") && timeout_err.message.contains("uncertain"),
            "{}",
            timeout_err.message
        );
        let timeout_art = timeout_err.artifact.expect("must record artifact on code: None timeout");
        assert!(timeout_art.final_uncertain);
        let staged = timeout_art
            .staged_temp_name
            .as_deref()
            .expect("must record caller-reserved staged_temp_name on single-shot timeout");
        assert!(leaf_dir.join(staged).is_file());
        cleanup_remote_transcript_artifact(&fx.runner, &timeout_art).unwrap();
        assert!(!leaf_dir.join(staged).exists(), "cleanup must remove caller-reserved temp file");

        // 9. `probe_host_python3` accepts >= 3.6 and reports clear reasons for missing or < 3.6.
        assert_eq!(probe_host_python3(&fx.runner), None);
        struct FakePyRunner {
            code: Option<i32>,
            stdout: &'static str,
            stderr: &'static str,
        }
        impl HostRunner for FakePyRunner {
            fn run(
                &self,
                _argv: &[&str],
                _cwd: Option<&str>,
                _within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                Ok(host_worktrees::RunOutput {
                    code: self.code,
                    stdout: self.stdout.to_owned(),
                    stderr: self.stderr.to_owned(),
                    truncated: false,
                    stdout_lossy: false,
                })
            }
        }
        let old_py = probe_host_python3(&FakePyRunner { code: Some(2), stdout: "3.5", stderr: "" })
            .expect("3.5 must be rejected");
        assert!(old_py.contains("3.5") && old_py.contains("3.6"), "{old_py}");
        let missing_py = probe_host_python3(&FakePyRunner {
            code: Some(127),
            stdout: "",
            stderr: "python3: not found",
        })
        .expect("missing python3 must be rejected");
        assert!(missing_py.contains("3.6"), "{missing_py}");

        // 10. Substituted staging temp file before commit leaves NO polluted final session file
        //     in `leaf_dir`, and exit 44 (uncertain post-link verification) records `final_uncertain = true`.
        struct SwapTempBeforeCommit<'a> {
            inner: &'a Scratch,
            leaf_dir: PathBuf,
        }
        impl HostRunner for SwapTempBeforeCommit<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if argv.get(3) == Some(&"commit") {
                    let tmp_name = argv[6];
                    let tmp_path = self.leaf_dir.join(tmp_name);
                    fs::remove_file(&tmp_path).unwrap();
                    fs::write(&tmp_path, b"substituted-evil-payload").unwrap();
                }
                self.inner.run(argv, cwd, within)
            }
            fn run_with_stdin(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                stdin: &[u8],
                within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                self.inner.run_with_stdin(argv, cwd, stdin, within)
            }
        }
        let swap_tmp = SwapTempBeforeCommit { inner: &fx.runner, leaf_dir: leaf_dir.to_path_buf() };
        let sub_err =
            upload_transcript_to_host_with_chunk_size(&swap_tmp, &target, payload, 16).unwrap_err();
        assert!(
            sub_err.message.contains("symlink") || sub_err.message.contains("changed"),
            "{}",
            sub_err.message
        );
        assert!(
            !Path::new(&target.full_path).exists(),
            "substituted temp file must never be left at final destination path"
        );
        // Clean retry after refusal succeeds cleanly (no permanent conflict!).
        for entry in fs::read_dir(leaf_dir).unwrap().flatten() {
            let _ = fs::remove_file(entry.path());
        }
        upload_transcript_to_host_with_chunk_size(&fx.runner, &target, payload, 16).unwrap();
        assert_eq!(fs::read(&target.full_path).unwrap(), payload);
        fs::remove_file(&target.full_path).unwrap();

        // Direct test of `publish_no_clobber` post-link mismatch AND post-link OSError:
        // once `os.link` succeeds, the helper MUST NEVER unlink `filename` by name; it MUST
        // preserve `filename` untouched and exit 44 (uncertain final)!
        let probe_script = format!(
            "{}\n",
            REMOTE_TRANSCRIPT_HELPER_PY.replace(
                "    if not stat.S_ISREG(st_tmp.st_mode) or (st_tmp.st_dev, st_tmp.st_ino) != (tmp_dev, tmp_ino):\n        die(18, \"staged temp file changed\")",
                "    pass"
            )
        );
        let evil_tmp = ".tempest-tx-postlink0000000000000000";
        fs::write(leaf_dir.join(evil_tmp), b"wrong-inode-payload").unwrap();
        let rb_runner = "import os, sys\nns = {}\nsrc = sys.argv[1]\nsrc = src.split('\\ncmd = sys.argv[1]')[0]\nexec(src, ns)\nleaf = ns['open_dir_chain'](sys.argv[2], sys.argv[3], False)\ntry:\n    ns['publish_no_clobber'](leaf, sys.argv[4], 0, 0, sys.argv[5], sys.argv[6])\nfinally:\n    os.close(leaf)\n";
        let rb_status = Command::new("python3")
            .args([
                "-c",
                rb_runner,
                &probe_script,
                &target.remote_home,
                &target.rel_dir,
                evil_tmp,
                &target.filename,
                &sha256_hex(payload),
            ])
            .output()
            .unwrap();
        assert_eq!(
            rb_status.status.code(),
            Some(44),
            "post-link mismatch must exit 44 (uncertain final), got {:?}",
            String::from_utf8_lossy(&rb_status.stderr)
        );
        assert_eq!(
            fs::read(&target.full_path).unwrap(),
            b"wrong-inode-payload",
            "post-link mismatch must preserve final pathname untouched rather than unlinking by name"
        );
        let _ = fs::remove_file(&target.full_path);
        let _ = fs::remove_file(leaf_dir.join(evil_tmp));

        // Direct test of post-link OSError (e.g. fchmod failure after link succeeded): MUST exit 44!
        let fchmod_fail_runner = "import os, sys\nns = {}\nsrc = sys.argv[1]\nsrc = src.split('\\ncmd = sys.argv[1]')[0]\nexec(src, ns)\norig_fchmod = os.fchmod\ndef boom(fd, mode):\n    raise OSError(5, 'EIO')\nos.fchmod = boom\nleaf = ns['open_dir_chain'](sys.argv[2], sys.argv[3], False)\ntry:\n    st = os.lstat(sys.argv[4], dir_fd=leaf)\n    ns['publish_no_clobber'](leaf, sys.argv[4], st.st_dev, st.st_ino, sys.argv[5], sys.argv[6])\nfinally:\n    os.fchmod = orig_fchmod\n    os.close(leaf)\n";
        let eio_tmp = ".tempest-tx-posteio0000000000000000";
        fs::write(leaf_dir.join(eio_tmp), payload).unwrap();
        let eio_status = Command::new("python3")
            .args([
                "-c",
                fchmod_fail_runner,
                REMOTE_TRANSCRIPT_HELPER_PY,
                &target.remote_home,
                &target.rel_dir,
                eio_tmp,
                &target.filename,
                &sha256_hex(payload),
            ])
            .output()
            .unwrap();
        assert_eq!(
            eio_status.status.code(),
            Some(44),
            "post-link OSError must exit 44 (uncertain final), got {:?}",
            String::from_utf8_lossy(&eio_status.stderr)
        );
        let _ = fs::remove_file(&target.full_path);
        let _ = fs::remove_file(leaf_dir.join(eio_tmp));

        // Direct test of post-link `os.unlink` PermissionError (both after verified publication
        // AND while unwinding an existing exit 44): MUST preserve exit 44 (never exit 1)!
        let unlink_perm_runner = "import os, sys\nns = {}\nsrc = sys.argv[1]\nsrc = src.split('\\ncmd = sys.argv[1]')[0]\nexec(src, ns)\norig_unlink = os.unlink\ndef perm_boom(*a, **kw):\n    raise PermissionError(13, 'EACCES')\nos.unlink = perm_boom\nleaf = ns['open_dir_chain'](sys.argv[2], sys.argv[3], False)\ntry:\n    st = os.lstat(sys.argv[4], dir_fd=leaf)\n    ns['publish_no_clobber'](leaf, sys.argv[4], st.st_dev, st.st_ino, sys.argv[5], sys.argv[6])\nfinally:\n    os.unlink = orig_unlink\n    os.close(leaf)\n";
        let perm_tmp = ".tempest-tx-postperm000000000000000";
        fs::write(leaf_dir.join(perm_tmp), payload).unwrap();
        let perm_ok_status = Command::new("python3")
            .args([
                "-c",
                unlink_perm_runner,
                REMOTE_TRANSCRIPT_HELPER_PY,
                &target.remote_home,
                &target.rel_dir,
                perm_tmp,
                &target.filename,
                &sha256_hex(payload),
            ])
            .output()
            .unwrap();
        assert_eq!(
            perm_ok_status.status.code(),
            Some(44),
            "post-link unlink PermissionError must exit 44 (never 1), got {:?}",
            String::from_utf8_lossy(&perm_ok_status.stderr)
        );
        let _ = fs::remove_file(&target.full_path);
        let _ = fs::remove_file(leaf_dir.join(perm_tmp));

        // Also inject PermissionError during cleanup when SHA-256 already triggered exit 44:
        // cleanup error MUST NOT mask exit 44 into exit 1!
        fs::write(leaf_dir.join(perm_tmp), payload).unwrap();
        let perm_mask_status = Command::new("python3")
            .args([
                "-c",
                unlink_perm_runner,
                REMOTE_TRANSCRIPT_HELPER_PY,
                &target.remote_home,
                &target.rel_dir,
                perm_tmp,
                &target.filename,
                "0000000000000000000000000000000000000000000000000000000000000000",
            ])
            .output()
            .unwrap();
        assert_eq!(
            perm_mask_status.status.code(),
            Some(44),
            "post-link unlink PermissionError must never mask exit 44, got {:?}",
            String::from_utf8_lossy(&perm_mask_status.stderr)
        );
        let _ = fs::remove_file(&target.full_path);
        let _ = fs::remove_file(leaf_dir.join(perm_tmp));

        // Idempotent retry (`FileExistsError` with pre-existing identical destination) where
        // `os.unlink` raises PermissionError MUST ALSO exit 44 (never reporting silent success
        // while leaving the private staged temp file behind)!
        fs::write(&target.full_path, payload).unwrap();
        fs::write(leaf_dir.join(perm_tmp), payload).unwrap();
        let perm_eexist_status = Command::new("python3")
            .args([
                "-c",
                unlink_perm_runner,
                REMOTE_TRANSCRIPT_HELPER_PY,
                &target.remote_home,
                &target.rel_dir,
                perm_tmp,
                &target.filename,
                &sha256_hex(payload),
            ])
            .output()
            .unwrap();
        assert_eq!(
            perm_eexist_status.status.code(),
            Some(44),
            "idempotent retry with unlink PermissionError must exit 44 (never 0), got {:?}",
            String::from_utf8_lossy(&perm_eexist_status.stderr)
        );
        let _ = fs::remove_file(&target.full_path);
        let _ = fs::remove_file(leaf_dir.join(perm_tmp));

        // Exit 44 (uncertain post-link verification) MUST record `final_uncertain = true`
        // for BOTH single-shot and multi-chunk publication!
        struct Exit44Runner;
        impl HostRunner for Exit44Runner {
            fn run(
                &self,
                argv: &[&str],
                _cwd: Option<&str>,
                _within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                if argv.get(3) == Some(&"init") {
                    return Ok(host_worktrees::RunOutput {
                        code: Some(0),
                        stdout: "1:1\n1:2\n".to_owned(),
                        stderr: String::new(),
                        truncated: false,
                        stdout_lossy: false,
                    });
                }
                if argv.get(3) == Some(&"commit") {
                    return Ok(host_worktrees::RunOutput {
                        code: Some(44),
                        stdout: String::new(),
                        stderr: "published destination failed verification".to_owned(),
                        truncated: false,
                        stdout_lossy: false,
                    });
                }
                Ok(host_worktrees::RunOutput {
                    code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    stdout_lossy: false,
                })
            }
            fn run_with_stdin(
                &self,
                argv: &[&str],
                _cwd: Option<&str>,
                _stdin: &[u8],
                _within: Duration,
            ) -> Result<host_worktrees::RunOutput, String> {
                let code = if argv.get(3) == Some(&"put-single") { Some(44) } else { Some(0) };
                Ok(host_worktrees::RunOutput {
                    code,
                    stdout: String::new(),
                    stderr: if code == Some(44) {
                        "published destination failed verification".to_owned()
                    } else {
                        String::new()
                    },
                    truncated: false,
                    stdout_lossy: false,
                })
            }
        }
        let err44_single =
            upload_transcript_to_host_with_chunk_size(&Exit44Runner, &target, payload, 4096)
                .unwrap_err();
        assert!(err44_single.message.contains("uncertain"), "{}", err44_single.message);
        assert!(
            err44_single
                .artifact
                .expect("single-shot exit 44 must record artifact")
                .final_uncertain
        );
        let err44_multi =
            upload_transcript_to_host_with_chunk_size(&Exit44Runner, &target, payload, 16)
                .unwrap_err();
        assert!(err44_multi.message.contains("uncertain"), "{}", err44_multi.message);
        assert!(
            err44_multi.artifact.expect("multi-chunk exit 44 must record artifact").final_uncertain
        );

        // 11. `verify_host_worktree_for_fallback`:
        //     (a) accepts a real linked worktree including one with a RELATIVE `gitdir` backlink,
        //     (b) refuses a moved-aside linked worktree replaced by a separate clone, AND
        //     (c) refuses a replaced PRIMARY checkout (`host_repo == host_worktree_path`) on the
        //         exact same path, branch, and commit SHA via `expected_common_dir_id`!
        let real_wt = fx._dir.path().join("host-wt-fallback");
        run_local_git_ok(
            &fx.host_repo,
            &["worktree", "add", "-q", "-b", "feat-sym", real_wt.to_str().unwrap()],
        )
        .unwrap();
        let real_wt_canon = fs::canonicalize(&real_wt).unwrap();
        let real_wt_str = real_wt_canon.to_string_lossy().into_owned();
        let host_repo_str = fx.host_repo.to_string_lossy().into_owned();
        let expected_common_id = host_git_common_dir_identity(&fx.runner, &host_repo_str).unwrap();
        let commit_sha = String::from_utf8(
            Command::new("git")
                .current_dir(&real_wt_canon)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        verify_host_worktree_for_fallback(
            &fx.runner,
            &host_repo_str,
            &real_wt_str,
            &expected_common_id,
            "feat-sym",
            &commit_sha,
        )
        .expect("real linked worktree must pass fallback verification");

        // Convert the worktree's administrative `gitdir` backlink to a relative path
        // (matching `git worktree add --relative-paths` / `worktree.useRelativePaths = true`).
        let live_git_dir = host_canonical_git_dir(&fx.runner, &real_wt_str, "--git-dir").unwrap();
        let rel_backlink = String::from_utf8(
            Command::new("python3")
                .args([
                    "-c",
                    "import os, sys; print(os.path.relpath(sys.argv[1], sys.argv[2]))",
                    &format!("{real_wt_str}/.git"),
                    &live_git_dir,
                ])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert!(rel_backlink.starts_with(".."), "expected relative backlink, got {rel_backlink:?}");
        fs::write(Path::new(&live_git_dir).join("gitdir"), &rel_backlink).unwrap();
        verify_host_worktree_for_fallback(
            &fx.runner,
            &host_repo_str,
            &real_wt_str,
            &expected_common_id,
            "feat-sym",
            &commit_sha,
        )
        .expect("relative-path worktree gitdir backlink must pass fallback verification");

        // Move the linked worktree aside and put an unrelated clone of the SAME branch+SHA there!
        let moved_aside = fx._dir.path().join("host-wt-moved-aside");
        fs::rename(&real_wt_canon, &moved_aside).unwrap();
        let clone_status = Command::new("git")
            .args(["clone", "-q", "-b", "feat-sym", fx.host_repo.to_str().unwrap(), &real_wt_str])
            .status()
            .unwrap();
        assert!(clone_status.success());
        let spoof_err = verify_host_worktree_for_fallback(
            &fx.runner,
            &host_repo_str,
            &real_wt_str,
            &expected_common_id,
            "feat-sym",
            &commit_sha,
        )
        .unwrap_err();
        assert!(
            spoof_err.contains("no longer a registered checkout"),
            "separate clone at former worktree path must be refused, got: {spoof_err}"
        );

        // Primary checkout replacement test: `host_repo == host_worktree_path`, replaced by a
        // fresh clone at the exact same path on the exact same branch and commit SHA!
        let primary_branch =
            run_local_git_ok(&fx.host_repo, &["rev-parse", "--abbrev-ref", "HEAD"])
                .unwrap()
                .trim()
                .to_owned();
        let primary_sha =
            run_local_git_ok(&fx.host_repo, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        verify_host_worktree_for_fallback(
            &fx.runner,
            &host_repo_str,
            &host_repo_str,
            &expected_common_id,
            &primary_branch,
            &primary_sha,
        )
        .expect("original primary checkout must pass fallback verification");
        let primary_aside = fx._dir.path().join("host-repo-orig");
        fs::rename(&fx.host_repo, &primary_aside).unwrap();
        let primary_clone = Command::new("git")
            .args([
                "clone",
                "-q",
                "-b",
                &primary_branch,
                primary_aside.to_str().unwrap(),
                &host_repo_str,
            ])
            .status()
            .unwrap();
        assert!(primary_clone.success());
        let primary_spoof = verify_host_worktree_for_fallback(
            &fx.runner,
            &host_repo_str,
            &host_repo_str,
            &expected_common_id,
            &primary_branch,
            &primary_sha,
        )
        .unwrap_err();
        assert!(
            primary_spoof.contains("was replaced"),
            "replaced primary checkout on same path/branch/SHA must be refused, got: {primary_spoof}"
        );
    }

    #[test]
    fn evaluate_omlx_blocker_requires_explicit_opt_in_when_host_lacks_omlx() {
        let mut host_info = HostMoveInspect {
            shared_remote: None,
            push_summary: None,
            existing_worktree: None,
            worktree_name: "feat".into(),
            dest_path: "/home/dev/tempest/workspaces/app/feat".into(),
            remote_home: "/home/dev".into(),
            repo_origin: None,
            python3_unavailable_reason: None,
            omlx_cli_path: None,
        };
        // Non-oMLX agent -> no blocker.
        assert_eq!(
            evaluate_omlx_blocker("devbox", Some(&host_info), false, Some("Claude"), false),
            None
        );
        // oMLX agent, host lacks oMLX, user hasn't opted in -> blocked.
        assert_eq!(
            evaluate_omlx_blocker("devbox", Some(&host_info), true, Some("Claude"), false),
            Some(MoveBlocker::OmlxUnavailableOnHost {
                machine: "devbox".into(),
                agent_name: "Claude".into(),
            })
        );
        // oMLX agent, host lacks oMLX, user opted in -> allowed.
        assert_eq!(
            evaluate_omlx_blocker("devbox", Some(&host_info), true, Some("Claude"), true),
            None
        );
        // oMLX agent, host has oMLX -> allowed without opting out.
        host_info.omlx_cli_path = Some("/usr/local/bin/omlx-cli".into());
        assert_eq!(
            evaluate_omlx_blocker("devbox", Some(&host_info), true, Some("Claude"), false),
            None
        );
    }
}
