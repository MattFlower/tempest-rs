//! Git, for the VCS view: what has changed, staging and committing it,
//! looking at earlier commits, and moving work between branches.
//!
//! Every function runs `git` and blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::git_patch::{
    DiscardBackupOptions, HunkAction, HunkActionError, MAX_PATCH_BYTES, ParsedFilePatch,
    RestoreDiscardError, RestoreDiscardResult, RestoreTarget, UntrackedPatchOptions, build_patch,
    build_untracked_file_patch_with_unix_mode, compute_discard_backup_digest,
    extract_new_file_bytes_from_patch, mark_discard_backup_restored, parse_discard_backup_bytes,
    parse_file_patch_bytes, prune_discard_backups, read_discard_backup_bytes_in_dir,
    save_discard_backup_with_options, validate_relative_path, worktrees_match,
};
use super::{Output, Tool, VcsError};
use crate::diff_comments::{
    ContainedFileBytes, group_bits_affect_access, is_protected_vcs_component,
    read_contained_regular_file_bytes, set_contained_regular_file_mode,
    write_contained_exclusive_file_with_mode,
};
use crate::files::infer_language;
use crate::pane::DiffScope;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeType {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    Untracked,
}

/// One change to one file. A file changed both in the index and in the
/// working tree appears twice, once staged and once not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    /// Where a renamed file came from.
    pub old_path: Option<String>,
    pub change_type: ChangeType,
    pub staged: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub branch: String,
    pub files: Vec<FileEntry>,
    /// Commits here that the upstream lacks, and the reverse.
    pub ahead: u32,
    pub behind: u32,
}

/// The two sides of a file's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub original_content: String,
    pub modified_content: String,
    pub file_path: String,
    pub language: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitEntry {
    /// The abbreviated hash.
    pub hash: String,
    pub full_hash: String,
    pub message: String,
    pub author: String,
    /// As git words it: "3 hours ago".
    pub date: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    pub is_remote: bool,
    pub remote: Option<String>,
    pub is_current: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchList {
    pub branches: Vec<BranchInfo>,
    /// `None` with a detached HEAD.
    pub current: Option<String>,
    pub remotes: Vec<String>,
}

fn change_type(status: char) -> ChangeType {
    match status {
        'A' => ChangeType::Added,
        'D' => ChangeType::Deleted,
        'R' => ChangeType::Renamed,
        'C' => ChangeType::Copied,
        _ => ChangeType::Modified,
    }
}

/// The path that follows `fields` space-separated fields. Paths may hold
/// spaces themselves, so the line cannot simply be split.
fn after_fields(line: &str, fields: usize) -> &str {
    line.splitn(fields + 1, ' ').nth(fields).unwrap_or_default()
}

/// Read `git status --porcelain=v2 --branch`.
pub fn parse_status(output: &str) -> Status {
    let mut status = Status::default();
    let entry =
        |path: &str, old_path: Option<&str>, change_type: ChangeType, staged: bool| FileEntry {
            path: path.to_owned(),
            old_path: old_path.map(str::to_owned),
            change_type,
            staged,
        };
    for line in output.lines().filter(|line| !line.is_empty()) {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            status.branch = head.to_owned();
        } else if let Some(counts) = line.strip_prefix("# branch.ab ") {
            // "+2 -1"
            let mut counts = counts.split(' ');
            let number = |text: Option<&str>| {
                text.and_then(|text| text.get(1..))
                    .and_then(|digits| digits.parse().ok())
                    .unwrap_or(0)
            };
            status.ahead = number(counts.next());
            status.behind = number(counts.next());
        } else if line.starts_with("# ") {
            continue;
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            // 1 XY sub mH mI mW hH hI path
            // 2 XY sub mH mI mW hH hI X<score> path<TAB>origPath
            let renamed = line.starts_with("2 ");
            let (entry_part, old_path) = match line.split_once('\t') {
                Some((before, after)) if renamed => (before, Some(after)),
                _ => (line, None),
            };
            let mut flags = entry_part.split(' ').nth(1).unwrap_or("..").chars();
            let (index, worktree) = (flags.next().unwrap_or('.'), flags.next().unwrap_or('.'));
            let path = after_fields(entry_part, if renamed { 9 } else { 8 });
            for (flag, staged) in [(index, true), (worktree, false)] {
                if flag != '.' && flag != '?' {
                    let kind = if renamed { ChangeType::Renamed } else { change_type(flag) };
                    status.files.push(entry(path, old_path, kind, staged));
                }
            }
        } else if line.starts_with("u ") {
            // Unmerged: u XY sub m1 m2 m3 hH hI hW path
            status.files.push(entry(after_fields(line, 10), None, ChangeType::Modified, false));
        } else if let Some(path) = line.strip_prefix("? ") {
            status.files.push(entry(path, None, ChangeType::Untracked, false));
        }
    }
    status
}

/// Read raw `git status --porcelain=v2 --branch -z` bytes without lossy UTF-8
/// decoding. Any entry whose path (or rename `origPath`) is not valid UTF-8 is
/// omitted so invalid-UTF-8 filenames can never alias a valid sibling containing
/// `U+FFFD`.
pub fn parse_status_z_bytes(output: &[u8]) -> Status {
    let mut status = Status::default();
    let entry =
        |path: &str, old_path: Option<&str>, change_type: ChangeType, staged: bool| FileEntry {
            path: path.to_owned(),
            old_path: old_path.map(str::to_owned),
            change_type,
            staged,
        };
    let mut records = output.split(|&b| b == 0);
    // Drop the trailing empty slice (or unterminated partial record).
    let _ = records.next_back();
    while let Some(raw_record) = records.next() {
        if raw_record.is_empty() {
            continue;
        }
        let renamed = raw_record.starts_with(b"2 ");
        // Always consume the paired `origPath` NUL record for type-2 entries
        // before validating UTF-8 so a non-UTF-8 filename never desyncs the stream.
        let raw_old_path = if renamed { records.next() } else { None };
        let Ok(record) = std::str::from_utf8(raw_record) else {
            continue;
        };
        if let Some(head) = record.strip_prefix("# branch.head ") {
            status.branch = head.to_owned();
        } else if let Some(counts) = record.strip_prefix("# branch.ab ") {
            let mut counts = counts.split(' ');
            let number = |text: Option<&str>| {
                text.and_then(|text| text.get(1..))
                    .and_then(|digits| digits.parse().ok())
                    .unwrap_or(0)
            };
            status.ahead = number(counts.next());
            status.behind = number(counts.next());
        } else if record.starts_with("# ") {
            continue;
        } else if record.starts_with("1 ") || renamed {
            let old_path = match raw_old_path {
                Some(bytes) => match std::str::from_utf8(bytes) {
                    Ok(valid) => Some(valid),
                    Err(_) => continue,
                },
                None if renamed => continue,
                None => None,
            };
            let mut flags = record.split(' ').nth(1).unwrap_or("..").chars();
            let (index, worktree) = (flags.next().unwrap_or('.'), flags.next().unwrap_or('.'));
            let path = after_fields(record, if renamed { 9 } else { 8 });
            for (flag, staged) in [(index, true), (worktree, false)] {
                if flag != '.' && flag != '?' {
                    let kind = if renamed { ChangeType::Renamed } else { change_type(flag) };
                    status.files.push(entry(path, old_path, kind, staged));
                }
            }
        } else if record.starts_with("u ") {
            status.files.push(entry(after_fields(record, 10), None, ChangeType::Modified, false));
        } else if let Some(path) = record.strip_prefix("? ") {
            status.files.push(entry(path, None, ChangeType::Untracked, false));
        }
    }
    status
}

/// Read `git status --porcelain=v2 --branch -z` (NUL-delimited, never quoted).
pub fn parse_status_z(output: &str) -> Status {
    parse_status_z_bytes(output.as_bytes())
}

/// A file changed between two commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub change_type: ChangeType,
}

/// Read `--name-status -z` output (NUL-delimited, never quoted).
pub fn parse_name_status_z(output: &str) -> Vec<ScopedFile> {
    let mut files = Vec::new();
    let mut parts = output.split('\0');
    let _ = parts.next_back();
    while let Some(code) = parts.next() {
        if code.is_empty() {
            continue;
        }
        let Some(first) = parts.next() else {
            break;
        };
        let flag = code.chars().next().unwrap_or('M');
        if matches!(flag, 'R' | 'C') {
            let Some(second) = parts.next() else {
                break;
            };
            files.push(ScopedFile {
                path: second.to_owned(),
                old_path: Some(first.to_owned()),
                change_type: change_type(flag),
            });
        } else {
            files.push(ScopedFile {
                path: first.to_owned(),
                old_path: None,
                change_type: change_type(flag),
            });
        }
    }
    files
}

/// Read `--name-status` output: `M\tpath`, `R100\told\tnew`.
pub fn parse_name_status(output: &str) -> Vec<ScopedFile> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let (code, first) = (parts.next()?, parts.next()?);
            let flag = code.chars().next().unwrap_or('M');
            Some(if matches!(flag, 'R' | 'C') {
                ScopedFile {
                    path: parts.next().unwrap_or(first).to_owned(),
                    old_path: Some(first.to_owned()),
                    change_type: change_type(flag),
                }
            } else {
                ScopedFile {
                    path: first.to_owned(),
                    old_path: None,
                    change_type: change_type(flag),
                }
            })
        })
        .collect()
}

