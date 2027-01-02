//! Git: worktrees are worktrees.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead as _, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::diff_filter::{
    LinguistAttrOverride, encode_nul_byte_paths, linguist_attrs_at,
    parse_linguist_check_attr_z_bytes, parse_numstat_z_bytes, should_include_bytes_in_diff_stats,
};
use super::{
    BRANCH_MOVED_ERROR, BaseSpec, BranchAt, BranchHealth, BranchOption, DIRTY_WORKTREE_ERROR,
    DiffStats, ResolvedBase, SUBMODULE_COMMITS_ERROR, SubmoduleWork, Tool, VcsError, VcsProvider,
    WorktreeEntry, is_commit_id, max_timestamp, path_modified_ms, symlink_modified_ms,
};
use crate::redact::{
    redact_host_paths_error, shown_host_path, without_secrets_in_output, without_secrets_in_path,
};
use crate::types::{UNCOMMITTED_STATUS, VcsType};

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

    fn run_raw_with_stdin(
        &self,
        args: &[&str],
        cwd: &Path,
        input: &[u8],
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        let mut full = vec!["-c", "color.ui=never"];
        full.extend_from_slice(args);
        self.git
            .output_raw_with_stdin(&full, cwd, input)
            .map_err(|error| VcsError(error.0.replacen("git -c color.ui=never ", "git ", 1)))
    }

    /// Resolve the repository's trunk branch label and existing commit OIDs
    /// (remote `origin/<branch>` and/or local `<branch>`, deduplicated).
    ///
    /// Priority:
    /// 1. Valid `refs/remotes/origin/HEAD` symbolic target (plus matching `refs/heads/<branch>`).
    /// 2. First of `main`, `master`, `trunk`, `develop` that exists under
    ///    `refs/remotes/origin/` or `refs/heads/` (never tags).
    /// 3. The branch checked out in the main repository root (`self.repo_path`).
    fn trunk_commits(&self) -> Result<(String, Vec<String>), VcsError> {
        const CANDIDATES: [&str; 4] = ["main", "master", "trunk", "develop"];
        let out = self.run(
            &[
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
            ],
            &self.repo_path,
        )?;
        let mut refs: HashMap<String, String> = HashMap::new();
        let mut origin_head: Option<(String, String)> = None;
        for line in out.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(refname), Some(oid), symref) =
                (parts.next(), parts.next(), parts.next().unwrap_or(""))
            else {
                continue;
            };
            if !is_commit_id(oid) {
                continue;
            }
            if refname == "refs/remotes/origin/HEAD" {
                if let Some(branch) = strip_trailing_newline(symref)
                    .strip_prefix("refs/remotes/origin/")
                    .filter(|b| !b.is_empty())
                {
                    origin_head = Some((branch.to_owned(), oid.to_owned()));
                }
            } else {
                refs.insert(refname.to_owned(), oid.to_owned());
            }
        }

        let push_unique = |vec: &mut Vec<String>, oid: &str| {
            if is_commit_id(oid) && !vec.iter().any(|existing| existing == oid) {
                vec.push(oid.to_owned());
            }
        };

        if let Some((branch, remote_oid)) = origin_head {
            let mut commits = Vec::new();
            push_unique(&mut commits, &remote_oid);
            let local_ref = format!("refs/heads/{branch}");
            if let Some(local_oid) = refs.get(&local_ref) {
                push_unique(&mut commits, local_oid);
            } else if let Ok((0, raw, _)) = self.run_raw(
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{local_ref}^{{commit}}"),
                ],
                &self.repo_path,
            ) && let Ok(text) = std::str::from_utf8(&raw)
            {
                push_unique(&mut commits, text.trim());
            }
            return Ok((branch, commits));
        }

        for candidate in CANDIDATES {
            let remote_ref = format!("refs/remotes/origin/{candidate}");
            let local_ref = format!("refs/heads/{candidate}");
            let mut commits = Vec::new();
            if let Some(oid) = refs.get(&remote_ref) {
                push_unique(&mut commits, oid);
            }
            if let Some(oid) = refs.get(&local_ref) {
                push_unique(&mut commits, oid);
            }
            if !commits.is_empty() {
                return Ok((candidate.to_owned(), commits));
            }
        }

        if let Some(branch) = self.exact_head_branch(&self.repo_path)? {
            let mut commits = Vec::new();
            for full_ref in
                [format!("refs/remotes/origin/{branch}"), format!("refs/heads/{branch}")]
            {
                if let Ok((0, raw, _)) = self.run_raw(
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "--end-of-options",
                        &format!("{full_ref}^{{commit}}"),
                    ],
                    &self.repo_path,
                ) && let Ok(text) = std::str::from_utf8(&raw)
                {
                    push_unique(&mut commits, text.trim());
                }
            }
            if !commits.is_empty() {
                return Ok((branch, commits));
            }
        }

        Ok(("main".to_owned(), Vec::new()))
    }

    fn is_ancestor(&self, ancestor: &str, descendant: &str, cwd: &Path) -> bool {
        matches!(
            self.run_raw(&["merge-base", "--is-ancestor", ancestor, descendant], cwd),
            Ok((0, _, _))
        )
    }

    /// Resolve `(toplevel, head_oid)` for `worktree_path` from raw bytes so
    /// neither trailing newlines nor non-UTF-8 Unix path bytes are altered.
    fn worktree_toplevel_and_head(
        &self,
        worktree_path: &Path,
    ) -> Result<(PathBuf, String), VcsError> {
        let (code, stdout, stderr) =
            self.run_raw(&["rev-parse", "--show-toplevel", "HEAD^{commit}"], worktree_path)?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "git rev-parse --show-toplevel HEAD^{{commit}} failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        let without_end = stdout.strip_suffix(b"\n").unwrap_or(&stdout);
        let Some(sep) = without_end.iter().rposition(|&b| b == b'\n') else {
            return Err(VcsError::new("Unexpected git rev-parse output"));
        };
        let top_bytes = &without_end[..sep];
        let head = std::str::from_utf8(&without_end[sep + 1..]).unwrap_or("").trim();
        if top_bytes.is_empty() || !is_commit_id(head) {
            return Err(VcsError::new("Could not resolve worktree HEAD"));
        }
        Ok((rel_path_from_bytes(top_bytes), head.to_owned()))
    }

    fn worktree_toplevel(&self, worktree_path: &Path) -> Result<PathBuf, VcsError> {
        let (code, stdout, stderr) =
            self.run_raw(&["rev-parse", "--show-toplevel"], worktree_path)?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "git rev-parse --show-toplevel failed (exit {code}): {}",
                stderr.trim()
            )));
        }
        let top_bytes = stdout.strip_suffix(b"\n").unwrap_or(&stdout);
        if top_bytes.is_empty() {
            return Err(VcsError::new("Could not resolve worktree root"));
        }
        Ok(rel_path_from_bytes(top_bytes))
    }

    /// Find the fork point where `head` diverged from trunk. When both
    /// `origin/<default>` and local `<default>` exist and yield distinct
    /// merge-bases (e.g. stale local `main` behind `origin/main`, or unpushed
    /// local commits on `main`), chooses the ancestor closest to `head`.
    /// On an orphan branch that shares no history with trunk, falls back to
    /// `head` so two unrelated trees are never diffed against each other.
    fn trunk_merge_base(&self, toplevel: &Path, head: &str) -> Result<String, VcsError> {
        let (_, trunk_oids) = self.trunk_commits()?;
        let mut bases: Vec<String> = Vec::new();
        for trunk_oid in trunk_oids {
            let mb = if trunk_oid == head {
                head.to_owned()
            } else {
                let (code, stdout, stderr) =
                    self.run_raw(&["merge-base", head, &trunk_oid], toplevel)?;
                match code {
                    0 => {
                        let Ok(text) = std::str::from_utf8(&stdout) else {
                            continue;
                        };
                        text.trim().to_owned()
                    }
                    // Exit 1 means no common ancestor (orphan branch).
                    1 => continue,
                    _ => {
                        return Err(VcsError::new(format!(
                            "git merge-base failed (exit {code}): {}",
                            stderr.trim()
                        )));
                    }
                }
            };
            if is_commit_id(&mb) && !bases.iter().any(|existing| existing == &mb) {
                bases.push(mb);
            }
        }

        match bases.len() {
            0 => Ok(head.to_owned()),
            1 => Ok(bases.into_iter().next().unwrap()),
            _ => {
                let mut best = bases[0].clone();
                for candidate in bases.into_iter().skip(1) {
                    if self.is_ancestor(&best, &candidate, toplevel) {
                        best = candidate;
                    } else if !self.is_ancestor(&candidate, &best, toplevel) {
                        // Criss-cross merge: pick the base with fewer commits to `head`.
                        let count_of = |base: &str| -> Option<u64> {
                            let range = format!("{base}..{head}");
                            self.run(&["rev-list", "--count", &range], toplevel)
                                .ok()?
                                .trim()
                                .parse()
                                .ok()
                        };
                        if let (Some(c_best), Some(c_cand)) =
                            (count_of(&best), count_of(&candidate))
                            && c_cand < c_best
                        {
                            best = candidate;
                        }
                    }
                }
                Ok(best)
            }
        }
    }

    /// Query `.gitattributes` (`linguist-generated` / `linguist-vendored`) on
    /// raw path bytes, falling back to `base_commit`'s `.gitattributes` for
    /// deleted files so retiring a generated file together with its attribute
    /// rule still excludes the deleted generated lines.
    fn linguist_overrides_bytes(
        &self,
        toplevel: &Path,
        base_commit: &str,
        paths: &[&[u8]],
    ) -> Option<HashMap<Vec<u8>, LinguistAttrOverride>> {
        if paths.is_empty() {
            return None;
        }
        let stdin = encode_nul_byte_paths(paths.iter().copied());
        let (code, stdout, _) = self
            .run_raw_with_stdin(
                &["check-attr", "--stdin", "-z", "linguist-generated", "linguist-vendored"],
                toplevel,
                &stdin,
            )
            .ok()?;
        if code != 0 {
            return None;
        }
        let mut map = parse_linguist_check_attr_z_bytes(&stdout);

        let missing_unspecified: Vec<&[u8]> = paths
            .iter()
            .copied()
            .filter(|p| {
                matches!(map.get(*p), None | Some(LinguistAttrOverride::Unspecified))
                    && std::fs::symlink_metadata(toplevel.join(rel_path_from_bytes(p))).is_err()
            })
            .collect();
        if !missing_unspecified.is_empty() {
            let base_stdin = encode_nul_byte_paths(missing_unspecified);
            if let Some(base_out) =
                linguist_attrs_at(&self.git, &[], toplevel, base_commit, &base_stdin)
            {
                for (path_b, val) in parse_linguist_check_attr_z_bytes(&base_out) {
                    map.entry(path_b).or_insert(val);
                }
            }
        }
        Some(map)
    }

    /// Compute filtered [`DiffStats`] in `toplevel` relative to `base_commit`,
    /// excluding package directories (`node_modules`, `vendor`, etc.),
    /// compilation outputs (`target`, `dist`, `build`, `.next`, bundles,
    /// sourcemaps), lockfiles, and `.gitattributes` `linguist-generated` /
    /// `linguist-vendored` paths.
    ///
    /// Runs rename-aware `--numstat -z -M` before path filtering so pure moves
    /// into or out of excluded directories pair cleanly regardless of diff size,
    /// and non-UTF-8 tracked filenames still honour `.gitattributes` and totals.
    fn diff_stats_against(
        &self,
        toplevel: &Path,
        base_commit: &str,
        include_untracked: bool,
    ) -> Result<DiffStats, VcsError> {
        let (code, raw_numstat, stderr) = self.run_raw(
            &[
                "diff",
                "--numstat",
                "-z",
                "--no-ext-diff",
                "--no-relative",
                "--submodule=short",
                "-M",
                base_commit,
            ],
            toplevel,
        )?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "git diff --numstat failed (exit {code}): {}",
                stderr.trim()
            )));
        }

        let mut tracked_raw: Vec<Vec<u8>> = Vec::new();
        let _ = parse_numstat_z_bytes(&raw_numstat, |path_b| {
            tracked_raw.push(path_b.to_vec());
            false
        });

        let untracked_raw: Vec<Vec<u8>> = if include_untracked
            && let Ok((0, raw_untracked, _)) =
                self.run_raw(&["ls-files", "--others", "--exclude-standard", "-z"], toplevel)
        {
            raw_untracked.split(|&b| b == 0).filter(|s| !s.is_empty()).map(<[u8]>::to_vec).collect()
        } else {
            Vec::new()
        };

        if raw_numstat.is_empty() && untracked_raw.is_empty() {
            return Ok(DiffStats::default());
        }

        let all_candidates: Vec<&[u8]> =
            tracked_raw.iter().chain(&untracked_raw).map(Vec::as_slice).collect();
        let overrides = self.linguist_overrides_bytes(toplevel, base_commit, &all_candidates);

        let mut kept_tracked: HashSet<Vec<u8>> = HashSet::new();
        let mut stats = parse_numstat_z_bytes(&raw_numstat, |path_b| {
            let keep = should_include_bytes_in_diff_stats(path_b, overrides.as_ref());
            if keep {
                kept_tracked.insert(path_b.to_vec());
            }
            keep
        });

        if include_untracked && !untracked_raw.is_empty() {
            const MAX_UNTRACKED_COUNT_BYTES: usize = 512 * 1024;
            for raw_rel in &untracked_raw {
                if !should_include_bytes_in_diff_stats(raw_rel, overrides.as_ref()) {
                    continue;
                }
                // A staged deletion plus an untracked replacement at the same path
                // already incremented `files_changed` once in `parse_numstat_z_bytes`,
                // while its replacement lines still count toward `additions`.
                if !kept_tracked.contains(raw_rel.as_slice()) {
                    stats.files_changed = stats.files_changed.saturating_add(1);
                }
                if let Ok(rel) = std::str::from_utf8(raw_rel)
                    && let Ok(Some(bytes)) = crate::fan_out::read_worktree_bytes_nofollow(
                        toplevel,
                        rel,
                        MAX_UNTRACKED_COUNT_BYTES,
                    )
                    && !bytes.contains(&0)
                {
                    let lines = bytes.iter().filter(|&&b| b == b'\n').count()
                        + usize::from(!bytes.is_empty() && *bytes.last().unwrap() != b'\n');
                    stats.additions = stats.additions.saturating_add(lines as u32);
                }
            }
        }

        Ok(stats)
    }

    /// Whether a full ref (e.g. `refs/heads/main`) exists in this repository.
    fn ref_exists(&self, full_ref: &str) -> Result<bool, VcsError> {
        let (code, _, stderr) =
            self.run_raw(&["show-ref", "--verify", "--quiet", full_ref], &self.repo_path)?;
        match code {
            0 => Ok(true),
            1 if stderr.trim().is_empty() => Ok(false),
            _ => Err(VcsError::new(format!(
                "git show-ref --verify --quiet {} failed (exit {code}): {stderr}",
                without_secrets_in_path(full_ref)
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
        if self.ref_exists("refs/heads/main")? || self.ref_exists("refs/remotes/origin/main")? {
            Ok("main".to_owned())
        } else {
            Ok("master".to_owned())
        }
    }

    /// Whether a rebase or bisect under way in any worktree is of this branch.
    /// `HEAD` is detached there meanwhile, so git does not list the branch as
    /// checked out.
    fn is_rebased_or_bisected(&self, branch: &str) -> Result<bool, VcsError> {
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let common = PathBuf::from(strip_trailing_newline(&self.run(&args, &self.repo_path)?));
        let mut git_dirs = vec![common.clone()];
        // There is no such directory before the first worktree is added.
        if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
            git_dirs.extend(entries.flatten().map(|entry| entry.path()));
        }
        let reference = format!("refs/heads/{branch}");
        let states = [
            ("rebase-merge/head-name", reference.as_str()),
            ("rebase-apply/head-name", reference.as_str()),
            // The branches `--update-refs` moves along, among their commits.
            ("rebase-merge/update-refs", reference.as_str()),
            ("BISECT_START", branch),
        ];
        Ok(git_dirs.iter().any(|dir| {
            states.iter().any(|(file, named)| {
                std::fs::read(dir.join(file))
                    .is_ok_and(|text| text.split(|b| *b == b'\n').any(|l| l == named.as_bytes()))
            })
        }))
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

impl GitProvider {
    /// Refuse to remove a worktree with uncommitted changes, and unless
    /// `lose_commits`, one with commits that are nowhere else. Git deletes what is
    /// ignored without a word, a repository in it as well.
    fn refuse_if_it_would_lose(&self, path: &Path, lose_commits: bool) -> Result<(), VcsError> {
        if self.has_uncommitted_changes(path)? {
            return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
        }
        let work = self.submodule_work_for(path, true, !lose_commits)?;
        if work.uncommitted {
            return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
        }
        if !lose_commits && work.commits {
            return Err(VcsError::new(SUBMODULE_COMMITS_ERROR));
        }
        Ok(())
    }

    /// Remove a worktree without `--force`, so that Git itself refuses if it has
    /// changes by then. It also refuses one with submodules, whatever is in them.
    fn remove_unforced(&self, path: &Path) -> Result<(), VcsError> {
        let removed = self.run(&["worktree", "remove", "--", path_str(path)], &self.repo_path);
        removed.map(drop).map_err(|refused| match self.has_uncommitted_changes(path) {
            Ok(true) => VcsError::new(DIRTY_WORKTREE_ERROR),
            _ => {
                let repo = self.repo_path.to_string_lossy();
                let wt = path.to_string_lossy();
                VcsError::new(redact_host_paths_error(&[repo.as_ref(), wt.as_ref()], &refused.0))
            }
        })
    }

    /// Record gitlink commits from `HEAD` of `git_dir` (which may have no work tree).
    fn record_head_gitlinks(
        &self,
        git_dir: &Path,
        recorded: &mut BTreeSet<String>,
    ) -> Result<(), VcsError> {
        let in_it = ["--git-dir", ".", "--work-tree", "."];
        if !matches!(
            self.run_raw(
                &[&in_it[..], &["rev-parse", "--quiet", "--verify", "HEAD"]].concat(),
                git_dir,
            ),
            Ok((0, _, _))
        ) {
            return Ok(());
        }
        let (code, stdout, stderr) = self.run_raw(
            &[&in_it[..], &["ls-tree", "-r", "-z", "--full-tree", "HEAD"]].concat(),
            git_dir,
        )?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "git ls-tree failed: {}",
                crate::redact::without_secrets_in_output(stderr.trim())
            )));
        }
        for entry in stdout.split(|&byte| byte == 0) {
            let Some(link) = entry.strip_prefix(b"160000 commit ") else { continue };
            let Some(tab) = link.iter().position(|&byte| byte == b'\t') else { continue };
            recorded.insert(String::from_utf8_lossy(&link[..tab]).into_owned());
        }
        Ok(())
    }

    /// Walk `git_dir/modules` (including nested submodules) and record any
    /// gitlinks from their `HEAD`s. Skips `git_dir`s already scanned.
    fn collect_stored_submodules(
        &self,
        git_dir: &Path,
        scan: &mut SubmoduleScan<'_>,
    ) -> Result<(), VcsError> {
        if !scan.scanned_modules.insert(git_dir.to_owned()) {
            return Ok(());
        }
        let modules = git_dir.join("modules");
        if !modules.is_dir() {
            return Ok(());
        }
        let mut stored = BTreeMap::new();
        submodule_git_dirs(&modules, git_dir, &mut stored);
        for (sub_dir, around) in stored {
            scan.scanned_modules.insert(sub_dir.clone());
            let is_new = !scan.found.git_dirs.contains_key(&sub_dir);
            scan.found.git_dirs.entry(sub_dir.clone()).or_default().extend(around);
            if is_new {
                self.record_head_gitlinks(&sub_dir, &mut scan.found.recorded)?;
            }
        }
        Ok(())
    }

    /// The repositories of the submodules checked out in `dir`, and in those.
    /// `.gitmodules` need not list them: one can be committed without it, and
    /// has its repository in its own directory then. That one stays when the
    /// submodule is taken out of the index, so what is checked out in the last
    /// commit counts too, and any repository that is untracked or ignored,
    /// including bare repositories. `around` is the git folder of `dir`.
    fn checked_out_submodules(
        &self,
        dir: &Path,
        around: &Path,
        scan: &mut SubmoduleScan<'_>,
    ) -> Result<(), VcsError> {
        if let Ok(real_dir) = dir.canonicalize()
            && !scan.visited_trees.insert(real_dir)
        {
            return Ok(());
        }
        // Said outright, as one whose directory was renamed names the old one. Read as
        // bytes: a folder whose name is no UTF-8 would not be found by what stands for it.
        let run = |args: &[&str]| {
            let in_it = ["--git-dir", ".git", "--work-tree", "."];
            match self.run_raw(&[&in_it[..], args].concat(), dir)? {
                (0, out, _) => Ok(out),
                (_, _, why) => Err(VcsError::new(format!(
                    "git {} failed: {}",
                    args[0],
                    crate::redact::without_secrets_in_output(why.trim())
                ))),
            }
        };
        let mut links = run(&["ls-files", "--stage", "-z"])?;
        // Before the first commit there is none.
        if run(&["rev-parse", "--quiet", "--verify", "HEAD"]).is_ok() {
            links.extend(run(&["ls-tree", "-r", "-z", "HEAD"])?);
        }
        // Key is path without trailing '/'; value is (is_tracked, is_ignored).
        let mut repos: BTreeMap<&[u8], (bool, bool)> = BTreeMap::new();
        let mut bare_candidates: BTreeSet<&[u8]> = BTreeSet::new();
        for entry in links.split(|&byte| byte == 0) {
            // `160000 <commit> <stage>` in the index, `160000 commit <commit>` in a tree.
            let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else { continue };
            let path = &entry[tab + 1..];
            if let Some(link) = entry[..tab].strip_prefix(b"160000 ") {
                if scan.check_commits {
                    let link =
                        String::from_utf8_lossy(link.strip_prefix(b"commit ").unwrap_or(link));
                    scan.found.recorded.extend(link.split(' ').next().map(str::to_owned));
                }
                repos.entry(path).or_default().0 = true;
            } else if scan.check_commits
                && (entry[..tab].starts_with(b"100") || entry[..tab].starts_with(b"120"))
                && let Some(bare) = path.strip_suffix(b"/HEAD").filter(|dir| !dir.is_empty())
            {
                // A bare repository whose `HEAD` file or symlink is tracked while
                // the rest of its folder is ignored will not appear in `ls-files --others`.
                bare_candidates.insert(bare);
            }
        }
        // Also of those deep in a folder that is ignored.
        let others = ["ls-files", "--others", "--exclude-standard", "-z"];
        let untracked = if scan.check_commits { run(&others)? } else { Vec::new() };
        let ignored = run(&[&others[..], &["--ignored"]].concat())?;
        if scan.check_commits {
            // Bare repositories (and separate git dirs) are listed file by file.
            bare_candidates
                .extend(bare_candidates_of(&untracked).chain(bare_candidates_of(&ignored)));
            for bare_rel in bare_candidates {
                let candidate = dir.join(rel_path_from_bytes(bare_rel));
                let head = candidate.join("HEAD");
                if (!head.is_file() && !head.is_symlink()) || !candidate.join("objects").is_dir() {
                    continue;
                }
                if !matches!(
                    self.run_raw(&["rev-parse", "--resolve-git-dir", "."], &candidate),
                    Ok((0, _, _))
                ) {
                    continue;
                }
                let Ok(git_dir) = candidate.canonicalize() else { continue };
                if !is_inside_any(&git_dir, scan.worktree_root, scan.own) {
                    continue;
                }
                scan.found.git_dirs.entry(git_dir.clone()).or_default().insert(around.to_owned());
                if git_dir.join("modules").is_dir() {
                    self.record_head_gitlinks(&git_dir, &mut scan.found.recorded)?;
                    self.collect_stored_submodules(&git_dir, scan)?;
                }
            }
        }
        for folder in folders_of(&untracked) {
            repos.entry(folder.strip_suffix(b"/").unwrap_or(folder)).or_default();
        }
        for folder in folders_of(&ignored) {
            repos.entry(folder.strip_suffix(b"/").unwrap_or(folder)).or_default().1 = true;
        }
        for (rel, (is_tracked, is_ignored)) in repos {
            let submodule = dir.join(rel_path_from_bytes(rel));
            let dot_git = submodule.join(".git");
            if !dot_git.exists() {
                continue;
            }
            if scan.check_uncommitted && !scan.found.uncommitted {
                let prefix = ["--git-dir", ".git", "--work-tree", "."];
                let dirty = if is_ignored {
                    has_uncommitted_changes_with(
                        &self.git,
                        &prefix,
                        &[
                            "status",
                            "--porcelain",
                            "--untracked-files=normal",
                            "--ignore-submodules=none",
                        ],
                        &submodule,
                    )?
                } else {
                    has_marked_uncommitted_changes(&self.git, &prefix, &submodule)?
                };
                if dirty {
                    scan.found.uncommitted = true;
                    if !scan.check_commits {
                        return Ok(());
                    }
                }
            }
            let git_dir = if dot_git.is_file() {
                let Some(target) = read_gitfile(&dot_git) else { continue };
                target
            } else if dot_git.is_dir() {
                dot_git
            } else {
                continue;
            };
            let Ok(git_dir) = git_dir.canonicalize() else { continue };
            // An untracked or ignored repository whose git directory is outside
            // this worktree (e.g., a linked worktree of another repository) stays
            // when this worktree is deleted. One whose git directory is inside
            // this worktree (e.g., `--separate-git-dir`) is deleted with it.
            let mut repo_git_dir = git_dir.clone();
            let is_elsewhere = if is_tracked {
                false
            } else if is_inside_any(&git_dir, scan.worktree_root, scan.own) {
                if git_dir.join("commondir").exists() {
                    match common_git_dir(&git_dir) {
                        Some(common) if is_inside_any(&common, scan.worktree_root, scan.own) => {
                            repo_git_dir = common;
                            false
                        }
                        Some(_) => true,
                        None => false,
                    }
                } else {
                    false
                }
            } else {
                true
            };
            if scan.check_commits && !is_elsewhere {
                scan.found
                    .git_dirs
                    .entry(repo_git_dir.clone())
                    .or_default()
                    .insert(around.to_owned());
                self.collect_stored_submodules(&repo_git_dir, scan)?;
            }
            self.checked_out_submodules(&submodule, &repo_git_dir, scan)?;
            if !scan.check_commits && scan.found.uncommitted {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Whether a submodule's repository has commits of its own ([`has_own_commits`]).
    fn has_commits_on_no_remote(
        &self,
        git_dir: &Path,
        around: &BTreeSet<PathBuf>,
        recorded: &BTreeSet<String>,
    ) -> Result<bool, VcsError> {
        // Its own work tree can be gone, which is an error. Any other will do.
        let in_it = ["--git-dir", path_str(git_dir), "--work-tree", path_str(&self.repo_path)];
        let run = |args: &[&str]| self.run(&[&in_it[..], args].concat(), &self.repo_path);
        // It can have worktrees of its own, which keep their commits in it. Not all
        // that git lists: one that is itself a worktree of another repository, which
        // stays, is only looked at for what it has.
        let mut dirs = vec![git_dir.to_owned()];
        if let Ok(worktrees) = std::fs::read_dir(git_dir.join("worktrees")) {
            // Not files, such as Finder's `.DS_Store`. A folder counts whatever is
            // missing in it: its log can be all that tells of a commit.
            dirs.extend(worktrees.flatten().map(|it| it.path()).filter(|it| it.is_dir()));
        }
        let heads = dirs.iter().map(|dir| self.head_of(dir)).collect::<Result<Vec<_>, _>>()?;
        let recorded_ever = || {
            let mut ever = BTreeSet::new();
            for git_dir in around {
                self.recorded_ever(git_dir, &mut ever)?;
            }
            Ok(ever)
        };
        has_own_commits(run, &heads, recorded, recorded_ever)
    }

    /// The commits of submodules that any commit of a repository points to.
    fn recorded_ever(&self, git_dir: &Path, ever: &mut BTreeSet<String>) -> Result<(), VcsError> {
        let in_it = ["--git-dir", path_str(git_dir), "--work-tree", path_str(&self.repo_path)];
        let mut git = self.git.command(&[&in_it[..], &GITLINK_HISTORY].concat())?;
        git.current_dir(&self.repo_path);
        git.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let failed = |why: String| {
            VcsError::new(format!("git log failed: {}", without_secrets_in_output(&why)))
        };
        let mut child = git.spawn().map_err(|error| failed(error.to_string()))?;
        // It tells of every file that was ever changed, which can be too much to keep.
        let lines =
            child.stdout.take().into_iter().flat_map(|out| BufReader::new(out).split(b'\n'));
        let mut read = Ok(());
        for line in lines {
            match line {
                Ok(line) => ever.extend(gitlink_of(&line)),
                Err(error) => {
                    read = Err(failed(error.to_string()));
                    break;
                }
            }
        }
        let status = child.wait().map_err(|error| failed(error.to_string()))?;
        read?;
        if status.success() { Ok(()) } else { Err(failed(status.to_string())) }
    }

    /// Where a repository or one of its worktrees is, by its own git folder.
    fn head_of(&self, git_dir: &Path) -> Result<Head, VcsError> {
        let git = |args: &[&str]| {
            let in_it = ["--git-dir", path_str(git_dir), "--work-tree", path_str(&self.repo_path)];
            self.run_raw(&[&in_it[..], args].concat(), &self.repo_path)
        };
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let (code, commit, _) = git(&["rev-parse", "--quiet", "--verify", "HEAD"])?;
        let on = (code == 0).then(|| text(&commit).trim().to_owned());
        // Before its first commit it is on a branch. Of one that is damaged git can
        // say no more than that there is no commit.
        let is_told = code == 0 || code == 1 && git(&["symbolic-ref", "--quiet", "HEAD"])?.0 == 0;
        let mut head = Head { on, is_damaged: !is_told, log: LogText::File(String::new()) };
        match std::fs::read(git_dir.join("logs/HEAD")) {
            Ok(log) => head.log = LogText::File(text(&log)),
            Err(error) if error.kind() != ErrorKind::NotFound => head.is_damaged = true,
            Err(_) if git_dir.join("reftable").is_dir() => {
                let show = ["reflog", "show", "--no-show-signature", "--date=unix"];
                let of_head = ["--format=%H%x09%gd%x09%gs", "HEAD", "--"];
                let (code, entries, _) = git(&[&show[..], &of_head].concat())?;
                // Git can print nothing of a damaged one and call it a success. One
                // that is there can be empty, and there is none before a commit.
                let is_told = code == 0 && !entries.is_empty()
                    || match git(&["reflog", "exists", "HEAD"])?.0 {
                        0 => code == 0,
                        1 => head.on.is_none(),
                        _ => false,
                    };
                head.is_damaged |= !is_told;
                head.log = LogText::Reflog(text(&entries));
            }
            Err(_) => {}
        }
        Ok(head)
    }
}

/// The folders in what `git ls-files --others -z` printed, byte for byte. Of folders,
/// git lists only repositories this way.
fn folders_of(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing.split(|&byte| byte == 0).filter(|path| path.ends_with(b"/"))
}

/// Candidate bare repositories (or separate git directories) in what
/// `git ls-files --others -z` printed, by their `HEAD` file.
fn bare_candidates_of(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing
        .split(|&byte| byte == 0)
        .filter_map(|path| path.strip_suffix(b"/HEAD").filter(|dir| !dir.is_empty()))
}

fn is_inside_any(path: &Path, worktree_root: &Path, own: &Path) -> bool {
    path.starts_with(worktree_root) || path.starts_with(own)
}

fn read_gitfile(dot_git: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(dot_git).ok()?;
    let mut rest = bytes.strip_prefix(b"gitdir:")?;
    while let Some(trimmed) = rest.strip_suffix(b"\n").or_else(|| rest.strip_suffix(b"\r")) {
        rest = trimmed;
    }
    let start = rest.iter().position(|&b| b != b' ' && b != b'\t')?;
    let target = &rest[start..];
    if target.is_empty() {
        return None;
    }
    Some(dot_git.parent()?.join(rel_path_from_bytes(target)))
}

fn common_git_dir(git_dir: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(git_dir.join("commondir")).ok()?;
    let mut rest = bytes.as_slice();
    while let Some(trimmed) = rest.strip_suffix(b"\n").or_else(|| rest.strip_suffix(b"\r")) {
        rest = trimmed;
    }
    if rest.is_empty() {
        return None;
    }
    git_dir.join(rel_path_from_bytes(rest)).canonicalize().ok()
}

/// The submodules found in a worktree.
#[derive(Default)]
struct Submodules {
    /// The git folder of each, with those of the repositories it is or was in.
    git_dirs: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// The commits of submodules that the repositories around them point to. Not
    /// whose each is: a path can have had another submodule before, or a worktree
    /// of one, and asking once too often loses nothing.
    recorded: BTreeSet<String>,
    /// Whether any submodule or other repository in the worktree has
    /// uncommitted changes not reported by the outer worktree's status.
    uncommitted: bool,
}

struct SubmoduleScan<'a> {
    worktree_root: &'a Path,
    own: &'a Path,
    check_uncommitted: bool,
    check_commits: bool,
    found: Submodules,
    scanned_modules: HashSet<PathBuf>,
    visited_trees: HashSet<PathBuf>,
}

/// Has git print what each commit on any branch, tag, stash or `HEAD` changed, a line
/// for each file. Of a merge it is what differs from all its parents: anything else
/// one of them has too. No setting may leave submodules or the first commit out.
pub(crate) const GITLINK_HISTORY: [&str; 13] = [
    "-c",
    "log.showRoot=true",
    "log",
    "--all",
    "--no-show-signature",
    "--no-color",
    "--format=",
    "--raw",
    "-c",
    "--no-abbrev",
    "--no-renames",
    "--ignore-submodules=none",
    "--",
];

/// The commit that a line of [`GITLINK_HISTORY`] says a submodule was put at:
/// `:<mode> 160000 <id> <commit> <status>`, with a colon, a mode and an ID more for
/// each further parent of a merge.
fn gitlink_of(line: &[u8]) -> Option<String> {
    let parents = line.iter().take_while(|&&byte| byte == b':').count();
    let mut fields = line.get(parents..)?.split(|&byte| byte == b' ');
    if parents == 0 || fields.nth(parents)? != b"160000" {
        return None;
    }
    String::from_utf8(fields.nth(parents)?.to_owned()).ok()
}

/// Where a repository or one of its worktrees is, and how it got there.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Head {
    /// The commit it is on. None before the first, or if git cannot tell. All zeros
    /// in a worktree that was not made to the end.
    pub(crate) on: Option<String>,
    /// Whether git cannot read what is there, or not all of it.
    pub(crate) is_damaged: bool,
    pub(crate) log: LogText,
}

/// A log of `HEAD`, empty where there is none.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LogText {
    /// What is in its file.
    File(String),
    /// What `git reflog show --date=unix --format=%H%x09%gd%x09%gs HEAD` printed.
    Reflog(String),
}

