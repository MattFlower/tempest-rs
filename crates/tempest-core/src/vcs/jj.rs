//! Jujutsu: workspaces are jj workspaces.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::{
    BaseSpec, BranchHealth, BranchOption, DiffStats, ResolvedBase, Tool, VcsError, VcsProvider,
    WorktreeEntry, is_commit_id, max_timestamp, parse_diff_stat_summary, path_modified_ms,
};
use crate::types::VcsType;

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
    VcsError::new(format!("Failed to {action} {}: {error}", path.display()))
}

impl JjProvider {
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
                "jj {} failed (exit {code}): {stderr}",
                args.join(" ")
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
        self.jj.run(&["workspace", "add", path_str(at_path), "--name", name], &self.repo_path)?;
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
                name,
                at_path.display(),
                branch,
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
        self.jj
            .run(&["diff", "--stat", "--from", base_commit, "--to", "@"], workspace_path)
            .map(|output| parse_diff_stat_summary(&output))
    }

    fn changed_files_from(
        &self,
        workspace_path: &Path,
        base_commit: &str,
    ) -> Result<Vec<String>, VcsError> {
        if !is_commit_id(base_commit) {
            return Err(VcsError::new(format!("Invalid base commit: {base_commit}")));
        }
        let out = self.jj.run(
            &[
                "diff",
                "--color=never",
                "--from",
                base_commit,
                "--to",
                "@",
                "-T",
                super::jj_changes::CHANGED_FILES_TEMPLATE,
            ],
            workspace_path,
        )?;
        let mut files = std::collections::BTreeSet::new();
        for changed in super::jj_changes::parse_changed_files_template(&out) {
            if !changed.path.is_empty() {
                files.insert(changed.path);
            }
        }
        Ok(files.into_iter().collect())
    }

    fn has_uncommitted_changes(&self, workspace_path: &Path) -> Result<bool, VcsError> {
        let out = self.jj.run(&["diff", "-r", "@", "--summary"], workspace_path)?;
        if !out.trim().is_empty() {
            return Ok(true);
        }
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
        let output = self.jj.run(&["workspace", "list"], &self.repo_path)?;
        Ok(output
            .lines()
            .map(parse_workspace_name)
            .filter(|name| !name.is_empty())
            .map(|name| {
                // jj does not record where a workspace lives. The default one
                // is the repository; the rest are where Tempest puts them.
                let path = if name == "default" {
                    self.repo_path.clone()
                } else {
                    worktree_root.join(&name)
                };
                WorktreeEntry { name, path }
            })
            // A workspace made elsewhere is not at that place, and whatever
            // is there instead is not ours to show, or to archive.
            .filter(|entry| entry.name == "default" || self.is_own_workspace(&entry.path))
            .collect())
    }

    fn archive_worktree(&self, name: &str, path: &Path) -> Result<(), VcsError> {
        // Nothing is deleted that is not this repository's workspace.
        if path.exists() && !self.is_own_workspace(path) {
            return Err(VcsError::new(format!(
                "{} is not a workspace of this repository; nothing was removed",
                path.display()
            )));
        }
        self.jj.run(&["workspace", "forget", name], &self.repo_path)?;
        if path.exists() {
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

    fn delete_branch(&self, branch: &str) -> Result<(), VcsError> {
        if self.is_protected_bookmark(branch)? {
            return Err(VcsError::new(format!("Cannot delete protected bookmark '{branch}'")));
        }
        let target = format!("exact:{branch}");
        self.jj.run(&["bookmark", "forget", "--", &target], &self.repo_path).map(drop)
    }

    fn diff_stats(&self, workspace_path: &Path) -> Result<DiffStats, VcsError> {
        self.jj
            .run(&["diff", "--stat", "--from", "roots(trunk()..@)-"], workspace_path)
            .map(|output| parse_diff_stat_summary(&output))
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
/// (`name: <change-id> <description>`). jj double-quotes names with spaces
/// or special characters and backslash-escapes quotes and backslashes inside.
pub fn parse_workspace_name(line: &str) -> String {
    let line = line.trim_start();
    let Some(quoted) = line.strip_prefix('"') else {
        return line.split_once(':').map(|(name, _)| name.trim().to_owned()).unwrap_or_default();
    };
    let mut name = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return name,
            '\\' => match chars.next() {
                Some(escaped) => name.push(escaped),
                None => name.push('\\'),
            },
            other => name.push(other),
        }
    }
    // The closing quote never came.
    String::new()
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
        assert_eq!(parse_workspace_name("  feature-x: abc def"), "feature-x");
        assert_eq!(parse_workspace_name(r#""with space": abc def"#), "with space");
        assert_eq!(
            parse_workspace_name(r#""quote \" and \\ slash": abc"#),
            r#"quote " and \ slash"#
        );
        assert_eq!(parse_workspace_name(r#""unterminated"#), "");
        assert_eq!(parse_workspace_name("no colon here"), "");
        assert_eq!(parse_workspace_name(""), "");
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
        assert!(jj.delete_branch("main").is_err());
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
        jj.delete_branch("topic").unwrap();
        assert_eq!(jj.list_branches().unwrap(), ["main"]);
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
        assert!(jj.delete_branch("release").is_err());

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
}
