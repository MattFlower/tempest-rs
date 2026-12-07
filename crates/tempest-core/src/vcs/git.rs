//! Git: worktrees are worktrees.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::{
    BaseSpec, BranchHealth, BranchOption, DIRTY_WORKTREE_ERROR, DiffStats, ResolvedBase, Tool,
    VcsError, VcsProvider, WorktreeEntry, is_commit_id, max_timestamp, parse_diff_stat_summary,
    path_modified_ms, symlink_modified_ms,
};
use crate::types::VcsType;

pub struct GitProvider {
    repo_path: PathBuf,
    git: Tool,
}

impl GitProvider {
    pub fn new(repo_path: &Path, git: Tool) -> Self {
        Self { repo_path: repo_path.to_owned(), git }
    }

    fn run(&self, args: &[&str], cwd: &Path) -> Result<String, VcsError> {
        let mut full = vec!["-c", "color.ui=never"];
        full.extend_from_slice(args);
        // Report the command without the colour override, as tempest2 does.
        self.git
            .run(&full, cwd)
            .map_err(|error| VcsError(error.0.replacen("git -c color.ui=never ", "git ", 1)))
    }

    fn run_raw(&self, args: &[&str], cwd: &Path) -> Result<(i32, Vec<u8>, String), VcsError> {
        let mut full = vec!["-c", "color.ui=never"];
        full.extend_from_slice(args);
        self.git
            .output_raw(&full, cwd)
            .map_err(|error| VcsError(error.0.replacen("git -c color.ui=never ", "git ", 1)))
    }

    /// `main` if it exists, otherwise `master`.
    fn base_branch(&self, cwd: &Path) -> &'static str {
        match self.run(&["rev-parse", "--verify", "main"], cwd) {
            Ok(_) => "main",
            Err(_) => "master",
        }
    }

    /// Whether a full ref (e.g. `refs/heads/main`) exists in this repository.
    fn ref_exists(&self, full_ref: &str) -> Result<bool, VcsError> {
        let (code, _, stderr) =
            self.run_raw(&["show-ref", "--verify", "--quiet", full_ref], &self.repo_path)?;
        match code {
            0 => Ok(true),
            1 if stderr.trim().is_empty() => Ok(false),
            _ => Err(VcsError::new(format!(
                "git show-ref --verify --quiet {full_ref} failed (exit {code}): {stderr}"
            ))),
        }
    }

    /// The exact local branch name `HEAD` points to in `cwd`, or `None` if
    /// detached. Fails on non-UTF-8 branch names or git errors so callers
    /// never conflate distinct refs.
    fn exact_head_branch(&self, cwd: &Path) -> Result<Option<String>, VcsError> {
        let (code, stdout, stderr) = self.run_raw(&["symbolic-ref", "-q", "HEAD"], cwd)?;
        match code {
            0 => {
                let text = std::str::from_utf8(&stdout)
                    .map_err(|_| VcsError::new("Branch name is not valid UTF-8"))?;
                let reference = strip_trailing_newline(text);
                Ok(reference
                    .strip_prefix("refs/heads/")
                    .filter(|branch| !branch.is_empty())
                    .map(str::to_owned))
            }
            // Exit 1 with no stderr is `git symbolic-ref -q` for a detached HEAD.
            1 if stderr.trim().is_empty() => Ok(None),
            _ => Err(VcsError::new(format!(
                "git symbolic-ref -q HEAD failed (exit {code}): {stderr}"
            ))),
        }
    }

    /// The repository's default branch: a valid `refs/remotes/origin/HEAD`
    /// target when present, otherwise `main` if `refs/heads/main` exists,
    /// otherwise `master`.
    fn default_branch(&self) -> Result<String, VcsError> {
        let (code, stdout, stderr) =
            self.run_raw(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], &self.repo_path)?;
        match code {
            0 => {
                let text = std::str::from_utf8(&stdout)
                    .map_err(|_| VcsError::new("Default branch name is not valid UTF-8"))?;
                let target = strip_trailing_newline(text);
                if let Some(branch) =
                    target.strip_prefix("refs/remotes/origin/").filter(|b| !b.is_empty())
                    && self.ref_exists(target)?
                {
                    return Ok(branch.to_owned());
                }
            }
            1 if stderr.trim().is_empty() => {}
            _ => {
                return Err(VcsError::new(format!(
                    "git symbolic-ref -q refs/remotes/origin/HEAD failed (exit {code}): {stderr}"
                )));
            }
        }
        if self.ref_exists("refs/heads/main")? {
            Ok("main".to_owned())
        } else {
            Ok("master".to_owned())
        }
    }

    /// Whether `branch` must never be deleted when archiving a worktree:
    /// the repository's default branch or the branch checked out in the main
    /// checkout. Errors propagate so callers fail closed.
    fn is_protected_branch(&self, branch: &str) -> Result<bool, VcsError> {
        if branch == self.default_branch()? {
            return Ok(true);
        }
        Ok(self.exact_head_branch(&self.repo_path)?.as_deref() == Some(branch))
    }
}