impl LogText {
    /// Whether lines of a file were cut off. One can lack its end, or have the next
    /// entry in the middle of it. Lines that are no entry at all are not looked for.
    /// `on` is the commit that the worktree is on.
    fn is_cut_off(&self, on: Option<&str>) -> bool {
        // What git prints comes from no lines, so a message there is only that.
        let LogText::File(log) = self else { return false };
        let entries: Vec<LogEntry> = LogEntry::all(log).flatten().collect();
        let next = entries.iter().skip(1).map(|it| Some(it.from)).chain([on]);
        let has_another = |(entry, next): (&LogEntry, Option<&str>)| {
            // What follows starts where the other one ended, and not where this one did.
            entry.has_another() || entry.can_have_another() && next != Some(entry.to)
        };
        !log.is_empty()
            && (!log.ends_with('\n')
                || log.contains('\0')
                || entries.iter().zip(next).any(has_another))
    }
}

/// A line of a log in a file:
/// `<from> <to> <name> <<email>> <time> <zone>`, and mostly a tab and a message.
struct LogEntry<'a> {
    from: &'a str,
    to: &'a str,
    name: &'a str,
    message: &'a str,
}

impl<'a> LogEntry<'a> {
    /// The entries of a log, with None for each line that is not as git writes it.
    fn all(log: &'a str) -> impl Iterator<Item = Option<Self>> {
        log.split_terminator('\n').map(Self::parse)
    }