/// The result of an operation that reports rather than fails: a pull, a
/// merge, a rebase. `Err` carries what git said went wrong.
pub type OpResult = Result<String, String>;

/// Inputs for staging, unstaging, or discarding a single hunk or selected lines.
pub struct HunkActionRequest<'a> {
    pub path: &'a str,
    pub old_path: Option<&'a str>,
    pub staged: bool,
    pub untracked: bool,
    pub hunk_index: usize,
    pub selected_lines: Option<&'a BTreeSet<usize>>,
    pub action: HunkAction,
    pub expected_fingerprint: &'a str,
    /// Required when `action == HunkAction::Discard`.
    pub backup_dir: Option<&'a Path>,
    pub worktree_label: &'a str,
}

/// Result of applying a hunk or line action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkActionResult {
    /// Path to the saved recovery patch when `action == HunkAction::Discard`.
    pub backup_path: Option<PathBuf>,
    /// SHA-256 hex digest of the saved patch body when `action == HunkAction::Discard`.
    pub patch_sha256: Option<String>,
    pub added: usize,
    pub removed: usize,
}

/// Verified restore payload handed to [`GitHost::restore_patch_atomic`].
pub struct RestorePatchSpec<'a> {
    pub file_path: &'a str,
    pub patch_bytes: &'a [u8],
    /// Originating herdr-core `core.id` recorded in the backup header (`# Machine-Id:`).
    pub expected_machine_id: Option<&'a str>,
    /// Present for wholly discarded untracked files with a saved POSIX mode:
    /// stage in a private `0600` temp file inside a VCS-invisible dir, verify
    /// and apply optional `expected_gid` when group bits affect access, apply
    /// `fchmod` on that descriptor, and publish exclusively via `linkat`.
    pub exclusive_new_file: Option<(&'a [u8], u32, Option<u32>)>,
}

/// Where git runs and where working-copy files are read or removed.
/// Implemented for a local worktree ([`LocalGit`]) and for a folder on an
/// SSH host reached through herdr-core.
pub trait GitHost: Send + Sync {
    fn run_git(&self, args: &[&str]) -> Result<Output, VcsError>;
    fn run_git_raw_bounded(
        &self,
        args: &[&str],
        max_bytes: u64,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        let out = self.run_git(args)?;
        if out.stdout.len() as u64 > max_bytes {
            return Err(VcsError::new(format!(
                "Diff is too large to display (exceeds {} MB).",
                (max_bytes / (1024 * 1024)).max(1)
            )));
        }
        Ok((out.code, out.stdout.into_bytes(), out.stderr))
    }
    fn run_git_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<Output, VcsError> {
        let _ = (args, stdin);
        Err(VcsError::new("Applying patches is not supported on this Git backend."))
    }
    fn read_file(&self, relative: &str) -> Option<String>;
    /// Descriptor-relative, symlink-safe raw read of a working-tree file capped
    /// at `max_bytes`. Rejects ancestor or final symlinks, non-regular files
    /// (such as FIFOs or directories), and oversized files.
    fn read_working_file_checked(
        &self,
        relative: &str,
        max_bytes: u64,
    ) -> Result<ContainedFileBytes, VcsError> {
        let _ = (relative, max_bytes);
        Err(VcsError::new("Checked working-tree file reads are not supported on this Git backend."))
    }
    fn remove_file(&self, relative: &str) -> Result<(), VcsError>;
    /// Restore raw POSIX permission bits (`mode & 0o777`) on a worktree-contained
    /// regular file without following symlinks (used after restoring a wholly
    /// discarded untracked file).
    fn set_working_file_mode(&self, relative: &str, mode: u32) -> Result<(), VcsError> {
        let _ = (relative, mode);
        Ok(())
    }
    /// Optional verified recovery target recorded in discard backup headers
    /// so remote SSH worktrees never guess `ssh <alias>`.
    fn restore_target(&self) -> Option<RestoreTarget> {
        None
    }
    /// Current verified permanent machine ID when this backend talks to an SSH
    /// host (`Ok(None)` for local Git). Remote backends MUST fail closed with
    /// `Err` if the connected machine identity cannot be verified.
    fn current_machine_id(&self) -> Result<Option<String>, VcsError> {
        Ok(None)
    }

    /// Optional single-session bound preview hook implemented by remote SSH
    /// backends so the file read, status check, git attributes, CRLF
    /// `hash-object` computation, and diff all execute inside ONE verified core
    /// session without ever re-sending raw file bytes over a mutable SSH alias,
    /// stamping `ParsedFilePatch.source_machine_id` directly from that session.
    fn read_file_patch_bound(
        &self,
        file_path: &str,
        old_path: Option<&str>,
        staged: bool,
        untracked: bool,
    ) -> Option<Result<ParsedFilePatch, VcsError>> {
        let _ = (file_path, old_path, staged, untracked);
        None
    }

    /// Optional single-session atomic discard hook implemented by remote SSH
    /// backends so the live source read, permanent `Machine-Id` backup stamping,
    /// durable local backup write, and reverse apply are all bound to one
    /// verified core matching `expected_machine_id`.
    fn discard_hunk_atomic(
        &self,
        req: &HunkActionRequest<'_>,
        expected_machine_id: Option<&str>,
    ) -> Option<Result<HunkActionResult, HunkActionError>> {
        let _ = (req, expected_machine_id);
        None
    }

    /// Atomically verify and restore a discard backup patch (or exclusively
    /// publish a wholly discarded untracked file with its exact POSIX mode).
    /// Remote implementations MUST bind the entire operation to
    /// `spec.expected_machine_id` before releasing any patch bytes.
    fn restore_patch_atomic(
        &self,
        spec: &RestorePatchSpec<'_>,
    ) -> Result<Option<u32>, RestoreDiscardError> {
        let _ = spec;
        Err(RestoreDiscardError::Vcs(VcsError::new(
            "Restoring discard backups is not supported on this Git backend.",
        )))
    }
}

/// A local working copy backed by a `git` binary and the local filesystem.
#[derive(Clone, Debug)]
pub struct LocalGit {
    tool: Tool,
    worktree: PathBuf,
}

impl LocalGit {
    pub fn new(tool: Tool, worktree: PathBuf) -> Self {
        Self { tool, worktree }
    }
}

impl GitHost for LocalGit {
    fn run_git(&self, args: &[&str]) -> Result<Output, VcsError> {
        self.tool.output(args, &self.worktree)
    }

    fn run_git_raw_bounded(
        &self,
        args: &[&str],
        max_bytes: u64,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.tool.output_raw_bounded(args, &self.worktree, max_bytes)
    }

    fn run_git_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<Output, VcsError> {
        self.tool.output_with_env_and_stdin(args, &self.worktree, &[], stdin)
    }

    fn read_file(&self, relative: &str) -> Option<String> {
        std::fs::read_to_string(self.worktree.join(relative)).ok()
    }

    fn read_working_file_checked(
        &self,
        relative: &str,
        max_bytes: u64,
    ) -> Result<ContainedFileBytes, VcsError> {
        read_contained_regular_file_bytes(&self.worktree, relative, max_bytes)
            .map_err(VcsError::new)
    }

    fn remove_file(&self, relative: &str) -> Result<(), VcsError> {
        match std::fs::remove_file(self.worktree.join(relative)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(VcsError::new(format!("Could not remove {relative}: {error}"))),
        }
    }

    fn set_working_file_mode(&self, relative: &str, mode: u32) -> Result<(), VcsError> {
        set_contained_regular_file_mode(&self.worktree, relative, mode).map_err(VcsError::new)
    }

    fn restore_target(&self) -> Option<RestoreTarget> {
        Some(RestoreTarget::Local(self.worktree.display().to_string()))
    }

    fn restore_patch_atomic(
        &self,
        spec: &RestorePatchSpec<'_>,
    ) -> Result<Option<u32>, RestoreDiscardError> {
        restore_local_patch_atomic(&self.tool, &self.worktree, spec)
    }
}

