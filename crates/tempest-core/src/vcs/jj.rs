//! Jujutsu: workspaces are jj workspaces.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::diff_filter::{
    LinguistAttrOverride, encode_nul_paths, linguist_attrs_at, parse_linguist_check_attr_z,
    should_include_in_diff_stats,
};
use super::{
    BRANCH_MOVED_ERROR, BaseSpec, BranchAt, BranchHealth, BranchOption, DiffStats, ResolvedBase,
    Tool, VcsError, VcsProvider, WorktreeEntry, is_commit_id, max_timestamp,
    parse_diff_stat_summary, path_modified_ms, redacted_command,
};
use crate::redact::{without_secrets_in_output, without_secrets_in_path};
use crate::types::VcsType;

const WORKSPACE_NAME_TEMPLATE: &str = r#"name ++ "\n""#;
/// Where each workspace was made. Unknown to Jujutsu before 0.40.
const WORKSPACE_ROOT_TEMPLATE: &str = r#"root ++ "\0""#;

fn is_direct_child_name(name: &str) -> bool {
    if name.contains('\\') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!((components.next(), components.next()), (Some(std::path::Component::Normal(_)), None))
}

pub struct JjProvider {
    repo_path: PathBuf,
    jj: Tool,
}

impl JjProvider {
    pub fn new(repo_path: &Path, jj: Tool) -> Self {
        Self { repo_path: repo_path.to_owned(), jj }
    }
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap_or_default()
}

fn io_error(action: &str, path: &Path, error: std::io::Error) -> VcsError {
    VcsError::new(format!(
        "Failed to {action} {}: {}",
        without_secrets_in_path(&path.display().to_string()),
        without_secrets_in_output(&error.to_string())
    ))
}