fn strip_trailing_newline(text: &str) -> &str {
    text.strip_suffix('\n').map(|s| s.strip_suffix('\r').unwrap_or(s)).unwrap_or(text)
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap_or_default()
}

impl VcsProvider for GitProvider {
    fn vcs_type(&self) -> VcsType {
        VcsType::Git
    }

    fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    fn create_worktree(
        &self,
        name: &str,
        at_path: &Path,
        branch: Option<&str>,
        use_existing_branch: bool,
    ) -> Result<(), VcsError> {
        let branch = branch.unwrap_or(name);
        let at_path = path_str(at_path);
        let args: &[&str] = if use_existing_branch {
            &["worktree", "add", at_path, branch]
        } else {
            &["worktree", "add", at_path, "-b", branch]
        };
        self.run(args, &self.repo_path).map(drop)
    }

    fn resolve_base(
        &self,
        base: &BaseSpec,
        current_worktree: Option<&Path>,
    ) -> Result<ResolvedBase, VcsError> {
        match base {
            BaseSpec::Trunk => {
                let default = self.default_branch()?;
                let local = format!("refs/heads/{default}");
                let remote = format!("refs/remotes/origin/{default}");
                let (target, label) = if self.ref_exists(&local)? {
                    (local, default)
                } else if self.ref_exists(&remote)? {
                    (remote, format!("origin/{default}"))
                } else {
                    let head_label = self
                        .exact_head_branch(&self.repo_path)?
                        .unwrap_or_else(|| "HEAD".to_owned());
                    ("HEAD".to_owned(), head_label)
                };
                let rev = format!("{target}^{{commit}}");
                let commit = self
                    .run(&["rev-parse", "--verify", "--end-of-options", &rev], &self.repo_path)?;
                let commit = commit.trim().to_owned();
                if !is_commit_id(&commit) {
                    return Err(VcsError::new(format!(
                        "Could not resolve base '{label}' to a commit"
                    )));
                }
                Ok(ResolvedBase { label, commit })
            }
            BaseSpec::CurrentHead => {
                let cwd = current_worktree.unwrap_or(self.repo_path.as_path());
                let label =
                    self.bookmark_name(cwd).ok().flatten().unwrap_or_else(|| "HEAD".to_owned());
                let commit =
                    self.run(&["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"], cwd)?;
                let commit = commit.trim().to_owned();
                if !is_commit_id(&commit) {
                    return Err(VcsError::new(format!(
                        "Could not resolve base '{label}' to a commit"
                    )));
                }
                Ok(ResolvedBase { label, commit })
            }
            BaseSpec::Ref(reference) => {
                let reference = reference.trim();
                if reference.is_empty()
                    || reference.starts_with('-')
                    || reference.chars().any(char::is_control)
                {
                    return Err(VcsError::new(format!("Invalid base reference: {reference}")));
                }
                // Match `list_branches` precedence: local branch first, then
                // origin-only remote branch (so an origin branch wins over a
                // same-named tag), and finally any explicit ref / tag / SHA.
                let local_branch = format!("refs/heads/{reference}^{{commit}}");
                let origin_branch = format!("refs/remotes/origin/{reference}^{{commit}}");
                let direct = format!("{reference}^{{commit}}");
                let resolved = self
                    .run(
                        &["rev-parse", "--verify", "--end-of-options", &local_branch],
                        &self.repo_path,
                    )
                    .or_else(|_| {
                        self.run(
                            &["rev-parse", "--verify", "--end-of-options", &origin_branch],
                            &self.repo_path,
                        )
                    })
                    .or_else(|_| {
                        self.run(
                            &["rev-parse", "--verify", "--end-of-options", &direct],
                            &self.repo_path,
                        )
                    })?;
                let commit = resolved.trim().to_owned();
                if !is_commit_id(&commit) {
                    return Err(VcsError::new(format!(
                        "Could not resolve base '{reference}' to a commit"
                    )));
                }
                Ok(ResolvedBase { label: reference.to_owned(), commit })
            }
        }
    }

