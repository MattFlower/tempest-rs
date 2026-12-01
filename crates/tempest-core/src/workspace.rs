//! Repositories the user has added and the workspaces in them.
//!
//! [`WorkspaceManager`] is the authority on both. Its methods run VCS
//! commands and block, so it belongs on a background thread behind a lock;
//! the UI keeps its own copy of the lists and refreshes it from what these
//! methods return. Sidebar details are gathered without the lock: take
//! [`WorkspaceManager::sidebar_targets`], then call
//! [`SidebarTarget::info`] on each.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{
    AppConfig, PathResolver, Paths, RepoSettings, RepoSettingsStore, home_dir, load_repo_paths,
    save_repo_paths,
};
use crate::types::VcsType;
use crate::vcs::{
    BranchHealth, DiffStats, Tool, VcsError, VcsProvider, detect_vcs, detect_vcs_type,
};

/// A repository in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRepo {
    pub id: String,
    pub path: String,
    pub name: String,
    pub is_expanded: bool,
    pub vcs_type: VcsType,
}

/// A working copy of a repository: the repository itself ("default"), or a
/// worktree / jj workspace under the workspace root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub path: String,
    pub repo_path: String,
}

/// What the sidebar shows beside a workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bookmark_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_stats: Option<DiffStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_health: Option<BranchHealth>,
}

/// A workspace paired with its provider, for work done outside the manager's lock.
#[derive(Clone)]
pub struct SidebarTarget {
    pub workspace_path: String,
    provider: Arc<dyn VcsProvider>,
}

impl SidebarTarget {
    /// Ask the VCS. `None` if the branch or the diff could not be read, in
    /// which case whatever was shown before should stay.
    pub fn info(&self) -> Option<SidebarInfo> {
        let path = Path::new(&self.workspace_path);
        Some(SidebarInfo {
            bookmark_name: self.provider.bookmark_name(path).ok()?,
            diff_stats: Some(self.provider.diff_stats(path).ok()?),
            branch_health: self.provider.branch_health(path),
        })
    }
}

/// A created workspace, and what went wrong afterwards if anything did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorkspace {
    pub workspace: Workspace,
    /// The prepare script failed. The workspace exists all the same.
    pub prepare_error: Option<String>,
}

/// The result of archiving a workspace, and what went wrong afterwards if
/// anything did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchivedWorkspace {
    /// Deleting the branch or bookmark failed. The workspace is archived all
    /// the same.
    pub branch_delete_error: Option<String>,
}

enum ArchiveBranch {
    Keep,
    Current,
    Expected(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamedWorkspace {
    pub repo_id: String,
    pub workspace: Workspace,
    pub old_path: String,
    pub new_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptResult {
    pub exit_code: i32,
    /// stdout followed by stderr, trimmed.
    pub output: String,
}

/// A stable id for a path: the first 16 hex digits of its SHA-256. The same
/// path always gives the same id, and tempest2 derives it the same way.
pub fn stable_id(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// The directory name for a repository's workspaces: its last two path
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

/// Run a script with the user's login shell and collect what it printed.
pub fn run_script(script: &str, cwd: &Path) -> ScriptResult {
    let output = Command::new("/bin/zsh")
        .args(["-l", "-c", script])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            ScriptResult {
                exit_code: output.status.code().unwrap_or(-1),
                output: text.trim().to_owned(),
            }
        }
        Err(error) => ScriptResult { exit_code: 1, output: error.to_string() },
    }
}

fn script_failure(kind: &str, result: &ScriptResult) -> String {
    format!("{kind} script failed (exit {}):\n{}", result.exit_code, result.output)
}

struct RepoEntry {
    repo: SourceRepo,
    provider: Arc<dyn VcsProvider>,
    workspaces: Vec<Workspace>,
}

pub struct WorkspaceManager {
    paths: Paths,
    resolver: PathResolver,
    config: AppConfig,
    repo_settings: RepoSettingsStore,
    repos: Vec<RepoEntry>,
    /// Repositories in `repos.json` that could not be opened this time.
    unopened: Vec<String>,
    remote_repos_cache: HashMap<String, Vec<String>>,
}

/// Whether a workspace may be called this: one plain directory name.
/// The same rule as tempest2's dialog.
pub fn is_valid_workspace_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.chars().any(|c| "/\\:*?\"<>|. ".contains(c) || c.is_control())
}

impl WorkspaceManager {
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

    pub fn save_config(&mut self, config: AppConfig) -> std::io::Result<()> {
        config.save(&self.paths)?;
        self.config = config;
        Ok(())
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
        self.persist_repo_list()?;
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
        };
        let workspaces = self.list_workspaces(&repo, provider.as_ref())?;
        self.repos.push(RepoEntry { repo: repo.clone(), provider, workspaces });
        Ok(repo)
    }