impl JjProvider {
    fn linguist_overrides(
        &self,
        workspace_path: &Path,
        from_commit: &str,
        paths: &[&str],
    ) -> Option<HashMap<String, LinguistAttrOverride>> {
        if paths.is_empty() {
            return None;
        }
        let ws_git = workspace_path.join(".git");
        let repo_git = self.repo_path.join(".git");
        let store_git = self.repo_path.join(".jj").join("repo").join("store").join("git");
        let external_git_dir = if ws_git.exists() {
            None
        } else if repo_git.exists() {
            Some(repo_git)
        } else if store_git.exists() {
            Some(store_git)
        } else {
            return None;
        };
        let git = Tool::new("git", None, self.jj.resolver.clone());
        let options = match &external_git_dir {
            None => Vec::new(),
            Some(git_dir) => {
                vec!["--git-dir", git_dir.to_str()?, "--work-tree", workspace_path.to_str()?]
            }
        };

        let stdin = encode_nul_paths(paths.iter().copied());
        let ask = ["check-attr", "--stdin", "-z", "linguist-generated", "linguist-vendored"];
        let args = [&options[..], &ask].concat();
        let (code, stdout, _) = git.output_raw_with_stdin(&args, workspace_path, &stdin).ok()?;
        if code != 0 {
            return None;
        }
        let mut map = parse_linguist_check_attr_z(&stdout);

        let missing_unspecified: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|p| {
                matches!(map.get(*p), None | Some(LinguistAttrOverride::Unspecified))
                    && std::fs::symlink_metadata(workspace_path.join(p)).is_err()
            })
            .collect();
        if !missing_unspecified.is_empty() {
            let base_stdin = encode_nul_paths(missing_unspecified);
            if let Some(base_out) =
                linguist_attrs_at(&git, &options, workspace_path, from_commit, &base_stdin)
            {
                for (path, val) in parse_linguist_check_attr_z(&base_out) {
                    map.entry(path).or_insert(val);
                }
            }
        }
        Some(map)
    }

    fn changed_paths_between(
        &self,
        workspace_path: &Path,
        from_rev: &str,
        to_rev: &str,
        ignore_working_copy: bool,
    ) -> Result<Vec<String>, VcsError> {
        let mut args = Vec::with_capacity(9);
        args.push("diff");
        if ignore_working_copy {
            args.push("--ignore-working-copy");
        }
        args.extend_from_slice(&[
            "--color=never",
            "--from",
            from_rev,
            "--to",
            to_rev,
            "-T",
            super::jj_changes::CHANGED_FILES_TEMPLATE,
        ]);
        let out = self.jj.run(&args, workspace_path)?;
        let mut files = BTreeSet::new();
        for changed in super::jj_changes::parse_changed_files_template(&out) {
            if !changed.path.is_empty() {
                files.insert(changed.path);
            }
        }
        Ok(files.into_iter().collect())
    }

    /// Snapshot the working copy once and pin both `from_rev` and `@` to exact
    /// immutable commit IDs so path enumeration and `--stat` always inspect the
    /// identical trees even if another `jj` process runs concurrently.
    fn resolve_diff_endpoints(
        &self,
        workspace_path: &Path,
        from_rev: &str,
    ) -> Result<(String, String), VcsError> {
        let revset = format!("@ | ({from_rev})");
        let out = self.jj.run(
            &[
                "log",
                "--no-graph",
                "-r",
                &revset,
                "-T",
                r#"if(self.current_working_copy(), "@:", "from:") ++ commit_id ++ "\n""#,
            ],
            workspace_path,
        )?;
        let mut at_id: Option<String> = None;
        let mut from_id: Option<String> = None;
        for line in out.lines() {
            if let Some(id) = line.strip_prefix("@:").map(str::trim).filter(|s| is_commit_id(s)) {
                at_id = Some(id.to_owned());
            } else if let Some(id) =
                line.strip_prefix("from:").map(str::trim).filter(|s| is_commit_id(s))
                && from_id.is_none()
            {
                from_id = Some(id.to_owned());
            }
        }
        let to_commit =
            at_id.ok_or_else(|| VcsError::new("Could not resolve working-copy commit `@`"))?;
        // When `from_rev` resolves to `@` itself (e.g. `@` is on trunk), the
        // union `@ | (from_rev)` emits only the `@:` line.
        let from_commit = from_id.unwrap_or_else(|| to_commit.clone());
        Ok((from_commit, to_commit))
    }

    /// Compute filtered [`DiffStats`] from `from_rev` to `@`, excluding package
    /// directories, compilation outputs, lockfiles, and (when colocated with
    /// Git) `.gitattributes` `linguist-generated` / `linguist-vendored` paths.
    fn diff_stats_rev(&self, workspace_path: &Path, from_rev: &str) -> Result<DiffStats, VcsError> {
        let (from_commit, to_commit) = self.resolve_diff_endpoints(workspace_path, from_rev)?;
        if from_commit == to_commit {
            return Ok(DiffStats::default());
        }
        let all_paths =
            self.changed_paths_between(workspace_path, &from_commit, &to_commit, true)?;
        if all_paths.is_empty() {
            return Ok(DiffStats::default());
        }
        let all_refs: Vec<&str> = all_paths.iter().map(String::as_str).collect();
        let overrides = self.linguist_overrides(workspace_path, &from_commit, &all_refs);
        let kept: Vec<&str> = all_paths
            .iter()
            .map(String::as_str)
            .filter(|path| should_include_in_diff_stats(path, overrides.as_ref()))
            .collect();
        if kept.is_empty() {
            return Ok(DiffStats::default());
        }
        if kept.len() == all_paths.len() {
            return self
                .jj
                .run(
                    &[
                        "diff",
                        "--ignore-working-copy",
                        "--stat",
                        "--from",
                        &from_commit,
                        "--to",
                        &to_commit,
                    ],
                    workspace_path,
                )
                .map(|output| parse_diff_stat_summary(&output));
        }

        let mut total = DiffStats::default();
        for chunk in kept.chunks(200) {
            let exact: Vec<String> =
                chunk.iter().map(|path| super::jj_changes::exact_file(path)).collect();
            let mut args: Vec<&str> = vec![
                "diff",
                "--ignore-working-copy",
                "--stat",
                "--from",
                &from_commit,
                "--to",
                &to_commit,
                "--",
            ];
            args.extend(exact.iter().map(String::as_str));
            let out = self.jj.run(&args, workspace_path)?;
            let part = parse_diff_stat_summary(&out);
            total.additions = total.additions.saturating_add(part.additions);
            total.deletions = total.deletions.saturating_add(part.deletions);
            total.files_changed = total.files_changed.saturating_add(part.files_changed);
        }
        Ok(total)
    }

    /// Whether a directory is a workspace of this repository: a jj
    /// workspace's `.jj/repo` is a file naming the repository's store.
    fn is_own_workspace(&self, path: &Path) -> bool {
        let link = path.join(".jj").join("repo");
        let Ok(target) = std::fs::read_to_string(&link) else {
            return false;
        };
        let named = path.join(".jj").join(target.trim());
        let (Ok(named), Ok(ours)) =
            (named.canonicalize(), self.repo_path.join(".jj").join("repo").canonicalize())
        else {
            return false;
        };
        named == ours
    }

    fn bookmarks_at(
        &self,
        revset: &str,
        local_only: bool,
        cwd: &Path,
    ) -> Result<Vec<String>, VcsError> {
        let template = if local_only {
            r#"local_bookmarks.map(|b| b.name()).join("\n") ++ "\n""#
        } else {
            r#"bookmarks.map(|b| b.name()).join("\n") ++ "\n""#
        };
        let args = ["log", "-r", revset, "--no-graph", "-T", template];
        let (code, stdout, stderr) = self.jj.output_raw(&args, cwd)?;
        if code != 0 {
            return Err(VcsError::new(format!(
                "{} failed (exit {code}): {stderr}",
                redacted_command("jj", &args)
            )));
        }
        let text = std::str::from_utf8(&stdout)
            .map_err(|_| VcsError::new("Bookmark name is not valid UTF-8"))?;
        Ok(text
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Whether `bookmark` must never be forgotten: standard trunk names, any
    /// bookmark (local or remote) on `trunk()`, or any local bookmark on the
    /// default workspace's `@`. Errors propagate so callers fail closed.
    fn is_protected_bookmark(&self, bookmark: &str) -> Result<bool, VcsError> {
        if matches!(bookmark, "main" | "master" | "trunk") {
            return Ok(true);
        }
        if self.bookmarks_at("trunk()", false, &self.repo_path)?.iter().any(|name| name == bookmark)
        {
            return Ok(true);
        }
        Ok(self.bookmarks_at("@", true, &self.repo_path)?.iter().any(|name| name == bookmark))
    }

    /// Workspace names registered in this repository. Uses `-T` so user
    /// `templates.workspace_list` settings and default output changes (such as
    /// ` (current)` and workspace roots in Jujutsu 0.44+) do not affect parsing;
    /// falls back to the default format on older `jj` binaries without `-T`.
    fn workspace_names(&self) -> Result<Vec<String>, VcsError> {
        let templated = self.jj.run(
            &[
                "--no-pager",
                "--color=never",
                "workspace",
                "list",
                "--ignore-working-copy",
                "-T",
                WORKSPACE_NAME_TEMPLATE,
            ],
            &self.repo_path,
        );
        match templated {
            Ok(output) => {
                Ok(output.lines().filter_map(super::jj_changes::parse_ref_symbol).collect())
            }
            Err(err) if super::jj_changes::is_unsupported_template_flag(&err) => {
                let output = self.jj.run(
                    &["--no-pager", "--color=never", "workspace", "list", "--ignore-working-copy"],
                    &self.repo_path,
                )?;
                Ok(output
                    .lines()
                    .map(parse_workspace_name)
                    .filter(|name| !name.is_empty())
                    .collect())
            }
            Err(err) => Err(err),
        }
    }

    /// Ask Jujutsu which registered workspace is the current one at
    /// `self.repo_path` (used only when the main workspace was renamed away
    /// from `"default"`). Uses `current_workspace` on Jujutsu 0.45+, falling
    /// back to an unambiguous single `target.current_working_copy()` match on
    /// Jujutsu 0.32–0.44.
    fn current_workspace_name(&self) -> Option<String> {
        let primary = self.jj.run(
            &[
                "--no-pager",
                "--color=never",
                "workspace",
                "list",
                "--ignore-working-copy",
                "-T",
                r#"if(current_workspace, name ++ "\n")"#,
            ],
            &self.repo_path,
        );
        let output = match primary {
            Ok(out) => out,
            Err(_) => self
                .jj
                .run(
                    &[
                        "--no-pager",
                        "--color=never",
                        "workspace",
                        "list",
                        "--ignore-working-copy",
                        "-T",
                        r#"if(target.current_working_copy(), name ++ "\n")"#,
                    ],
                    &self.repo_path,
                )
                .ok()?,
        };
        let mut names = output.lines().filter_map(super::jj_changes::parse_ref_symbol);
        let only = names.next()?;
        names.next().is_none().then_some(only)
    }

    /// Where Jujutsu has it recorded that workspaces were made, which can be
    /// anywhere. Empty if it is too old to say.
    fn recorded_roots(&self) -> Result<Vec<PathBuf>, VcsError> {
        let listed = self.jj.run(
            &[
                "--no-pager",
                "--color=never",
                "workspace",
                "list",
                "--ignore-working-copy",
                "-T",
                WORKSPACE_ROOT_TEMPLATE,
            ],
            &self.repo_path,
        );
        match listed {
            // Of one that was made before roots were recorded, it prints an error.
            Ok(roots) => {
                Ok(roots.split('\0').map(PathBuf::from).filter(|root| root.is_absolute()).collect())
            }
            Err(error)
                if super::jj_changes::is_unsupported_template_flag(&error)
                    || error.0.contains("Failed to parse template") =>
            {
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    /// Resolve every workspace entry: the repository's own workspace is named
    /// `"default"` and lives at `self.repo_path`; the rest live under
    /// `worktree_root`.
    fn workspace_entries(&self, worktree_root: &Path) -> Result<Vec<WorktreeEntry>, VcsError> {
        let names = self.workspace_names()?;
        let current_renamed = if !names.iter().any(|name| name == "default")
            && self.repo_path.join(".jj").join("repo").is_dir()
        {
            self.current_workspace_name()
        } else {
            None
        };
        Ok(names
            .into_iter()
            .filter_map(|name| {
                if name == "default" || current_renamed.as_deref() == Some(name.as_str()) {
                    Some(WorktreeEntry { name: "default".to_owned(), path: self.repo_path.clone() })
                } else if is_direct_child_name(&name) {
                    let path = worktree_root.join(&name);
                    Some(WorktreeEntry { name, path })
                } else {
                    // Reject absolute, nested, or traversal workspace names so
                    // `worktree_root.join(&name)` can never escape `worktree_root`.
                    None
                }
            })
            .collect())
    }
}

impl VcsProvider for JjProvider {
    fn vcs_type(&self) -> VcsType {
        VcsType::Jj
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
        // Named, because jj's own default moved: from 0.48 it is the closest
        // immutable commit, which leaves out commits not yet pushed.
        self.jj.run(
            &["workspace", "add", path_str(at_path), "--name", name, "-r", "@-"],
            &self.repo_path,
        )?;
        if let Some(branch) = branch.filter(|_| use_existing_branch) {
            self.jj.run(&["git", "import"], at_path)?;
            self.jj.run(&["new", branch], at_path)?;
        }
        Ok(())
    }

    fn resolve_base(
        &self,
        base: &BaseSpec,
        current_worktree: Option<&Path>,
    ) -> Result<ResolvedBase, VcsError> {
        let query_commit = |revset: &str, label: &str, cwd: &Path| -> Result<String, VcsError> {
            let out = self
                .jj
                .run(&["log", "-r", revset, "--no-graph", "-T", r#"commit_id ++ "\n""#], cwd)?;
            let commits: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            match commits.as_slice() {
                [] => Err(VcsError::new(format!("Could not resolve '{label}' to a commit"))),
                [only] if is_commit_id(only) => Ok((*only).to_owned()),
                [only] => Err(VcsError::new(format!("Invalid commit id '{only}' for '{label}'"))),
                _ => Err(VcsError::new(format!(
                    "Base reference '{label}' resolves to multiple commits (conflicted bookmark); resolve the conflict or specify a commit id"
                ))),
            }
        };
        match base {
            BaseSpec::Trunk => {
                let commit = query_commit("trunk()", "trunk", &self.repo_path)?;
                Ok(ResolvedBase { label: "trunk".to_owned(), commit })
            }
            BaseSpec::CurrentHead => {
                let cwd = current_worktree.unwrap_or(self.repo_path.as_path());
                let commit = query_commit("@", "@", cwd)?;
                let label =
                    self.bookmark_name(cwd).ok().flatten().unwrap_or_else(|| "@".to_owned());
                Ok(ResolvedBase { label, commit })
            }
            BaseSpec::Ref(reference) => {
                let reference = reference.trim();
                if reference.is_empty()
                    || reference.starts_with('-')
                    || reference
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace() || "\"'\\()|&~:".contains(c))
                {
                    return Err(VcsError::new(format!("Invalid base reference: {reference}")));
                }
                let exact_bookmark = format!(r#"bookmarks(exact:"{reference}")"#);
                let commit = match query_commit(&exact_bookmark, reference, &self.repo_path) {
                    Ok(c) => c,
                    Err(err) if err.0.contains("multiple commits") => return Err(err),
                    Err(_) if reference.chars().all(|c| c.is_ascii_alphanumeric()) => {
                        query_commit(reference, reference, &self.repo_path)?
                    }
                    Err(_) => {
                        return Err(VcsError::new(format!(
                            "Base reference not found: {reference}"
                        )));
                    }
                };
                Ok(ResolvedBase { label: reference.to_owned(), commit })
            }
        }
    }

    fn create_worktree_at(
        &self,
        name: &str,
        at_path: &Path,
        branch: &str,
        start_point: &str,
    ) -> Result<(), VcsError> {
        if !is_commit_id(start_point) {
            return Err(VcsError::new(format!("Invalid base commit: {start_point}")));
        }
        if branch.is_empty() || branch.starts_with('-') || branch.chars().any(char::is_control) {
            return Err(VcsError::new("That is not a bookmark's name"));
        }
        self.jj.run(
            &["workspace", "add", path_str(at_path), "--name", name, "-r", start_point],
            &self.repo_path,
        )?;
        if let Err(err) = self.jj.run(&["bookmark", "create", branch, "-r", "@"], at_path) {
            // jj has no atomic conditional `workspace forget` bound to a
            // verified path/registration, so never run destructive automatic
            // rollback here: preserve the partial workspace and report its path
            // for manual recovery.
            return Err(VcsError::new(format!(
                "Created jj workspace '{}' at {}, but failed to create bookmark '{}': {}. Left the partial workspace intact for manual recovery.",
                without_secrets_in_path(name),
                without_secrets_in_path(&at_path.display().to_string()),
                without_secrets_in_path(branch),
                err.0.trim()
            )));
        }
        Ok(())
    }

    fn diff_stats_from(
        &self,
        workspace_path: &Path,
        base_commit: &str,
    ) -> Result<DiffStats, VcsError> {
        if !is_commit_id(base_commit) {
            return Err(VcsError::new(format!("Invalid base commit: {base_commit}")));
        }
        self.diff_stats_rev(workspace_path, base_commit)
    }

    fn changed_files_from(
        &self,
        workspace_path: &Path,
        base_commit: &str,
    ) -> Result<Vec<String>, VcsError> {
        if !is_commit_id(base_commit) {
            return Err(VcsError::new(format!("Invalid base commit: {base_commit}")));
        }
        self.changed_paths_between(workspace_path, base_commit, "@", false)
    }

    fn has_uncommitted_changes(&self, workspace_path: &Path) -> Result<bool, VcsError> {
        let out = self.jj.run(&["diff", "-r", "@", "--summary"], workspace_path)?;
        if !out.trim().is_empty() {
            return Ok(true);
        }
        self.has_changes_in_no_commit(workspace_path)
    }

    fn has_changes_in_no_commit(&self, workspace_path: &Path) -> Result<bool, VcsError> {
        // Files outside `snapshot.auto-track` or above `snapshot.max-new-file-size`
        // do not appear in `@`'s diff. Compare non-ignored on-disk entries against
        // `@`'s tracked file list and fail closed on any unknown/unreadable entry.
        let tracked_out =
            self.jj.run(&["file", "list", "-r", "@", "--color=never"], workspace_path)?;
        let tracked: std::collections::HashSet<String> =
            tracked_out.lines().map(str::to_owned).collect();

        // Disable search-only `.ignore` files so jj-applicable gitignore rules
        // are the only exclusions applied (a `.ignore` entry must never hide
        // uncommitted work from Keep's dirty check).
        let walker = ignore::WalkBuilder::new(workspace_path)
            .hidden(false)
            .follow_links(false)
            .ignore(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .require_git(false)
            .filter_entry(|entry| {
                let name = entry.file_name();
                name != ".jj" && name != ".git"
            })
            .build();

        for entry in walker {
            let Ok(entry) = entry else {
                return Ok(true);
            };
            if entry.depth() == 0 {
                continue;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(workspace_path) else {
                return Ok(true);
            };
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if !tracked.contains(&rel_str) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn create_worktree_from_base(
        &self,
        name: &str,
        at_path: &Path,
        base_branch: Option<&str>,
    ) -> Result<(), VcsError> {
        // Without `-r`, `jj workspace add` starts from `@-`, omitting work in `@`.
        // Pass `@` when no base is specified so the new workspace starts from
        // the current working copy, matching Git's HEAD behavior.
        let rev = base_branch.unwrap_or("@");
        self.jj
            .run(
                &["workspace", "add", path_str(at_path), "--name", name, "--revision", rev],
                &self.repo_path,
            )
            .map(drop)
    }

    fn create_worktree_at_ref(
        &self,
        name: &str,
        at_path: &Path,
        _branch: &str,
        start_point: &str,
        head_oid: &str,
    ) -> Result<(), VcsError> {
        self.jj.run(&["workspace", "add", path_str(at_path), "--name", name], &self.repo_path)?;
        let result = (|| -> Result<(), VcsError> {
            self.jj.run(&["git", "import"], at_path)?;
            self.jj.run(&["new", head_oid], at_path)?;
            Ok(())
        })();
        // Remove the temporary synthetic remote ref (`refs/remotes/__tempest_pr__/...`)
        // once imported (or on failure) so `jj` does not keep synthetic remote bookmarks.
        if start_point.starts_with("refs/remotes/__tempest_pr__/")
            && let Ok(git_root) =
                self.jj.run(&["--no-pager", "--color=never", "git", "root"], &self.repo_path)
        {
            let git_root = git_root.trim();
            if !git_root.is_empty() {
                let git = Tool::new("git", None, self.jj.resolver.clone());
                let _ = git.output(
                    &["--git-dir", git_root, "update-ref", "-d", start_point],
                    &self.repo_path,
                );
                let _ = self.jj.run(&["git", "import"], &self.repo_path);
            }
        }
        if result.is_err() {
            let _ = self.archive_worktree(name, at_path);
        }
        result
    }

    fn list_worktrees(&self, worktree_root: &Path) -> Result<Vec<WorktreeEntry>, VcsError> {
        Ok(self
            .workspace_entries(worktree_root)?
            .into_iter()
            // A workspace made elsewhere is not at that place, and whatever
            // is there instead is not ours to show, or to archive.
            .filter(|entry| entry.name == "default" || self.is_own_workspace(&entry.path))
            .collect())
    }

    fn all_worktree_paths(&self, worktree_root: &Path) -> Result<Vec<PathBuf>, VcsError> {
        // Include existing workspaces belonging to this repository plus
        // missing/offline paths, while skipping existing directories belonging
        // to something else.
        let may_be_own = |path: &Path| !path.exists() || self.is_own_workspace(path);
        let mut paths: Vec<PathBuf> = self
            .workspace_entries(worktree_root)?
            .into_iter()
            .filter(|entry| entry.name == "default" || may_be_own(&entry.path))
            .map(|entry| entry.path)
            .collect();
        // Those made elsewhere than under this repo's worktree root.
        for root in self.recorded_roots()? {
            if !paths.contains(&root) && may_be_own(&root) {
                paths.push(root);
            }
        }
        Ok(paths)
    }

    fn is_worktree_at(&self, path: &Path) -> bool {
        self.is_own_workspace(path)
    }

    fn archive_worktree(&self, name: &str, path: &Path) -> Result<(), VcsError> {
        self.archive_worktree_before(name, path, &mut || Ok(()))
    }

    fn archive_worktree_before(
        &self,
        name: &str,
        path: &Path,
        before_remove: &mut dyn FnMut() -> Result<(), VcsError>,
    ) -> Result<(), VcsError> {
        // Nothing is deleted that is not this repository's workspace.
        if path.exists() && !self.is_own_workspace(path) {
            return Err(VcsError::new(format!(
                "{} is not a workspace of this repository; nothing was removed",
                without_secrets_in_path(&path.display().to_string())
            )));
        }
        before_remove()?;
        self.jj.run(&["workspace", "forget", name], &self.repo_path)?;
        if path.exists() {
            before_remove()?;
            std::fs::remove_dir_all(path).map_err(|error| io_error("remove", path, error))?;
        }
        Ok(())
    }

    fn rename_worktree(
        &self,
        path: &Path,
        new_name: &str,
        new_path: &Path,
    ) -> Result<(), VcsError> {
        self.jj.run(&["workspace", "rename", new_name], path)?;
        if path != new_path {
            std::fs::rename(path, new_path).map_err(|error| io_error("move", path, error))?;
        }
        Ok(())
    }

    fn bookmark_name(&self, workspace_path: &Path) -> Result<Option<String>, VcsError> {
        let output =
            self.jj.run(&["log", "-r", "@", "--no-graph", "-T", "bookmarks"], workspace_path)?;
        // Several bookmarks are separated by spaces; take the first.
        Ok(output.split_whitespace().next().map(str::to_owned))
    }

    fn last_commit_time(&self, workspace_path: &Path) -> Option<i64> {
        let template = r#"committer.timestamp().format("%s") ++ "\n""#;
        let output = self
            .jj
            .run(
                &["log", "-r", "heads(::@- ~ empty())", "--no-graph", "-T", template],
                workspace_path,
            )
            .ok()?;
        // A merge has several heads: the newest counts.
        output.lines().filter_map(|line| line.trim().parse().ok()).max()
    }

    fn last_modified_time_ms(&self, workspace_path: &Path) -> Option<i64> {
        let template = r#"committer.timestamp().format("%s") ++ "\n""#;
        let vcs_ms = self
            .jj
            .run(
                &["log", "-r", "@ | heads(::@- ~ empty())", "--no-graph", "-T", template],
                workspace_path,
            )
            .ok()
            .and_then(|output| {
                output.lines().filter_map(|line| line.trim().parse::<i64>().ok()).max()
            })
            .and_then(|secs| secs.checked_mul(1000));
        max_timestamp(vcs_ms, path_modified_ms(workspace_path))
    }

    fn deletable_branch(&self, workspace_path: &Path) -> Option<String> {
        if workspace_path == self.repo_path {
            return None;
        }
        let local = self.bookmarks_at("@", true, workspace_path).ok()?;
        let mut eligible = Vec::new();
        for bookmark in local {
            if !self.is_protected_bookmark(&bookmark).ok()? {
                eligible.push(bookmark);
            }
        }
        // Only offer automatic forgetting when there is a single unambiguous
        // eligible bookmark on `@`.
        (eligible.len() == 1).then(|| eligible.into_iter().next().unwrap())
    }

    fn branch_target(&self, branch: &str) -> Result<Option<String>, VcsError> {
        let name = branch.replace('\\', r"\\").replace('"', r#"\""#);
        let revset = format!(r#"bookmarks(exact:"{name}")"#);
        let template = r#"change_id ++ "\n""#;
        let args = ["log", "-r", &revset, "--no-graph", "-T", template, "--ignore-working-copy"];
        // Several when the bookmark is conflicted.
        let changes = self.jj.run(&args, &self.repo_path)?;
        Ok(Some(changes.trim().to_owned()).filter(|changes| !changes.is_empty()))
    }

    fn delete_branch(&self, branch: &BranchAt) -> Result<(), VcsError> {
        let BranchAt { name, at } = branch;
        if self.is_protected_bookmark(name)? {
            return Err(VcsError::new(format!("Cannot delete protected bookmark '{name}'")));
        }
        // Jujutsu cannot do both in one step. It need not: the commits of a
        // forgotten bookmark stay in the repository, and in its log.
        if self.branch_target(name)?.is_some_and(|now| now != *at) {
            return Err(VcsError::new(BRANCH_MOVED_ERROR));
        }
        let target = format!("exact:{name}");
        self.jj.run(&["bookmark", "forget", "--", &target], &self.repo_path).map(drop)
    }

    fn diff_stats(&self, workspace_path: &Path) -> Result<DiffStats, VcsError> {
        self.diff_stats_rev(
            workspace_path,
            r#"latest(heads(::@ & ::coalesce(trunk() ~ root(), bookmarks(exact:"main"), bookmarks(exact:"master"), bookmarks(exact:"trunk"), root())))"#,
        )
    }

    fn branch_health(&self, workspace_path: &Path) -> Option<BranchHealth> {
        let log = |revset: &str, template: &str| {
            self.jj.run(&["log", "-r", revset, "--no-graph", "-T", template], workspace_path).ok()
        };
        if log("@", r#"if(conflict, "true", "false")"#)?.trim() == "true" {
            return Some(BranchHealth::HasConflicts);
        }
        // Empty means trunk is not an ancestor of the working copy.
        if log("trunk() & ::@", "change_id.short(8)")?.trim().is_empty() {
            return Some(BranchHealth::NeedsRebase);
        }
        Some(BranchHealth::Ok)
    }

    fn list_branch_options(&self) -> Result<Vec<BranchOption>, VcsError> {
        let output = self.jj.run(
            &[
                "bookmark",
                "list",
                "--all-remotes",
                "--template",
                r#"name ++ "\t" ++ remote ++ "\t" ++ present ++ "\n""#,
            ],
            &self.repo_path,
        )?;
        Ok(parse_bookmark_options(&output))
    }

    fn is_branch_pushed(&self, branch: &str) -> bool {
        self.jj
            .run(&["bookmark", "list", "--tracked", "-T", r#"name ++ "\n""#], &self.repo_path)
            .is_ok_and(|output| output.lines().any(|line| line.trim() == branch))
    }
}

/// Bookmarks to start a workspace from, out of `jj bookmark list
/// --all-remotes` printing `name\tremote\tpresent` per line. A local
/// bookmark counts only while present (one deleted but not yet pushed is
/// still listed); a remote one is offered as `name@remote`, which `jj new`
/// resolves, unless a local bookmark of that name is there. The `git`
/// pseudo-remote of a colocated repository mirrors the local bookmarks and
/// is left out.
fn parse_bookmark_options(output: &str) -> Vec<BranchOption> {
    let rows: Vec<(&str, &str, bool)> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let (name, remote, present) = (fields.next()?, fields.next()?, fields.next()?);
            (!name.is_empty()).then_some((name, remote, present == "true"))
        })
        .collect();
    let local: HashSet<&str> = rows
        .iter()
        .filter(|(_, remote, present)| remote.is_empty() && *present)
        .map(|(name, ..)| *name)
        .collect();
    let mut options: Vec<BranchOption> = rows
        .iter()
        .filter(|(_, _, present)| *present)
        .filter_map(|(name, remote, _)| match *remote {
            "" => Some(BranchOption { name: (*name).to_owned(), local: true }),
            "git" => None,
            _ if local.contains(name) => None,
            remote => Some(BranchOption { name: format!("{name}@{remote}"), local: false }),
        })
        .collect();
    options.sort_by_key(|option| option.name.to_lowercase());
    options
}

/// The workspace name from one line of `jj workspace list`
/// (`name: <change-id> <description>`, or `name (current): <path> <change-id> ...`
/// in Jujutsu 0.45+). jj double-quotes names with spaces or special characters
/// and backslash-escapes quotes and backslashes inside.
pub fn parse_workspace_name(line: &str) -> String {
    super::jj_changes::split_workspace_line(line).map(|(name, _)| name).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn bookmark_options_keep_deleted_and_remote_bookmarks_apart() {
        let output = "gone\t\tfalse\ngone\torigin\ttrue\nkeep\t\ttrue\nkeep\tgit\ttrue\n\
                      keep\torigin\ttrue\nonly-here\t\ttrue\nonly-there\torigin\ttrue\n";
        let option = |name: &str, local| BranchOption { name: name.to_owned(), local };
        assert_eq!(
            parse_bookmark_options(output),
            [
                option("gone@origin", false),
                option("keep", true),
                option("only-here", true),
                option("only-there@origin", false),
            ]
        );
    }

    #[test]
    fn workspace_names() {
        assert_eq!(
            parse_workspace_name("default: qpvuntsm 1a2b3c4d (empty) (no description set)"),
            "default"
        );
        assert_eq!(
            parse_workspace_name(
                "default (current): . qpvuntsm 1a2b3c4d (empty) (no description set)"
            ),
            "default"
        );
        assert_eq!(parse_workspace_name("  feature-x: abc def"), "feature-x");
        assert_eq!(parse_workspace_name("  feature-x (current): . abc def"), "feature-x");
        assert_eq!(parse_workspace_name(r#""with space": abc def"#), "with space");
        assert_eq!(parse_workspace_name(r#""with space" (current): . abc def"#), "with space");
        assert_eq!(
            parse_workspace_name(r#""foo (current)": ../ws/parens vlurxvyn 8c2da994"#),
            "foo (current)"
        );
        assert_eq!(
            parse_workspace_name(r#""foo (current)" (current): . vlurxvyn 8c2da994"#),
            "foo (current)"
        );
        assert_eq!(parse_workspace_name(r#""my:ws": ../ws/c oknypwuw 78136dc9"#), "my:ws");
        assert_eq!(
            parse_workspace_name(r#""quote \" and \\ slash": abc"#),
            r#"quote " and \ slash"#
        );
        assert_eq!(parse_workspace_name(r#""a\tb\nc\rd\x1be\x7ff": abc"#), "a\tb\nc\rd\x1be\x7ff");
        assert_eq!(parse_workspace_name(r#""unterminated"#), "");
        assert_eq!(parse_workspace_name(r#""quoted without colon""#), "");
        assert_eq!(parse_workspace_name("no colon here"), "");
        assert_eq!(parse_workspace_name(": missing name"), "");
        assert_eq!(parse_workspace_name(""), "");

        assert_eq!(
            super::super::jj_changes::parse_ref_symbol("default").as_deref(),
            Some("default")
        );
        assert_eq!(
            super::super::jj_changes::parse_ref_symbol("  feat-1\r").as_deref(),
            Some("feat-1")
        );
        assert_eq!(
            super::super::jj_changes::parse_ref_symbol(r#""with space""#).as_deref(),
            Some("with space")
        );
        assert_eq!(
            super::super::jj_changes::parse_ref_symbol(r#""quote \" and \\ slash""#).as_deref(),
            Some(r#"quote " and \ slash"#)
        );
        assert_eq!(
            super::super::jj_changes::parse_ref_symbol(r#""a\tb\x1fb""#).as_deref(),
            Some("a\tb\x1fb")
        );
        assert_eq!(super::super::jj_changes::parse_ref_symbol(""), None);
        assert_eq!(super::super::jj_changes::parse_ref_symbol(r#""unterminated"#), None);
        assert_eq!(super::super::jj_changes::parse_ref_symbol(r#""trailing" junk"#), None);
    }

    #[test]
    fn list_worktrees_handles_custom_template_renamed_main_and_old_jj_fallback() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init . && echo one > file.txt && jj --quiet describe -m first && jj --quiet new",
        );

        struct CleanupDir(Option<PathBuf>);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                if let Some(dir) = self.0.take() {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        // Override both `templates.workspace_list` and `ui.color` in repo config
        // to prove `-T` + `--color=never` stays immune to user formatting config.
        sh(&repo, r#"jj --quiet config set --repo templates.workspace_list '"BROKEN\n"'"#);
        sh(&repo, r#"jj --quiet config set --repo ui.color '"always"'"#);
        let repo_config_dir = tool("jj")
            .run(&["config", "path", "--repo"], &repo)
            .ok()
            .and_then(|out| PathBuf::from(out.trim()).parent().map(Path::to_path_buf))
            .filter(|dir| {
                dir.parent().and_then(Path::file_name).and_then(|n| n.to_str()) == Some("repos")
            });
        let _cleanup_jj_config = CleanupDir(repo_config_dir);

        let jj = JjProvider::new(&repo, tool("jj"));
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();
        let feature = workspaces.join("feature");
        jj.create_worktree("feature", &feature, None, false).unwrap();

        let entries = jj.list_worktrees(&workspaces).unwrap();
        let summary: Vec<(&str, &Path)> =
            entries.iter().map(|e| (e.name.as_str(), e.path.as_path())).collect();
        assert_eq!(summary, [("default", repo.as_path()), ("feature", feature.as_path())]);
        assert_eq!(
            jj.all_worktree_paths(&workspaces).unwrap(),
            vec![repo.clone(), feature.clone()]
        );

        // Simulate an older `jj` binary (< 0.32) that rejects `-T` on
        // `workspace list`, and ensure the fallback strips `(current)` too.
        let old_jj_shim = root.join("old-jj.sh");
        std::fs::write(
            &old_jj_shim,
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-T\" ]; then\n    echo \"error: unexpected argument '-T' found\" >&2\n    exit 2\n  fi\ndone\nprintf 'default (current): . qpvuntsm 1a2b3c4d (empty)\\nfeature: ../workspaces/feature zzzzyyyy 99887766 (empty)\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&old_jj_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_jj = JjProvider::new(&repo, tool(&old_jj_shim.to_string_lossy()));
        let fallback_entries = old_jj.list_worktrees(&workspaces).unwrap();
        let fallback_summary: Vec<(&str, &Path)> =
            fallback_entries.iter().map(|e| (e.name.as_str(), e.path.as_path())).collect();
        assert_eq!(fallback_summary, [("default", repo.as_path()), ("feature", feature.as_path())]);
        let expected = vec![repo.clone(), feature.clone()];
        assert_eq!(old_jj.all_worktree_paths(&workspaces).unwrap(), expected);

        // Renaming the main workspace away from `default` still exposes the
        // repository checkout as `default` in both `list_worktrees` and
        // `all_worktree_paths`.
        sh(&repo, "jj --quiet workspace rename laptop");
        let renamed_entries = jj.list_worktrees(&workspaces).unwrap();
        let renamed_summary: Vec<(&str, &Path)> =
            renamed_entries.iter().map(|e| (e.name.as_str(), e.path.as_path())).collect();
        assert!(
            renamed_summary.contains(&("default", repo.as_path()))
                && renamed_summary.contains(&("feature", feature.as_path()))
                && renamed_summary.len() == 2,
            "renamed main workspace should still appear as default: {renamed_summary:?}"
        );
        let renamed_paths = jj.all_worktree_paths(&workspaces).unwrap();
        assert!(
            renamed_paths.contains(&repo)
                && renamed_paths.contains(&feature)
                && renamed_paths.len() == 2,
            "all_worktree_paths should map renamed main workspace to repo path: {renamed_paths:?}"
        );

        // Forgetting the main workspace must NOT fabricate a `default` entry.
        sh(&repo, "jj --quiet workspace forget laptop");
        let forgotten_entries = jj.list_worktrees(&workspaces).unwrap();
        let forgotten_summary: Vec<(&str, &Path)> =
            forgotten_entries.iter().map(|e| (e.name.as_str(), e.path.as_path())).collect();
        assert_eq!(forgotten_summary, [("feature", feature.as_path())]);
    }

    #[test]
    fn a_workspace_made_elsewhere_is_among_all_paths_where_jj_says_where_it_is() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let (repo, workspaces) = (root.join("app"), root.join("workspaces"));
        let elsewhere = root.join("else where");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&workspaces).unwrap();
        sh(&repo, "jj --quiet git init .");
        if !jj_records_roots(&repo) {
            eprintln!("skipped: jj is too old to say where workspaces are");
            return;
        }
        sh(&repo, "jj --quiet workspace add '../else where' --name away");

        let jj = JjProvider::new(&repo, tool("jj"));
        let listed = jj.list_worktrees(&workspaces).unwrap();
        assert_eq!(listed, [WorktreeEntry { name: "default".to_owned(), path: repo.clone() }]);
        let all = jj.all_worktree_paths(&workspaces).unwrap();
        assert!(all.contains(&repo) && all.contains(&elsewhere), "{all:?}");

        // What is there now is not of this repository.
        std::fs::remove_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(!jj.all_worktree_paths(&workspaces).unwrap().contains(&elsewhere));

        // One that takes templates and has no `root` yet, and one that fails.
        let shim = |name: &str, says: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = root.join(name);
            let script = format!(
                "#!/bin/sh\ncase \"$*\" in *root*) echo \"{says}\" >&2; exit 1;; esac\necho default\n"
            );
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            JjProvider::new(&repo, tool(&path.to_string_lossy()))
        };
        let old = shim("jj-0.39.sh", "Error: Failed to parse template: Keyword root doesn't exist");
        assert_eq!(old.all_worktree_paths(&workspaces).unwrap(), std::slice::from_ref(&repo));
        let failing = shim("jj-failing.sh", "Error: The repository is broken");
        assert!(failing.all_worktree_paths(&workspaces).is_err());
    }

    #[test]
    fn non_child_workspace_names_cannot_escape_worktree_root() {
        let (_guard, root) = scratch();
        let repo = root.join("app");
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&workspaces).unwrap();

        let shim = root.join("jj-escape.sh");
        std::fs::write(
            &shim,
            "#!/bin/sh\ncat <<'EOF'\ndefault\n\"/tmp/escaped-abs\"\n\"../escaped-rel\"\n\"nested/ws\"\n\"back\\\\slash\"\n\".\"\n\"..\"\nvalid-offline\nEOF\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let jj = JjProvider::new(&repo, tool(&shim.to_string_lossy()));
        let listed = jj.list_worktrees(&workspaces).unwrap();
        assert_eq!(listed, [WorktreeEntry { name: "default".to_owned(), path: repo.clone() }]);

        let all_paths = jj.all_worktree_paths(&workspaces).unwrap();
        assert_eq!(all_paths, vec![repo, workspaces.join("valid-offline")]);
    }

    #[test]
    fn workspace_lifecycle() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init . && echo one > file.txt && jj --quiet describe -m first && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        let jj = JjProvider::new(&repo, tool("jj"));
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();

        assert_eq!(jj.list_branches().unwrap(), ["main"]);
        let feature = workspaces.join("feature");
        jj.create_worktree("feature", &feature, Some("main"), true).unwrap();
        assert!(feature.join("file.txt").exists(), "started from main");

        let entries = jj.list_worktrees(&workspaces).unwrap();
        let summary: Vec<(&str, &Path)> =
            entries.iter().map(|e| (e.name.as_str(), e.path.as_path())).collect();
        assert_eq!(summary, [("default", repo.as_path()), ("feature", feature.as_path())]);

        assert_eq!(jj.bookmark_name(&feature).unwrap(), None);
        assert_eq!(jj.deletable_branch(&feature), None);
        // The working copy does not count, edited or not: `second` below it does.
        sh(
            &repo,
            "echo more >> file.txt && JJ_TIMESTAMP=2001-02-03T04:05:06Z jj --quiet describe -m second && JJ_TIMESTAMP=2001-02-03T04:05:06Z jj --quiet new && echo wip > wip.txt",
        );
        assert_eq!(jj.last_commit_time(&repo), Some(981_173_106));
        sh(&feature, "echo two >> file.txt && jj --quiet bookmark create topic -r @");
        assert_eq!(jj.bookmark_name(&feature).unwrap().as_deref(), Some("topic"));
        assert_eq!(jj.deletable_branch(&feature).as_deref(), Some("topic"));
        assert!(delete(&jj, "main").is_err());
        assert!(!jj.is_branch_pushed("topic"));

        let renamed = workspaces.join("renamed");
        jj.rename_worktree(&feature, "renamed", &renamed).unwrap();
        let names: Vec<String> =
            jj.list_worktrees(&workspaces).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["default", "renamed"]);
        assert!(renamed.join("file.txt").exists() && !feature.exists());

        jj.archive_worktree("renamed", &renamed).unwrap();
        assert!(!renamed.exists());
        assert_eq!(jj.list_worktrees(&workspaces).unwrap().len(), 1);
        // Edits make its commit anew, which is no other place for it to be.
        let seen =
            BranchAt { name: "topic".into(), at: jj.branch_target("topic").unwrap().unwrap() };
        sh(&repo, "jj --quiet bookmark set topic -r main --allow-backwards");
        assert_eq!(jj.delete_branch(&seen), Err(VcsError::new(BRANCH_MOVED_ERROR)));
        assert!(jj.list_branches().unwrap().contains(&"topic".to_owned()));
        delete(&jj, "topic").unwrap();
        assert_eq!(jj.branch_target("topic").unwrap(), None);
        assert_eq!(jj.list_branches().unwrap(), ["main"]);
    }

    /// Forget a bookmark where it is now.
    fn delete(jj: &JjProvider, name: &str) -> Result<(), VcsError> {
        let at = jj.branch_target(name)?.expect("the bookmark exists");
        jj.delete_branch(&BranchAt { name: name.to_owned(), at })
    }

    #[test]
    fn custom_trunk_and_multiple_bookmarks_protection() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        // Set up an upstream Git repo with default branch `release`, cloned into jj
        // with `trunk() = release@origin`.
        let upstream = root.join("upstream");
        std::fs::create_dir_all(&upstream).unwrap();
        sh(
            &upstream,
            "git init -q -b release && echo one > f && git add . && git commit -q -m first",
        );
        let repo = root.join("repo");
        sh(&root, &format!("jj --quiet git clone {} {}", upstream.display(), repo.display()));
        sh(&repo, r#"jj --quiet config set --repo 'revset-aliases."trunk()"' 'release@origin'"#);
        // Clean up jj's per-repo config directory when the test finishes.
        struct CleanupDir(Option<PathBuf>);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                if let Some(dir) = self.0.take() {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        let repo_config_dir = tool("jj")
            .run(&["config", "path", "--repo"], &repo)
            .ok()
            .and_then(|out| PathBuf::from(out.trim()).parent().map(Path::to_path_buf))
            .filter(|dir| {
                dir.parent().and_then(Path::file_name).and_then(|n| n.to_str()) == Some("repos")
            });
        let _cleanup_jj_config = CleanupDir(repo_config_dir);

        let jj = JjProvider::new(&repo, tool("jj"));
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();

        // Advance local `release` onto a workspace's `@` while `release@origin` stays behind.
        let ws = workspaces.join("ws");
        jj.create_worktree("ws", &ws, None, false).unwrap();
        sh(
            &ws,
            "echo two >> f && jj --quiet describe -m ahead && jj --quiet bookmark move release --to @",
        );
        assert_eq!(
            jj.deletable_branch(&ws),
            None,
            "custom trunk bookmark stays protected even after local moves ahead of remote"
        );
        assert!(delete(&jj, "release").is_err());

        // Adding a single eligible bookmark beside the protected `release` bookmark
        // offers that eligible bookmark (filtering out the protected one).
        sh(&ws, "jj --quiet bookmark create feat-a -r @");
        assert_eq!(jj.deletable_branch(&ws).as_deref(), Some("feat-a"));

        // Adding a second eligible bookmark makes automatic forgetting ambiguous.
        sh(&ws, "jj --quiet bookmark create feat-b -r @");
        assert_eq!(jj.deletable_branch(&ws), None);
    }

    #[test]
    fn fan_out_jj_resolve_base_create_worktree_at_and_changed_files() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init --colocate && echo one > notes.txt && jj --quiet describe -m initial && jj --quiet bookmark create main -r @ && jj --quiet new",
        );

        let jj = JjProvider::new(&repo, tool("jj"));
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();

        let base = jj.resolve_base(&BaseSpec::Ref("main".into()), None).unwrap();
        assert_eq!(base.label, "main");
        assert!(!base.commit.is_empty());

        let ws1 = workspaces.join("fan-1");
        jj.create_worktree_at("fan-1", &ws1, "fan-out/run-1", &base.commit).unwrap();

        // Duplicate bookmark name must fail cleanly, preserve the partial
        // workspace (no destructive automatic rollback), and report its path
        // for manual recovery.
        let ws2 = workspaces.join("fan-2");
        let dup_err =
            jj.create_worktree_at("fan-2", &ws2, "fan-out/run-1", &base.commit).unwrap_err();
        assert!(
            dup_err.0.contains(&ws2.display().to_string()) && dup_err.0.contains("manual recovery"),
            "error must report partial workspace path: {}",
            dup_err.0
        );
        assert!(ws2.is_dir(), "partial workspace directory must be preserved intact");
        jj.archive_worktree_checked("fan-2", &ws2, true).unwrap();

        // Under snapshot.auto-track=none(), a non-ignored new file is absent from
        // `jj diff -r @ --summary` yet MUST still be detected as uncommitted work!
        struct CleanupDir(Option<PathBuf>);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                if let Some(dir) = self.0.take() {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        sh(&ws1, r#"jj --quiet config set --repo 'snapshot.auto-track' 'none()'"#);
        let repo_config_dir = tool("jj")
            .run(&["config", "path", "--repo"], &repo)
            .ok()
            .and_then(|out| PathBuf::from(out.trim()).parent().map(Path::to_path_buf))
            .filter(|dir| {
                dir.parent().and_then(Path::file_name).and_then(|n| n.to_str()) == Some("repos")
            });
        let _cleanup_jj_config = CleanupDir(repo_config_dir);
        assert!(
            !jj.has_uncommitted_changes(&ws1).unwrap(),
            "clean workspace starts with no uncommitted changes"
        );
        std::fs::write(ws1.join("untracked-wip.txt"), "do not lose me\n").unwrap();
        assert!(
            jj.has_uncommitted_changes(&ws1).unwrap(),
            "untracked file outside snapshot.auto-track must report dirty"
        );
        let err = jj.archive_worktree_checked("fan-1", &ws1, false).unwrap_err();
        assert_eq!(err.0, crate::vcs::DIRTY_WORKTREE_ERROR);
        assert!(ws1.join("untracked-wip.txt").is_file());
        std::fs::remove_file(ws1.join("untracked-wip.txt")).unwrap();
        // Even with a tracked search-only `.ignore` excluding a draft file,
        // `snapshot.auto-track=none()` + that draft on disk must still report dirty
        // and survive clean-only archive!
        std::fs::write(ws1.join(".ignore"), "draft.txt\n").unwrap();
        sh(
            &ws1,
            "jj --quiet file track .ignore && jj --quiet describe -m 'add .ignore' && jj --quiet new",
        );
        assert!(!jj.has_uncommitted_changes(&ws1).unwrap());
        std::fs::write(ws1.join("draft.txt"), "precious draft\n").unwrap();
        assert!(
            jj.has_uncommitted_changes(&ws1).unwrap(),
            "search-only .ignore must NOT hide uncommitted jj draft"
        );
        let err = jj.archive_worktree_checked("fan-1", &ws1, false).unwrap_err();
        assert_eq!(err.0, crate::vcs::DIRTY_WORKTREE_ERROR);
        assert!(ws1.join("draft.txt").is_file(), "draft must survive clean-only archive");
        std::fs::remove_file(ws1.join("draft.txt")).unwrap();
        sh(&ws1, r#"jj --quiet config set --repo 'snapshot.auto-track' 'all()'"#);

        // Verify bookmark-create failure preserves the partial workspace without
        // destructive automatic rollback — even if the workspace is renamed in
        // place and another workspace reuses its old jj name before `bookmark
        // create` returns!
        let ws_orig = workspaces.join("ws-orig");
        let ws_reused = workspaces.join("ws-reused");
        let interleave_script = workspaces.join("jj-interleave-bookmark.sh");
        let real_jj = crate::config::PathResolver::default().resolve("jj", None).unwrap();
        std::fs::write(
            &interleave_script,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"bookmark\" ] && [ \"$2\" = \"create\" ]; then\n  '{}' --quiet workspace rename ws-renamed\n  '{}' --quiet -R '{}' workspace add '{}' --name ws-orig -r '{}'\n  echo 'simulated bookmark create failure' >&2\n  exit 1\nfi\nexec '{}' \"$@\"\n",
                real_jj.display(),
                real_jj.display(),
                repo.display(),
                ws_reused.display(),
                base.commit,
                real_jj.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&interleave_script, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let interleaved_jj = JjProvider::new(&repo, tool(&interleave_script.to_string_lossy()));
        let bm_err = interleaved_jj
            .create_worktree_at("ws-orig", &ws_orig, "fan-out/interleaved", &base.commit)
            .unwrap_err();
        assert!(
            bm_err.0.contains(&ws_orig.display().to_string())
                && bm_err.0.contains("manual recovery"),
            "error must report created workspace path for manual recovery, got: {}",
            bm_err.0
        );
        assert!(ws_orig.is_dir(), "renamed partial workspace directory must stay intact");
        assert!(ws_reused.is_dir(), "reused workspace directory must stay intact");
        let ws_list = tool("jj").run(&["workspace", "list"], &repo).unwrap();
        assert!(
            ws_list.contains("ws-renamed:"),
            "renamed workspace must still be registered: {ws_list}"
        );
        assert!(ws_list.contains("ws-orig:"), "reused workspace must NOT be forgotten: {ws_list}");
        jj.archive_worktree_checked("ws-renamed", &ws_orig, true).unwrap();
        jj.archive_worktree_checked("ws-orig", &ws_reused, true).unwrap();

        // Edit an existing file and add a file with spaces in its name.
        std::fs::write(ws1.join("notes.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(ws1.join("new file.txt"), "hello\n").unwrap();

        let files = jj.changed_files_from(&ws1, &base.commit).unwrap();
        assert!(files.contains(&"notes.txt".to_owned()), "got: {files:?}");
        assert!(files.contains(&"new file.txt".to_owned()), "got: {files:?}");

        let stats = jj.diff_stats_from(&ws1, &base.commit).unwrap();
        assert_eq!(stats.files_changed, 3);
        assert!(stats.additions >= 3);

        // Clean-only archive refuses dirty jj workspace.
        let err = jj.archive_worktree_checked("fan-1", &ws1, false).unwrap_err();
        assert_eq!(err.0, crate::vcs::DIRTY_WORKTREE_ERROR);
        assert!(ws1.exists());

        // Dirty-confirmed archive removes it.
        jj.archive_worktree_checked("fan-1", &ws1, true).unwrap();
        assert!(!ws1.exists());
    }

    #[test]
    fn jj_diff_stats_handles_on_trunk_merged_trunk_and_excludes_packages_build_and_lockfiles() {
        if !has("jj") {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let (_guard, root) = scratch();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "jj --quiet git init --colocate && printf 'gen.ts linguist-generated\\n' > .gitattributes && echo base > base.txt && jj --quiet describe -m initial && jj --quiet bookmark create main -r @",
        );
        let jj = JjProvider::new(&repo, tool("jj"));

        // When `@` IS `trunk()`, `diff_stats` succeeds with 0 changes instead of failing
        // on an empty `roots(trunk()..@)-` revset.
        assert_eq!(jj.diff_stats(&repo).unwrap(), DiffStats::default());

        let m1 = tool("jj")
            .run(&["log", "-r", "main", "--no-graph", "-T", "commit_id"], &repo)
            .unwrap()
            .trim()
            .to_owned();

        // Create a feature workspace from `m1` with real code + auto-snapshotted noise.
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();
        let feat = workspaces.join("feat");
        jj.create_worktree_at("feat", &feat, "feat-bm", &m1).unwrap();

        let huge = "x\n".repeat(4_000);
        std::fs::create_dir_all(feat.join("node_modules/pkg")).unwrap();
        std::fs::write(feat.join("node_modules/pkg/index.js"), &huge).unwrap();
        std::fs::create_dir_all(feat.join("dist")).unwrap();
        std::fs::write(feat.join("dist/bundle.js"), &huge).unwrap();
        std::fs::write(feat.join("package-lock.json"), &huge).unwrap();
        std::fs::write(feat.join("gen.ts"), &huge).unwrap();
        std::fs::write(feat.join("build.rs"), "fn main() {}\n").unwrap();
        std::fs::write(feat.join("src.rs"), "pub fn f() {}\npub fn g() {}\n").unwrap();

        assert_eq!(
            jj.diff_stats(&feat).unwrap(),
            DiffStats { additions: 3, deletions: 0, files_changed: 2 }
        );
        assert_eq!(
            jj.diff_stats_from(&feat, &m1).unwrap(),
            DiffStats { additions: 3, deletions: 0, files_changed: 2 }
        );
        assert!(
            jj.changed_files_from(&feat, &m1).unwrap().contains(&"package-lock.json".to_owned())
        );

        // When a custom `trunk()` is configured (`release`), a secondary local
        // bookmark named `main` on `@` must NOT shadow `trunk()` and zero out stats.
        sh(&repo, &format!("jj --quiet bookmark create release -r {m1}"));
        sh(&feat, "jj --quiet bookmark set main -r @");
        let custom_out = tool("jj")
            .run(
                &[
                    "--config",
                    r#"revset-aliases."trunk()"="release""#,
                    "log",
                    "-r",
                    r#"latest(heads(::@ & ::coalesce(trunk() ~ root(), bookmarks(exact:"main"), bookmarks(exact:"master"), bookmarks(exact:"trunk"), root())))"#,
                    "--no-graph",
                    "-T",
                    "commit_id",
                ],
                &feat,
            )
            .unwrap();
        assert_eq!(custom_out.trim(), m1);
        sh(&feat, &format!("jj --quiet bookmark set --allow-backwards main -r {m1}"));

        // Advance `main` with 2,000 lines, then merge `main` into `feat`: the 2,000
        // trunk lines must NOT be counted in `feat`'s diff stats!
        sh(&repo, &format!("jj --quiet new {m1} -m 'trunk advance'"));
        std::fs::write(repo.join("trunk_only.txt"), "t\n".repeat(2_000)).unwrap();
        sh(&repo, "jj --quiet bookmark set main -r @");
        let f_commit = tool("jj")
            .run(&["log", "-r", "@", "--no-graph", "-T", "commit_id"], &feat)
            .unwrap()
            .trim()
            .to_owned();
        sh(&feat, &format!("jj --quiet new {f_commit} main -m 'merge main'"));
        std::fs::write(feat.join("src.rs"), "pub fn f() {}\npub fn g() {}\npub fn h() {}\n")
            .unwrap();
        assert_eq!(
            jj.diff_stats(&feat).unwrap(),
            DiffStats { additions: 4, deletions: 0, files_changed: 2 }
        );

        // Non-colocated `jj git init --no-colocate` repositories still honor
        // `.gitattributes` (including retired generated files whose rule was
        // removed in `@`) via `.jj/repo/store/git`.
        let non_coloc = root.join("non-coloc");
        std::fs::create_dir_all(&non_coloc).unwrap();
        sh(
            &non_coloc,
            "jj --quiet git init --no-colocate && printf 'gen.ts linguist-generated\\nretired.ts linguist-generated\\n' > .gitattributes && yes x | head -n 500 > retired.ts && jj --quiet describe -m base && jj --quiet bookmark create main -r @ && jj --quiet new",
        );
        assert!(!non_coloc.join(".git").exists(), "expected non-colocated jj repo");
        std::fs::remove_file(non_coloc.join("retired.ts")).unwrap();
        std::fs::write(non_coloc.join(".gitattributes"), "gen.ts linguist-generated\n").unwrap();
        std::fs::write(non_coloc.join("gen.ts"), "g\n".repeat(1_000)).unwrap();
        std::fs::write(non_coloc.join("real.rs"), "pub fn ok() {}\n").unwrap();
        // Only `.gitattributes` (-1 line) and `real.rs` (+1 line) count; both
        // `gen.ts` (+1,000) and deleted `retired.ts` (-500) are excluded, also
        // with a git that has no `check-attr --source`.
        for jj in [tool("jj"), Tool::new("jj", None, old_git_resolver(&root))] {
            assert_eq!(
                JjProvider::new(&non_coloc, jj).diff_stats(&non_coloc).unwrap(),
                DiffStats { additions: 1, deletions: 1, files_changed: 2 }
            );
        }
    }

    #[test]
    fn jj_errors_hide_sign_ins_from_workspace_list_and_commands() {
        use std::os::unix::fs::PermissionsExt;
        let (_guard, root) = scratch();
        let repo = root.join("jj-repo");
        std::fs::create_dir_all(&repo).unwrap();

        let shim = root.join("failing-jj");
        std::fs::write(
            &shim,
            "#!/bin/sh\necho 'Error: bad config at https://build:s3cret@forge.test/repo?token=tok_hidden' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let jj =
            JjProvider::new(&repo, Tool::new("jj", Some(shim.display().to_string()), resolver()));
        let err = jj.all_worktree_paths(&root).unwrap_err();
        assert!(!err.0.contains("s3cret"), "leaked password: {}", err.0);
        assert!(!err.0.contains("tok_hidden"), "leaked query: {}", err.0);
        assert!(err.0.contains("https://…@forge.test/repo?…"), "{}", err.0);

        // Partial workspace creation failure hides sign-ins in both the path and
        // the bookmark name.
        let partial_shim = root.join("partial-jj");
        std::fs::write(
            &partial_shim,
            "#!/bin/sh\nif [ \"$1\" = workspace ]; then exit 0; fi\necho 'bookmark failed' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&partial_shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let partial_ws = root.join("ws");
        std::fs::create_dir_all(&partial_ws).unwrap();
        let partial_jj = JjProvider::new(
            &repo,
            Tool::new("jj", Some(partial_shim.display().to_string()), resolver()),
        );
        let partial_err = partial_jj
            .create_worktree_at(
                "ws",
                &partial_ws,
                "https://build:s3cret@forge.test/repo",
                "1111111111111111111111111111111111111111",
            )
            .unwrap_err();
        assert!(!partial_err.0.contains("s3cret"), "{}", partial_err.0);
        assert!(partial_err.0.contains("https://…@forge.test/repo"), "{}", partial_err.0);
    }
}