    fn create_worktree_at(
        &self,
        _name: &str,
        at_path: &Path,
        branch: &str,
        start_point: &str,
    ) -> Result<(), VcsError> {
        if branch.is_empty() || branch.starts_with('-') || branch.chars().any(char::is_control) {
            return Err(VcsError::new("That is not a branch's name"));
        }
        if !is_commit_id(start_point) {
            return Err(VcsError::new(format!("Invalid base commit: {start_point}")));
        }
        let at_path = path_str(at_path);
        if at_path.is_empty() || at_path.starts_with('-') {
            return Err(VcsError::new("Invalid worktree path"));
        }
        self.run(&["worktree", "add", "-b", branch, "--", at_path, start_point], &self.repo_path)
            .map(drop)
    }

    fn diff_stats_from(
        &self,
        worktree_path: &Path,
        base_commit: &str,
    ) -> Result<DiffStats, VcsError> {
        if !is_commit_id(base_commit) {
            return Err(VcsError::new(format!("Invalid base commit: {base_commit}")));
        }
        let out = self.run(&["diff", "--stat", base_commit], worktree_path)?;
        let mut stats = parse_diff_stat_summary(&out);
        // Include untracked non-ignored files so agents' new files show up
        // before they stage or commit them.
        if let Ok((0, raw, _)) =
            self.run_raw(&["ls-files", "--others", "--exclude-standard", "-z"], worktree_path)
        {
            const MAX_UNTRACKED_COUNT_BYTES: usize = 512 * 1024;
            for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
                let Ok(rel) = std::str::from_utf8(entry) else {
                    continue;
                };
                stats.files_changed = stats.files_changed.saturating_add(1);
                if let Ok(Some(bytes)) = crate::fan_out::read_worktree_bytes_nofollow(
                    worktree_path,
                    rel,
                    MAX_UNTRACKED_COUNT_BYTES,
                ) && !bytes.contains(&0)
                {
                    let lines = bytes.iter().filter(|&&b| b == b'\n').count()
                        + usize::from(!bytes.is_empty() && *bytes.last().unwrap() != b'\n');
                    stats.additions = stats.additions.saturating_add(lines as u32);
                }
            }
        }
        Ok(stats)
    }

    fn changed_files_from(
        &self,
        worktree_path: &Path,
        base_commit: &str,
    ) -> Result<Vec<String>, VcsError> {
        if !is_commit_id(base_commit) {
            return Err(VcsError::new(format!("Invalid base commit: {base_commit}")));
        }
        let mut files = std::collections::BTreeSet::new();
        let (code, raw, stderr) =
            self.run_raw(&["diff", "--name-only", "-z", base_commit], worktree_path)?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "git diff --name-only failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            if let Ok(path) = std::str::from_utf8(entry) {
                files.insert(path.to_owned());
            }
        }
        if let Ok((0, raw, _)) =
            self.run_raw(&["ls-files", "--others", "--exclude-standard", "-z"], worktree_path)
        {
            for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
                if let Ok(path) = std::str::from_utf8(entry) {
                    files.insert(path.to_owned());
                }
            }
        }
        Ok(files.into_iter().collect())
    }

    fn has_uncommitted_changes(&self, worktree_path: &Path) -> Result<bool, VcsError> {
        let out = self.run(&["status", "--porcelain", "--untracked-files=all"], worktree_path)?;
        Ok(!out.trim().is_empty())
    }

    fn create_worktree_from_base(
        &self,
        name: &str,
        at_path: &Path,
        base_branch: Option<&str>,
    ) -> Result<(), VcsError> {
        let at_path = path_str(at_path);
        let args: Vec<&str> = match base_branch {
            Some(base) => vec!["worktree", "add", at_path, "-b", name, base],
            None => vec!["worktree", "add", at_path, "-b", name],
        };
        self.run(&args, &self.repo_path).map(drop)
    }

    fn create_worktree_at_ref(
        &self,
        _name: &str,
        at_path: &Path,
        branch: &str,
        _start_point: &str,
        head_oid: &str,
    ) -> Result<(), VcsError> {
        if !crate::pr::review::is_commit_oid(head_oid) {
            return Err(VcsError::new("Invalid target commit OID for pull request checkout."));
        }
        let full_branch = format!("refs/heads/{branch}");
        let at_path_str = path_str(at_path);
        // Disable hooks (`core.hooksPath=/dev/null`) when materializing a PR
        // checkout so a worktree-relative `core.hooksPath` (e.g. `.githooks`)
        // can never execute PR-author `post-checkout` code during creation.
        if self.ref_exists(&full_branch)? {
            let rev = format!("{full_branch}^{{commit}}");
            let existing = self.run(&["rev-parse", "--verify", &rev], &self.repo_path)?;
            let existing_oid = existing.trim();
            if !existing_oid.eq_ignore_ascii_case(head_oid) {
                return Err(VcsError::new(format!(
                    "Local branch '{branch}' already exists at a different commit ({}); refusing to overwrite it.",
                    &existing_oid[..existing_oid.len().min(12)]
                )));
            }
            self.run(
                &["-c", "core.hooksPath=/dev/null", "worktree", "add", at_path_str, branch],
                &self.repo_path,
            )?;
        } else {
            // Create the new branch directly from the verified immutable
            // `head_oid` rather than a mutable fetch ref.
            self.run(
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "worktree",
                    "add",
                    at_path_str,
                    "-b",
                    branch,
                    head_oid,
                ],
                &self.repo_path,
            )?;
        }
        // Verify the materialized worktree HEAD matches `head_oid` before any
        // `.worktreeinclude` copy or prepare script runs (guards against a
        // concurrent update to an existing local branch).
        let checked_out = self
            .run(&["rev-parse", "--verify", "HEAD^{commit}"], at_path)
            .map(|out| out.trim().to_owned());
        match checked_out {
            Ok(actual) if actual.eq_ignore_ascii_case(head_oid) => Ok(()),
            Ok(actual) => {
                let _ = self.run(
                    &[
                        "-c",
                        "core.hooksPath=/dev/null",
                        "worktree",
                        "remove",
                        "--force",
                        at_path_str,
                    ],
                    &self.repo_path,
                );
                Err(VcsError::new(format!(
                    "Checked-out commit {} does not match verified PR head {}; worktree removed.",
                    &actual[..actual.len().min(12)],
                    &head_oid[..head_oid.len().min(12)],
                )))
            }
            Err(error) => {
                let _ = self.run(
                    &[
                        "-c",
                        "core.hooksPath=/dev/null",
                        "worktree",
                        "remove",
                        "--force",
                        at_path_str,
                    ],
                    &self.repo_path,
                );
                Err(error)
            }
        }
    }

    fn list_worktrees(&self, _worktree_root: &Path) -> Result<Vec<WorktreeEntry>, VcsError> {
        self.run(&["worktree", "list", "--porcelain"], &self.repo_path)
            .map(|out| parse_worktree_list(&out))
    }

    fn archive_worktree(&self, _name: &str, path: &Path) -> Result<(), VcsError> {
        if path == self.repo_path {
            return Err(VcsError::new("Cannot archive main worktree"));
        }
        self.run(&["worktree", "remove", "--force", path_str(path)], &self.repo_path).map(drop)
    }

    fn archive_worktree_checked(
        &self,
        _name: &str,
        path: &Path,
        allow_dirty: bool,
    ) -> Result<(), VcsError> {
        if path == self.repo_path {
            return Err(VcsError::new("Cannot archive main worktree"));
        }
        if allow_dirty {
            return self
                .run(&["worktree", "remove", "--force", path_str(path)], &self.repo_path)
                .map(drop);
        }
        if self.has_uncommitted_changes(path)? {
            return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
        }
        // Clean-only approval: omit `--force` so Git itself refuses if the tree became dirty.
        self.run(&["worktree", "remove", "--", path_str(path)], &self.repo_path).map(drop)
    }

    fn rename_worktree(
        &self,
        path: &Path,
        _new_name: &str,
        new_path: &Path,
    ) -> Result<(), VcsError> {
        self.run(&["worktree", "move", path_str(path), path_str(new_path)], &self.repo_path)
            .map(drop)
    }

    fn bookmark_name(&self, worktree_path: &Path) -> Result<Option<String>, VcsError> {
        let output = self.run(&["rev-parse", "--abbrev-ref", "HEAD"], worktree_path)?;
        let branch = output.trim();
        // A detached HEAD prints "HEAD".
        Ok((branch != "HEAD").then(|| branch.to_owned()))
    }

    fn deletable_branch(&self, worktree_path: &Path) -> Option<String> {
        if worktree_path == self.repo_path {
            return None;
        }
        let branch = self.exact_head_branch(worktree_path).ok()??;
        (!self.is_protected_branch(&branch).ok()?).then_some(branch)
    }

    fn delete_branch(&self, branch: &str) -> Result<(), VcsError> {
        if self.is_protected_branch(branch)? {
            return Err(VcsError::new(format!("Cannot delete protected branch '{branch}'")));
        }
        self.run(&["branch", "-D", "--", branch], &self.repo_path).map(drop)
    }

    fn last_commit_time(&self, worktree_path: &Path) -> Option<i64> {
        let output = self
            .run(&["log", "-1", "--no-show-signature", "--format=%ct", "HEAD"], worktree_path)
            .ok()?;
        output.trim().parse().ok()
    }

    fn last_modified_time_ms(&self, worktree_path: &Path) -> Option<i64> {
        const MAX_STATUS_BYTES: u64 = 256 * 1024;
        let mut latest = self.last_commit_time(worktree_path).and_then(|s| s.checked_mul(1000));
        latest = max_timestamp(latest, path_modified_ms(worktree_path));
        if let Ok((stdout, truncated)) = self.git.output_raw_prefix(
            &[
                "-c",
                "color.ui=never",
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
            ],
            worktree_path,
            MAX_STATUS_BYTES,
        ) {
            let slice = if truncated {
                // Keep only complete NUL-terminated records when killed early.
                stdout.iter().rposition(|&b| b == 0).map_or(&[][..], |end| &stdout[..=end])
            } else {
                &stdout[..]
            };
            latest = max_timestamp(latest, latest_dirty_mtime_ms(worktree_path, slice));
        }
        latest
    }

    fn diff_stats(&self, worktree_path: &Path) -> Result<DiffStats, VcsError> {
        let base = self.base_branch(worktree_path);
        self.run(&["diff", "--stat", base], worktree_path).map(|out| parse_diff_stat_summary(&out))
    }

    fn branch_health(&self, worktree_path: &Path) -> Option<BranchHealth> {
        let unmerged = self.run(&["ls-files", "--unmerged"], worktree_path).ok()?;
        if !unmerged.trim().is_empty() {
            return Some(BranchHealth::HasConflicts);
        }
        let base = self.base_branch(worktree_path);
        // Exit 1 means the base is not an ancestor of HEAD.
        Some(match self.run(&["merge-base", "--is-ancestor", base, "HEAD"], worktree_path) {
            Ok(_) => BranchHealth::Ok,
            Err(_) => BranchHealth::NeedsRebase,
        })
    }

    fn list_branch_options(&self) -> Result<Vec<BranchOption>, VcsError> {
        // Full ref names: the short form of `refs/remotes/origin/HEAD` is
        // "origin/HEAD" or just "origin", depending on the Git version.
        let refs = self.run(
            &["for-each-ref", "--format=%(refname)", "refs/heads/", "refs/remotes/"],
            &self.repo_path,
        )?;
        // Worktree directory names stand in for the branches already checked out.
        let taken: HashSet<String> =
            self.list_worktrees(Path::new(""))?.into_iter().map(|entry| entry.name).collect();

        // Local branches come first in `for-each-ref`'s output, so a branch
        // both here and on origin is listed once, as local.
        let mut seen = HashSet::new();
        let mut branches: Vec<BranchOption> = refs
            .lines()
            .map(str::trim)
            .filter(|reference| !reference.ends_with("/HEAD"))
            .filter_map(|reference| {
                // Branches on origin are offered by their bare name; those on
                // other remotes keep the remote's name in front.
                match reference.strip_prefix("refs/heads/") {
                    Some(name) => Some((name, true)),
                    None => reference
                        .strip_prefix("refs/remotes/origin/")
                        .or_else(|| reference.strip_prefix("refs/remotes/"))
                        .map(|name| (name, false)),
                }
            })
            .filter(|(name, _)| {
                !name.is_empty() && !taken.contains(*name) && seen.insert(name.to_string())
            })
            .map(|(name, local)| BranchOption { name: name.to_owned(), local })
            .collect();
        branches.sort_by_key(|option| option.name.to_lowercase());
        Ok(branches)
    }

    fn is_branch_pushed(&self, branch: &str) -> bool {
        let reference = format!("refs/remotes/origin/{branch}");
        self.run(&["rev-parse", "--verify", &reference], &self.repo_path).is_ok()
    }
}