fn restore_local_patch_atomic(
    tool: &Tool,
    worktree: &Path,
    spec: &RestorePatchSpec<'_>,
) -> Result<Option<u32>, RestoreDiscardError> {
    if let Some((content_bytes, mode, expected_gid)) = spec.exclusive_new_file {
        // Refuse if the path is already tracked in the index so we never shadow a tracked file.
        let tracked = tool.output(
            &[
                "--literal-pathspecs",
                "-c",
                "color.ui=never",
                "-c",
                "core.quotePath=false",
                "ls-files",
                "--error-unmatch",
                "--",
                spec.file_path,
            ],
            worktree,
        )?;
        if tracked.code == 0 {
            return Err(RestoreDiscardError::DoesNotApply {
                file_path: spec.file_path.to_owned(),
                detail: format!("{} is already tracked in the index", spec.file_path),
            });
        }
        if tracked.code != 1 {
            let detail = tracked.stderr.trim();
            return Err(RestoreDiscardError::Vcs(VcsError::new(if detail.is_empty() {
                format!("git ls-files failed with exit code {}", tracked.code)
            } else {
                detail.to_owned()
            })));
        }
        if spec.file_path.split('/').any(is_protected_vcs_component) {
            return Err(RestoreDiscardError::InvalidBackup(format!(
                "Refusing to restore into protected VCS metadata path: {}",
                spec.file_path
            )));
        }
        match write_contained_exclusive_file_with_mode(
            worktree,
            spec.file_path,
            content_bytes,
            mode,
            expected_gid,
        ) {
            Ok(()) => return Ok(Some(mode & 0o777)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(RestoreDiscardError::DoesNotApply {
                    file_path: spec.file_path.to_owned(),
                    detail: format!("{} already exists in working directory", spec.file_path),
                });
            }
            Err(err) => {
                return Err(RestoreDiscardError::Vcs(VcsError::new(format!(
                    "Could not restore {}: {err}",
                    spec.file_path
                ))));
            }
        }
    }

    let check = tool.output_with_env_and_stdin(
        &[
            "--literal-pathspecs",
            "-c",
            "color.ui=never",
            "-c",
            "core.quotePath=false",
            "apply",
            "--check",
            "--whitespace=nowarn",
        ],
        worktree,
        &[],
        spec.patch_bytes,
    )?;
    if check.code != 0 {
        let detail = check.stderr.trim();
        let detail = if detail.is_empty() {
            format!("git apply --check exited with {}", check.code)
        } else {
            detail.to_owned()
        };
        return Err(RestoreDiscardError::DoesNotApply {
            file_path: spec.file_path.to_owned(),
            detail,
        });
    }
    let applied = tool.output_with_env_and_stdin(
        &[
            "--literal-pathspecs",
            "-c",
            "color.ui=never",
            "-c",
            "core.quotePath=false",
            "apply",
            "--whitespace=nowarn",
        ],
        worktree,
        &[],
        spec.patch_bytes,
    )?;
    if applied.code != 0 {
        let detail = applied.stderr.trim();
        let detail = if detail.is_empty() {
            format!("git apply exited with {}", applied.code)
        } else {
            detail.to_owned()
        };
        return Err(RestoreDiscardError::DoesNotApply {
            file_path: spec.file_path.to_owned(),
            detail,
        });
    }
    Ok(None)
}

enum Backend<'a> {
    Local { tool: &'a Tool, worktree: &'a Path },
    Host(&'a dyn GitHost),
}

/// Git for one working copy, local or on another machine.
pub struct GitChanges<'a> {
    backend: Backend<'a>,
}

impl<'a> GitChanges<'a> {
    pub fn new(tool: &'a Tool, worktree: &'a Path) -> Self {
        Self { backend: Backend::Local { tool, worktree } }
    }

    pub fn on_host(host: &'a dyn GitHost) -> Self {
        Self { backend: Backend::Host(host) }
    }

    fn output(&self, args: &[&str]) -> Result<super::Output, VcsError> {
        // Paths are named, not matched: `draft[1].txt` must not also mean
        // `draft1.txt`. And they are printed as they are, not escaped.
        let mut full =
            vec!["--literal-pathspecs", "-c", "color.ui=never", "-c", "core.quotePath=false"];
        full.extend_from_slice(args);
        match self.backend {
            Backend::Local { tool, worktree } => tool.output(&full, worktree),
            Backend::Host(host) => host.run_git(&full),
        }
    }

    fn output_raw_bounded(
        &self,
        args: &[&str],
        max_bytes: u64,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        let mut full =
            vec!["--literal-pathspecs", "-c", "color.ui=never", "-c", "core.quotePath=false"];
        full.extend_from_slice(args);
        match self.backend {
            Backend::Local { tool, worktree } => {
                tool.output_raw_bounded(&full, worktree, max_bytes)
            }
            Backend::Host(host) => host.run_git_raw_bounded(&full, max_bytes),
        }
    }