    fn parse(line: &'a str) -> Option<Self> {
        // There can be a tab in the name, but neither `<` nor `>`.
        let (who, when) = line.split_once('>')?;
        let mut parts = who.splitn(3, ' ');
        let (from, to, name) = (parts.next()?, parts.next()?, parts.next()?);
        let are_ids = is_id(from) && is_id(to) && from.len() == to.len();
        // Another entry can go on in the name.
        let is_name = name.matches('<').count() == 1
            && (name.starts_with('<') || name.contains(" <"))
            && !name.split(' ').any(is_id);
        let message = Self::message(when)?;
        (are_ids && is_name).then_some(Self { from, to, name, message })
    }

    /// Whether another entry goes on in it. One with a message has a tab before that,
    /// and git writes none in a message. One without can only be told from the subject
    /// of a commit, `Parse Jo <j@e> 1 +0000`, and other messages have none. Of those it
    /// matters if the rest is lost: a checkout says what was left.
    fn has_another(&self) -> bool {
        let (before, last) = self.message.rsplit_once('\t').unwrap_or(("", self.message));
        let has_subject = self.message.split_once(": ").is_some_and(|(action, _)| {
            let command = action.split(' ').next();
            let with_subject = ["commit", "cherry-pick", "revert", "am", "rebase", "pull"];
            command.is_some_and(|it| with_subject.contains(&it))
        });
        before.split('\t').any(Self::is_end)
            || Self::is_end(last) && !has_subject
            || self.words_before_a_name().any(|it| it.ends_with(self.to))
    }

    /// Whether it looks as if another entry goes on in it, though it need not.
    fn can_have_another(&self) -> bool {
        let ends_in_id = |word: &str| {
            let at = word.len().checked_sub(self.to.len());
            at.and_then(|at| word.get(at..)).is_some_and(is_id)
        };
        Self::is_end(self.message) || self.words_before_a_name().any(ends_in_id)
    }

    /// The words of its name that have another after them. If an entry that lost its
    /// first commit goes on in the name, its second one is at the end of such a word.
    fn words_before_a_name(&self) -> impl Iterator<Item = &'a str> {
        let name = self.name.split('<').next().unwrap_or_default().trim_end();
        name.rsplit(' ').skip(1)
    }

    /// Whether it ends as an entry without a message does.
    fn is_end(text: &str) -> bool {
        text.rsplit_once('>').is_some_and(|(_, when)| Self::message(when).is_some())
    }

    /// What follows ` <time> <zone>`.
    fn message(when: &str) -> Option<&str> {
        let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        let (when, message) = when.split_once('\t').unwrap_or((when, ""));
        let (time, zone) = when.strip_prefix(' ')?.split_once(' ')?;
        let is_zone = zone.len() == 5 && zone.strip_prefix(['+', '-']).is_some_and(is_number);
        (is_number(time) && is_zone).then_some(message)
    }
}

/// Whether it is the full ID of a commit, as git writes it.
fn is_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_zero(id: &str) -> bool {
    id.bytes().all(|byte| byte == b'0')
}

/// Whether a repository has commits or a stash that, as far as it knows, are on
/// no branch of a remote. `run` is git in it, wherever it is, and `heads` are
/// where it and each of its worktrees are. `recorded` are the commits that
/// repositories around it point to, which can be those of other submodules.
/// `recorded_ever` reads those that any commit of theirs points to, which can take
/// long, so it is asked only if there may be one that is lost.
/// An error if none are found, but what is damaged could have told of some.
pub(crate) fn has_own_commits<E: From<String>>(
    run: impl Fn(&[&str]) -> Result<String, E>,
    heads: &[Head],
    recorded: &BTreeSet<String>,
    recorded_ever: impl FnOnce() -> Result<BTreeSet<String>, E>,
) -> Result<bool, E> {
    let trusted_since = match heads.iter().any(|head| matches!(head.log, LogText::Reflog(_))) {
        true => {
            // By git's clock, and the most careful of what is set, for any ref.
            // What git does unless told otherwise always counts.
            let default = "gc.tempest.reflogExpireUnreachable=30.days";
            let keys = r"^gc\.(.*\.)?reflogexpireunreachable$";
            // If it is set to what is no time, nothing is trusted. Git's error has it.
            let set = run(&["-c", default, "config", "--type=expiry-date", "--get-regexp", keys]);
            let set = set.unwrap_or_default();
            let times = set.lines().filter_map(|line| line.rsplit(' ').next()?.parse().ok());
            times.max().unwrap_or(u64::MAX)
        }
        false => 0,
    };
    let logs = heads.iter().enumerate().map(|(number, head)| {
        let log = match &head.log {
            LogText::File(log) => Cow::Borrowed(log.as_str()),
            LogText::Reflog(entries) => {
                Cow::Owned(log_of_reflog(entries, number > 0, trusted_since))
            }
        };
        (head.on.as_deref().filter(|on| !is_zero(on)), log)
    });
    let logs: Vec<(Option<&str>, Cow<str>)> = logs.collect();
    let on: Vec<&str> = logs.iter().filter_map(|(on, _)| *on).collect();
    let is_damaged =
        heads.iter().any(|head| head.is_damaged || head.log.is_cut_off(head.on.as_deref()))
            || logs.iter().any(|(_, log)| LogEntry::all(log).any(|it| it.is_none()));
    match finds_own_commits(run, HeadLog::parse(&logs), &on, recorded, recorded_ever)? {
        false if is_damaged => {
            Err("It could not be told what commits a damaged submodule has".to_owned().into())
        }
        found => Ok(found),
    }
}

/// [`has_own_commits`] by what `log` tells and `heads`, the commits the repository
/// and its worktrees are on.
fn finds_own_commits<E>(
    run: impl Fn(&[&str]) -> Result<String, E>,
    log: HeadLog,
    heads: &[&str],
    recorded: &BTreeSet<String>,
    recorded_ever: impl FnOnce() -> Result<BTreeSet<String>, E>,
) -> Result<bool, E> {
    // Its branches and its stash. Without a log from the start it cannot be
    // told where the commits it is on and the tagged ones came from, so
    // those count too.
    let mut kept = vec!["rev-list", "--max-count=1"];
    kept.extend(["--exclude=refs/tags/*", "--exclude=refs/remotes/*", "--glob=refs/*"]);
    if !log.is_whole {
        kept.push("--tags");
        kept.extend(heads);
    }
    kept.extend(["--not", "--remotes"]);
    if !run(&kept)?.trim().is_empty() {
        return Ok(true);
    }
    if log.is_whole && log.made_here.is_empty() {
        return Ok(false);
    }
    // What is on no branch: the commits it is on, those that were left
    // without one, which the repository around it can still point to, and
    // tagged ones. Most of these came from the remote, as with a submodule
    // that is kept at a tag or was fetched by commit. The log tells.
    let made_here = |found: String| found.lines().any(|it| log.made_here.contains(it));
    let mut loose = vec!["rev-list", "--tags"];
    loose.extend(heads);
    loose.extend(["--not", "--remotes"]);
    if made_here(run(&loose)?) {
        return Ok(true);
    }
    // One that was left with `git reset`, or whose branch was deleted, was
    // thrown away, unless the repository around it still points to it. Where a
    // log does not go back to the start, it cannot be told that it was fetched.
    let counts = |it: &&str| !log.is_whole || log.made_here.contains(it);
    let recorded: Vec<&str> = recorded.iter().map(String::as_str).filter(counts).collect();
    // Git may have deleted these by now. Anything else that is missing is
    // damage, and an error: what is left of it is not to be deleted.
    let on_no_remote = |ids: &[&str]| {
        let mut left = vec!["rev-list", "--ignore-missing"];
        left.extend(ids);
        left.extend(["--not", "--remotes"]);
        run(&left)
    };
    // A worktree that is damaged is on the last one in its log, which git does not say.
    let left = [&log.left_loose[..], &log.ends, &recorded].concat();
    if !left.is_empty()
        && on_no_remote(&left)?
            .lines()
            .any(|it| log.made_here.contains(it) || recorded.contains(&it))
    {
        return Ok(true);
    }
    // An earlier commit of the repository around it can point to one that was left
    // with `git reset`, and cannot be checked out in full without it. Few have any
    // that this could be, and only for those is the history read.
    let which_are_on_no_remote = |ids: Vec<&str>| {
        let mut found = HashSet::new();
        // A command for a host can only be so long.
        for ids in ids.chunks(500) {
            let left = on_no_remote(ids)?;
            found.extend(left.lines().filter(|it| ids.contains(it)).map(str::to_owned));
        }
        Ok(found)
    };
    if !log.is_whole {
        let ever = recorded_ever()?;
        return Ok(!which_are_on_no_remote(ever.iter().map(String::as_str).collect())?.is_empty());
    }
    let lost = which_are_on_no_remote(log.made_here.iter().copied().collect())?;
    Ok(!lost.is_empty() && recorded_ever()?.iter().any(|it| lost.contains(it)))
}

