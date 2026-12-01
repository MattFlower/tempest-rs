//! Git: workspaces are worktrees.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::{
    BranchHealth, DiffStats, Tool, VcsError, VcsProvider, WorkspaceEntry, parse_diff_stat_summary,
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

    /// `main` if it exists, otherwise `master`.
    fn base_branch(&self, cwd: &Path) -> &'static str {
        match self.run(&["rev-parse", "--verify", "main"], cwd) {
            Ok(_) => "main",
            Err(_) => "master",
        }
    }

    /// The repository's default branch: `origin/HEAD` when configured,
    /// otherwise `main` if it exists, otherwise `master`.
    fn default_branch(&self) -> String {
        if let Ok(reference) =
            self.run(&["symbolic-ref", "refs/remotes/origin/HEAD"], &self.repo_path)
            && let Some(branch) = reference.trim().strip_prefix("refs/remotes/origin/")
            && !branch.is_empty()
        {
            return branch.to_owned();
        }
        self.base_branch(&self.repo_path).to_owned()
    }

    /// Whether `branch` must never be deleted when archiving a worktree:
    /// the repository's default branch or the branch checked out in the main
    /// checkout.
    fn is_protected_branch(&self, branch: &str) -> bool {
        if branch == self.default_branch() {
            return true;
        }
        matches!(self.bookmark_name(&self.repo_path), Ok(Some(main_branch)) if main_branch == branch)
    }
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

    fn create_workspace(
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

    fn list_workspaces(&self, _workspace_root: &Path) -> Result<Vec<WorkspaceEntry>, VcsError> {
        self.run(&["worktree", "list", "--porcelain"], &self.repo_path)
            .map(|out| parse_worktree_list(&out))
    }

    fn archive_workspace(&self, _name: &str, path: &Path) -> Result<(), VcsError> {
        if path == self.repo_path {
            return Err(VcsError::new("Cannot archive main worktree"));
        }
        self.run(&["worktree", "remove", "--force", path_str(path)], &self.repo_path).map(drop)
    }

    fn rename_workspace(
        &self,
        path: &Path,
        _new_name: &str,
        new_path: &Path,
    ) -> Result<(), VcsError> {
        self.run(&["worktree", "move", path_str(path), path_str(new_path)], &self.repo_path)
            .map(drop)
    }

    fn bookmark_name(&self, workspace_path: &Path) -> Result<Option<String>, VcsError> {
        let output = self.run(&["rev-parse", "--abbrev-ref", "HEAD"], workspace_path)?;
        let branch = output.trim();
        // A detached HEAD prints "HEAD".
        Ok((branch != "HEAD").then(|| branch.to_owned()))
    }

    fn deletable_branch(&self, workspace_path: &Path) -> Option<String> {
        if workspace_path == self.repo_path {
            return None;
        }
        let branch = self.bookmark_name(workspace_path).ok()??;
        (!self.is_protected_branch(&branch)).then_some(branch)
    }

    fn delete_branch(&self, branch: &str) -> Result<(), VcsError> {
        if self.is_protected_branch(branch) {
            return Err(VcsError::new(format!("Cannot delete protected branch '{branch}'")));
        }
        self.run(&["branch", "-D", "--", branch], &self.repo_path).map(drop)
    }

    fn diff_stats(&self, workspace_path: &Path) -> Result<DiffStats, VcsError> {
        let base = self.base_branch(workspace_path);
        self.run(&["diff", "--stat", base], workspace_path).map(|out| parse_diff_stat_summary(&out))
    }

    fn branch_health(&self, workspace_path: &Path) -> Option<BranchHealth> {
        let unmerged = self.run(&["ls-files", "--unmerged"], workspace_path).ok()?;
        if !unmerged.trim().is_empty() {
            return Some(BranchHealth::HasConflicts);
        }
        let base = self.base_branch(workspace_path);
        // Exit 1 means the base is not an ancestor of HEAD.
        Some(match self.run(&["merge-base", "--is-ancestor", base, "HEAD"], workspace_path) {
            Ok(_) => BranchHealth::Ok,
            Err(_) => BranchHealth::NeedsRebase,
        })
    }

    fn list_branches(&self) -> Result<Vec<String>, VcsError> {
        // Full ref names: the short form of `refs/remotes/origin/HEAD` is
        // "origin/HEAD" or just "origin", depending on the Git version.
        let refs = self.run(
            &["for-each-ref", "--format=%(refname)", "refs/heads/", "refs/remotes/"],
            &self.repo_path,
        )?;
        // Worktree directory names stand in for the branches already checked out.
        let taken: HashSet<String> =
            self.list_workspaces(Path::new(""))?.into_iter().map(|entry| entry.name).collect();

        let mut seen = HashSet::new();
        let mut branches: Vec<String> = refs
            .lines()
            .map(str::trim)
            .filter(|reference| !reference.ends_with("/HEAD"))
            .filter_map(|reference| {
                // Branches on origin are offered by their bare name; those on
                // other remotes keep the remote's name in front.
                reference
                    .strip_prefix("refs/heads/")
                    .or_else(|| reference.strip_prefix("refs/remotes/origin/"))
                    .or_else(|| reference.strip_prefix("refs/remotes/"))
            })
            .filter(|name| {
                !name.is_empty() && !taken.contains(*name) && seen.insert(name.to_string())
            })
            .map(str::to_owned)
            .collect();
        branches.sort_by_key(|name| name.to_lowercase());
        Ok(branches)
    }

    fn is_branch_pushed(&self, branch: &str) -> bool {
        let reference = format!("refs/remotes/origin/{branch}");
        self.run(&["rev-parse", "--verify", &reference], &self.repo_path).is_ok()
    }
}