    fn run_raw_bounded(&self, args: &[&str], max_bytes: u64) -> Result<Vec<u8>, VcsError> {
        let (code, stdout, stderr) = self.output_raw_bounded(args, max_bytes)?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "{} failed (exit {code}): {}",
                super::redacted_command("git", args),
                crate::redact::without_secrets_in_output(&stderr).trim()
            )));
        }
        Ok(stdout)
    }

    fn read_working_file_checked(
        &self,
        relative: &str,
        max_bytes: u64,
    ) -> Result<ContainedFileBytes, VcsError> {
        match self.backend {
            Backend::Local { worktree, .. } => {
                read_contained_regular_file_bytes(worktree, relative, max_bytes)
                    .map_err(VcsError::new)
            }
            Backend::Host(host) => host.read_working_file_checked(relative, max_bytes),
        }
    }

    fn output_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<super::Output, VcsError> {
        let mut full =
            vec!["--literal-pathspecs", "-c", "color.ui=never", "-c", "core.quotePath=false"];
        full.extend_from_slice(args);
        match self.backend {
            Backend::Local { tool, worktree } => {
                tool.output_with_env_and_stdin(&full, worktree, &[], stdin)
            }
            Backend::Host(host) => host.run_git_with_stdin(&full, stdin),
        }
    }

    fn run_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<String, VcsError> {
        let output = self.output_with_stdin(args, stdin)?;
        if output.code != 0 {
            let cleaned = crate::redact::without_secrets_in_output(&output.stderr);
            let reason = cleaned.trim();
            return Err(VcsError::new(if reason.is_empty() {
                format!("{} failed (exit {})", super::redacted_command("git", args), output.code)
            } else {
                format!("{} failed: {reason}", super::redacted_command("git", args))
            }));
        }
        Ok(output.stdout)
    }

    fn read_working_file(&self, relative: &str) -> String {
        match self.backend {
            Backend::Local { worktree, .. } => {
                std::fs::read_to_string(worktree.join(relative)).unwrap_or_default()
            }
            Backend::Host(host) => host.read_file(relative).unwrap_or_default(),
        }
    }

    fn remove_working_file(&self, relative: &str) -> Result<(), VcsError> {
        match self.backend {
            Backend::Local { worktree, .. } => {
                match std::fs::remove_file(worktree.join(relative)) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => {
                        Err(VcsError::new(format!("Could not remove {relative}: {error}")))
                    }
                }
            }
            Backend::Host(host) => host.remove_file(relative),
        }
    }

    fn run(&self, args: &[&str]) -> Result<String, VcsError> {
        let output = self.output(args)?;
        if output.code != 0 {
            return Err(VcsError::new(format!(
                "{} failed (exit {}): {}",
                super::redacted_command("git", args),
                output.code,
                crate::redact::without_secrets_in_output(&output.stderr)
            )));
        }
        Ok(output.stdout)
    }

    /// Run something whose failure is a message for the user, not an error.
    fn op(&self, args: &[&str], fallback: &str, both_streams: bool) -> OpResult {
        let output = self.output(args).map_err(|error| error.0)?;
        if output.code != 0 {
            let said =
                [&output.stderr, &output.stdout].into_iter().find(|text| !text.trim().is_empty());
            return Err(said
                .map(|text| crate::redact::without_secrets_in_output(text).trim().to_owned())
                .unwrap_or_else(|| fallback.to_owned()));
        }
        Ok(if both_streams {
            let combined = format!(
                "{}{}",
                crate::redact::without_secrets_in_output(&output.stdout),
                crate::redact::without_secrets_in_output(&output.stderr)
            );
            crate::redact::without_secrets_in_output(&combined).trim().to_owned()
        } else {
            crate::redact::without_secrets_in_output(&output.stdout).trim().to_owned()
        })
    }

    pub fn status(&self) -> Result<Status, VcsError> {
        const MAX_STATUS_BYTES: u64 = 8 * 1024 * 1024;
        self.run_raw_bounded(
            &["status", "--porcelain=v2", "--branch", "--untracked-files=all", "-z"],
            MAX_STATUS_BYTES,
        )
        .map(|raw| parse_status_z_bytes(&raw))
    }

    fn with_paths(&self, args: &[&str], paths: &[String]) -> Result<(), VcsError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut full: Vec<&str> = args.to_vec();
        full.push("--");
        full.extend(paths.iter().map(String::as_str));
        self.run(&full).map(|_| ())
    }

    pub fn stage(&self, paths: &[String]) -> Result<(), VcsError> {
        self.with_paths(&["add"], paths)
    }

    pub fn unstage(&self, paths: &[String]) -> Result<(), VcsError> {
        self.with_paths(&["restore", "--staged"], paths)
    }

    pub fn stage_all(&self) -> Result<(), VcsError> {
        self.run(&["add", "-A"]).map(|_| ())
    }

    pub fn unstage_all(&self) -> Result<(), VcsError> {
        self.run(&["reset", "HEAD"]).map(|_| ())
    }

    /// Throw away the changes to these files: staged ones are unstaged,
    /// tracked ones go back to the last commit, new ones are deleted.
    pub fn revert(&self, paths: &[String]) -> Result<(), VcsError> {
        if paths.is_empty() {
            return Ok(());
        }
        let status = self.status()?;
        let mut by_path: BTreeMap<&str, Vec<&FileEntry>> = BTreeMap::new();
        for file in &status.files {
            by_path.entry(file.path.as_str()).or_default().push(file);
        }
        let (mut staged, mut tracked, mut untracked) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for path in paths {
            let Some(entries) = by_path.get(path.as_str()) else {
                continue;
            };
            if entries.iter().any(|entry| entry.staged) {
                staged.insert(path.clone());
            }
            // A renamed file goes back under its old name too.
            for old in entries.iter().filter_map(|entry| entry.old_path.clone()) {
                staged.insert(old.clone());
                tracked.insert(old);
            }
            if entries.iter().any(|entry| entry.change_type != ChangeType::Untracked) {
                tracked.insert(path.clone());
            } else {
                untracked.insert(path.clone());
            }
        }
        let list = |set: BTreeSet<String>| set.into_iter().collect::<Vec<_>>();
        self.with_paths(&["restore", "--staged"], &list(staged))?;
        // A file added and never committed has nothing to go back to.
        // Asked with `ls-tree` (exit 0 with empty stdout means absent from
        // HEAD; any nonzero exit is a real Git error and aborts before
        // deleting anything).
        let (mut committed, mut added) = (Vec::new(), Vec::new());
        for path in list(tracked) {
            let listed = self.run(&["ls-tree", "-z", "HEAD", "--", &path])?;
            if listed.is_empty() { added.push(path) } else { committed.push(path) }
        }
        self.with_paths(&["checkout", "HEAD"], &committed)?;
        for path in untracked.iter().chain(&added) {
            self.remove_working_file(path)?;
        }
        Ok(())
    }

    /// Commit what is staged. Returns the new commit's abbreviated hash.
    pub fn commit(&self, message: &str, amend: bool) -> Result<Option<String>, String> {
        let mut args = vec!["commit", "-m", message];
        if amend {
            args.push("--amend");
        }
        let output = self.output(&args).map_err(|error| error.0)?;
        if output.code != 0 {
            let said =
                [&output.stderr, &output.stdout].into_iter().find(|text| !text.trim().is_empty());
            return Err(said
                .map(|text| crate::redact::without_secrets_in_output(text).trim().to_owned())
                .unwrap_or_else(|| "Commit failed".to_owned()));
        }
        // "[main 1a2b3c4] message" or "[main (root-commit) 1a2b3c4] message"
        let hash = output.stdout.lines().next().and_then(|line| {
            let inside = line.strip_prefix('[')?.split(']').next()?;
            let hash = inside.rsplit(' ').next()?;
            hash.chars().all(|c| c.is_ascii_hexdigit()).then(|| hash.to_owned())
        });
        Ok(hash)
    }

    /// Push the current branch, setting its upstream if it has none.
    pub fn push(&self) -> OpResult {
        let first = self.op(&["push"], "Push failed", true);
        if first.is_ok() {
            return first;
        }
        let branch = self.run(&["rev-parse", "--abbrev-ref", "HEAD"]).map_err(|error| error.0)?;
        self.op(&["push", "--set-upstream", "origin", branch.trim()], "Push failed", true)
            .map_err(|second| if second == "Push failed" { first.unwrap_err() } else { second })
    }

    fn show(&self, spec: &str) -> String {
        self.run(&["show", spec]).unwrap_or_default()
    }

    fn diff_of(&self, file_path: &str, original: String, modified: String) -> FileDiff {
        FileDiff {
            original_content: original,
            modified_content: modified,
            file_path: file_path.to_owned(),
            language: infer_language(file_path),
        }
    }

    /// A file's two sides: for a staged change, the last commit against
    /// the index; otherwise the index (or last commit) against the file.
    pub fn file_diff(&self, file_path: &str, staged: bool) -> FileDiff {
        if staged {
            let (original, modified) =
                (self.show(&format!("HEAD:{file_path}")), self.show(&format!(":{file_path}")));
            return self.diff_of(file_path, original, modified);
        }
        let modified = self.read_working_file(file_path);
        let original = self
            .run(&["show", &format!(":{file_path}")])
            .or_else(|_| self.run(&["show", &format!("HEAD:{file_path}")]))
            .unwrap_or_default();
        self.diff_of(file_path, original, modified)
    }

    fn restore_target(&self) -> Option<RestoreTarget> {
        match self.backend {
            Backend::Local { worktree, .. } => {
                Some(RestoreTarget::Local(worktree.display().to_string()))
            }
            Backend::Host(host) => host.restore_target(),
        }
    }

    /// Evaluate `.gitattributes` and Git's own clean-conversion oracle
    /// (`git hash-object --stdin --path=...`, read-only) for an untracked file
    /// so partial staging respects `-diff`, clean filters, `ident`,
    /// `working-tree-encoding`, and Git's exact CRLF/auto-text heuristics.
    fn untracked_patch_options(
        &self,
        file_path: &str,
        bytes: &[u8],
    ) -> Result<UntrackedPatchOptions, VcsError> {
        let raw_attrs = self.run_raw_bounded(
            &[
                "check-attr",
                "-z",
                "diff",
                "filter",
                "working-tree-encoding",
                "ident",
                "--",
                file_path,
            ],
            64 * 1024,
        )?;
        let mut diff_attr = "unspecified";
        let mut filter_attr = "unspecified";
        let mut encoding_attr = "unspecified";
        let mut ident_attr = "unspecified";

        let mut parts = raw_attrs.split(|&b| b == 0);
        let _ = parts.next_back();
        while let (Some(_path), Some(attr), Some(val)) = (parts.next(), parts.next(), parts.next())
        {
            let Ok(attr_s) = std::str::from_utf8(attr) else { continue };
            let Ok(val_s) = std::str::from_utf8(val) else { continue };
            match attr_s {
                "diff" => diff_attr = val_s,
                "filter" => filter_attr = val_s,
                "working-tree-encoding" => encoding_attr = val_s,
                "ident" => ident_attr = val_s,
                _ => {}
            }
        }

        let force_binary = diff_attr == "unset";
        if force_binary {
            return Ok(UntrackedPatchOptions {
                force_binary: true,
                clean_eol_lf: false,
                whole_file_only_reason: None,
            });
        }

        if !matches!(filter_attr, "unspecified" | "unset") {
            return Ok(UntrackedPatchOptions {
                force_binary: false,
                clean_eol_lf: false,
                whole_file_only_reason: Some(format!(
                    "This untracked file uses Git clean filter “{filter_attr}” — stage it as a whole file instead."
                )),
            });
        }
        if !matches!(encoding_attr, "unspecified" | "unset") {
            return Ok(UntrackedPatchOptions {
                force_binary: false,
                clean_eol_lf: false,
                whole_file_only_reason: Some(format!(
                    "This untracked file uses working-tree-encoding “{encoding_attr}” — stage it as a whole file instead."
                )),
            });
        }
        if ident_attr == "set" {
            return Ok(UntrackedPatchOptions {
                force_binary: false,
                clean_eol_lf: false,
                whole_file_only_reason: Some(
                    "This untracked file uses the Git `ident` attribute — stage it as a whole file instead."
                        .to_owned(),
                ),
            });
        }

        // Only files containing CR can undergo EOL clean conversion once
        // `filter`, `working-tree-encoding`, and `ident` are ruled out.
        if !bytes.contains(&b'\r') || bytes.contains(&0) || std::str::from_utf8(bytes).is_err() {
            return Ok(UntrackedPatchOptions::default());
        }

        // Ask Git itself (read-only, no `-w`) whether its clean pipeline
        // changes these exact bytes for `file_path`, and whether pure
        // `\r\n -> \n` produces the exact same object hash.
        let path_arg = format!("--path={file_path}");
        let raw_hash = self
            .run_with_stdin(&["hash-object", "--stdin", "--no-filters"], bytes)?
            .trim()
            .to_owned();
        let clean_hash =
            self.run_with_stdin(&["hash-object", "--stdin", &path_arg], bytes)?.trim().to_owned();
        if raw_hash == clean_hash {
            return Ok(UntrackedPatchOptions {
                force_binary: false,
                clean_eol_lf: false,
                whole_file_only_reason: None,
            });
        }

        let mut lf_bytes = Vec::with_capacity(bytes.len());
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes[idx] == b'\r' && bytes.get(idx + 1) == Some(&b'\n') {
                lf_bytes.push(b'\n');
                idx += 2;
            } else {
                lf_bytes.push(bytes[idx]);
                idx += 1;
            }
        }
        let lf_hash = self
            .run_with_stdin(&["hash-object", "--stdin", "--no-filters"], &lf_bytes)?
            .trim()
            .to_owned();
        if lf_hash == clean_hash {
            Ok(UntrackedPatchOptions {
                force_binary: false,
                clean_eol_lf: true,
                whole_file_only_reason: None,
            })
        } else {
            Ok(UntrackedPatchOptions {
                force_binary: false,
                clean_eol_lf: false,
                whole_file_only_reason: Some(
                    "This untracked file requires Git clean conversion — stage it as a whole file instead."
                        .to_owned(),
                ),
            })
        }
    }

    /// Ask git for the exact unified patch of one working or staged file,
    /// including hunks, mode changes, renames, binary status, and a SHA-256
    /// fingerprint for stale-diff detection.
    pub fn file_patch(
        &self,
        file_path: &str,
        old_path: Option<&str>,
        staged: bool,
        untracked: bool,
    ) -> Result<ParsedFilePatch, VcsError> {
        validate_relative_path(file_path)?;
        if let Some(old) = old_path {
            validate_relative_path(old)?;
        }
        if let Backend::Host(host) = self.backend
            && let Some(bound) = host.read_file_patch_bound(file_path, old_path, staged, untracked)
        {
            return bound;
        }
        let source_machine_id = match self.backend {
            Backend::Local { .. } => None,
            Backend::Host(host) => host.current_machine_id()?,
        };
        let verify_source_machine = || -> Result<(), VcsError> {
            if let Backend::Host(host) = self.backend {
                let after = host.current_machine_id()?;
                if after != source_machine_id {
                    return Err(VcsError("SSH host changed while loading diff; retry.".into()));
                }
            }
            Ok(())
        };
        if !staged {
            // Verify containment, regular-file status (refusing symlinks and
            // FIFOs without blocking), and byte cap on the live working file
            // before touching git for either display or partial actions.
            let checked = self.read_working_file_checked(file_path, MAX_PATCH_BYTES)?;
            if untracked {
                // Confirm the path is still untracked using raw NUL-delimited
                // status bytes so a file staged, deleted, or committed
                // externally triggers a stale-diff mismatch.
                let check = self.run_raw_bounded(
                    &["status", "--porcelain=v2", "--untracked-files=all", "-z", "--", file_path],
                    1024 * 1024,
                )?;
                let still_untracked = parse_status_z_bytes(&check).files.iter().any(|f| {
                    f.path == file_path && f.change_type == ChangeType::Untracked && !f.staged
                });
                if !still_untracked {
                    verify_source_machine()?;
                    let mut parsed = parse_file_patch_bytes(b"", file_path)?;
                    parsed.source_machine_id = source_machine_id;
                    return Ok(parsed);
                }
                return match checked {
                    ContainedFileBytes::NotFound => {
                        verify_source_machine()?;
                        let mut parsed = parse_file_patch_bytes(b"", file_path)?;
                        parsed.source_machine_id = source_machine_id;
                        Ok(parsed)
                    }
                    ContainedFileBytes::Contents { bytes, executable, mode, gid } => {
                        let git_mode = if executable { "100755" } else { "100644" };
                        let attrs = self.untracked_patch_options(file_path, &bytes)?;
                        verify_source_machine()?;
                        let mut parsed = build_untracked_file_patch_with_unix_mode(
                            file_path, &bytes, git_mode, mode, &attrs,
                        )?;
                        parsed.untracked_unix_gid = gid;
                        parsed.source_machine_id = source_machine_id;
                        Ok(parsed)
                    }
                };
            }
        }
        let raw_bytes = if staged {
            let mut args = vec![
                "diff",
                "--cached",
                "-M",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "-U3",
                "--",
            ];
            if let Some(old) = old_path
                && old != file_path
            {
                args.push(old);
            }
            args.push(file_path);
            self.run_raw_bounded(&args, MAX_PATCH_BYTES)?
        } else {
            self.run_raw_bounded(
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "-U3",
                    "--",
                    file_path,
                ],
                MAX_PATCH_BYTES,
            )?
        };
        verify_source_machine()?;
        let mut parsed = parse_file_patch_bytes(&raw_bytes, file_path)?;
        parsed.source_machine_id = source_machine_id;
        Ok(parsed)
    }

    /// Stage, unstage, or discard a single hunk (or selected lines inside it)
    /// against the live diff reported by git. Refuses with
    /// [`HunkActionError::StaleDiff`] if the file's diff changed since it was
    /// shown, and saves a recoverable backup patch before discarding.
    pub fn apply_hunk_action(
        &self,
        req: &HunkActionRequest<'_>,
    ) -> Result<HunkActionResult, HunkActionError> {
        self.apply_hunk_action_with_machine(req, None)
    }

    /// Variant of [`Self::apply_hunk_action`] that threads the immutable
    /// `expected_machine_id` captured when the diff preview was loaded (required
    /// for remote SSH host discards so an alias rebind cannot discard another
    /// host's matching diff).
    pub fn apply_hunk_action_with_machine(
        &self,
        req: &HunkActionRequest<'_>,
        expected_machine_id: Option<&str>,
    ) -> Result<HunkActionResult, HunkActionError> {
        match req.action {
            HunkAction::Stage | HunkAction::Discard if req.staged => {
                return Err(HunkActionError::vcs(
                    "Stage and Discard apply only to unstaged changes.",
                ));
            }
            HunkAction::Unstage if !req.staged => {
                return Err(HunkActionError::vcs("Unstage applies only to staged changes."));
            }
            _ => {}
        }

        if req.action == HunkAction::Discard
            && let Backend::Host(host) = self.backend
            && let Some(result) = host.discard_hunk_atomic(req, expected_machine_id)
        {
            return result;
        }

        let live = self.file_patch(req.path, req.old_path, req.staged, req.untracked)?;
        if live.fingerprint != req.expected_fingerprint {
            return Err(HunkActionError::StaleDiff);
        }

        let built = build_patch(&live, req.hunk_index, req.selected_lines, req.action)?;

        match req.action {
            HunkAction::Stage => {
                self.run_with_stdin(&["apply", "--whitespace=nowarn", "--cached"], &built.bytes)?;
                Ok(HunkActionResult {
                    backup_path: None,
                    patch_sha256: None,
                    added: built.added,
                    removed: built.removed,
                })
            }
            HunkAction::Unstage => {
                self.run_with_stdin(
                    &["apply", "--whitespace=nowarn", "--cached", "--reverse"],
                    &built.bytes,
                )?;
                Ok(HunkActionResult {
                    backup_path: None,
                    patch_sha256: None,
                    added: built.added,
                    removed: built.removed,
                })
            }
            HunkAction::Discard => {
                let Some(backup_dir) = req.backup_dir else {
                    return Err(HunkActionError::vcs(
                        "Cannot discard without a backup directory configured.",
                    ));
                };
                let target = self.restore_target();
                let original_mode = if built.removes_whole_untracked_file {
                    live.untracked_unix_mode
                } else {
                    None
                };
                let original_gid = if original_mode.is_some_and(group_bits_affect_access) {
                    live.untracked_unix_gid
                } else {
                    None
                };
                let patch_sha256 = compute_discard_backup_digest(
                    req.worktree_label,
                    target.as_ref().and_then(RestoreTarget::machine_id),
                    original_mode,
                    original_gid,
                    &built.bytes,
                );
                let backup_path = save_discard_backup_with_options(
                    backup_dir,
                    req.worktree_label,
                    req.path,
                    &built.bytes,
                    DiscardBackupOptions {
                        restore_target: target.as_ref(),
                        added: built.added,
                        removed: built.removed,
                        original_mode,
                        original_gid,
                    },
                )?;
                if let Err(err) = self
                    .run_with_stdin(&["apply", "--whitespace=nowarn", "--reverse"], &built.bytes)
                {
                    // Never delete the backup after an error: on SSH hosts (or
                    // interrupted local runs) the apply may already have
                    // modified the working tree before the error was reported.
                    return Err(HunkActionError::vcs(format!(
                        "{err} (backup kept at {})",
                        backup_path.display()
                    )));
                }
                prune_discard_backups(backup_dir, &backup_path);
                Ok(HunkActionResult {
                    backup_path: Some(backup_path),
                    patch_sha256: Some(patch_sha256),
                    added: built.added,
                    removed: built.removed,
                })
            }
        }
    }

    /// Re-apply a previously saved discard backup patch directly through this
    /// backend's verified transport (`LocalGit` or `RemoteGit` over herdr-core).
    pub fn restore_discard_backup(
        &self,
        backup_path: &Path,
    ) -> Result<RestoreDiscardResult, RestoreDiscardError> {
        self.restore_discard_backup_for_worktree(backup_path, None)
    }

    /// Re-apply a previously saved discard backup patch, verifying that it
    /// belongs to `expected_worktree` (when given).
    pub fn restore_discard_backup_for_worktree(
        &self,
        backup_path: &Path,
        expected_worktree: Option<&str>,
    ) -> Result<RestoreDiscardResult, RestoreDiscardError> {
        let Some(parent_dir) = backup_path.parent() else {
            return Err(RestoreDiscardError::InvalidBackup(
                "Discard backup path has no parent directory.".into(),
            ));
        };
        let Some(filename) = backup_path.file_name().and_then(|n| n.to_str()) else {
            return Err(RestoreDiscardError::InvalidBackup(
                "Discard backup path has an invalid filename.".into(),
            ));
        };
        self.restore_discard_backup_checked(parent_dir, filename, expected_worktree, None)
    }

    /// Re-apply a previously saved discard backup opened strictly relative to
    /// the verified private `backup_dir`, requiring a matching `# Worktree:`
    /// header when `expected_worktree` is supplied, verifying `expected_patch_sha256`
    /// (binding the previewed patch to its exact bytes), publishing wholly
    /// discarded untracked files exclusively at their original POSIX mode
    /// before exposing them, binding remote restores to the recorded
    /// `# Machine-Id:`, and marking the backup restored until pruned.
    pub fn restore_discard_backup_checked(
        &self,
        backup_dir: &Path,
        filename: &str,
        expected_worktree: Option<&str>,
        expected_patch_sha256: Option<&str>,
    ) -> Result<RestoreDiscardResult, RestoreDiscardError> {
        let bytes = read_discard_backup_bytes_in_dir(backup_dir, filename)?;
        let parsed = parse_discard_backup_bytes(&bytes, Some(filename), None)?;
        if let Some(expected) = expected_worktree {
            if parsed.worktree.is_empty() {
                return Err(RestoreDiscardError::InvalidBackup(
                    "Discard backup is missing its Worktree header.".into(),
                ));
            }
            if !worktrees_match(expected, &parsed.worktree) {
                return Err(RestoreDiscardError::WorktreeMismatch {
                    expected: expected.to_owned(),
                    actual: parsed.worktree,
                });
            }
        }
        if let Some(expected_sha) = expected_patch_sha256
            && parsed.patch_sha256 != expected_sha
        {
            return Err(RestoreDiscardError::BackupChanged);
        }

        let exclusive_bytes: Option<(Vec<u8>, u32, Option<u32>)> = if parsed.is_new_file_patch
            && let Some(mode) = parsed.original_mode
        {
            let content = extract_new_file_bytes_from_patch(&parsed.patch_body)?;
            Some((content, mode, parsed.original_gid))
        } else {
            None
        };

        let spec = RestorePatchSpec {
            file_path: &parsed.file_path,
            patch_bytes: &parsed.patch_body,
            expected_machine_id: parsed.machine_id.as_deref(),
            exclusive_new_file: exclusive_bytes.as_ref().map(|(b, m, g)| (b.as_slice(), *m, *g)),
        };

        let mode_restored = match self.backend {
            Backend::Local { tool, worktree } => restore_local_patch_atomic(tool, worktree, &spec)?,
            Backend::Host(host) => host.restore_patch_atomic(&spec)?,
        };

        let backup_path = backup_dir.join(filename);
        let restored_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let warning = mark_discard_backup_restored(&backup_path, restored_at_ms)
            .err()
            .map(|err| format!("Changes were restored, but could not mark backup restored: {err}"));

        Ok(RestoreDiscardResult {
            file_path: parsed.file_path,
            added: parsed.added,
            removed: parsed.removed,
            backup_path,
            restored_at_ms,
            mode_restored,
            warning,
        })
    }

    /// The most recent commits, newest first, and the current branch.
    pub fn recent_commits(&self, count: usize) -> Result<(Vec<CommitEntry>, String), VcsError> {
        let log = self.run(&[
            "log",
            "--pretty=format:%h%x00%H%x00%s%x00%an%x00%ar",
            "-n",
            &count.to_string(),
        ])?;
        let commits = log
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\0').map(str::to_owned);
                Some(CommitEntry {
                    hash: parts.next()?,
                    full_hash: parts.next()?,
                    message: parts.next()?,
                    author: parts.next()?,
                    date: parts.next()?,
                })
            })
            .collect();
        let branch = self.run(&["rev-parse", "--abbrev-ref", "HEAD"])?;
        Ok((commits, branch.trim().to_owned()))
    }

    /// Resolve `(merge_base_sha, trunk_label)` for `DiffScope::SinceTrunk`,
    /// preferring `refs/remotes/origin/HEAD`, then `main`/`master`/`trunk`/`develop`
    /// across `refs/remotes/origin/` and `refs/heads/`, and choosing the trunk
    /// merge-base closest to `HEAD` so stale local `main` never inflates the range.
    pub fn trunk_merge_base(&self) -> Result<(String, String), VcsError> {
        const CANDIDATES: [&str; 4] = ["main", "master", "trunk", "develop"];
        let out = self.run(&[
            "for-each-ref",
            "--format=%(refname)\t%(objectname)\t%(symref)",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
            "refs/heads/main",
            "refs/remotes/origin/master",
            "refs/heads/master",
            "refs/remotes/origin/trunk",
            "refs/heads/trunk",
            "refs/remotes/origin/develop",
            "refs/heads/develop",
        ])?;
        let mut refs: BTreeMap<String, String> = BTreeMap::new();
        let mut origin_head: Option<(String, String)> = None;
        for line in out.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(refname), Some(oid), symref) =
                (parts.next(), parts.next(), parts.next().unwrap_or(""))
            else {
                continue;
            };
            if !super::is_commit_id(oid) {
                continue;
            }
            if refname == "refs/remotes/origin/HEAD" {
                let clean_symref = symref
                    .strip_suffix('\n')
                    .map(|s| s.strip_suffix('\r').unwrap_or(s))
                    .unwrap_or(symref);
                if let Some(branch) =
                    clean_symref.strip_prefix("refs/remotes/origin/").filter(|b| !b.is_empty())
                {
                    origin_head = Some((branch.to_owned(), oid.to_owned()));
                }
            } else {
                refs.insert(refname.to_owned(), oid.to_owned());
            }
        }

        let push_unique = |vec: &mut Vec<String>, oid: &str| {
            if super::is_commit_id(oid) && !vec.iter().any(|existing| existing == oid) {
                vec.push(oid.to_owned());
            }
        };

        let (label, trunk_oids) = if let Some((branch, remote_oid)) = origin_head {
            let mut commits = Vec::new();
            push_unique(&mut commits, &remote_oid);
            let local_ref = format!("refs/heads/{branch}");
            if let Some(local_oid) = refs.get(&local_ref) {
                push_unique(&mut commits, local_oid);
            } else if let Ok(output) = self.output(&[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{local_ref}^{{commit}}"),
            ]) && output.code == 0
            {
                push_unique(&mut commits, output.stdout.trim());
            }
            (branch, commits)
        } else {
            let mut found = None;
            for candidate in CANDIDATES {
                let mut commits = Vec::new();
                if let Some(oid) = refs.get(&format!("refs/remotes/origin/{candidate}")) {
                    push_unique(&mut commits, oid);
                }
                if let Some(oid) = refs.get(&format!("refs/heads/{candidate}")) {
                    push_unique(&mut commits, oid);
                }
                if !commits.is_empty() {
                    found = Some((candidate.to_owned(), commits));
                    break;
                }
            }
            match found {
                Some(pair) => pair,
                None => {
                    let mb = self.run(&["merge-base", "HEAD", "master"])?;
                    return Ok((mb.trim().to_owned(), "master".to_owned()));
                }
            }
        };

        let mut bases: Vec<String> = Vec::new();
        let mut last_err = None;
        for oid in trunk_oids {
            match self.output(&["merge-base", "HEAD", &oid]) {
                Ok(output) if output.code == 0 => {
                    let mb = output.stdout.trim();
                    push_unique(&mut bases, mb);
                }
                Ok(output) => {
                    last_err = Some(VcsError::new(format!(
                        "git merge-base HEAD {label} failed (exit {}): {}",
                        output.code,
                        crate::redact::without_secrets_in_output(&output.stderr).trim()
                    )));
                }
                Err(err) => last_err = Some(err),
            }
        }
        if bases.is_empty() {
            return Err(last_err.unwrap_or_else(|| {
                VcsError::new(format!("Could not find merge-base with {label}"))
            }));
        }
        let mut best = bases[0].clone();
        for candidate in bases.into_iter().skip(1) {
            if self
                .output(&["merge-base", "--is-ancestor", &best, &candidate])
                .is_ok_and(|o| o.code == 0)
            {
                best = candidate;
            } else if !self
                .output(&["merge-base", "--is-ancestor", &candidate, &best])
                .is_ok_and(|o| o.code == 0)
            {
                let count_of = |base: &str| -> Option<u64> {
                    let range = format!("{base}..HEAD");
                    self.run(&["rev-list", "--count", &range]).ok()?.trim().parse().ok()
                };
                if let (Some(c_best), Some(c_cand)) = (count_of(&best), count_of(&candidate))
                    && c_cand < c_best
                {
                    best = candidate;
                }
            }
        }
        Ok((best, label))
    }

    /// The files changed in a scope, and a line describing it. The
    /// working copy's own changes come from [`GitChanges::status`].
    pub fn scoped_files(
        &self,
        scope: DiffScope,
        commit: Option<&str>,
    ) -> Result<(Vec<ScopedFile>, String), VcsError> {
        match (scope, commit) {
            (DiffScope::SingleCommit, Some(commit)) => {
                let files = self.run(&[
                    "diff-tree",
                    "--no-commit-id",
                    "-r",
                    "--name-status",
                    "-z",
                    commit,
                ])?;
                let summary = self.run(&["log", "--format=%h — %s", "-n", "1", commit])?;
                Ok((parse_name_status_z(&files), summary.trim().to_owned()))
            }
            (DiffScope::SinceTrunk, _) => {
                let (merge_base, base) = self.trunk_merge_base()?;
                let range = format!("{merge_base}..HEAD");
                let files = self.run(&["diff", "--name-status", "-z", &range])?;
                let count: u32 =
                    self.run(&["rev-list", "--count", &range])?.trim().parse().unwrap_or(0);
                let plural = if count == 1 { "" } else { "s" };
                Ok((parse_name_status_z(&files), format!("{count} commit{plural} since {base}")))
            }
            _ => Ok((Vec::new(), String::new())),
        }
    }

    /// A file's two sides within a scope.
    pub fn scoped_file_diff(
        &self,
        scope: DiffScope,
        file_path: &str,
        commit: Option<&str>,
    ) -> FileDiff {
        let (original, modified) = match (scope, commit) {
            (DiffScope::SingleCommit, Some(commit)) => (
                self.show(&format!("{commit}~1:{file_path}")),
                self.show(&format!("{commit}:{file_path}")),
            ),
            (DiffScope::SinceTrunk, _) => match self.trunk_merge_base() {
                Ok((base, _)) => (
                    self.show(&format!("{base}:{file_path}")),
                    self.show(&format!("HEAD:{file_path}")),
                ),
                Err(_) => (String::new(), String::new()),
            },
            _ => (String::new(), String::new()),
        };
        self.diff_of(file_path, original, modified)
    }

    /// Local branches, then remote ones, each by name.
    pub fn branches(&self) -> Result<BranchList, VcsError> {
        let remotes: Vec<String> = self
            .run(&["remote"])?
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        let current = match self.output(&["rev-parse", "--abbrev-ref", "HEAD"]) {
            Ok(output) if output.code == 0 && output.stdout.trim() != "HEAD" => {
                Some(output.stdout.trim().to_owned())
            }
            _ => None,
        };
        // Full names, so a branch called like a remote is not taken for one.
        let refs =
            self.run(&["for-each-ref", "--format=%(refname)", "refs/heads/", "refs/remotes/"])?;
        let mut branches: Vec<BranchInfo> = refs
            .lines()
            .filter_map(|full| {
                if let Some(name) = full.trim().strip_prefix("refs/heads/") {
                    return Some(BranchInfo {
                        name: name.to_owned(),
                        is_remote: false,
                        remote: None,
                        is_current: current.as_deref() == Some(name),
                    });
                }
                let name = full.trim().strip_prefix("refs/remotes/")?;
                if name.ends_with("/HEAD") {
                    return None;
                }
                let remote =
                    remotes.iter().find(|remote| name.starts_with(&format!("{remote}/")))?;
                Some(BranchInfo {
                    name: name.to_owned(),
                    is_remote: true,
                    remote: Some(remote.clone()),
                    is_current: false,
                })
            })
            .collect();
        branches.sort_by(|a, b| (a.is_remote, &a.name).cmp(&(b.is_remote, &b.name)));
        Ok(BranchList { branches, current, remotes })
    }

    pub fn pull(&self) -> OpResult {
        self.op(&["pull"], "Pull failed", false)
    }

    pub fn fetch_all(&self) -> OpResult {
        self.op(&["fetch", "--all", "--prune"], "Fetch failed", true)
    }

    pub fn push_branch(&self, branch: &str, remote: &str) -> OpResult {
        not_an_option(branch)?;
        not_an_option(remote)?;
        self.op(&["push", "--set-upstream", remote, branch], "Push failed", true)
    }

    pub fn merge(&self, branch: &str) -> OpResult {
        not_an_option(branch)?;
        self.op(&["merge", "--no-edit", branch], "Merge failed", false)
    }

    pub fn rebase_onto(&self, branch: &str) -> OpResult {
        not_an_option(branch)?;
        self.op(&["rebase", branch], "Rebase failed", false)
    }
}