fn rel_path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Path::new(OsStr::from_bytes(bytes)).to_path_buf()
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).as_ref())
    }
}

/// Latest modification timestamp among changed/untracked paths reported by
/// `git status --porcelain=v1 -z`, capped so huge dirty trees stay fast.
fn latest_dirty_mtime_ms(worktree_path: &Path, raw: &[u8]) -> Option<i64> {
    const MAX_STAT_ENTRIES: usize = 256;
    let mut latest: Option<i64> = None;
    let mut iter = raw.split(|&b| b == 0);
    let mut checked = 0usize;
    while let Some(entry) = iter.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let (x, y) = (entry[0], entry[1]);
        let path_bytes = &entry[3..];
        let is_rename_or_copy = matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C');
        // Rename/copy entries emit the original path as the next NUL token.
        let orig_bytes = if is_rename_or_copy { iter.next() } else { None };
        if path_bytes.is_empty() {
            continue;
        }
        checked += 1;
        if checked > MAX_STAT_ENTRIES {
            break;
        }
        let full = worktree_path.join(rel_path_from_bytes(path_bytes));
        let mtime = symlink_modified_ms(&full).or_else(|| full.parent().and_then(path_modified_ms));
        latest = max_timestamp(latest, mtime);
        // Pure renames preserve the file's mtime, so check source and
        // destination directory mtimes as well.
        if is_rename_or_copy {
            latest = max_timestamp(latest, full.parent().and_then(path_modified_ms));
            if let Some(orig) = orig_bytes.filter(|b| !b.is_empty()) {
                let orig_full = worktree_path.join(rel_path_from_bytes(orig));
                latest = max_timestamp(latest, orig_full.parent().and_then(path_modified_ms));
            }
        }
    }
    latest
}