/// The entries of a [`LogText::Reflog`], written as they would be in a file.
///
/// Git does not print where `HEAD` was before an entry, so one that was dropped in
/// between seldom shows. A log with an entry from before `trusted_since`, which git
/// drops though newer and older ones stay, is written as one whose start is missing.
/// A line that is not as git prints it is written as one that is no entry either.
fn log_of_reflog(entries: &str, is_linked: bool, trusted_since: u64) -> String {
    let mut log = String::new();
    let mut before = None;
    // `HEAD@{1798500531}`. What they say need not be in order.
    let time = |at: &str| at.split(['{', '}']).nth(1)?.parse::<u64>().ok();
    let entries: Vec<[&str; 3]> = entries
        .lines()
        .rev() // The newest is first.
        .map(|line| {
            let mut parts = line.splitn(3, '\t');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(to), Some(at), Some(message)) if time(at).is_some() => [to, at, message],
                _ => [""; 3],
            }
        })
        .collect();
    let is_recent = entries.iter().all(|[_, at, _]| time(at).is_some_and(|at| at > trusted_since));
    for [to, _, message] in entries {
        // This one does say where it was before, if `HEAD` was on no branch.
        let left =
            message.strip_prefix("checkout: moving from ").and_then(|it| it.split(' ').next());
        let left = left.filter(|it| it.len() == to.len() && is_id(it));
        let (nothing, dropped) = ("0".repeat(to.len()), "f".repeat(to.len()));
        let from = match before.replace(to) {
            Some(before) => left.unwrap_or(before),
            None => {
                let is_first = message.starts_with("clone: ")
                    || message.starts_with("commit (initial)")
                    || (is_linked && message.is_empty());
                if is_first && is_recent { &nothing } else { &dropped }
            }
        };
        log.push_str(&format!("{from} {to} <> 0 +0000\t{message}\n"));
    }
    log
}

/// What the logs of a repository's `HEAD`, one for each of its worktrees, tell
/// of where commits came from.
struct HeadLog<'a> {
    /// The commits made in it, and not fetched into it.
    made_here: HashSet<&'a str>,
    /// Those it was on without a branch when it went to another.
    left_loose: Vec<&'a str>,
    /// The last commit in each.
    ends: Vec<&'a str>,
    /// Whether all go back to when the worktree was made, each entry starts where
    /// the one before it ended, and the last ends where the worktree is: git drops
    /// old entries, also from between and from the end.
    is_whole: bool,
}

impl<'a> HeadLog<'a> {
    /// Of each worktree the commit it is on, if git can tell, and its log.
    fn parse(logs: &'a [(Option<&str>, Cow<str>)]) -> Self {
        let end = |log: &'a str| {
            let last = LogEntry::all(log).last()??;
            (!is_zero(last.to)).then_some(last.to)
        };
        let is_whole = |(on, log): &'a (Option<&str>, Cow<str>)| {
            let mut before = None;
            let mut follows = |entry: Option<LogEntry<'a>>| {
                entry.is_some_and(|entry| match before.replace(entry.to) {
                    Some(before) => before == entry.from,
                    None => is_zero(entry.from),
                })
            };
            !log.is_empty()
                && LogEntry::all(log).all(&mut follows)
                && on.is_none_or(|on| end(log) == Some(on))
        };
        let mut found = HeadLog {
            made_here: HashSet::new(),
            left_loose: Vec::new(),
            ends: logs.iter().filter_map(|(_, log)| end(log)).collect(),
            is_whole: logs.iter().all(is_whole),
        };
        let entries = logs.iter().enumerate().flat_map(|(worktree, (_, log))| {
            LogEntry::all(log).enumerate().map(move |(number, entry)| (worktree, number, entry))
        });
        for (worktree, number, entry) in entries {
            let Some(LogEntry { from, to, message: entry, .. }) = entry else { continue };
            // As when a worktree is made. Of others it is not known what made them.
            // Where the start of a log is not trusted, it still most likely is that.
            let is_start = is_zero(from) || worktree > 0 && from.bytes().all(|byte| byte == b'f');
            if entry.is_empty() && number == 0 && is_start {
                continue;
            }
            // If this is no subject but another entry, that can have said that it was left.
            if LogEntry::is_end(entry) {
                found.left_loose.push(to);
            }
            // What follows can be the subject of a commit, which can say anything.
            let (action, message) = entry.split_once(": ").unwrap_or((entry, ""));
            let command = action.split(' ').next().unwrap_or_default();
            if command == "checkout"
                && let Some(moved) = message.strip_prefix("moving from ")
                && moved.split(' ').next() == Some(from)
                && !found.left_loose.contains(&from)
            {
                found.left_loose.push(from);
            }
            // Everything else makes one: `commit`, `cherry-pick`, `revert`, `am`,
            // a merge that is one, a step of a rebase.
            let only_moves = match command {
                "clone" | "checkout" | "reset" => true,
                "merge" | "pull" | "rebase" => {
                    action.ends_with(" (start)") || message.eq_ignore_ascii_case("fast-forward")
                }
                _ => false,
            };
            if !only_moves {
                found.made_here.insert(to);
            }
        }
        found
    }
}

/// The repositories of submodules below `dir`, a `modules` directory of git's.
/// A submodule's name can have slashes, and it can have submodules itself. `around`
/// is the git folder that `modules` is in.
fn submodule_git_dirs(dir: &Path, around: &Path, found: &mut BTreeMap<PathBuf, BTreeSet<PathBuf>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().filter(|it| it.file_type().is_ok_and(|kind| kind.is_dir())) {
        let path = entry.path();
        if path.join("HEAD").is_file() && path.join("objects").is_dir() {
            let git_dir = path.canonicalize().unwrap_or(path);
            submodule_git_dirs(&git_dir.join("modules"), &git_dir, found);
            found.entry(git_dir).or_default().insert(around.to_owned());
        } else {
            submodule_git_dirs(&path, around, found);
        }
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
        let toplevel = self.worktree_toplevel(worktree_path)?;
        self.diff_stats_against(&toplevel, base_commit, true)
    }

    fn changed_files_from(
        &self,
        worktree_path: &Path,
        base_commit: &str,
    ) -> Result<Vec<String>, VcsError> {
        if !is_commit_id(base_commit) {
            return Err(VcsError::new(format!("Invalid base commit: {base_commit}")));
        }
        let mut files = BTreeSet::new();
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
        has_git_uncommitted_changes(&self.git, worktree_path)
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
        let list = ["worktree", "list", "--porcelain", "-z"];
        let (mut asked, mut end) = (&list[..], b'\0');
        let (mut code, mut stdout, mut stderr) = self.run_raw(asked, &self.repo_path)?;
        // An option it does not know: a Git before 2.36 has no `-z`, and a
        // path with a line break in it is then not told from other lines.
        if code == 129 {
            (asked, end) = (&list[..3], b'\n');
            (code, stdout, stderr) = self.run_raw(asked, &self.repo_path)?;
        }
        if code != 0 {
            return Err(VcsError::new(format!(
                "git {} failed (exit {code}): {}",
                asked.join(" "),
                stderr.trim()
            )));
        }
        Ok(parse_worktree_list(&stdout, end))
    }

    fn is_worktree_at(&self, path: &Path) -> bool {
        let ask = |what: &str, cwd: &Path| {
            let said = self.run(&["rev-parse", "--path-format=absolute", what], cwd).ok()?;
            Path::new(said.trim_end_matches('\n')).canonicalize().ok()
        };
        let common = ask("--git-common-dir", path);
        common.is_some()
            && common == ask("--git-common-dir", &self.repo_path)
            && ask("--show-toplevel", path) == path.canonicalize().ok()
    }

    fn submodule_work(&self, worktree_path: &Path) -> Result<SubmoduleWork, VcsError> {
        self.submodule_work_for(worktree_path, true, true)
    }

    fn submodule_work_for(
        &self,
        worktree_path: &Path,
        check_uncommitted: bool,
        check_commits: bool,
    ) -> Result<SubmoduleWork, VcsError> {
        if !check_uncommitted && !check_commits {
            return Ok(SubmoduleWork::default());
        }
        let own = self.run(&["rev-parse", "--absolute-git-dir"], worktree_path)?;
        let own = PathBuf::from(strip_trailing_newline(&own));
        let own_real = own.canonicalize().unwrap_or(own);
        let worktree_root =
            worktree_path.canonicalize().unwrap_or_else(|_| worktree_path.to_owned());
        let mut scan = SubmoduleScan {
            worktree_root: &worktree_root,
            own: &own_real,
            check_uncommitted,
            check_commits,
            found: Submodules::default(),
            scanned_modules: HashSet::new(),
            visited_trees: HashSet::new(),
        };
        if check_commits {
            // Also those of submodules that are not checked out just now.
            self.collect_stored_submodules(&own_real, &mut scan)?;
        }
        self.checked_out_submodules(worktree_path, &own_real, &mut scan)?;
        let mut commits = false;
        if check_commits {
            for (git_dir, around) in &scan.found.git_dirs {
                if self.has_commits_on_no_remote(git_dir, around, &scan.found.recorded)? {
                    commits = true;
                    break;
                }
            }
        }
        Ok(SubmoduleWork { commits, uncommitted: scan.found.uncommitted })
    }

    fn archive_worktree(&self, _name: &str, path: &Path) -> Result<(), VcsError> {
        if path == self.repo_path {
            return Err(VcsError::new("Cannot archive main worktree"));
        }
        let repo = self.repo_path.to_string_lossy();
        let wt = path.to_string_lossy();
        self.run(&["worktree", "remove", "--force", path_str(path)], &self.repo_path)
            .map(drop)
            .map_err(|error| {
                VcsError::new(redact_host_paths_error(&[repo.as_ref(), wt.as_ref()], &error.0))
            })
    }

    fn archive_worktree_before(
        &self,
        name: &str,
        path: &Path,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        if path == self.repo_path {
            return Err(VcsError::new("Cannot archive main worktree"));
        }
        before_remove()?;
        self.archive_worktree(name, path)
    }

    fn archive_worktree_checked_before(
        &self,
        name: &str,
        path: &Path,
        allow_dirty: bool,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        if allow_dirty || path == self.repo_path {
            return self.archive_worktree_before(name, path, before_remove);
        }
        if let Err(error) = self.refuse_if_it_would_lose(path, false) {
            if matches!(error.0.as_str(), DIRTY_WORKTREE_ERROR | SUBMODULE_COMMITS_ERROR) {
                before_remove()?;
            }
            return Err(error);
        }
        before_remove()?;
        match self.remove_unforced(path) {
            Err(error) if error.0 == DIRTY_WORKTREE_ERROR => {
                before_remove()?;
                Err(error)
            }
            removed => removed,
        }
    }

    fn archive_clean_worktree_before(
        &self,
        name: &str,
        path: &Path,
        lose_commits: bool,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        if path == self.repo_path {
            return self.archive_worktree(name, path);
        }
        if let Err(error) = self.refuse_if_it_would_lose(path, lose_commits) {
            if matches!(error.0.as_str(), DIRTY_WORKTREE_ERROR | SUBMODULE_COMMITS_ERROR) {
                before_remove()?;
            }
            return Err(error);
        }
        before_remove()?;
        match self.remove_unforced(path) {
            // Git never removes a worktree with submodules in it unforced.
            // All that `--force` skips besides is the check just made again. It
            // says nothing of a stash or edit in an ignored repository made since
            // the first look. Looking for one takes a while, in which a file can
            // be saved, or another worktree made inside it.
            Err(_) if matches!(self.has_uncommitted_changes(path), Ok(false)) => {
                let work = self.submodule_work_for(path, true, !lose_commits)?;
                if work.uncommitted {
                    before_remove()?;
                    return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
                }
                if !lose_commits && work.commits {
                    before_remove()?;
                    return Err(VcsError::new(SUBMODULE_COMMITS_ERROR));
                }
                if self.has_uncommitted_changes(path)? {
                    before_remove()?;
                    return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
                }
                before_remove()?;
                self.archive_worktree(name, path)
            }
            Err(error) if error.0 == DIRTY_WORKTREE_ERROR => {
                before_remove()?;
                Err(error)
            }
            removed => removed,
        }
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

    fn branch_target(&self, branch: &str) -> Result<Option<String>, VcsError> {
        let reference = format!("refs/heads/{branch}");
        if !self.ref_exists(&reference)? {
            return Ok(None);
        }
        let commit = self.run(&["rev-parse", "--verify", &reference], &self.repo_path)?;
        Ok(Some(commit.trim().to_owned()))
    }

    fn delete_branch(&self, branch: &BranchAt) -> Result<(), VcsError> {
        let BranchAt { name, at } = branch;
        if self.is_protected_branch(name)? {
            return Err(VcsError::new(format!("Cannot delete protected branch '{name}'")));
        }
        // `git branch -D` cannot be told which commit is expected. What it does
        // besides is done here: it keeps a branch another worktree is on or
        // will go back to, and removes the branch's settings.
        let reference = format!("refs/heads/{name}");
        let used_at =
            self.run(&["for-each-ref", "--format=%(worktreepath)", &reference], &self.repo_path)?;
        if !used_at.trim().is_empty() {
            return Err(VcsError::new(format!(
                "it is checked out at {}",
                shown_host_path(used_at.trim())
            )));
        }
        if self.is_rebased_or_bisected(name)? {
            return Err(VcsError::new("a worktree is in the middle of a rebase or bisect of it"));
        }
        let args = ["update-ref", "--no-deref", "-d", &reference, at];
        if let Err(error) = self.run(&args, &self.repo_path) {
            let moved = self.branch_target(name)?.is_some_and(|now| now != *at);
            return Err(if moved { VcsError::new(BRANCH_MOVED_ERROR) } else { error });
        }
        // Fails when the branch had no settings.
        let section = format!("branch.{name}");
        let _ = self.run(&["config", "--local", "--remove-section", &section], &self.repo_path);
        Ok(())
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
        let (toplevel, head) = self.worktree_toplevel_and_head(worktree_path)?;
        let merge_base = self.trunk_merge_base(&toplevel, &head)?;
        self.diff_stats_against(&toplevel, &merge_base, false)
    }

    fn branch_health(&self, worktree_path: &Path) -> Option<BranchHealth> {
        let unmerged = self.run(&["ls-files", "--unmerged"], worktree_path).ok()?;
        if !unmerged.trim().is_empty() {
            return Some(BranchHealth::HasConflicts);
        }
        let (default, trunk_oids) = self.trunk_commits().ok()?;
        if trunk_oids.is_empty() {
            return None;
        }
        // A checkout of the trunk branch itself only pulls, never rebases onto itself.
        if self.exact_head_branch(worktree_path).ok().flatten().as_deref() == Some(default.as_str())
        {
            return Some(BranchHealth::Ok);
        }
        for trunk_oid in trunk_oids {
            if !self.is_ancestor(&trunk_oid, "HEAD", worktree_path) {
                return Some(BranchHealth::NeedsRebase);
            }
        }
        Some(BranchHealth::Ok)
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

    fn local_branches(&self) -> Result<Vec<String>, VcsError> {
        let refs =
            self.run(&["for-each-ref", "--format=%(refname)", "refs/heads/"], &self.repo_path)?;
        Ok(refs
            .lines()
            .filter_map(|reference| reference.strip_prefix("refs/heads/"))
            .map(str::to_owned)
            .collect())
    }

    fn is_branch_pushed(&self, branch: &str) -> bool {
        let reference = format!("refs/remotes/origin/{branch}");
        self.run(&["rev-parse", "--verify", &reference], &self.repo_path).is_ok()
    }
}

/// Whether a Git working tree has uncommitted changes, including edits to
/// tracked files marked `--assume-unchanged` or `--skip-worktree` that exist on
/// disk. Files omitted by a sparse checkout are also marked `S`, are not on
/// disk, and do not count.
pub(crate) fn has_git_uncommitted_changes(
    git: &Tool,
    worktree_path: &Path,
) -> Result<bool, VcsError> {
    has_uncommitted_changes_with(git, &[], &UNCOMMITTED_STATUS, worktree_path)
}

fn has_uncommitted_changes_with(
    git: &Tool,
    prefix: &[&str],
    status_args: &[&str],
    worktree_path: &Path,
) -> Result<bool, VcsError> {
    let mut args = Vec::with_capacity(2 + prefix.len() + status_args.len());
    args.extend_from_slice(&["-c", "color.ui=never"]);
    args.extend_from_slice(prefix);
    args.extend_from_slice(status_args);
    let (code, stdout, stderr) = git.output_raw(&args, worktree_path)?;
    if code != 0 {
        return Err(VcsError::new(format!(
            "git status failed: {}",
            without_secrets_in_output(stderr.trim())
        )));
    }
    if !stdout.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(true);
    }
    has_marked_uncommitted_changes(git, prefix, worktree_path)
}

/// Whether any tracked file marked `--assume-unchanged` or `--skip-worktree`
/// exists on disk in `worktree_path` and differs from the index.
fn has_marked_uncommitted_changes(
    git: &Tool,
    prefix: &[&str],
    worktree_path: &Path,
) -> Result<bool, VcsError> {
    let run_ls_files = |extra: &[&str]| {
        let mut args = Vec::with_capacity(2 + prefix.len() + 5 + extra.len());
        args.extend_from_slice(&["-c", "color.ui=never"]);
        args.extend_from_slice(prefix);
        args.extend_from_slice(&["ls-files", "-v", "-s", "--full-name"]);
        args.extend_from_slice(extra);
        args.push("-z");
        git.output_raw(&args, worktree_path)
    };
    let (mut code, mut stdout, mut stderr) = run_ls_files(&["--sparse"])?;
    // Git before 2.34 does not know `--sparse`.
    if code == 129 {
        (code, stdout, stderr) = run_ls_files(&[])?;
    }
    if code != 0 {
        return Err(VcsError::new(format!(
            "git ls-files failed: {}",
            without_secrets_in_output(stderr.trim())
        )));
    }
    if stdout.is_empty() {
        return Ok(false);
    }

    let mut missing_prefixes: HashSet<PathBuf> = HashSet::new();
    let mut index_info = Vec::new();
    for record in stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        if record.len() < 3 || record[1] != b' ' {
            return Err(VcsError::new("Unexpected output from git ls-files"));
        }
        let tag = record[0];
        if tag != b'S' && !tag.is_ascii_lowercase() {
            continue;
        }
        let body = &record[2..];
        let Some(tab) = body.iter().position(|&b| b == b'\t') else {
            return Err(VcsError::new("Unexpected output from git ls-files"));
        };
        let meta = &body[..tab];
        let path_bytes = &body[tab + 1..];
        if path_bytes.is_empty() {
            return Err(VcsError::new("Unexpected output from git ls-files"));
        }
        let mut fields = meta.split(|&b| b == b' ');
        let (Some(mode), Some(_oid), Some(stage), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(VcsError::new("Unexpected output from git ls-files"));
        };
        // Sparse directory entries (`S 040000 <tree> 0\tdir/`) are omitted from
        // disk; Git's own `status` expands the index if any file is placed in one.
        if mode == b"040000" {
            continue;
        }
        // An unmerged stage entry is always uncommitted work.
        if stage != b"0" {
            return Ok(true);
        }
        let rel = strict_rel_path_from_bytes(path_bytes)?;
        if path_exists_in_worktree(worktree_path, &rel, &mut missing_prefixes)? {
            index_info.extend_from_slice(body);
            index_info.push(0);
        }
    }
    if index_info.is_empty() {
        return Ok(false);
    }

    let temp_dir = tempfile::tempdir().map_err(|error| {
        VcsError::new(format!(
            "Could not create temporary git index directory: {}",
            without_secrets_in_output(&error.to_string())
        ))
    })?;
    let temp_index = temp_dir.path().join("index");
    let index_env = [("GIT_INDEX_FILE", temp_index.as_os_str())];

    let mut update_args = Vec::with_capacity(2 + prefix.len() + 3);
    update_args.extend_from_slice(&["-c", "color.ui=never"]);
    update_args.extend_from_slice(prefix);
    update_args.extend_from_slice(&["update-index", "-z", "--index-info"]);
    let (code, _, stderr) = git.output_raw_with_os_env_and_stdin(
        &update_args,
        worktree_path,
        &index_env,
        Some(&index_info),
    )?;
    if code != 0 {
        return Err(VcsError::new(format!(
            "git update-index failed: {}",
            without_secrets_in_output(stderr.trim())
        )));
    }

    let mut diff_args = Vec::with_capacity(4 + prefix.len() + 5);
    diff_args.extend_from_slice(&["-c", "color.ui=never", "-c", "core.fsmonitor=false"]);
    diff_args.extend_from_slice(prefix);
    diff_args.extend_from_slice(&[
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        "--quiet",
    ]);
    let (code, _, stderr) =
        git.output_raw_with_os_env_and_stdin(&diff_args, worktree_path, &index_env, None)?;
    match code {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(VcsError::new(format!(
            "git diff failed: {}",
            without_secrets_in_output(stderr.trim())
        ))),
    }
}