/// Parse `git worktree list --porcelain`. The first block is the main
/// worktree, named "default". The rest are named after their directory, so
/// workspace names do not depend on branch names.
pub fn parse_worktree_list(output: &str) -> Vec<WorkspaceEntry> {
    output
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .enumerate()
        .filter_map(|(index, block)| {
            let path = block.lines().find_map(|line| line.strip_prefix("worktree ")).unwrap_or("");
            if index == 0 {
                return Some(WorkspaceEntry {
                    name: "default".to_owned(),
                    path: PathBuf::from(path),
                });
            }
            (!path.is_empty()).then(|| WorkspaceEntry {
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
    fn worktree_lifecycle() {
        let (_guard, root) = scratch();
        let repo = git_repo(&root, "app");
        let git = GitProvider::new(&repo, tool("git"));
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();

        sh(&repo, "git branch existing && git branch zebra && git branch Apple");
        assert_eq!(git.list_branches().unwrap(), ["Apple", "existing", "main", "zebra"]);

        let feature = workspaces.join("feature");
        git.create_workspace("feature", &feature, None, false).unwrap();
        let reused = workspaces.join("reused");
        git.create_workspace("reused", &reused, Some("existing"), true).unwrap();

        let names: Vec<String> =
            git.list_workspaces(&workspaces).unwrap().into_iter().map(|e| e.name).collect();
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

        let renamed = workspaces.join("renamed");
        git.rename_workspace(&feature, "renamed", &renamed).unwrap();
        assert!(renamed.join("file.txt").exists() && !feature.exists());

        // Removal is forced: uncommitted work does not block it.
        sh(&renamed, "echo dirty > dirty.txt");
        git.archive_workspace("renamed", &renamed).unwrap();
        assert!(!renamed.exists());
        assert_eq!(
            git.archive_workspace("default", &repo),
            Err(VcsError::new("Cannot archive main worktree"))
        );

        assert!(!git.is_branch_pushed("main"));
        let error = git.create_workspace("reused", &reused, Some("existing"), true).unwrap_err();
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
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&workspaces).unwrap();

        // Main worktree itself is never deletable.
        assert_eq!(git.deletable_branch(&repo), None);

        // Normal feature worktree: deletable, and `delete_branch` removes even unmerged commits.
        let feature = workspaces.join("feature");
        git.create_workspace("feature", &feature, None, false).unwrap();
        sh(&feature, "echo unmerged > u.txt && git add . && git commit -q -m unmerged");
        assert_eq!(git.deletable_branch(&feature).as_deref(), Some("feature"));
        git.archive_workspace("feature", &feature).unwrap();
        git.delete_branch("feature").unwrap();
        assert!(!git.list_branches().unwrap().contains(&"feature".to_owned()));

        // Detached HEAD has no branch to delete.
        let detached = workspaces.join("detached");
        git.create_workspace("detached", &detached, None, false).unwrap();
        sh(&detached, "git checkout -q --detach");
        assert_eq!(git.deletable_branch(&detached), None);

        // A worktree checked out on the repository's default branch (`origin/HEAD` = `develop`)
        // is protected even if the main checkout switched to another branch.
        sh(&repo, "git checkout -q -b main-checkout-branch");
        let on_default = workspaces.join("on-default");
        git.create_workspace("on-default", &on_default, Some("develop"), true).unwrap();
        assert_eq!(git.deletable_branch(&on_default), None);
        assert!(git.delete_branch("develop").is_err());

        // A branch checked out in the main checkout is also protected.
        let same_as_main = workspaces.join("same-as-main");
        sh(
            &repo,
            &format!("git worktree add -q --force {} main-checkout-branch", same_as_main.display()),
        );
        assert_eq!(git.deletable_branch(&same_as_main), None);
        assert!(git.delete_branch("main-checkout-branch").is_err());
    }
}