/// A branch or remote named like an option (`--abort`) would be taken by
/// git for one. Such a name is refused rather than passed on.
fn not_an_option(name: &str) -> Result<(), String> {
    if name.starts_with('-') || name.is_empty() {
        return Err(format!("“{name}” cannot be used here: it reads as an option, not a name."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PathResolver;
    use std::process::Command;

    struct Repo {
        dir: tempfile::TempDir,
        tool: Tool,
    }

    impl Repo {
        fn new() -> Repo {
            let dir = tempfile::tempdir().unwrap();
            crate::vcs::test_support::init_empty_git_repo(dir.path());
            Repo { dir, tool: Tool::new("git", None, PathResolver::default()) }
        }

        fn git(&self, args: &[&str]) -> String {
            let done =
                Command::new("git").args(args).current_dir(self.dir.path()).output().unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).into_owned()
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn commit_all(&self, message: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", message]);
        }

        fn changes(&self) -> GitChanges<'_> {
            GitChanges::new(&self.tool, self.dir.path())
        }
    }

    #[test]
    fn only_the_files_named_are_touched_whatever_they_are_called() {
        let repo = Repo::new();
        for name in ["draft[1].txt", "draft1.txt", "café.txt", "a b.txt", "a\tb.txt", "*.txt"] {
            repo.write(name, "committed\n");
        }
        repo.commit_all("first");
        for name in ["draft[1].txt", "draft1.txt", "café.txt", "a b.txt", "a\tb.txt", "*.txt"] {
            repo.write(name, "changed\n");
        }
        let changes = repo.changes();
        // Names come back as they are, never quoted even with tabs.
        let listed: Vec<String> =
            changes.status().unwrap().files.into_iter().map(|f| f.path).collect();
        assert!(
            listed.contains(&"café.txt".to_owned())
                && listed.contains(&"draft[1].txt".to_owned())
                && listed.contains(&"a\tb.txt".to_owned()),
            "{listed:?}"
        );

        // Brackets, stars, and tabs are part of a name, not a pattern or escape.
        changes.revert(&paths(&["draft[1].txt", "a\tb.txt"])).unwrap();
        changes.revert(&paths(&["*.txt"])).unwrap();
        let read = |name: &str| std::fs::read_to_string(repo.dir.path().join(name)).unwrap();
        assert_eq!(read("draft[1].txt"), "committed\n");
        assert_eq!(read("a\tb.txt"), "committed\n");
        assert_eq!(read("*.txt"), "committed\n");
        for untouched in ["draft1.txt", "café.txt", "a b.txt"] {
            assert_eq!(read(untouched), "changed\n", "{untouched} was reverted too");
        }
        changes.stage(&paths(&["café.txt"])).unwrap();
        let staged: Vec<String> = changes
            .status()
            .unwrap()
            .files
            .into_iter()
            .filter(|f| f.staged)
            .map(|f| f.path)
            .collect();
        assert_eq!(staged, ["café.txt"]);
        changes.revert(&paths(&["café.txt", "a b.txt"])).unwrap();
        assert_eq!(
            (read("café.txt"), read("a b.txt")),
            ("committed\n".to_owned(), "committed\n".to_owned())
        );
    }

    #[test]
    fn reverting_a_renamed_file_puts_the_old_one_back() {
        let repo = Repo::new();
        repo.write("old.txt", "text\n");
        repo.commit_all("first");
        repo.git(&["mv", "old.txt", "new.txt"]);
        let changes = repo.changes();
        changes.revert(&paths(&["new.txt"])).unwrap();
        assert!(repo.dir.path().join("old.txt").exists());
        assert!(!repo.dir.path().join("new.txt").exists());
        assert!(changes.status().unwrap().files.is_empty());
    }

    #[test]
    fn a_name_that_reads_as_an_option_is_refused() {
        let repo = Repo::new();
        repo.write("a.txt", "one\n");
        repo.commit_all("first");
        let changes = repo.changes();
        for attempt in [
            changes.merge("--abort"),
            changes.rebase_onto("--abort"),
            changes.push_branch("-f", "origin"),
            changes.push_branch("main", "--mirror"),
        ] {
            assert!(attempt.unwrap_err().contains("reads as an option"));
        }
    }

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn status_lines_are_parsed() {
        let output = "# branch.oid abc\n# branch.head feature/x\n# branch.upstream origin/feature/x\n# branch.ab +2 -1\n\
1 M. N... 100644 100644 100644 aaa bbb staged.rs\n\
1 .M N... 100644 100644 100644 aaa bbb dir with space/unstaged file.rs\n\
1 MM N... 100644 100644 100644 aaa bbb both.rs\n\
1 A. N... 000000 100644 100644 000 bbb added.rs\n\
1 .D N... 100644 100644 000000 aaa aaa deleted.rs\n\
2 R. N... 100644 100644 100644 aaa bbb R100 new name.rs\told name.rs\n\
u UU N... 100644 100644 100644 100644 aaa bbb ccc conflicted.rs\n\
? untracked file.txt\n";
        let status = parse_status(output);
        assert_eq!((status.branch.as_str(), status.ahead, status.behind), ("feature/x", 2, 1));
        let shown: Vec<String> = status
            .files
            .iter()
            .map(|file| {
                format!(
                    "{}{:?} {}",
                    if file.staged { "+" } else { " " },
                    file.change_type,
                    file.path
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                "+Modified staged.rs",
                " Modified dir with space/unstaged file.rs",
                "+Modified both.rs",
                " Modified both.rs",
                "+Added added.rs",
                " Deleted deleted.rs",
                "+Renamed new name.rs",
                " Modified conflicted.rs",
                " Untracked untracked file.txt",
            ]
        );
        assert_eq!(status.files[6].old_path.as_deref(), Some("old name.rs"));
        assert_eq!(parse_status(""), Status::default());
    }

    #[test]
    fn name_status_lines_are_parsed() {
        let files = parse_name_status(
            "M\tsrc/a.rs\nA\tnew file.rs\nD\tgone.rs\nR087\told.rs\tnew.rs\nC100\tbase.rs\tcopy.rs\n\n",
        );
        let shown: Vec<String> =
            files.iter().map(|file| format!("{:?} {}", file.change_type, file.path)).collect();
        assert_eq!(
            shown,
            [
                "Modified src/a.rs",
                "Added new file.rs",
                "Deleted gone.rs",
                "Renamed new.rs",
                "Copied copy.rs"
            ]
        );
        assert_eq!(files[3].old_path.as_deref(), Some("old.rs"));
    }

    #[test]
    fn staging_committing_and_reverting() {
        let repo = Repo::new();
        repo.write("a.txt", "one\n");
        repo.write("b.txt", "two\n");
        repo.commit_all("first");
        let changes = repo.changes();

        repo.write("a.txt", "one changed\n");
        repo.write("new file.txt", "new\n");
        let status = changes.status().unwrap();
        assert_eq!(status.branch, "main");
        assert_eq!(status.files.len(), 2);
        assert!(status.files.iter().all(|file| !file.staged));

        changes.stage(&paths(&["a.txt"])).unwrap();
        let staged: Vec<_> =
            changes.status().unwrap().files.into_iter().filter(|file| file.staged).collect();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].path, "a.txt");
        // The two sides of the staged change, and of the untracked file.
        let diff = changes.file_diff("a.txt", true);
        assert_eq!(
            (diff.original_content.as_str(), diff.modified_content.as_str()),
            ("one\n", "one changed\n")
        );
        assert_eq!(diff.language, "plaintext");
        let untracked = changes.file_diff("new file.txt", false);
        assert_eq!(
            (untracked.original_content.as_str(), untracked.modified_content.as_str()),
            ("", "new\n")
        );

        changes.unstage(&paths(&["a.txt"])).unwrap();
        assert!(changes.status().unwrap().files.iter().all(|file| !file.staged));
        changes.stage_all().unwrap();
        assert!(changes.status().unwrap().files.iter().all(|file| file.staged));
        changes.unstage_all().unwrap();
        changes.stage(&[]).unwrap();

        // Nothing staged: git's own message comes back.
        assert!(changes.commit("empty", false).unwrap_err().contains("no changes added to commit"));
        changes.stage(&paths(&["a.txt"])).unwrap();
        let hash = changes.commit("second", false).unwrap().unwrap();
        assert!(repo.git(&["rev-parse", "HEAD"]).starts_with(&hash));
        changes.commit("second, reworded", true).unwrap();
        let (commits, branch) = changes.recent_commits(10).unwrap();
        assert_eq!(branch, "main");
        let messages: Vec<&str> = commits.iter().map(|commit| commit.message.as_str()).collect();
        assert_eq!(messages, ["second, reworded", "first"]);
        assert_eq!(commits[0].author, "Tester");
        assert!(commits[0].full_hash.starts_with(&commits[0].hash));

        // Revert: a changed file, a staged new file, and an untracked one.
        repo.write("b.txt", "two changed\n");
        repo.write("staged new.txt", "x\n");
        changes.stage(&paths(&["staged new.txt", "b.txt"])).unwrap();
        changes
            .revert(&paths(&["b.txt", "staged new.txt", "new file.txt", "not changed.txt"]))
            .unwrap();
        assert_eq!(std::fs::read_to_string(repo.dir.path().join("b.txt")).unwrap(), "two\n");
        assert!(!repo.dir.path().join("staged new.txt").exists());
        assert!(!repo.dir.path().join("new file.txt").exists());
        assert!(changes.status().unwrap().files.is_empty());
    }

    #[test]
    fn scopes_show_a_commit_or_everything_since_trunk() {
        let repo = Repo::new();
        repo.write("a.txt", "one\n");
        repo.write("old.txt", "x\ny\nz\n");
        repo.commit_all("base");
        repo.git(&["checkout", "-q", "-b", "feature"]);
        repo.write("a.txt", "one\ntwo\n");
        repo.commit_all("add a line");
        repo.git(&["mv", "old.txt", "renamed.txt"]);
        repo.write("added.txt", "new\n");
        repo.commit_all("rename and add");
        let changes = repo.changes();

        let (files, summary) = changes.scoped_files(DiffScope::SinceTrunk, None).unwrap();
        assert_eq!(summary, "2 commits since main");
        let mut shown: Vec<String> =
            files.iter().map(|file| format!("{:?} {}", file.change_type, file.path)).collect();
        shown.sort();
        assert_eq!(shown, ["Added added.txt", "Modified a.txt", "Renamed renamed.txt"]);
        let diff = changes.scoped_file_diff(DiffScope::SinceTrunk, "a.txt", None);
        assert_eq!(
            (diff.original_content.as_str(), diff.modified_content.as_str()),
            ("one\n", "one\ntwo\n")
        );

        let (commits, _) = changes.recent_commits(5).unwrap();
        let middle = &commits[1].hash;
        let (files, summary) = changes.scoped_files(DiffScope::SingleCommit, Some(middle)).unwrap();
        assert_eq!(summary, format!("{middle} — add a line"));
        assert_eq!(files.len(), 1);
        let diff = changes.scoped_file_diff(DiffScope::SingleCommit, "a.txt", Some(middle));
        assert_eq!(
            (diff.original_content.as_str(), diff.modified_content.as_str()),
            ("one\n", "one\ntwo\n")
        );
        // A file the commit added has no earlier side.
        let added =
            changes.scoped_file_diff(DiffScope::SingleCommit, "added.txt", Some(&commits[0].hash));
        assert_eq!(
            (added.original_content.as_str(), added.modified_content.as_str()),
            ("", "new\n")
        );
        assert_eq!(
            changes.scoped_files(DiffScope::CurrentChange, None).unwrap(),
            (vec![], String::new())
        );
    }

    #[test]
    fn branches_remotes_merging_and_rebasing() {
        let origin = Repo::new();
        origin.write("a.txt", "one\n");
        origin.commit_all("base");
        let repo = Repo::new();
        repo.git(&["remote", "add", "origin", &origin.dir.path().to_string_lossy()]);
        let changes = repo.changes();
        assert!(changes.fetch_all().is_ok());
        repo.git(&["checkout", "-q", "-b", "main", "origin/main"]);
        repo.git(&["checkout", "-q", "-b", "feature"]);
        repo.write("b.txt", "feature\n");
        repo.commit_all("feature work");

        let listed = changes.branches().unwrap();
        assert_eq!(listed.current.as_deref(), Some("feature"));
        assert_eq!(listed.remotes, ["origin"]);
        let shown: Vec<String> = listed
            .branches
            .iter()
            .map(|branch| {
                format!(
                    "{}{}{}",
                    branch.name,
                    if branch.is_remote { " (remote)" } else { "" },
                    if branch.is_current { " *" } else { "" }
                )
            })
            .collect();
        assert_eq!(shown, ["feature *", "main", "origin/main (remote)"]);

        // Upstream moves on; the feature branch is rebased onto it, then merged.
        origin.write("a.txt", "one\nupstream\n");
        origin.commit_all("upstream work");
        changes.fetch_all().unwrap();
        changes.rebase_onto("origin/main").unwrap();
        assert!(repo.dir.path().join("b.txt").exists());
        assert_eq!(
            std::fs::read_to_string(repo.dir.path().join("a.txt")).unwrap(),
            "one\nupstream\n"
        );
        repo.git(&["checkout", "-q", "main"]);
        changes.pull().unwrap();
        changes.merge("feature").unwrap();
        assert!(repo.dir.path().join("b.txt").exists());

        // Pushing a branch with no upstream sets one.
        repo.git(&["checkout", "-q", "-b", "to-push"]);
        changes.push().unwrap();
        assert!(origin.git(&["branch", "--list", "to-push"]).contains("to-push"));
        changes.push_branch("feature", "origin").unwrap();

        // Failures come back as git's own words.
        assert!(changes.merge("no-such-branch").unwrap_err().contains("no-such-branch"));
        assert!(changes.rebase_onto("no-such-branch").is_err());
        // A detached HEAD has no current branch.
        repo.git(&["checkout", "-q", "--detach"]);
        assert_eq!(changes.branches().unwrap().current, None);
    }

    #[test]
    fn since_trunk_prefers_newer_origin_trunk_over_stale_local_branch() {
        let origin = Repo::new();
        origin.write("a.txt", "one\n");
        origin.commit_all("initial");
        origin.git(&["branch", "-m", "main", "develop"]);

        let repo = Repo::new();
        repo.git(&["remote", "add", "origin", &origin.dir.path().to_string_lossy()]);
        repo.changes().fetch_all().unwrap();
        repo.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/develop"]);
        repo.git(&["checkout", "-q", "-b", "develop", "origin/develop"]);

        // Origin `develop` advances while local `develop` stays stale.
        origin.write("trunk.txt", "from trunk\n");
        origin.commit_all("trunk commit");
        repo.changes().fetch_all().unwrap();

        repo.git(&["checkout", "-q", "-b", "feature", "origin/develop"]);
        repo.write("feat.txt", "only feature\n");
        repo.commit_all("feature commit");

        let (files, summary) = repo.changes().scoped_files(DiffScope::SinceTrunk, None).unwrap();
        assert_eq!(summary, "1 commit since develop");
        let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["feat.txt"]);
    }

    #[test]
    fn git_changes_hides_sign_ins_and_queries_in_failed_and_ok_ops() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("fake-git");
        std::fs::write(
            &shim,
            concat!(
                "#!/bin/sh\n",
                "for arg; do\n",
                "  case \"$arg\" in\n",
                "    fetch) echo \"fatal: unable to access 'https://build:s3cret@forge.test/repo.git?token=q_secret': failed\" >&2; exit 128 ;;\n",
                "    push) printf 'To https://build:s3cret'; printf '@forge.test/repo.git\\n' >&2; exit 0 ;;\n",
                "    pull) echo \"stdout error https://build:s3cret@forge.test/repo.git\"; exit 1 ;;\n",
                "  esac\n",
                "done\n",
                "exit 1\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tool = Tool::new("git", Some(shim.display().to_string()), PathResolver::default());
        let changes = GitChanges::new(&tool, dir.path());

        let fetch_err = changes.fetch_all().unwrap_err();
        assert!(!fetch_err.contains("s3cret"), "{fetch_err}");
        assert!(!fetch_err.contains("q_secret"), "{fetch_err}");
        assert!(fetch_err.contains("https://…@forge.test/repo.git?…"), "{fetch_err}");

        let push_ok = changes.push().unwrap();
        assert!(!push_ok.contains("s3cret"), "{push_ok}");
        assert!(push_ok.contains("https://…@forge.test/repo.git"), "{push_ok}");

        let pull_err = changes.pull().unwrap_err();
        assert!(!pull_err.contains("s3cret"), "{pull_err}");
        assert!(pull_err.contains("https://…@forge.test/repo.git"), "{pull_err}");
    }
}