fn strict_rel_path_from_bytes(bytes: &[u8]) -> Result<PathBuf, VcsError> {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Ok(Path::new(OsStr::from_bytes(bytes)).to_path_buf())
    }
    #[cfg(not(unix))]
    {
        let text =
            std::str::from_utf8(bytes).map_err(|_| VcsError::new("Non-UTF-8 path in git index"))?;
        Ok(PathBuf::from(text))
    }
}

fn path_exists_in_worktree(
    root: &Path,
    rel: &Path,
    missing_prefixes: &mut HashSet<PathBuf>,
) -> Result<bool, VcsError> {
    use std::path::Component;

    let mut prefix = PathBuf::new();
    let mut current = root.to_path_buf();
    let mut components = rel.components().peekable();
    if components.peek().is_none() {
        return Err(VcsError::new("Unexpected empty path in git index"));
    }
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            return Err(VcsError::new(format!(
                "Unexpected path in git index: {}",
                without_secrets_in_output(&without_secrets_in_path(&rel.to_string_lossy()))
            )));
        };
        prefix.push(part);
        if missing_prefixes.contains(&prefix) {
            return Ok(false);
        }
        current.push(part);
        let is_parent = components.peek().is_some();
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                if is_parent {
                    missing_prefixes.insert(prefix);
                }
                return Ok(false);
            }
            Err(error) => {
                return Err(VcsError::new(format!(
                    "Could not inspect {}: {}",
                    without_secrets_in_output(&without_secrets_in_path(&current.to_string_lossy())),
                    without_secrets_in_output(&error.to_string())
                )));
            }
        };
        if is_parent && !meta.file_type().is_dir() {
            // Do not traverse through a symlink or file where the index expects a directory.
            missing_prefixes.insert(prefix);
            return Ok(false);
        }
    }
    Ok(true)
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