    pub fn remove_repo(&mut self, repo_id: &str) -> Result<(), VcsError> {
        if let Some(index) = self.repos.iter().position(|entry| entry.repo.id == repo_id) {
            let entry = self.repos.remove(index);
            self.remote_repos_cache.remove(&entry.repo.path);
        }
        self.persist_repo_list()
    }

    /// Clone `url` to `local_path` (a leading `~` is expanded) and add it.
    pub fn clone_repo(
        &mut self,
        vcs_type: VcsType,
        url: &str,
        local_path: &str,
        colocate: bool,
    ) -> Result<SourceRepo, VcsError> {
        let home = home_dir();
        let target = match local_path.strip_prefix('~') {
            Some("") => home,
            Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
            _ => PathBuf::from(local_path),
        };
        // One place, said in full: a relative path would be one thing to
        // us and another to the tool, and a `..` in it could name a
        // directory that is already someone's.
        let plain = target.is_absolute()
            && target.components().all(|part| {
                matches!(part, std::path::Component::RootDir | std::path::Component::Normal(_))
            })
            && target.file_name().is_some();
        if !plain {
            return Err(VcsError::new(format!(
                "Give the whole path of a new folder, without “..”: {}",
                target.display()
            )));
        }
        if url.trim().is_empty() || url.starts_with('-') {
            return Err(VcsError::new("That is not a repository's address"));
        }
        if target.exists() {
            return Err(VcsError::new(format!("Path already exists: {}", target.display())));
        }
        let parent = target.parent().unwrap_or(Path::new("/"));
        std::fs::create_dir_all(parent).map_err(|error| VcsError::new(error.to_string()))?;

        // Cloned beside where it is to go, under a name of our own, and
        // moved there when it is whole. A clone that fails leaves nothing
        // of ours behind, and nothing that was there is ever removed.
        let staging =
            parent.join(format!(".tempest-clone-{}-{}", std::process::id(), crate::time::now_ms()));
        let staging_str = staging.to_string_lossy().into_owned();
        let (tool, args): (Tool, Vec<&str>) = match vcs_type {
            VcsType::Jj => {
                let flag = if colocate { "--colocate" } else { "--no-colocate" };
                let tool = Tool::new("jj", self.config.jj_path.clone(), self.resolver.clone());
                (tool, vec!["git", "clone", flag, "--", url, &staging_str])
            }
            VcsType::Git => {
                let tool = Tool::new("git", self.config.git_path.clone(), self.resolver.clone());
                (tool, vec!["clone", "--", url, &staging_str])
            }
        };
        let output = tool.output(&args, parent)?;
        if output.code != 0 {
            let _ = std::fs::remove_dir_all(&staging);
            let detail = if output.stderr.is_empty() { output.stdout } else { output.stderr };
            return Err(VcsError::new(format!(
                "Clone failed (exit {}):\n{}",
                output.code,
                detail.trim()
            )));
        }
        // Not over anything that has appeared there meanwhile.
        if target.exists() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(VcsError::new(format!("Path already exists: {}", target.display())));
        }
        if let Err(error) = std::fs::rename(&staging, &target) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(VcsError::new(format!("Could not put the clone in place: {error}")));
        }
        let target_str = target.to_string_lossy().into_owned();
        self.add_repo(&target_str)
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

    // --- Workspaces ---

    /// Where Tempest keeps the workspaces of a repository.
    fn workspace_root(&self, repo_path: &str) -> PathBuf {
        Path::new(&self.config.workspace_root).join(repo_slug(repo_path))
    }

    fn list_workspaces(
        &self,
        repo: &SourceRepo,
        provider: &dyn VcsProvider,
    ) -> Result<Vec<Workspace>, VcsError> {
        let entries = provider.list_workspaces(&self.workspace_root(&repo.path))?;
        Ok(entries
            .into_iter()
            .filter(|entry| entry.path.exists())
            .map(|entry| {
                let path = entry.path.to_string_lossy().into_owned();
                Workspace {
                    id: stable_id(&path),
                    name: entry.name,
                    path,
                    repo_path: repo.path.clone(),
                }
            })
            .collect())
    }

    pub fn workspaces(&self, repo_id: &str) -> Vec<Workspace> {
        self.entry(repo_id).map(|entry| entry.workspaces.clone()).unwrap_or_default()
    }

    pub fn all_workspaces(&self) -> Vec<Workspace> {
        self.repos.iter().flat_map(|entry| entry.workspaces.iter().cloned()).collect()
    }

    pub fn find_workspace_by_path(&self, path: &str) -> Option<&Workspace> {
        self.repos.iter().flat_map(|entry| entry.workspaces.iter()).find(|ws| ws.path == path)
    }

    fn locate(&self, workspace_id: &str) -> Option<(usize, usize)> {
        self.repos.iter().enumerate().find_map(|(repo_index, entry)| {
            let index = entry.workspaces.iter().position(|ws| ws.id == workspace_id)?;
            Some((repo_index, index))
        })
    }

    /// Branches a new workspace could start from. Empty if they cannot be listed.
    pub fn branches(&self, repo_id: &str) -> Vec<String> {
        self.entry(repo_id)
            .and_then(|entry| entry.provider.list_branches().ok())
            .unwrap_or_default()
    }

    /// Create a workspace, then run the repository's prepare script in it.
    pub fn create_workspace(
        &mut self,
        repo_id: &str,
        name: &str,
        branch: Option<&str>,
        use_existing_branch: bool,
    ) -> Result<CreatedWorkspace, VcsError> {
        // The name becomes a directory under the workspace root and the
        // branch an argument: neither may be a path or read as an option,
        // whoever asks (the app's dialog checks; the command line and the
        // agents' tools come straight here).
        if !is_valid_workspace_name(name) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        if branch.is_some_and(|branch| branch.starts_with('-') || branch.is_empty()) {
            return Err(VcsError::new("That is not a branch's name"));
        }
        let entry = self.entry(repo_id).ok_or_else(|| VcsError::new("Repository not found"))?;
        let repo_path = entry.repo.path.clone();
        let provider = entry.provider.clone();
        let root = self.workspace_root(&repo_path).join(name);
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(|error| VcsError::new(error.to_string()))?;
        }
        provider.create_workspace(name, &root, branch, use_existing_branch)?;

        let path = root.to_string_lossy().into_owned();
        let workspace = Workspace {
            id: stable_id(&path),
            name: name.to_owned(),
            path,
            repo_path: repo_path.clone(),
        };
        if let Some(entry) = self.entry_mut(repo_id) {
            entry.workspaces.push(workspace.clone());
        }

        let prepare = self.repo_settings.get(&repo_path).prepare_script;
        let prepare_error = (!prepare.trim().is_empty())
            .then(|| run_script(&prepare, &root))
            .filter(|result| result.exit_code != 0)
            .map(|result| script_failure("Prepare", &result));
        Ok(CreatedWorkspace { workspace, prepare_error })
    }

    /// Rename a workspace and move its directory. The workspace gets a new
    /// id, because ids derive from paths.
    pub fn rename_workspace(
        &mut self,
        workspace_id: &str,
        new_name: &str,
    ) -> Result<RenamedWorkspace, VcsError> {
        if new_name.is_empty() || new_name.chars().any(|c| "/\\:*?\"<>|. ".contains(c)) {
            return Err(VcsError::new("Name contains invalid characters"));
        }
        let (repo_index, index) =
            self.locate(workspace_id).ok_or_else(|| VcsError::new("Workspace not found"))?;
        let entry = &self.repos[repo_index];
        let workspace = entry.workspaces[index].clone();
        if workspace.name == "default" {
            return Err(VcsError::new("Cannot rename the default workspace"));
        }
        if workspace.name == new_name {
            return Err(VcsError::new("New name is the same as the current name"));
        }
        if entry.workspaces.iter().any(|ws| ws.name == new_name) {
            return Err(VcsError::new("A workspace with that name already exists"));
        }
        let new_path = self.workspace_root(&entry.repo.path).join(new_name);
        if new_path.exists() {
            return Err(VcsError::new("A directory with that name already exists"));
        }
        entry.provider.rename_workspace(Path::new(&workspace.path), new_name, &new_path)?;

        let new_path = new_path.to_string_lossy().into_owned();
        let renamed = Workspace {
            id: stable_id(&new_path),
            name: new_name.to_owned(),
            path: new_path.clone(),
            repo_path: workspace.repo_path.clone(),
        };
        // Page previews are filed under the workspace id.
        let previews = self.paths.webpage_previews_dir();
        let _ = std::fs::rename(previews.join(&workspace.id), previews.join(&renamed.id));

        let entry = &mut self.repos[repo_index];
        entry.workspaces[index] = renamed.clone();
        Ok(RenamedWorkspace {
            repo_id: entry.repo.id.clone(),
            workspace: renamed,
            old_path: workspace.path,
            new_path,
        })
    }

    /// Run the repository's archive script, then remove the workspace. A
    /// failing script stops the archive. When `delete_branch` is true and the
    /// workspace is on a deletable branch or bookmark, delete it after the
    /// workspace is gone; a failure there is reported on the result rather
    /// than undoing the archive.
    pub fn archive_workspace(
        &mut self,
        workspace_id: &str,
        delete_branch: bool,
    ) -> Result<ArchivedWorkspace, VcsError> {
        let policy = if delete_branch { ArchiveBranch::Current } else { ArchiveBranch::Keep };
        self.archive_workspace_with_policy(workspace_id, policy)
    }

    /// Like [`Self::archive_workspace`], but deletes `expected_branch` only if
    /// the workspace is still exclusively on that exact deletable branch or
    /// bookmark immediately before removal. If the workspace switched refs (or
    /// the ref became protected), both refs are kept and a notice is returned
    /// on [`ArchivedWorkspace::branch_delete_error`].
    pub fn archive_workspace_deleting_branch(
        &mut self,
        workspace_id: &str,
        expected_branch: Option<&str>,
    ) -> Result<ArchivedWorkspace, VcsError> {
        let policy = match expected_branch {
            Some(branch) => ArchiveBranch::Expected(branch.to_owned()),
            None => ArchiveBranch::Keep,
        };
        self.archive_workspace_with_policy(workspace_id, policy)
    }

    fn archive_workspace_with_policy(
        &mut self,
        workspace_id: &str,
        policy: ArchiveBranch,
    ) -> Result<ArchivedWorkspace, VcsError> {
        let (repo_index, index) =
            self.locate(workspace_id).ok_or_else(|| VcsError::new("Workspace not found"))?;
        let entry = &self.repos[repo_index];
        let workspace = entry.workspaces[index].clone();
        let provider = entry.provider.clone();
        let path = Path::new(&workspace.path);
        let kind = match provider.vcs_type() {
            VcsType::Git => "branch",
            VcsType::Jj => "bookmark",
        };

        let archive = self.repo_settings.get(&workspace.repo_path).archive_script;
        if !archive.trim().is_empty() {
            let result = run_script(&archive, path);
            if result.exit_code != 0 {
                return Err(VcsError::new(script_failure("Archive", &result)));
            }
        }
        // Re-check the branch right before removing the worktree, since its
        // directory will no longer exist afterwards and the archive script or
        // another terminal may have changed it.
        let (branch_to_delete, stale_notice) = match policy {
            ArchiveBranch::Keep => (None, None),
            ArchiveBranch::Current => {
                let current = (workspace.name != "default")
                    .then(|| provider.deletable_branch(path))
                    .flatten();
                (current, None)
            }
            ArchiveBranch::Expected(expected) => {
                let current = (workspace.name != "default")
                    .then(|| provider.deletable_branch(path))
                    .flatten();
                if current.as_deref() == Some(expected.as_str()) {
                    (Some(expected), None)
                } else {
                    (
                        None,
                        Some(format!(
                            "Archived {}, but kept {kind} “{expected}” because the workspace is no longer exclusively on it (or it is now protected).",
                            workspace.name
                        )),
                    )
                }
            }
        };
        provider.archive_workspace(&workspace.name, path)?;
        let _ = std::fs::remove_dir_all(self.paths.webpage_previews_dir().join(&workspace.id));
        self.repos[repo_index].workspaces.remove(index);

        let branch_delete_error = match branch_to_delete {
            Some(branch) => provider.delete_branch(&branch).err().map(|error| {
                format!(
                    "Archived {}, but could not delete {kind} “{branch}”: {}",
                    workspace.name,
                    error.0.trim()
                )
            }),
            None => stale_notice,
        };
        Ok(ArchivedWorkspace { branch_delete_error })
    }

    /// Ask the VCS again which workspaces a repository has.
    pub fn refresh_workspaces(&mut self, repo_id: &str) -> Vec<Workspace> {
        let Some(index) = self.repos.iter().position(|entry| entry.repo.id == repo_id) else {
            return Vec::new();
        };
        let entry = &self.repos[index];
        if let Ok(workspaces) = self.list_workspaces(&entry.repo, entry.provider.as_ref()) {
            self.repos[index].workspaces = workspaces;
        }
        self.repos[index].workspaces.clone()
    }

    /// Refresh every repository and return the ones whose set of workspaces
    /// changed, to pick up worktrees added or removed outside Tempest.
    pub fn check_for_workspace_changes(&mut self) -> Vec<(String, Vec<Workspace>)> {
        let ids = |workspaces: &[Workspace]| {
            let mut ids: Vec<String> = workspaces.iter().map(|ws| ws.id.clone()).collect();
            ids.sort();
            ids
        };
        let repo_ids: Vec<String> = self.repos.iter().map(|entry| entry.repo.id.clone()).collect();
        repo_ids
            .into_iter()
            .filter_map(|repo_id| {
                let before = ids(&self.workspaces(&repo_id));
                let after = self.refresh_workspaces(&repo_id);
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
        self.repo_settings.set(repo_path, settings);
        self.repo_settings.save(&self.paths)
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

    fn provider_for_workspace(&self, workspace_path: &str) -> Option<(&Workspace, &RepoEntry)> {
        let workspace = self.find_workspace_by_path(workspace_path)?;
        let entry = self.repos.iter().find(|entry| entry.repo.path == workspace.repo_path)?;
        Some((workspace, entry))
    }

    /// The workspace's current branch or bookmark, asked of the VCS now.
    pub fn branch_name(&self, workspace_path: &str) -> Option<String> {
        let (workspace, entry) = self.provider_for_workspace(workspace_path)?;
        entry.provider.bookmark_name(Path::new(&workspace.path)).ok()?
    }

    /// The branch (Git) or local bookmark (Jujutsu) that may be deleted when
    /// archiving `workspace_path`, or `None` if there is none or it is protected.
    pub fn deletable_branch(&self, workspace_path: &str) -> Option<String> {
        let (workspace, entry) = self.provider_for_workspace(workspace_path)?;
        if workspace.name == "default" {
            return None;
        }
        entry.provider.deletable_branch(Path::new(&workspace.path))
    }

    /// The repository path and branch of a workspace that is on a branch.
    pub fn workspace_vcs_info(&self, workspace_path: &str) -> Option<(String, String)> {
        let (_, entry) = self.provider_for_workspace(workspace_path)?;
        Some((entry.repo.path.clone(), self.branch_name(workspace_path)?))
    }

    /// The GitHub page for a workspace: its branch if that has been pushed,
    /// otherwise the repository.
    pub fn repo_github_url(&mut self, workspace_path: &str) -> Result<String, VcsError> {
        let (workspace, entry) = self
            .provider_for_workspace(workspace_path)
            .ok_or_else(|| VcsError::new("Workspace not found."))?;
        let repo_path = workspace.repo_path.clone();
        let provider = entry.provider.clone();
        let slugs = self.remote_repos(&repo_path);
        let slug =
            slugs.first().ok_or_else(|| VcsError::new("No remote repository configured."))?;
        let base = format!("https://github.com/{slug}");
        Ok(match self.branch_name(workspace_path) {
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

    /// Every workspace with its provider, for gathering sidebar details
    /// without holding on to the manager.
    pub fn sidebar_targets(&self) -> Vec<SidebarTarget> {
        self.repos
            .iter()
            .flat_map(|entry| {
                entry.workspaces.iter().map(|workspace| SidebarTarget {
                    workspace_path: workspace.path.clone(),
                    provider: entry.provider.clone(),
                })
            })
            .collect()
    }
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
            let config = json!({ "workspaceRoot": root.join("workspaces") });
            std::fs::create_dir_all(paths.root()).unwrap();
            std::fs::write(paths.config_file(), config.to_string()).unwrap();
            Self { _guard: guard, root, paths }
        }
        fn manager(&self) -> WorkspaceManager {
            WorkspaceManager::load(self.paths.clone(), resolver(), &|_| false)
        }
    }

    fn names(workspaces: &[Workspace]) -> Vec<&str> {
        workspaces.iter().map(|ws| ws.name.as_str()).collect()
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
        assert_eq!(names(&manager.workspaces(&repo.id)), ["default"]);
        assert!(
            manager
                .add_repo(fixture.root.to_str().unwrap())
                .unwrap_err()
                .0
                .starts_with("Not a repository")
        );

        // A second launch finds it again, folded if the session says so.
        let reloaded =
            WorkspaceManager::load(fixture.paths.clone(), resolver(), &|id| id == repo.id);
        assert_eq!(reloaded.repos().len(), 1);
        assert!(!reloaded.repos()[0].is_expanded);

        manager.remove_repo(&repo.id).unwrap();
        assert!(fixture.manager().repos().is_empty());
    }

    #[test]
    fn workspace_lifecycle_with_scripts() {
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

        let created = manager.create_workspace(&repo.id, "feature", None, false).unwrap();
        assert_eq!(created.prepare_error, None);
        let workspace = created.workspace;
        let expected = fixture.root.join("workspaces").join(repo_slug(&repo_path)).join("feature");
        assert_eq!(Path::new(&workspace.path), expected);
        assert!(expected.join("prepared.txt").exists());
        assert_eq!(names(&manager.workspaces(&repo.id)), ["default", "feature"]);
        assert_eq!(manager.branch_name(&workspace.path).as_deref(), Some("feature"));
        assert_eq!(
            manager.workspace_vcs_info(&workspace.path),
            Some((repo_path.clone(), "feature".into()))
        );
        assert!(manager.create_workspace("nope", "x", None, false).is_err());

        // Sidebar details are gathered from targets, outside the manager.
        let target = manager
            .sidebar_targets()
            .into_iter()
            .find(|target| target.workspace_path == workspace.path)
            .unwrap();
        let info = target.info().unwrap();
        assert_eq!(info.bookmark_name.as_deref(), Some("feature"));
        // The untracked file the prepare script wrote does not count.
        assert_eq!(info.diff_stats, Some(DiffStats::default()));
        assert_eq!(info.branch_health, Some(BranchHealth::Ok));

        // Rename: validation, then the move.
        let rename = |manager: &mut WorkspaceManager, id: &str, name: &str| {
            manager.rename_workspace(id, name).map_err(|error| error.0)
        };
        let default_id = manager.workspaces(&repo.id)[0].id.clone();
        assert_eq!(
            rename(&mut manager, &workspace.id, "has space").unwrap_err(),
            "Name contains invalid characters"
        );
        assert_eq!(
            rename(&mut manager, &workspace.id, "feature").unwrap_err(),
            "New name is the same as the current name"
        );
        assert_eq!(
            rename(&mut manager, &default_id, "other").unwrap_err(),
            "Cannot rename the default workspace"
        );
        assert_eq!(rename(&mut manager, "missing", "other").unwrap_err(), "Workspace not found");
        let previews = fixture.paths.webpage_previews_dir();
        std::fs::create_dir_all(previews.join(&workspace.id)).unwrap();

        let renamed = manager.rename_workspace(&workspace.id, "better").unwrap();
        assert_eq!(renamed.old_path, workspace.path);
        assert_eq!(renamed.workspace.id, stable_id(&renamed.new_path));
        assert!(Path::new(&renamed.new_path).join("prepared.txt").exists());
        assert!(
            previews.join(&renamed.workspace.id).exists() && !previews.join(&workspace.id).exists()
        );
        assert_eq!(names(&manager.workspaces(&repo.id)), ["default", "better"]);

        // A failing archive script stops the archive.
        let keep = Path::new(&renamed.new_path).join("keep-me");
        std::fs::write(&keep, "").unwrap();
        let error = manager.archive_workspace(&renamed.workspace.id, false).unwrap_err();
        assert!(error.0.starts_with("Archive script failed (exit 1)"), "{error}");
        assert!(keep.exists());
        std::fs::remove_file(&keep).unwrap();
        assert_eq!(
            manager.archive_workspace(&renamed.workspace.id, false).unwrap(),
            ArchivedWorkspace { branch_delete_error: None }
        );
        assert!(!Path::new(&renamed.new_path).exists());
        assert!(!previews.join(&renamed.workspace.id).exists());
        assert_eq!(names(&manager.workspaces(&repo.id)), ["default"]);
    }

    #[test]
    fn a_failing_prepare_script_still_leaves_the_workspace() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_path = repo_path.to_str().unwrap();
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path).unwrap();
        let settings =
            RepoSettings { prepare_script: "echo broken >&2; exit 7".into(), ..Default::default() };
        manager.save_repo_settings(repo_path, &settings).unwrap();

        let created = manager.create_workspace(&repo.id, "w", None, false).unwrap();
        assert_eq!(
            created.prepare_error.as_deref(),
            Some("Prepare script failed (exit 7):\nbroken")
        );
        assert!(Path::new(&created.workspace.path).exists());
    }

    #[test]
    fn worktrees_made_outside_tempest_are_noticed() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path.to_str().unwrap()).unwrap();
        assert!(manager.check_for_workspace_changes().is_empty());

        let outside = fixture.root.join("elsewhere");
        sh(&repo_path, &format!("git worktree add -q {} -b outside", outside.display()));
        let changes = manager.check_for_workspace_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, repo.id);
        assert_eq!(names(&changes[0].1), ["default", "elsewhere"]);
        assert!(manager.check_for_workspace_changes().is_empty());
    }

    #[test]
    fn github_links_and_cloning() {
        let fixture = Fixture::new();
        let upstream = git_repo(&fixture.root, "upstream");
        let mut manager = fixture.manager();

        let target = fixture.root.join("clones/app");
        let repo = manager
            .clone_repo(VcsType::Git, upstream.to_str().unwrap(), target.to_str().unwrap(), false)
            .unwrap();
        assert_eq!(repo.path, target.to_str().unwrap());
        let again = manager.clone_repo(
            VcsType::Git,
            upstream.to_str().unwrap(),
            target.to_str().unwrap(),
            false,
        );
        assert!(again.unwrap_err().0.starts_with("Path already exists"));
        let missing = fixture.root.join("clones/missing");
        let failed =
            manager.clone_repo(VcsType::Git, "/no/such/repo", missing.to_str().unwrap(), false);
        assert!(failed.unwrap_err().0.starts_with("Clone failed (exit "));
        assert!(!missing.exists());
        // Nothing of ours is left beside it either.
        let leftovers = std::fs::read_dir(missing.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tempest-clone-"))
            .count();
        assert_eq!(leftovers, 0);
        // A place said in part, or by way of `..`, is refused before
        // anything is made or removed: what is there stays.
        let kept = missing.parent().unwrap().join("kept");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("file"), "mine").unwrap();
        for place in ["relative/copy".to_owned(), format!("{}/x/..", kept.display())] {
            let refused = manager.clone_repo(VcsType::Git, "/no/such/repo", &place, false);
            assert!(refused.unwrap_err().0.starts_with("Give the whole path"), "{place}");
        }
        let refused =
            manager.clone_repo(VcsType::Git, "--upload-pack=x", missing.to_str().unwrap(), false);
        assert_eq!(refused.unwrap_err().0, "That is not a repository's address");
        assert_eq!(std::fs::read_to_string(kept.join("file")).unwrap(), "mine");

        sh(&target, "git remote set-url origin git@github.com:Owner/App.git");
        assert_eq!(manager.remote_repos(&repo.path), ["Owner/App"]);
        // main exists on the remote-tracking side from the clone.
        assert_eq!(
            manager.repo_github_url(&repo.path).unwrap(),
            "https://github.com/Owner/App/tree/main"
        );
        let created = manager.create_workspace(&repo.id, "topic-one", None, false).unwrap();
        // A name is one plain directory name, whoever asks.
        for bad in ["topic/one", "../escape", "/abs", "-flag", "a b", "", "."] {
            let refused = manager.create_workspace(&repo.id, bad, None, false).unwrap_err();
            assert_eq!(refused.0, "Name contains invalid characters", "{bad:?}");
        }
        let refused =
            manager.create_workspace(&repo.id, "fine", Some("--detach"), true).unwrap_err();
        assert_eq!(refused.0, "That is not a branch's name");
        assert_eq!(
            manager.repo_github_url(&created.workspace.path).unwrap(),
            "https://github.com/Owner/App",
            "an unpushed branch links to the repository"
        );
        assert_eq!(manager.repo_github_url("/nowhere").unwrap_err().0, "Workspace not found.");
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
        let ws_delete = manager.create_workspace(&repo.id, "delete-me", None, false).unwrap();
        sh(
            Path::new(&ws_delete.workspace.path),
            "echo work > work.txt && git add . && git commit -q -m unmerged",
        );
        assert_eq!(
            manager.deletable_branch(&ws_delete.workspace.path).as_deref(),
            Some("delete-me")
        );
        let archived = manager.archive_workspace(&ws_delete.workspace.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!Path::new(&ws_delete.workspace.path).exists());
        assert!(!git_branch_exists(&repo_path, "delete-me"));

        // When delete_branch is false, the worktree is removed and the branch is kept.
        let ws_keep = manager.create_workspace(&repo.id, "keep-me", None, false).unwrap();
        let archived = manager.archive_workspace(&ws_keep.workspace.id, false).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!Path::new(&ws_keep.workspace.path).exists());
        assert!(git_branch_exists(&repo_path, "keep-me"));

        // When branch deletion fails (here, another worktree also has the branch checked out),
        // the archive still succeeds and reports the deletion error.
        let ws_first =
            manager.create_workspace(&repo.id, "shared-a", Some("shared"), false).unwrap();
        let ws_second = manager.create_workspace(&repo.id, "shared-b", None, false).unwrap();
        sh(Path::new(&ws_second.workspace.path), "git checkout -q --ignore-other-worktrees shared");
        let archived = manager.archive_workspace(&ws_first.workspace.id, true).unwrap();
        assert!(!Path::new(&ws_first.workspace.path).exists(), "worktree was removed");
        assert!(
            !manager.workspaces(&repo.id).iter().any(|ws| ws.id == ws_first.workspace.id),
            "workspace was dropped from the manager"
        );
        assert!(git_branch_exists(&repo_path, "shared"), "branch stayed because delete failed");
        let error = archived.branch_delete_error.expect("branch deletion failure is reported");
        assert!(error.contains("shared"), "{error}");
        let _ = manager.archive_workspace(&ws_second.workspace.id, false).unwrap();

        // Switching branches after confirmation (e.g. from another terminal or archive script)
        // preserves both branches and reports why the confirmed one was kept.
        let ws_switched =
            manager.create_workspace(&repo.id, "switch-ws", Some("branch-a"), false).unwrap();
        sh(Path::new(&ws_switched.workspace.path), "git checkout -q -b branch-b");
        let archived = manager
            .archive_workspace_deleting_branch(&ws_switched.workspace.id, Some("branch-a"))
            .unwrap();
        assert!(!Path::new(&ws_switched.workspace.path).exists());
        assert!(git_branch_exists(&repo_path, "branch-a"), "confirmed branch was kept");
        assert!(git_branch_exists(&repo_path, "branch-b"), "switched-to branch was never deleted");
        let notice = archived.branch_delete_error.expect("stale ref mismatch is reported");
        assert!(notice.contains("branch-a"), "{notice}");

        // Failing archive script with delete_branch=true leaves worktree, previews, and branch intact.
        let ws_script_fail =
            manager.create_workspace(&repo.id, "script-fail", None, false).unwrap();
        let previews = fixture.paths.webpage_previews_dir();
        std::fs::create_dir_all(previews.join(&ws_script_fail.workspace.id)).unwrap();
        manager
            .save_repo_settings(
                repo_str,
                &RepoSettings { archive_script: "exit 1".into(), ..Default::default() },
            )
            .unwrap();
        assert!(manager.archive_workspace(&ws_script_fail.workspace.id, true).is_err());
        assert!(Path::new(&ws_script_fail.workspace.path).exists());
        assert!(previews.join(&ws_script_fail.workspace.id).exists());
        assert!(manager.workspaces(&repo.id).iter().any(|ws| ws.id == ws_script_fail.workspace.id));
        assert!(git_branch_exists(&repo_path, "script-fail"));
        manager.save_repo_settings(repo_str, &RepoSettings::default()).unwrap();

        // Locked Git worktree fails removal and leaves worktree, previews, workspace, and branch intact.
        let ws_locked = manager.create_workspace(&repo.id, "locked-ws", None, false).unwrap();
        std::fs::create_dir_all(previews.join(&ws_locked.workspace.id)).unwrap();
        sh(&repo_path, &format!("git worktree lock {}", ws_locked.workspace.path));
        assert!(manager.archive_workspace(&ws_locked.workspace.id, true).is_err());
        assert!(Path::new(&ws_locked.workspace.path).exists());
        assert!(previews.join(&ws_locked.workspace.id).exists());
        assert!(manager.workspaces(&repo.id).iter().any(|ws| ws.id == ws_locked.workspace.id));
        assert!(git_branch_exists(&repo_path, "locked-ws"));
        sh(&repo_path, &format!("git worktree unlock {}", ws_locked.workspace.path));
        let _ = manager.archive_workspace(&ws_locked.workspace.id, true).unwrap();
        let _ = manager.archive_workspace(&ws_script_fail.workspace.id, true).unwrap();

        // Default branch protection: archiving a worktree on `main` never deletes `main`.
        sh(&repo_path, "git checkout -q -b other-main");
        let ws_on_main = manager.create_workspace(&repo.id, "on-main", Some("main"), true).unwrap();
        assert_eq!(manager.deletable_branch(&ws_on_main.workspace.path), None);
        let archived = manager.archive_workspace(&ws_on_main.workspace.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!Path::new(&ws_on_main.workspace.path).exists());
        assert!(git_branch_exists(&repo_path, "main"), "default branch is never deleted");
    }

    #[test]
    fn archiving_jj_workspace_forgets_bookmark_when_requested() {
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

        // Workspace without a bookmark: nothing to delete, archiving succeeds.
        let plain = manager.create_workspace(&repo.id, "plain", None, false).unwrap();
        assert_eq!(manager.deletable_branch(&plain.workspace.path), None);
        let archived = manager.archive_workspace(&plain.workspace.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);

        // Workspace with a bookmark: forgotten when requested, kept when not.
        let forget_ws = manager.create_workspace(&repo.id, "forget-me", None, false).unwrap();
        sh(Path::new(&forget_ws.workspace.path), "jj --quiet bookmark create topic-a -r @");
        assert_eq!(manager.deletable_branch(&forget_ws.workspace.path).as_deref(), Some("topic-a"));
        let archived = manager.archive_workspace(&forget_ws.workspace.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!jj_local_bookmarks(&repo_path).contains(&"topic-a".to_owned()));

        let keep_ws = manager.create_workspace(&repo.id, "keep-me", None, false).unwrap();
        sh(Path::new(&keep_ws.workspace.path), "jj --quiet bookmark create topic-b -r @");
        let archived = manager.archive_workspace(&keep_ws.workspace.id, false).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(jj_local_bookmarks(&repo_path).contains(&"topic-b".to_owned()));
    }
}