/// Parse `git worktree list --porcelain`. The first block is the main
/// worktree, named "default". The rest are named after their directory, so
/// worktree names do not depend on branch names.
pub fn parse_worktree_list(output: &str) -> Vec<WorktreeEntry> {
    output
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .enumerate()
        .filter_map(|(index, block)| {
            let path = block.lines().find_map(|line| line.strip_prefix("worktree ")).unwrap_or("");
            if index == 0 {
                return Some(WorktreeEntry {
                    name: "default".to_owned(),
                    path: PathBuf::from(path),
                });
            }
            (!path.is_empty()).then(|| WorktreeEntry {
                name: path.rsplit('/').next().unwrap_or(path).to_owned(),
                path: PathBuf::from(path),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn parses_the_worktree_list() {
        let output = "worktree /code/app\nHEAD abc\nbranch refs/heads/main\n\nworktree /ws/code-app/feature-x\nHEAD def\nbranch refs/heads/some/other-branch\n\nworktree /ws/code-app/detached\nHEAD 123\ndetached\n\n";
        let entries = parse_worktree_list(output);
        let summary: Vec<(&str, &str)> =
            entries.iter().map(|e| (e.name.as_str(), e.path.to_str().unwrap())).collect();
        assert_eq!(
            summary,
            [
                ("default", "/code/app"),
                ("feature-x", "/ws/code-app/feature-x"),
                ("detached", "/ws/code-app/detached")
            ]
        );
        assert!(parse_worktree_list("").is_empty());
    }

    #[test]
    fn last_commit_time_is_the_head_commits() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        sh(
            &repo,
            "echo more > more.txt && git add more.txt && GIT_COMMITTER_DATE='2001-02-03T04:05:06Z' git commit -qm more",
        );
        assert_eq!(git.last_commit_time(&repo), Some(981_173_106));
        assert_eq!(git.last_commit_time(&root.join("missing")), None);
    }

    #[test]
    fn last_modified_time_ms_reflects_uncommitted_file_edits() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/file.txt"), "v1\n").unwrap();
        sh(&repo, "git add sub/file.txt && git commit -qm nested");
        let before = git.last_modified_time_ms(&repo).expect("has modified time");
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::fs::write(repo.join("sub/file.txt"), "v2 edited\n").unwrap();
        let after = git.last_modified_time_ms(&repo).expect("has modified time");
        assert!(
            after > before,
            "nested file edit should advance last_modified_time_ms ({after} > {before})"
        );
        assert_eq!(git.last_modified_time_ms(&root.join("missing")), None);
    }

    #[test]
    fn last_modified_time_ms_reflects_in_place_edits_inside_untracked_dirs_and_staged_renames() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("src/old.txt"), "unchanged\n").unwrap();
        std::fs::write(repo.join("docs/keep.txt"), "keep\n").unwrap();
        sh(&repo, "git add src/old.txt docs/keep.txt && git commit -qm setup");

        // Create an untracked directory containing a file, wait, then overwrite the file in place.
        std::fs::create_dir_all(repo.join("drafts")).unwrap();
        std::fs::write(repo.join("drafts/note.txt"), "v1\n").unwrap();
        let after_create = git.last_modified_time_ms(&repo).expect("has modified time");
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(repo.join("drafts/note.txt"), "v2 in place\n").unwrap();
        let after_in_place = git.last_modified_time_ms(&repo).expect("has modified time");
        assert!(
            after_in_place > after_create,
            "overwriting an existing file inside an untracked dir must advance last_modified_time_ms ({after_in_place} > {after_create})"
        );

        // Remove the untracked dir and test a pure staged rename between existing nested dirs.
        std::fs::remove_dir_all(repo.join("drafts")).unwrap();
        let before_rename = git.last_modified_time_ms(&repo).expect("has modified time");
        std::thread::sleep(std::time::Duration::from_millis(30));
        sh(&repo, "git mv src/old.txt docs/new.txt");
        let after_rename = git.last_modified_time_ms(&repo).expect("has modified time");
        assert!(
            after_rename > before_rename,
            "a pure staged rename between nested dirs must advance last_modified_time_ms ({after_rename} > {before_rename})"
        );
    }

    #[test]
    fn output_raw_prefix_truncates_large_output_without_buffering_everything() {
        let (_guard, root) = scratch();
        let (bytes, truncated) = tool("sh")
            .output_raw_prefix(&["-c", "yes abcdefghij | head -c 10000"], &root, 64)
            .unwrap();
        assert!(truncated);
        assert_eq!(bytes.len(), 64);

        let (small, small_truncated) =
            tool("sh").output_raw_prefix(&["-c", "printf hello"], &root, 64).unwrap();
        assert!(!small_truncated);
        assert_eq!(small, b"hello");
    }

    #[test]
    fn worktree_lifecycle() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();

        sh(&repo, "git branch existing && git branch zebra && git branch Apple");
        assert_eq!(git.list_branches().unwrap(), ["Apple", "existing", "main", "zebra"]);

        let feature = worktrees.join("feature");
        git.create_worktree("feature", &feature, None, false).unwrap();
        let reused = worktrees.join("reused");
        git.create_worktree("reused", &reused, Some("existing"), true).unwrap();

        let names: Vec<String> =
            git.list_worktrees(&worktrees).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["default", "feature", "reused"]);
        assert_eq!(git.bookmark_name(&feature).unwrap().as_deref(), Some("feature"));
        assert_eq!(git.bookmark_name(&reused).unwrap().as_deref(), Some("existing"));
        // "feature" is now both a branch and a worktree name, so it is not offered.
        assert_eq!(git.list_branches().unwrap(), ["Apple", "existing", "main", "zebra"]);

        // Uncommitted and committed work both count against main.
        assert_eq!(git.diff_stats(&feature).unwrap(), DiffStats::default());
        sh(
            &feature,
            "echo two >> file.txt && echo new > other.txt && git add . && git commit -q -m second && echo three >> file.txt",
        );
        assert_eq!(
            git.diff_stats(&feature).unwrap(),
            DiffStats { additions: 3, deletions: 0, files_changed: 2 }
        );
        assert_eq!(git.branch_health(&feature), Some(BranchHealth::Ok));
        sh(&repo, "echo main-only > main.txt && git add . && git commit -q -m third");
        assert_eq!(git.branch_health(&feature), Some(BranchHealth::NeedsRebase));
        sh(
            &feature,
            "git stash -q && echo conflict > main.txt && git add . && git commit -q -m clash && (git merge main -q -m merge || true)",
        );
        assert_eq!(git.branch_health(&feature), Some(BranchHealth::HasConflicts));
        sh(&feature, "git merge --abort");

        sh(&feature, "git checkout -q --detach");
        assert_eq!(git.bookmark_name(&feature).unwrap(), None);

        let renamed = worktrees.join("renamed");
        git.rename_worktree(&feature, "renamed", &renamed).unwrap();
        assert!(renamed.join("file.txt").exists() && !feature.exists());

        // Removal is forced: uncommitted work does not block it.
        sh(&renamed, "echo dirty > dirty.txt");
        git.archive_worktree("renamed", &renamed).unwrap();
        assert!(!renamed.exists());
        assert_eq!(
            git.archive_worktree("default", &repo),
            Err(VcsError::new("Cannot archive main worktree"))
        );

        assert!(!git.is_branch_pushed("main"));
        let error = git.create_worktree("reused", &reused, Some("existing"), true).unwrap_err();
        assert!(error.0.starts_with("git worktree add "), "{error}");
        assert!(error.0.contains("failed (exit "), "{error}");
    }

    #[test]
    fn remote_branches_are_listed_without_the_origin_prefix() {
        let (_guard, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        sh(&upstream, "git branch remote-only");
        sh(&root, "git clone -q upstream clone");
        let git = GitProvider::new(&root.join("clone"), tool("git"));
        assert_eq!(git.list_branches().unwrap(), ["main", "remote-only"]);
        let options = git.list_branch_options().unwrap();
        assert_eq!(
            options,
            [
                BranchOption { name: "main".into(), local: true },
                BranchOption { name: "remote-only".into(), local: false },
            ]
        );
        assert!(git.is_branch_pushed("remote-only"));
        assert!(!git.is_branch_pushed("nope"));
    }

    #[test]
    fn deletable_and_protected_branches() {
        let (_guard, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        sh(&upstream, "git branch -m main develop");
        sh(&root, "git clone -q upstream clone");
        let repo = root.join("clone");
        let git = GitProvider::new(&repo, tool("git"));
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();

        // Main worktree itself is never deletable.
        assert_eq!(git.deletable_branch(&repo), None);

        // Normal feature worktree: deletable, and `delete_branch` removes even unmerged commits.
        let feature = worktrees.join("feature");
        git.create_worktree("feature", &feature, None, false).unwrap();
        sh(&feature, "echo unmerged > u.txt && git add . && git commit -q -m unmerged");
        assert_eq!(git.deletable_branch(&feature).as_deref(), Some("feature"));
        git.archive_worktree("feature", &feature).unwrap();
        git.delete_branch("feature").unwrap();
        assert!(!git.list_branches().unwrap().contains(&"feature".to_owned()));

        // Detached HEAD has no branch to delete.
        let detached = worktrees.join("detached");
        git.create_worktree("detached", &detached, None, false).unwrap();
        sh(&detached, "git checkout -q --detach");
        assert_eq!(git.deletable_branch(&detached), None);

        // A worktree checked out on the repository's default branch (`origin/HEAD` = `develop`)
        // is protected even if the main checkout switched to another branch.
        sh(&repo, "git checkout -q -b main-checkout-branch");
        let on_default = worktrees.join("on-default");
        git.create_worktree("on-default", &on_default, Some("develop"), true).unwrap();
        assert_eq!(git.deletable_branch(&on_default), None);
        assert!(git.delete_branch("develop").is_err());

        // A branch checked out in the main checkout is also protected.
        let same_as_main = worktrees.join("same-as-main");
        sh(
            &repo,
            &format!("git worktree add -q --force {} main-checkout-branch", same_as_main.display()),
        );
        assert_eq!(git.deletable_branch(&same_as_main), None);
        assert!(git.delete_branch("main-checkout-branch").is_err());

        // A branch sharing a name with a tag is resolved cleanly (not `heads/dup`).
        let dup = worktrees.join("dup");
        git.create_worktree("dup", &dup, None, false).unwrap();
        sh(&repo, "git tag dup");
        assert_eq!(git.deletable_branch(&dup).as_deref(), Some("dup"));
        git.archive_worktree("dup", &dup).unwrap();
        git.delete_branch("dup").unwrap();

        // Trailing Unicode whitespace (U+00A0) is preserved so it never conflates
        // with a separate plain `topic` branch.
        sh(&repo, "git branch topic");
        let nbsp_branch = "topic\u{00A0}";
        let nbsp_ws = worktrees.join("nbsp");
        git.create_worktree("nbsp", &nbsp_ws, Some(nbsp_branch), false).unwrap();
        assert_eq!(git.deletable_branch(&nbsp_ws).as_deref(), Some(nbsp_branch));
        git.archive_worktree("nbsp", &nbsp_ws).unwrap();
        git.delete_branch(nbsp_branch).unwrap();
        assert!(git.ref_exists("refs/heads/topic").unwrap(), "plain `topic` stayed untouched");
        assert!(!git.ref_exists(&format!("refs/heads/{nbsp_branch}")).unwrap());
    }

    #[test]
    fn fallback_default_branch_ignores_main_tag_and_dangling_origin_head() {
        let (_guard, root) = scratch();
        // Default branch is `master`, with a tag named `main` and no `origin/HEAD`.
        let repo = root.join("master-repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -q -b master && echo one > f && git add . && git commit -q -m first && git tag main",
        );
        let git = GitProvider::new(&repo, tool("git"));
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();

        // Switch main checkout away from `master`, then check out `master` in a worktree.
        sh(&repo, "git checkout -q -b side");
        let on_master = worktrees.join("on-master");
        git.create_worktree("on-master", &on_master, Some("master"), true).unwrap();
        assert_eq!(git.deletable_branch(&on_master), None, "tag `main` must not unprotect master");
        assert!(git.delete_branch("master").is_err());

        // A dangling `refs/remotes/origin/HEAD` pointing at a missing ref is ignored.
        sh(&repo, "git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/gone");
        assert_eq!(git.deletable_branch(&on_master), None);
        assert!(git.delete_branch("master").is_err());
    }
}