/// Parse `git worktree list --porcelain`, whose lines end in `end`. The first
/// block is the main worktree, named "default". The rest are named after their
/// directory, so worktree names do not depend on branch names.
fn parse_worktree_list(output: &[u8], end: u8) -> Vec<WorktreeEntry> {
    let lines: Vec<&[u8]> = output.split(|&byte| byte == end).collect();
    lines
        .split(|line| line.is_empty())
        .filter(|block| !block.is_empty())
        .enumerate()
        .filter_map(|(index, block)| {
            let path = block.iter().find_map(|line| line.strip_prefix(b"worktree "));
            let path = path.unwrap_or_default();
            let name = if index == 0 {
                "default".to_owned()
            } else if path.is_empty() {
                return None;
            } else {
                let folder = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
                String::from_utf8_lossy(folder).into_owned()
            };
            Some(WorktreeEntry { name, path: rel_path_from_bytes(path) })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn a_line_of_a_log_counts_only_as_git_writes_it() {
        let (a, b) = ("a1".repeat(20), "b2".repeat(20));
        // `on` is where what follows starts.
        let ends = |line: &str, on: &str| {
            let is_cut_off = LogText::File(format!("{line}\n")).is_cut_off(Some(on));
            let entry = LogEntry::parse(line).filter(|_| !is_cut_off);
            entry.map(|entry| entry.message.to_owned())
        };
        for (line, message) in [
            (format!("{a} {b} Jo <j@e> 1798500531 -0500\tcommit: own"), "commit: own"),
            (format!("{a} {b} J\to K <j@e> 1 +0000\tcommit: x > 1\ty"), "commit: x > 1\ty"),
            // Subjects that look like a part of an entry.
            (
                format!("{a} {b} Jo <j@e> 1 +0000\tcommit: K <k@e> 2 +0000"),
                "commit: K <k@e> 2 +0000",
            ),
            (
                format!("{a} {b} Jo <j@e> 1 +0000\tcommit: {b} {a} K <k@e> 2 +0000"),
                &format!("commit: {b} {a} K <k@e> 2 +0000"),
            ),
            (format!("{a} {b} é-{a} <j@{a}> 1 +0000\tx"), "x"),
            (format!("{a} {b} <> 0 +0000\t"), ""),
            (format!("{a} {b} Jo <j@e> 1 +0000"), ""),
            (
                format!(
                    "{} {} Jo <j@e> 1 +0000\tx",
                    a.repeat(2)[..64].to_owned(),
                    &b.repeat(2)[..64]
                ),
                "x",
            ),
        ] {
            let to = line.split(' ').nth(1).unwrap();
            assert_eq!(ends(&line, to).as_deref(), Some(message), "{line}");
        }
        let next = format!("{b} {a} Jo <j@e> 1 +0000");
        for line in [
            // Cut off, and gone on with the next entry.
            format!("{a} {next}\tcommit: own"),
            format!("{a} {b} {next}\tcommit: own"),
            format!("{a} {b} J{next}\tcommit: own"),
            format!("{a} {b} Jo <j@{next}\tcommit: own"),
            format!("{a} {b} Jo <j@e> 1{next}\tcommit: own"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckout: mov{next}\tcommit: own"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckout: mov{next}"),
            format!("{a} {b} Jo <j@e> 1 +0000\t{next}"),
            // Not all of its commits are there, or its message is not.
            format!("{a} {b} Jo <j@e> 1 +0000\tcommit: é{b} K <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckout: mov K <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheck K <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckK: L <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\trebase (start): check K <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcommit: ow K <k@e> 2 +0000"),
            format!("{a} {b} Jo {a} K <k@e> 2 +0000\tcommit: own"),
            format!("{a} {b} Jo{a} K <k@e> 2 +0000\tcommit: own"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckout: mov{a} Jo <j@e> 2 +0000\tcommit: own"),
            // Its name is like a commit.
            format!("{a} {b} Jo <j@e> 1 +0000\tx{b} {a} {a} <j@e> 2 +0000\tcommit: own"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcommit: é{a} {b} J{next}\tcommit: own"),
            // Otherwise not as it was.
            format!("{} {b} Jo <j@e> 1 +0000", a.to_uppercase()),
            format!("{a} {b} Jo<j@e> 1 +0000"),
            format!("{a}00 {b} Jo <j@e> 1 +0000"),
            format!("{a} {b} Jo <j@e> 1"),
            a.clone(),
            String::new(),
        ] {
            assert_eq!(ends(&line, &a), None, "{line}");
        }
        // What follows can start there too, if the second entry did not move.
        for line in [
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckout: mov K <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcheckK: L <k@e> 2 +0000"),
            format!("{a} {b} Jo <j@e> 1 +0000\tcommit: ow K <k@e> 2 +0000\tcommit: a > b"),
            format!("{a} {b} Jo {a} K <k@e> 2 +0000\tcommit: own"),
            format!("{a} {b} Jo{b} K <k@e> 2 +0000\tcommit: own"),
        ] {
            assert_eq!(ends(&line, &b), None, "{line}");
        }
        // Git may have dropped what comes next. A name says nothing then.
        let line = format!("{a} {b} Jo-{a} <j@{a}> 1 +0000\tcommit: own");
        assert_eq!(ends(&line, &a).as_deref(), Some("commit: own"));
    }

    #[test]
    fn a_commit_counts_if_what_said_that_it_was_left_can_be_lost() {
        let (a, b) = ("a1".repeat(20), "b2".repeat(20));
        let made = format!("{} {a} Jo <j@e> 1 +0000\tclone: from x\n", "0".repeat(40));
        let back = format!("{b} {a} Jo <j@e> 1 +0000\tcheckout: moving from br to v1\n");
        let own = format!("{a} {b} Jo <j@e> 1 +0000\tcommit: ow");
        let found = |lines: &str, is_pushed: bool| {
            let log = LogText::File(format!("{made}{lines}{back}"));
            let head = Head { on: Some(a.clone()), is_damaged: false, log };
            // It is on no branch and has no tag.
            let run = |args: &[&str]| {
                let is_asked = args.contains(&"--ignore-missing") && args.contains(&b.as_str());
                Ok::<_, VcsError>(if is_asked && !is_pushed { b.clone() } else { String::new() })
            };
            has_own_commits(run, &[head], &BTreeSet::new(), || Ok(BTreeSet::new()))
        };
        let left = format!("{b} {b} Jo <j@e> 2 +0000\tcheckout: moving from {b} to br\n");
        assert_eq!(found(&format!("{own}n\n{left}"), false), Ok(true));
        // It was thrown away.
        assert_eq!(found(&format!("{own}n\n"), false), Ok(false));
        for joined in [
            format!("{own} K <k@e> 2 +0000\n"),
            format!("{own}{b} {b} K <k@e> 2 +0000\n"),
            format!("{own}n\n{b} {b} Jo <j@e> 1 +0000\trebase (start): che K <k@e> 2 +0000\n"),
        ] {
            assert_eq!(found(&joined, false), Ok(true), "{joined}");
            assert_eq!(found(&joined, true), Ok(false), "{joined}");
        }
    }

    #[test]
    fn what_git_prints_of_a_log_and_cannot_be_read_is_not_taken_for_nothing() {
        let a = "a1".repeat(20);
        let found = |entries: String| {
            let head =
                Head { on: Some(a.clone()), is_damaged: false, log: LogText::Reflog(entries) };
            let run = |_: &[&str]| Ok::<_, VcsError>(String::new());
            has_own_commits(run, &[head], &BTreeSet::new(), || Ok(BTreeSet::new()))
        };
        let clone = format!("{a}\tHEAD@{{1}}\tclone: from x\n");
        assert_eq!(found(clone.clone()), Ok(false));
        assert!(found(format!("what is this\n{clone}")).is_err());
        assert!(found(format!("{a}\n{clone}")).is_err());
        assert!(found(format!("{a}\tHEAD\tclone: from x\n")).is_err());
        assert!(found(format!("{a}\tHEAD@{{2}}\n{clone}")).is_err());
        // What was left is a branch, though it is called what a commit could be.
        let branch = "AB".repeat(20);
        let back = format!("{a}\tHEAD@{{2}}\tcheckout: moving from {branch} to main\n");
        assert_eq!(found(format!("{back}{clone}")), Ok(false));
    }

    #[test]
    fn parses_the_worktree_list() {
        let output = "worktree /code/app\nHEAD abc\nbranch refs/heads/main\n\nworktree /ws/code-app/feature-x\nHEAD def\nbranch refs/heads/some/other-branch\n\nworktree /ws/code-app/detached\nHEAD 123\ndetached\n\n";
        for end in *b"\n\0" {
            let output = output.replace('\n', &char::from(end).to_string());
            let entries = parse_worktree_list(output.as_bytes(), end);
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
            assert!(parse_worktree_list(b"", end).is_empty());
        }
    }

    #[test]
    fn a_worktrees_path_is_kept_byte_for_byte() {
        for end in *b"\n\0" {
            let mut output =
                b"worktree /app\n\nworktree /w/wt-\xff\n\nworktree /w/wt-\xef\xbf\xbd\n\n".to_vec();
            output.iter_mut().filter(|byte| **byte == b'\n').for_each(|byte| *byte = end);
            let entries = parse_worktree_list(&output, end);
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[1].path, rel_path_from_bytes(b"/w/wt-\xff"));
            assert_eq!(entries[2].path, Path::new("/w/wt-\u{fffd}"));
        }
    }

    #[test]
    fn a_repository_among_ignored_files_is_kept_byte_for_byte() {
        let listing = b"notes.txt\0vendor/lib\xff/\0vendor/lib\xef\xbf\xbd/\0a/b\nc/\0";
        let folders: Vec<_> = folders_of(listing).map(rel_path_from_bytes).collect();
        let as_they_are = [&b"vendor/lib\xff/"[..], b"vendor/lib\xef\xbf\xbd/", b"a/b\nc/"];
        assert_eq!(folders, as_they_are.map(rel_path_from_bytes));
        assert_eq!(folders_of(b"").count(), 0);
    }

    #[test]
    fn gitfile_and_commondir_preserve_embedded_newlines_and_trim_trailing_line_endings() {
        let (_guard, root) = scratch();
        let checkout = root.join("checkout");
        let meta = root.join("meta\nstore");
        let common = root.join("common");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::create_dir_all(&common).unwrap();

        let dot_git = checkout.join(".git");
        std::fs::write(&dot_git, format!("gitdir: {}\n\n", meta.display())).unwrap();
        assert_eq!(read_gitfile(&dot_git), Some(meta.clone()));

        std::fs::write(&dot_git, "gitdir: ../.meta\r\n\r\n").unwrap();
        assert_eq!(read_gitfile(&dot_git), Some(checkout.join("../.meta")));

        std::fs::write(meta.join("commondir"), format!("{}\n\n", common.display())).unwrap();
        assert_eq!(common_git_dir(&meta), Some(common.canonicalize().unwrap()));
    }

    #[test]
    fn nested_git_status_errors_redact_credentials() {
        let (_guard, root) = scratch();
        let library = git_repo(&root, "library");
        let repo = git_repo(&root, "app");
        let path = root.join("wt");
        let git = GitProvider::new(&repo, tool("git"));
        git.create_worktree("wt", &path, Some("wt"), false).unwrap();
        let setup = format!(
            "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
             && git clone -q '{}' vendor/lib \
             && echo '*.txt filter=fail' > vendor/lib/.gitattributes \
             && git -C vendor/lib config filter.fail.required true \
             && git -C vendor/lib config filter.fail.clean 'echo cannot reach https://alice:example-token-12345@git.example/repo >&2; exit 1' \
             && echo two > vendor/lib/file.txt",
            library.display()
        );
        sh(&path, &setup);

        let err = git.submodule_work(&path).unwrap_err();
        assert!(!err.0.contains("example-token-12345"), "secret leaked: {}", err.0);
        assert!(!err.0.contains("alice:"), "username leaked: {}", err.0);
    }

    #[test]
    fn checked_out_submodules_errors_redact_credentials() {
        let (_guard, root) = scratch();
        let library = git_repo(&root, "library");
        let repo = git_repo(&root, "app");
        let path = root.join("wt");
        let git = GitProvider::new(&repo, tool("git"));
        git.create_worktree("wt", &path, Some("wt"), false).unwrap();

        let broken_dir = root.join("https:").join("alice:example-ls-files-secret@forge.test");
        std::fs::create_dir_all(&broken_dir).unwrap();
        let broken_cfg = broken_dir.join("config");
        std::fs::write(&broken_cfg, "[broken\nnot valid\n").unwrap();

        let setup = format!(
            "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
             && git clone -q '{}' vendor/lib",
            library.display()
        );
        sh(&path, &setup);

        let sub_cfg = path.join("vendor/lib/.git/config");
        let existing = std::fs::read_to_string(&sub_cfg).unwrap();
        std::fs::write(
            &sub_cfg,
            format!("{existing}\n[include]\n\tpath = {}\n", broken_cfg.display()),
        )
        .unwrap();

        for err in [
            git.has_commits_only_in_submodules(&path).unwrap_err(),
            git.submodule_work(&path).unwrap_err(),
        ] {
            assert!(!err.0.contains("example-ls-files-secret"), "secret leaked: {}", err.0);
            assert!(!err.0.contains("alice:"), "username leaked: {}", err.0);
            assert!(err.0.contains("…@forge.test/config"), "unexpected error: {}", err.0);
        }
    }

    #[test]
    fn what_is_made_while_git_refuses_to_remove_a_worktree_is_not_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let (_guard, root) = scratch();
        git_repo(&root, "library");
        let repo = git_repo(&root, "app");
        let path = root.join("wt");
        let git = GitProvider::new(&repo, tool("git"));
        git.create_worktree("wt", &path, Some("wt"), false).unwrap();
        let add = "git clone -q ../library lib && git add lib 2> /dev/null && git commit -q -m lib";
        sh(&path, add);

        // A Git that somebody else is quicker than, once it is asked. Before the
        // command it gets `-c color.ui=never`, and after it the worktree.
        let slow = root.join("slow-git");
        let stash = "cd lib && echo late > file.txt \
                     && git -c user.name=T -c user.email=t@e.test stash -q";
        let late = "echo late > late.txt";
        // While it is looked for a stash again, in what that asks first.
        let while_looking = format!(
            ": > \"$0.asked\")\n[ ! -e \"$0.asked\" ] || [ \"$7 $8\" != 'ls-files --stage' ] \
             || (rm \"$0.asked\" && {late}"
        );
        for (made, lose_commits, why) in [
            (stash, false, SUBMODULE_COMMITS_ERROR),
            (late, true, DIRTY_WORKTREE_ERROR),
            (&while_looking, false, DIRTY_WORKTREE_ERROR),
        ] {
            let script = format!(
                "#!/bin/sh\n[ \"$3 $4 $5\" != 'worktree remove --' ] || (cd \"$6\" && {made})\n\
                 exec git \"$@\"\n"
            );
            std::fs::write(&slow, script).unwrap();
            std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
            let slow = Tool::new("git", Some(slow.display().to_string()), resolver());
            let kept =
                GitProvider::new(&repo, slow).archive_clean_worktree("wt", &path, lose_commits);
            assert_eq!(kept, Err(VcsError::new(why)));
            assert!(path.join("lib/.git").exists());
            sh(&path, "rm -f late.txt && git -C lib stash clear");
        }

        // `before_remove` is called both before unforced removal and again
        // right before forced removal after the submodule fallback.
        let mut checks = 0usize;
        let stopped = git.archive_clean_worktree_before("wt", &path, true, &mut || {
            checks += 1;
            if checks == 2 {
                return Err(VcsError::new("nested-before-force"));
            }
            Ok(())
        });
        assert_eq!(stopped, Err(VcsError::new("nested-before-force")));
        assert_eq!(checks, 2);
        assert!(path.join("lib/.git").exists());

        git.archive_clean_worktree("wt", &path, true).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn worktrees_are_listed_whatever_their_folders_are_called() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app\nold");
        let mut made = vec![("default".to_owned(), repo.clone())];
        for (index, name) in ["wt\nbare", "wt\n\nworktree ", "wt\r", "plain"].iter().enumerate() {
            let path = root.join(name);
            let git = GitProvider::new(&repo, tool("git"));
            git.create_worktree(name, &path, Some(&format!("b{index}")), false).unwrap();
            made.push(((*name).to_owned(), path));
        }
        let listed = |git: Tool| {
            let listed = GitProvider::new(&repo, git).list_worktrees(&root).unwrap();
            let mut listed: Vec<_> = listed.into_iter().map(|e| (e.name, e.path)).collect();
            listed[1..].sort();
            listed
        };
        made[1..].sort();
        assert_eq!(listed(tool("git")), made);

        // A Git before 2.36 has no `-z`, and is asked without it.
        use std::os::unix::fs::PermissionsExt;
        let old = root.join("old-git");
        let script =
            "#!/bin/sh\nfor arg; do [ \"$arg\" != -z ] || exit 129; done\nexec git \"$@\"\n";
        std::fs::write(&old, script).unwrap();
        std::fs::set_permissions(&old, PermissionsExt::from_mode(0o755)).unwrap();
        let old = Tool::new("git", Some(old.to_string_lossy().into_owned()), resolver());
        assert!(listed(old).contains(&("plain".to_owned(), root.join("plain"))));

        let nowhere = GitProvider::new(&root, tool("git")).list_worktrees(&root).unwrap_err();
        assert!(nowhere.0.contains("not a git repository"), "{nowhere}");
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
    fn local_branches_include_the_ones_checked_out_in_worktrees() {
        let (_guard, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        sh(&upstream, "git branch remote-only");
        sh(&root, "git clone -q upstream clone");
        let clone = root.join("clone");
        sh(&clone, "git branch topic/one && git worktree add -q -b me ../me");
        let git = GitProvider::new(&clone, tool("git"));
        // The worktree's folder is named like its branch, so it is not offered
        // to start from.
        assert_eq!(git.list_branches().unwrap(), ["main", "remote-only", "topic/one"]);
        assert_eq!(git.local_branches().unwrap(), ["main", "me", "topic/one"]);

        // Git takes a no-break space at the end of a name, which makes it another name.
        sh(&clone, "git branch 'zed\u{a0}'");
        assert_eq!(git.local_branches().unwrap(), ["main", "me", "topic/one", "zed\u{a0}"]);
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
        delete(&git, "feature").unwrap();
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
        assert!(delete(&git, "develop").is_err());

        // A branch checked out in the main checkout is also protected.
        let same_as_main = worktrees.join("same-as-main");
        sh(
            &repo,
            &format!("git worktree add -q --force {} main-checkout-branch", same_as_main.display()),
        );
        assert_eq!(git.deletable_branch(&same_as_main), None);
        assert!(delete(&git, "main-checkout-branch").is_err());

        // A branch sharing a name with a tag is resolved cleanly (not `heads/dup`).
        let dup = worktrees.join("dup");
        git.create_worktree("dup", &dup, None, false).unwrap();
        sh(&repo, "git tag dup");
        assert_eq!(git.deletable_branch(&dup).as_deref(), Some("dup"));
        git.archive_worktree("dup", &dup).unwrap();
        delete(&git, "dup").unwrap();

        // Trailing Unicode whitespace (U+00A0) is preserved so it never conflates
        // with a separate plain `topic` branch.
        sh(&repo, "git branch topic");
        let nbsp_branch = "topic\u{00A0}";
        let nbsp_ws = worktrees.join("nbsp");
        git.create_worktree("nbsp", &nbsp_ws, Some(nbsp_branch), false).unwrap();
        assert_eq!(git.deletable_branch(&nbsp_ws).as_deref(), Some(nbsp_branch));
        git.archive_worktree("nbsp", &nbsp_ws).unwrap();
        delete(&git, nbsp_branch).unwrap();
        assert!(git.ref_exists("refs/heads/topic").unwrap(), "plain `topic` stayed untouched");
        assert!(!git.ref_exists(&format!("refs/heads/{nbsp_branch}")).unwrap());
    }

    /// Delete a branch where it is now.
    fn delete(git: &GitProvider, name: &str) -> Result<(), VcsError> {
        let at = git.branch_target(name)?.expect("the branch exists");
        git.delete_branch(&BranchAt { name: name.to_owned(), at })
    }

    #[test]
    fn a_branch_is_deleted_only_where_it_was_seen() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "repo");
        let git = GitProvider::new(&repo, tool("git"));
        sh(&repo, "git branch topic && git tag topic && git config branch.topic.remote origin");
        let seen =
            BranchAt { name: "topic".into(), at: git.branch_target("topic").unwrap().unwrap() };

        let token = "ghp_0123456789abcdef0123456789abcdef0123";
        let elsewhere = root.join(token);
        git.create_worktree(token, &elsewhere, Some("topic"), true).unwrap();
        let error = git.delete_branch(&seen).unwrap_err();
        assert!(error.0.contains("checked out at"), "{error}");
        assert!(!error.0.contains(token), "standalone token leaked: {error}");
        assert!(error.0.contains("…"), "expected redaction ellipsis: {error}");

        // Scheme-less sign-in in a local checkout path is also hidden in both
        // 'checked out at' and locked-worktree removal errors.
        let signed_parent = root.join("alice:violet7391@forge.test");
        std::fs::create_dir_all(&signed_parent).unwrap();
        let signed_wt = signed_parent.join("wt");
        git.create_worktree("wt", &signed_wt, Some("signed-topic"), false).unwrap();
        let signed_seen = BranchAt {
            name: "signed-topic".into(),
            at: git.branch_target("signed-topic").unwrap().unwrap(),
        };
        let signed_err = git.delete_branch(&signed_seen).unwrap_err();
        assert!(signed_err.0.contains("checked out at"), "{signed_err}");
        assert!(
            !signed_err.0.contains("alice") && !signed_err.0.contains("violet7391"),
            "scheme-less sign-in leaked in checked-out error: {signed_err}"
        );
        sh(&repo, &format!("git worktree lock '{}'", signed_wt.display()));
        let locked_err = git.archive_worktree("wt", &signed_wt).unwrap_err();
        assert!(
            !locked_err.0.contains("alice") && !locked_err.0.contains("violet7391"),
            "scheme-less sign-in leaked in removal error: {locked_err}"
        );
        sh(&repo, &format!("git worktree unlock '{}'", signed_wt.display()));
        git.archive_worktree("wt", &signed_wt).unwrap();
        delete(&git, "signed-topic").unwrap();

        // In the middle of either, no worktree has it checked out.
        for (start, stop) in [
            ("git bisect start -q && git checkout -q --detach", "git bisect reset 2>&1"),
            ("! git rebase -q --force-rebase --exec false HEAD~1 2>&1", "git rebase --abort"),
        ] {
            sh(&elsewhere, "git commit -q --allow-empty -m more");
            let at = git.branch_target("topic").unwrap().unwrap();
            sh(&elsewhere, start);
            let error = git.delete_branch(&BranchAt { name: "topic".into(), at }).unwrap_err();
            assert!(error.0.contains("rebase or bisect"), "{error}");
            sh(&elsewhere, stop);
        }

        sh(&elsewhere, "git commit -q --allow-empty -m late");
        let late = git.branch_target("topic").unwrap();
        git.archive_worktree(token, &elsewhere).unwrap();
        assert_eq!(git.delete_branch(&seen), Err(VcsError::new(BRANCH_MOVED_ERROR)));
        assert_eq!(git.branch_target("topic").unwrap(), late);
        sh(&repo, "git config branch.topic.remote");

        delete(&git, "topic").unwrap();
        assert_eq!(git.branch_target("topic").unwrap(), None);
        sh(&repo, "! git config branch.topic.remote && git rev-parse -q --verify refs/tags/topic");
        // Gone already: git says so.
        assert_ne!(git.delete_branch(&seen).unwrap_err().0, BRANCH_MOVED_ERROR);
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
        assert!(delete(&git, "master").is_err());

        // A dangling `refs/remotes/origin/HEAD` pointing at a missing ref is ignored.
        sh(&repo, "git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/gone");
        assert_eq!(git.deletable_branch(&on_master), None);
        assert!(delete(&git, "master").is_err());
    }

    #[test]
    fn diff_stats_uses_closest_trunk_merge_base_when_local_main_is_stale_and_origin_advances() {
        let (_guard, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        sh(&upstream, "git branch -m main develop");
        sh(&root, "git clone -q upstream clone");
        let repo = root.join("clone");
        let git = GitProvider::new(&repo, tool("git"));
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();

        // Simulate 500 lines landing on upstream `develop` while local `develop` stays stale!
        let big_trunk: String = (0..500).map(|i| format!("trunk line {i}\n")).collect();
        std::fs::write(upstream.join("trunk_growth.txt"), &big_trunk).unwrap();
        sh(&upstream, "git add . && git commit -q -m 'trunk moved far ahead'");
        sh(&repo, "git fetch -q origin");

        // Create a worktree from `origin/develop` (like a checked-out PR or new worktree).
        let pr_wt = worktrees.join("pr-1");
        sh(&repo, &format!("git worktree add -q -b pr-1 {} origin/develop", pr_wt.display()));
        std::fs::write(pr_wt.join("feature.rs"), "pub fn run() {}\npub fn stop() {}\n").unwrap();
        sh(&pr_wt, "git add feature.rs && git commit -q -m 'add feature'");

        // Advance `origin/develop` AGAIN by another 400 lines after `pr-1` branched!
        let later_trunk: String = (0..400).map(|i| format!("later trunk {i}\n")).collect();
        std::fs::write(upstream.join("later_trunk.txt"), &later_trunk).unwrap();
        sh(&upstream, "git add . && git commit -q -m 'more commits on trunk'");
        sh(&repo, "git fetch -q origin");

        // Neither the 500 lines since stale local `develop` nor the 400 lines
        // merged to `origin/develop` after `pr-1` forked may be counted!
        assert_eq!(
            git.diff_stats(&pr_wt).unwrap(),
            DiffStats { additions: 2, deletions: 0, files_changed: 1 }
        );
        // `pr-1` is behind `origin/develop` even though stale local `develop` is an ancestor,
        // while the `develop` checkout itself reports `Ok`.
        assert_eq!(git.branch_health(&pr_wt), Some(BranchHealth::NeedsRebase));
        assert_eq!(git.branch_health(&repo), Some(BranchHealth::Ok));
        // Meanwhile, the clean stale local `develop` checkout itself shows 0 changes.
        assert_eq!(git.diff_stats(&repo).unwrap(), DiffStats::default());

        // An orphan worktree (e.g. `gh-pages`) sharing no history with trunk
        // must not diff the two unrelated root trees against each other.
        let orphan = worktrees.join("gh-pages");
        sh(&repo, &format!("git worktree add -q --detach {}", orphan.display()));
        sh(
            &orphan,
            "git checkout -q --orphan gh-pages && git rm -rfq . && echo site > index.html && git add index.html && git commit -q -m pages",
        );
        assert_eq!(git.diff_stats(&orphan).unwrap(), DiffStats::default());
        std::fs::write(orphan.join("index.html"), "site\nupdated\n").unwrap();
        assert_eq!(
            git.diff_stats(&orphan).unwrap(),
            DiffStats { additions: 1, deletions: 0, files_changed: 1 }
        );
    }

    #[test]
    fn diff_stats_and_diff_stats_from_exclude_packages_build_outputs_lockfiles_and_linguist_generated()
     {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();

        std::fs::write(
            repo.join(".gitattributes"),
            "src/api/schema.ts linguist-generated=true\nthird_party/** linguist-vendored\nstatic/manual.min.js -linguist-generated\n",
        )
        .unwrap();
        sh(&repo, "git add .gitattributes && git commit -q -m 'add gitattributes'");
        let base = git.resolve_base(&BaseSpec::Trunk, None).unwrap();

        let wt = worktrees.join("feat");
        git.create_worktree_at("feat", &wt, "feat", &base.commit).unwrap();

        // Real hand-written changes (+4 lines across 3 files: src/lib.rs, build.rs, static/manual.min.js)
        std::fs::create_dir_all(wt.join("src/api")).unwrap();
        std::fs::write(wt.join("src/lib.rs"), "pub fn a() {}\npub fn b() {}\n").unwrap();
        std::fs::write(wt.join("build.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir_all(wt.join("static")).unwrap();
        std::fs::write(wt.join("static/manual.min.js"), "const ok = 1;\n").unwrap();

        // Noise that used to inflate diff counts by tens of thousands of lines:
        let huge = "x\n".repeat(5_000);
        std::fs::create_dir_all(wt.join("node_modules/pkg")).unwrap();
        std::fs::write(wt.join("node_modules/pkg/index.js"), &huge).unwrap();
        std::fs::create_dir_all(wt.join("dist")).unwrap();
        std::fs::write(wt.join("dist/app.js"), &huge).unwrap();
        std::fs::create_dir_all(wt.join("target/debug")).unwrap();
        std::fs::write(wt.join("target/debug/out.rs"), &huge).unwrap();
        std::fs::create_dir_all(wt.join("build")).unwrap();
        std::fs::write(wt.join("build/bundle.js"), &huge).unwrap();
        std::fs::write(wt.join("package-lock.json"), &huge).unwrap();
        std::fs::write(wt.join("Cargo.lock"), &huge).unwrap();
        std::fs::write(wt.join("static/app.min.js"), &huge).unwrap();
        std::fs::write(wt.join("static/app.js.map"), &huge).unwrap();
        std::fs::write(wt.join("src/api/schema.ts"), &huge).unwrap();
        std::fs::create_dir_all(wt.join("third_party/c")).unwrap();
        std::fs::write(wt.join("third_party/c/lib.c"), &huge).unwrap();

        // Before staging: `diff_stats_from` counts untracked non-excluded files only,
        // while `changed_files_from` still exposes all changed files for inspection.
        assert_eq!(
            git.diff_stats_from(&wt, &base.commit).unwrap(),
            DiffStats { additions: 4, deletions: 0, files_changed: 3 }
        );
        assert!(git.changed_files_from(&wt, &base.commit).unwrap().contains(&"Cargo.lock".into()));

        // Even if everything is staged and committed, `diff_stats` and `diff_stats_from`
        // count only the 3 real files (+4 -0), ignoring all 50,000+ lines of noise.
        sh(&wt, "git add -f . && git commit -q -m 'commit everything'");
        assert_eq!(
            git.diff_stats(&wt).unwrap(),
            DiffStats { additions: 4, deletions: 0, files_changed: 3 }
        );
        assert_eq!(
            git.diff_stats_from(&wt, &base.commit).unwrap(),
            DiffStats { additions: 4, deletions: 0, files_changed: 3 }
        );

        // Moving an unchanged tracked file into `dist/` (or back into `src/`)
        // pairs as a pure rename rather than inflating additions or deletions.
        let move_wt = worktrees.join("pure-move");
        std::fs::write(repo.join("movable.rs"), "fn line() {}\n".repeat(500)).unwrap();
        sh(&repo, "git add movable.rs && git commit -q -m 'add movable'");
        let move_base = git.resolve_base(&BaseSpec::Trunk, None).unwrap();
        git.create_worktree_at("pure-move", &move_wt, "pure-move", &move_base.commit).unwrap();
        std::fs::create_dir_all(move_wt.join("dist")).unwrap();
        sh(&move_wt, "git mv movable.rs dist/movable.rs");
        assert_eq!(git.diff_stats(&move_wt).unwrap(), DiffStats::default());
        assert_eq!(git.diff_stats_from(&move_wt, &move_base.commit).unwrap(), DiffStats::default());
    }

    #[test]
    fn diff_stats_handles_retired_gitattributes_staged_deletion_replacements_and_non_utf8_paths() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        let worktrees = root.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();

        std::fs::write(repo.join(".gitattributes"), "legacy_gen.ts linguist-generated\n").unwrap();
        std::fs::write(repo.join("legacy_gen.ts"), "x\n".repeat(2_000)).unwrap();
        std::fs::write(repo.join("replaced.txt"), "old1\nold2\n").unwrap();
        sh(&repo, "git add . && git commit -q -m 'seed generated and replaced'");
        let base = git.resolve_base(&BaseSpec::Trunk, None).unwrap();

        // 1. Retiring a generated file AND removing its `.gitattributes` rule in the same
        // branch must still exclude the deleted generated file by the rule at the base,
        // also with a git that has no `check-attr --source`.
        let retire_wt = worktrees.join("retire");
        git.create_worktree_at("retire", &retire_wt, "retire", &base.commit).unwrap();
        sh(&retire_wt, "git rm -q legacy_gen.ts .gitattributes && git commit -q -m 'retire'");
        let old_git = Tool::new("git", None, old_git_resolver(&root));
        for git in [&git, &GitProvider::new(&repo, old_git)] {
            assert_eq!(
                git.diff_stats(&retire_wt).unwrap(),
                DiffStats { additions: 0, deletions: 1, files_changed: 1 }
            );
            assert_eq!(
                git.diff_stats_from(&retire_wt, &base.commit).unwrap(),
                DiffStats { additions: 0, deletions: 1, files_changed: 1 }
            );
        }

        // 2. Staged deletion (`git rm replaced.txt`) plus a brand-new untracked file at
        // the exact same path must count both the old deletions and the new untracked
        // lines while deduplicating `files_changed` to 1.
        let replace_wt = worktrees.join("replace");
        git.create_worktree_at("replace", &replace_wt, "replace", &base.commit).unwrap();
        sh(&replace_wt, "git rm -q replaced.txt");
        std::fs::write(replace_wt.join("replaced.txt"), "new1\nnew2\nnew3\n").unwrap();
        assert_eq!(
            git.diff_stats_from(&replace_wt, &base.commit).unwrap(),
            DiffStats { additions: 3, deletions: 2, files_changed: 1 }
        );

        // 3. Non-UTF-8 tracked paths in Git trees (built via `mktree -z` so APFS on
        // macOS never rejects invalid UTF-8 on disk) both honor `.gitattributes` via
        // raw-byte `check-attr` and count normally when not excluded.
        let raw_repo = git_repo(&root, "raw-repo");
        let raw_git = GitProvider::new(&raw_repo, tool("git"));
        std::fs::write(raw_repo.join(".gitattributes"), "*.gen.ts linguist-generated\n").unwrap();
        sh(&raw_repo, "git add .gitattributes && git commit -q -m 'attrs'");
        let g_tool = tool("git");
        let gen_blob = String::from_utf8(
            g_tool
                .output_raw_with_stdin(
                    &["hash-object", "-w", "--stdin"],
                    &raw_repo,
                    "g\n".repeat(1_000).as_bytes(),
                )
                .unwrap()
                .1,
        )
        .unwrap();
        let gen_blob = gen_blob.trim();
        let src_blob = String::from_utf8(
            g_tool
                .output_raw_with_stdin(
                    &["hash-object", "-w", "--stdin"],
                    &raw_repo,
                    b"int main(void) { return 0; }\n",
                )
                .unwrap()
                .1,
        )
        .unwrap();
        let src_blob = src_blob.trim();
        let mut tree_input = raw_git.run_raw(&["ls-tree", "-z", "HEAD"], &raw_repo).unwrap().1;
        tree_input.extend_from_slice(format!("100644 blob {gen_blob}\t").as_bytes());
        tree_input.extend_from_slice(b"schema_\xff.gen.ts\0");
        tree_input.extend_from_slice(format!("100644 blob {src_blob}\t").as_bytes());
        tree_input.extend_from_slice(b"hand_\xff.c\0");
        let tree_oid = String::from_utf8(
            g_tool.output_raw_with_stdin(&["mktree", "-z"], &raw_repo, &tree_input).unwrap().1,
        )
        .unwrap();
        let non_utf8_base = g_tool
            .run(&["commit-tree", tree_oid.trim(), "-p", "HEAD", "-m", "non-utf8"], &raw_repo)
            .unwrap();
        // Diffing from `non_utf8_base` sees both non-UTF-8 files deleted:
        // `schema_\xff.gen.ts` (-1,000 lines) is excluded by `.gitattributes`, while
        // `hand_\xff.c` (-1 line) is counted.
        assert_eq!(
            raw_git.diff_stats_from(&raw_repo, non_utf8_base.trim()).unwrap(),
            DiffStats { additions: 0, deletions: 1, files_changed: 1 }
        );
    }

    #[test]
    fn git_errors_hide_sign_ins_from_config_paths_and_values() {
        let (_guard, root) = scratch();

        // 1. Broken included config file at a path naming an address with a sign-in
        //    (the exact TEM-151 scenario).
        let repo = git_repo(&root, "app-include");
        let broken_dir = root.join("https:").join("build:s3cret@forge.test");
        std::fs::create_dir_all(&broken_dir).unwrap();
        let broken_cfg = broken_dir.join("config");
        std::fs::write(&broken_cfg, "[broken\nnot valid\n").unwrap();
        let config_path = repo.join(".git/config");
        let existing = std::fs::read_to_string(&config_path).unwrap();
        std::fs::write(
            &config_path,
            format!("{existing}\n[include]\n\tpath = {}\n", broken_cfg.display()),
        )
        .unwrap();

        let git = GitProvider::new(&repo, tool("git"));
        let list_err = git.list_worktrees(&root).unwrap_err();
        assert!(!list_err.0.contains("s3cret"), "list_worktrees leaked: {}", list_err.0);
        assert!(list_err.0.contains("…@forge.test"), "{}", list_err.0);

        let status_err = git.has_uncommitted_changes(&repo).unwrap_err();
        assert!(!status_err.0.contains("s3cret"), "status leaked: {}", status_err.0);

        // 2. Broken boolean config value holding an address with a sign-in
        //    (e.g. `core.bare` set by a script before `git status` or `git worktree add`).
        let repo2 = git_repo(&root, "app-bare");
        let base_commit = tool("git").run(&["rev-parse", "HEAD"], &repo2).unwrap();
        let base_commit = base_commit.trim();
        sh(&repo2, "git config core.bare 'https://build:s3cret@forge.test/repo'");
        let git2 = GitProvider::new(&repo2, tool("git"));

        let add_err =
            git2.create_worktree_at("wt", &root.join("wt"), "wt-branch", base_commit).unwrap_err();
        assert!(!add_err.0.contains("s3cret"), "create_worktree_at leaked: {}", add_err.0);
        assert!(add_err.0.contains("https://…@forge.test/repo"), "{}", add_err.0);

        let list_err2 = git2.list_worktrees(&root).unwrap_err();
        assert!(!list_err2.0.contains("s3cret"), "list_worktrees leaked: {}", list_err2.0);
        assert!(list_err2.0.contains("https://…@forge.test/repo"), "{}", list_err2.0);
    }

    #[test]
    fn has_uncommitted_changes_detects_edits_in_assume_unchanged_and_skip_worktree_files() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        sh(
            &repo,
            "printf 'orig\\n' > settings.ini \
             && printf 'crlf\\n' > crlf.txt \
             && printf 'crlf.txt text eol=crlf\\n' > .gitattributes \
             && printf 'a\\n' > 'has space \"quote\".txt' \
             && printf 'b\\n' > --dash.txt \
             && git add . && git commit -q -m files",
        );

        let wt = root.join("wt");
        let git = GitProvider::new(&repo, tool("git"));
        git.create_worktree("feat", &wt, None, false).unwrap();
        // Force a checkout of crlf.txt so disk has CRLF while the index holds LF.
        sh(
            &wt,
            "rm crlf.txt && git checkout -q -- crlf.txt && git config diff.external /bin/false",
        );
        assert!(!git.has_uncommitted_changes(&wt).unwrap());

        // Marking files without editing them must not count as uncommitted changes,
        // even with CRLF conversion and `diff.external` set.
        sh(
            &wt,
            "git update-index --assume-unchanged -- settings.ini crlf.txt 'has space \"quote\".txt' --dash.txt",
        );
        assert!(!git.has_uncommitted_changes(&wt).unwrap());

        // Editing an `--assume-unchanged` file must be detected and block checked removal.
        std::fs::write(wt.join("settings.ini"), "edited\n").unwrap();
        assert!(git.has_uncommitted_changes(&wt).unwrap());
        let err = git.archive_worktree_checked("feat", &wt, false).unwrap_err();
        assert_eq!(err.0, DIRTY_WORKTREE_ERROR);
        assert!(wt.join("settings.ini").exists());
        let err = git.archive_clean_worktree("feat", &wt, false).unwrap_err();
        assert_eq!(err.0, DIRTY_WORKTREE_ERROR);
        assert!(wt.join("settings.ini").exists());

        // Restoring the file makes the worktree clean again.
        std::fs::write(wt.join("settings.ini"), "orig\n").unwrap();
        assert!(!git.has_uncommitted_changes(&wt).unwrap());

        // Editing a CRLF-converted marked file must be detected.
        std::fs::write(wt.join("crlf.txt"), "crlf edited\r\n").unwrap();
        assert!(git.has_uncommitted_changes(&wt).unwrap());
        std::fs::write(wt.join("crlf.txt"), "crlf\r\n").unwrap();
        assert!(!git.has_uncommitted_changes(&wt).unwrap());

        // Editing a marked file with spaces/quotes or leading dashes must be detected.
        std::fs::write(wt.join("has space \"quote\".txt"), "changed\n").unwrap();
        assert!(git.has_uncommitted_changes(&wt).unwrap());
        std::fs::write(wt.join("has space \"quote\".txt"), "a\n").unwrap();
        assert!(!git.has_uncommitted_changes(&wt).unwrap());

        // `--skip-worktree` behaves the same when on disk.
        sh(
            &wt,
            "git update-index --no-assume-unchanged settings.ini && git update-index --skip-worktree settings.ini",
        );
        assert!(!git.has_uncommitted_changes(&wt).unwrap());
        std::fs::write(wt.join("settings.ini"), "local skip edit\n").unwrap();
        assert!(git.has_uncommitted_changes(&wt).unwrap());
        let err = git.archive_worktree_checked("feat", &wt, false).unwrap_err();
        assert_eq!(err.0, DIRTY_WORKTREE_ERROR);

        // Both flags set together are also detected.
        sh(&wt, "git update-index --assume-unchanged settings.ini");
        assert!(git.has_uncommitted_changes(&wt).unwrap());

        // Replacing a marked file with a broken symlink counts as a change.
        #[cfg(unix)]
        {
            std::fs::remove_file(wt.join("settings.ini")).unwrap();
            assert!(!git.has_uncommitted_changes(&wt).unwrap());
            std::os::unix::fs::symlink("/nonexistent/target", wt.join("settings.ini")).unwrap();
            assert!(git.has_uncommitted_changes(&wt).unwrap());
        }

        // Forced removal (`allow_dirty: true`) still succeeds.
        git.archive_worktree_checked("feat", &wt, true).unwrap();
        assert!(!wt.exists());
    }

    #[test]
    fn sparse_checkout_omitted_files_do_not_count_as_uncommitted() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "sparse-app");
        sh(
            &repo,
            "mkdir -p keep drop/nested \
             && printf 'keep\\n' > keep/k.txt \
             && printf 'drop\\n' > drop/d.txt \
             && printf 'nested\\n' > drop/nested/n.txt \
             && git add . && git commit -q -m tree",
        );

        let git = GitProvider::new(&repo, tool("git"));
        for (name, extra) in [("sparse-std", ""), ("sparse-idx", "--sparse-index")] {
            let wt = root.join(name);
            git.create_worktree(name, &wt, None, false).unwrap();
            sh(
                &wt,
                &format!("git sparse-checkout init --cone {extra} && git sparse-checkout set keep"),
            );
            assert!(!wt.join("drop/d.txt").exists());
            assert!(
                !git.has_uncommitted_changes(&wt).unwrap(),
                "{name}: sparse-omitted S entries must not count as uncommitted"
            );

            // A marked file that IS checked out and edited must still count.
            sh(&wt, "git update-index --skip-worktree keep/k.txt");
            assert!(!git.has_uncommitted_changes(&wt).unwrap());
            std::fs::write(wt.join("keep/k.txt"), "edited\n").unwrap();
            assert!(git.has_uncommitted_changes(&wt).unwrap());
            assert_eq!(
                git.archive_worktree_checked(name, &wt, false).unwrap_err().0,
                DIRTY_WORKTREE_ERROR
            );
            std::fs::write(wt.join("keep/k.txt"), "keep\n").unwrap();
            assert!(!git.has_uncommitted_changes(&wt).unwrap());

            // Clean sparse checkout archives without `--force`.
            git.archive_worktree_checked(name, &wt, false).unwrap();
            assert!(!wt.exists());
        }
    }

    #[test]
    fn submodule_marked_file_edits_count_as_uncommitted() {
        let (_guard, root) = scratch();
        let sub = git_repo(&root, "sub");
        sh(&sub, "printf 'orig\\n' > settings.ini && git add settings.ini && git commit -q -m s");

        let repo = git_repo(&root, "outer");
        sh(
            &repo,
            &format!(
                "git -c protocol.file.allow=always submodule -q add {} lib \
                 && echo ignored/ > .gitignore \
                 && git add . && git commit -q -m sub",
                sub.display()
            ),
        );

        let wt = root.join("wt");
        let git = GitProvider::new(&repo, tool("git"));
        git.create_worktree("feat", &wt, None, false).unwrap();
        sh(&wt, "git -c protocol.file.allow=always submodule -q update --init");
        assert_eq!(git.submodule_work(&wt).unwrap(), SubmoduleWork::default());

        // Tracked submodule with an `--assume-unchanged` edit inside it.
        let lib = wt.join("lib");
        sh(&lib, "git update-index --assume-unchanged settings.ini");
        assert_eq!(git.submodule_work(&wt).unwrap(), SubmoduleWork::default());
        std::fs::write(lib.join("settings.ini"), "edited\n").unwrap();
        assert!(git.submodule_work(&wt).unwrap().uncommitted);
        assert_eq!(
            git.archive_clean_worktree("feat", &wt, false).unwrap_err().0,
            DIRTY_WORKTREE_ERROR
        );
        std::fs::write(lib.join("settings.ini"), "orig\n").unwrap();
        assert!(!git.submodule_work(&wt).unwrap().uncommitted);

        // Ignored nested repository with a `--skip-worktree` edit inside it.
        sh(
            &wt,
            &format!(
                "git clone -q {} ignored/own \
                 && git -C ignored/own update-index --skip-worktree settings.ini",
                sub.display()
            ),
        );
        assert!(!git.submodule_work(&wt).unwrap().uncommitted);
        std::fs::write(wt.join("ignored/own/settings.ini"), "edited\n").unwrap();
        assert!(git.submodule_work(&wt).unwrap().uncommitted);
        assert_eq!(
            git.archive_clean_worktree("feat", &wt, true).unwrap_err().0,
            DIRTY_WORKTREE_ERROR
        );
        assert!(wt.join("ignored/own/settings.ini").exists());
    }

    #[cfg(unix)]
    #[test]
    fn marked_path_inspection_error_redacts_embedded_credentials() {
        use std::os::unix::fs::PermissionsExt;

        let (_guard, root) = scratch();
        let repo = git_repo(&root, "secret-path");
        let secret_key = "AKIA0123456789ABCDEF";
        sh(
            &repo,
            &format!(
                "mkdir -p private && printf 'x\\n' > private/{secret_key} \
                 && git add . && git commit -q -m secret \
                 && git update-index --assume-unchanged private/{secret_key}"
            ),
        );
        let private_dir = repo.join("private");
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

        let git = GitProvider::new(&repo, tool("git"));
        let result = git.has_uncommitted_changes(&repo);
        // Restore permissions before asserting so tempfile cleanup always succeeds.
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.unwrap_err();
        assert!(
            !err.0.contains(secret_key),
            "inspection error leaked credential in filename: {}",
            err.0
        );

        // Also redact multiline URL sign-ins and queries inside path components.
        let repo2 = git_repo(&root, "secret-url-path");
        let multiline_dir =
            repo2.join("https:").join("example.test").join("search?q=case\nPatient-Jane-Doe");
        std::fs::create_dir_all(&multiline_dir).unwrap();
        std::fs::write(multiline_dir.join("settings.ini"), "x\n").unwrap();
        sh(
            &repo2,
            "git add . && git commit -q -m url && git update-index --assume-unchanged 'https:/example.test/search?q=case\nPatient-Jane-Doe/settings.ini'",
        );
        std::fs::set_permissions(&multiline_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let git2 = GitProvider::new(&repo2, tool("git"));
        let result2 = git2.has_uncommitted_changes(&repo2);
        std::fs::set_permissions(&multiline_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err2 = result2.unwrap_err();
        assert!(
            !err2.0.contains("Patient-Jane-Doe"),
            "inspection error leaked multiline URL query: {}",
            err2.0
        );
    }
}
