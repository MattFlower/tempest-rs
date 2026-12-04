//! Repositories the user has added and the worktrees in them.
//!
//! [`WorktreeManager`] is the authority on both. Its methods run VCS
//! commands and block, so it belongs on a background thread behind a lock;
//! the UI keeps its own copy of the lists and refreshes it from what these
//! methods return. Sidebar details are gathered without the lock: take
//! [`WorktreeManager::sidebar_targets`], then call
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
    BaseSpec, BranchHealth, DiffStats, ResolvedBase, Tool, VcsError, VcsProvider, detect_vcs,
    detect_vcs_type,
};
use crate::worktree_titles::{self, TitleOutcome, TitleSource};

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

    /// Ask the VCS. `None` if the branch or the diff could not be read, in
    /// which case whatever was shown before should stay.
    pub fn info(&self) -> Option<SidebarInfo> {
        let path = Path::new(&self.worktree_path);
        Some(SidebarInfo {
            bookmark_name: self.provider.bookmark_name(path).ok()?,
            diff_stats: Some(self.provider.diff_stats(path).ok()?),
            branch_health: self.provider.branch_health(path),
        })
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
}

/// A created worktree, and what went wrong afterwards if anything did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub worktree: Worktree,
    /// The prepare script failed. The worktree exists all the same.
    pub prepare_error: Option<String>,
}

/// The result of archiving a worktree, and what went wrong afterwards if
/// anything did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchivedWorktree {
    /// Deleting the branch or bookmark failed. The worktree is archived all
    /// the same.
    pub branch_delete_error: Option<String>,
}

enum ArchiveBranch {
    Keep,
    Current,
    Expected(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamedWorktree {
    pub repo_id: String,
    pub worktree: Worktree,
    pub old_path: String,
    pub new_path: String,
    /// The title could not be moved with it. The worktree is renamed all
    /// the same.
    pub title_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptResult {
    pub exit_code: i32,
    /// stdout followed by stderr, trimmed.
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
            .map(|entry| {
                let path = entry.path.to_string_lossy().into_owned();
                Worktree {
                    id: stable_id(&path),
                    name: entry.name,
                    title: titles.remove(&path).map(|title| title.title),
                    path,
                    repo_path: repo.path.clone(),
                }
            })
            .collect())
    }

    pub fn worktrees(&self, repo_id: &str) -> Vec<Worktree> {
        self.entry(repo_id).map(|entry| entry.worktrees.clone()).unwrap_or_default()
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
    /// its own, then run the repository's prepare script in it.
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
        provider.create_worktree_at(name, &root, branch, start_point)?;

        let path = root.to_string_lossy().into_owned();
        // Clear any stale persisted worktree title left behind by an earlier
        // externally-removed worktree at this same path.
        let _ = worktree_titles::remove(&self.paths, &path);
        let worktree = Worktree {
            id: stable_id(&path),
            name: name.to_owned(),
            path,
            repo_path: repo_path.clone(),
            title: None,
        };
        if let Some(entry) = self.entry_mut(repo_id) {
            entry.worktrees.push(worktree.clone());
        }

        let prepare = self.repo_settings.get(&repo_path).prepare_script;
        let prepare_error = (!prepare.trim().is_empty())
            .then(|| run_script(&prepare, &root))
            .filter(|result| result.exit_code != 0)
            .map(|result| script_failure("Prepare", &result));
        Ok(CreatedWorktree { worktree, prepare_error })
    }

    /// Create a worktree, then run the repository's prepare script in it.
    pub fn create_worktree(
        &mut self,
        repo_id: &str,
        name: &str,
        branch: Option<&str>,
        use_existing_branch: bool,
    ) -> Result<CreatedWorktree, VcsError> {
        // The name becomes a directory under the worktree root and the
        // branch an argument: neither may be a path or read as an option,
        // whoever asks (the app's dialog checks; the command line and the
        // agents' tools come straight here).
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
        provider.create_worktree(name, &root, branch, use_existing_branch)?;

        let path = root.to_string_lossy().into_owned();
        // A worktree once at this path, removed without Tempest, may have
        // left its title behind; it is not this one's. Should that fail the
        // old title shows, which is not worth failing the worktree over.
        let _ = worktree_titles::remove(&self.paths, &path);
        let worktree = Worktree {
            id: stable_id(&path),
            name: name.to_owned(),
            path,
            repo_path: repo_path.clone(),
            title: None,
        };
        if let Some(entry) = self.entry_mut(repo_id) {
            entry.worktrees.push(worktree.clone());
        }

        let prepare = self.repo_settings.get(&repo_path).prepare_script;
        let prepare_error = (!prepare.trim().is_empty())
            .then(|| run_script(&prepare, &root))
            .filter(|result| result.exit_code != 0)
            .map(|result| script_failure("Prepare", &result));
        Ok(CreatedWorktree { worktree, prepare_error })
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

        let entry = &mut self.repos[repo_index];
        entry.worktrees[index] = renamed.clone();
        Ok(RenamedWorktree {
            repo_id: entry.repo.id.clone(),
            worktree: renamed,
            old_path: worktree.path,
            new_path,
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
    /// on [`ArchivedWorktree::branch_delete_error`].
    pub fn archive_worktree_deleting_branch(
        &mut self,
        worktree_id: &str,
        expected_branch: Option<&str>,
    ) -> Result<ArchivedWorktree, VcsError> {
        let policy = match expected_branch {
            Some(branch) => ArchiveBranch::Expected(branch.to_owned()),
            None => ArchiveBranch::Keep,
        };
        self.archive_worktree_with_policy(worktree_id, policy, true, None)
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

    /// Phase 1 of checked Keep deletion: verifies `expected_identity`, runs the
    /// repository's archive script (if configured), and re-verifies identity
    /// afterwards WITHOUT removing the worktree yet. This lets the caller
    /// re-establish agent/editor quiescence before Phase 2 commits removal.
    pub fn prepare_archive_worktree_checked(
        &self,
        worktree_id: &str,
        expected_identity: &crate::fan_out::WorktreeIdentity,
    ) -> Result<(), VcsError> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
        let worktree = &self.repos[repo_index].worktrees[index];
        let path = Path::new(&worktree.path);
        if !expected_identity.matches(path) {
            return Err(VcsError::new(format!(
                "Refused to remove {}: a different directory now exists at that path.",
                worktree.name
            )));
        }
        let archive = self.repo_settings.get(&worktree.repo_path).archive_script;
        if !archive.trim().is_empty() {
            let result = run_script(&archive, path);
            if result.exit_code != 0 {
                return Err(VcsError::new(script_failure("Archive", &result)));
            }
        }
        if !expected_identity.matches(path) {
            return Err(VcsError::new(format!(
                "Refused to remove {}: directory identity changed before removal.",
                worktree.name
            )));
        }
        Ok(())
    }

    /// Phase 2 of checked Keep deletion: re-verifies `expected_identity`, checks
    /// clean status when `allow_dirty` is `false`, removes the worktree via
    /// `provider.archive_worktree_checked`, and deletes `expected_branch` if
    /// still exclusively checked out.
    pub fn commit_archive_worktree_checked(
        &mut self,
        worktree_id: &str,
        expected_branch: Option<&str>,
        allow_dirty: bool,
        expected_identity: &crate::fan_out::WorktreeIdentity,
    ) -> Result<ArchivedWorktree, VcsError> {
        let policy = match expected_branch {
            Some(branch) => ArchiveBranch::Expected(branch.to_owned()),
            None => ArchiveBranch::Keep,
        };
        self.commit_archive_worktree_with_policy(
            worktree_id,
            policy,
            allow_dirty,
            Some(expected_identity),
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
        expected_branch: Option<&str>,
        allow_dirty: bool,
        expected_identity: Option<&crate::fan_out::WorktreeIdentity>,
    ) -> Result<ArchivedWorktree, VcsError> {
        let policy = match expected_branch {
            Some(branch) => ArchiveBranch::Expected(branch.to_owned()),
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
                worktree.name
            )));
        }

        let archive = self.repo_settings.get(&worktree.repo_path).archive_script;
        if !archive.trim().is_empty() {
            let result = run_script(&archive, path);
            if result.exit_code != 0 {
                return Err(VcsError::new(script_failure("Archive", &result)));
            }
        }
        self.commit_archive_worktree_with_policy(
            worktree_id,
            policy,
            allow_dirty,
            expected_identity,
        )
    }

    fn commit_archive_worktree_with_policy(
        &mut self,
        worktree_id: &str,
        policy: ArchiveBranch,
        allow_dirty: bool,
        expected_identity: Option<&crate::fan_out::WorktreeIdentity>,
    ) -> Result<ArchivedWorktree, VcsError> {
        let (repo_index, index) =
            self.locate(worktree_id).ok_or_else(|| VcsError::new("Worktree not found"))?;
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
            return Err(VcsError::new(format!(
                "Refused to remove {}: directory identity changed before removal.",
                worktree.name
            )));
        }
        if !allow_dirty && provider.has_uncommitted_changes(path)? {
            return Err(VcsError::new(crate::vcs::DIRTY_WORKTREE_ERROR));
        }
        // Re-check the branch right before removing the worktree, since its
        // directory will no longer exist afterwards and the archive script or
        // another terminal may have changed it.
        let (branch_to_delete, stale_notice) = match policy {
            ArchiveBranch::Keep => (None, None),
            ArchiveBranch::Current => {
                let current =
                    (worktree.name != "default").then(|| provider.deletable_branch(path)).flatten();
                (current, None)
            }
            ArchiveBranch::Expected(expected) => {
                let current =
                    (worktree.name != "default").then(|| provider.deletable_branch(path)).flatten();
                if current.as_deref() == Some(expected.as_str()) {
                    (Some(expected), None)
                } else {
                    (
                        None,
                        Some(format!(
                            "Archived {}, but kept {kind} “{expected}” because the worktree is no longer exclusively on it (or it is now protected).",
                            worktree.name
                        )),
                    )
                }
            }
        };
        provider.archive_worktree_checked(&worktree.name, path, allow_dirty)?;
        let _ = std::fs::remove_dir_all(self.paths.webpage_previews_dir().join(&worktree.id));
        // Should this fail, the entry is cleared when a worktree is next
        // made at this path.
        let _ = worktree_titles::remove(&self.paths, &worktree.path);
        self.repos[repo_index].worktrees.remove(index);

        let branch_delete_error = match branch_to_delete {
            Some(branch) => provider.delete_branch(&branch).err().map(|error| {
                format!(
                    "Archived {}, but could not delete {kind} “{branch}”: {}",
                    worktree.name,
                    error.0.trim()
                )
            }),
            None => stale_notice,
        };
        Ok(ArchivedWorktree { branch_delete_error })
    }

    /// Ask the VCS again which worktrees a repository has.
    pub fn refresh_worktrees(&mut self, repo_id: &str) -> Vec<Worktree> {
        let Some(index) = self.repos.iter().position(|entry| entry.repo.id == repo_id) else {
            return Vec::new();
        };
        let entry = &self.repos[index];
        if let Ok(worktrees) = self.list_worktrees(&entry.repo, entry.provider.as_ref()) {
            self.repos[index].worktrees = worktrees;
        }
        self.repos[index].worktrees.clone()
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

    /// The branch (Git) or local bookmark (Jujutsu) that may be deleted when
    /// archiving `worktree_path`, or `None` if there is none or it is protected.
    pub fn deletable_branch(&self, worktree_path: &str) -> Option<String> {
        let (worktree, entry) = self.provider_for_worktree(worktree_path)?;
        if worktree.name == "default" {
            return None;
        }
        entry.provider.deletable_branch(Path::new(&worktree.path))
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
        assert_eq!(
            manager.archive_worktree(&renamed.worktree.id, false).unwrap(),
            ArchivedWorktree { branch_delete_error: None }
        );
        assert!(!Path::new(&renamed.new_path).exists());
        assert!(!previews.join(&renamed.worktree.id).exists());
        assert!(worktree_titles::load(&fixture.paths).is_empty(), "and goes with it");
        assert_eq!(names(&manager.worktrees(&repo.id)), ["default"]);
    }

    #[test]
    fn a_failing_prepare_script_still_leaves_the_worktree() {
        let fixture = Fixture::new();
        let repo_path = git_repo(&fixture.root, "app");
        let repo_path = repo_path.to_str().unwrap();
        let mut manager = fixture.manager();
        let repo = manager.add_repo(repo_path).unwrap();
        let settings =
            RepoSettings { prepare_script: "echo broken >&2; exit 7".into(), ..Default::default() };
        manager.save_repo_settings(repo_path, &settings).unwrap();

        let created = manager.create_worktree(&repo.id, "w", None, false).unwrap();
        assert_eq!(
            created.prepare_error.as_deref(),
            Some("Prepare script failed (exit 7):\nbroken")
        );
        assert!(Path::new(&created.worktree.path).exists());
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
        assert_eq!(
            manager.deletable_branch(&ws_delete.worktree.path).as_deref(),
            Some("delete-me")
        );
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
        sh(Path::new(&ws_switched.worktree.path), "git checkout -q -b branch-b");
        let archived = manager
            .archive_worktree_deleting_branch(&ws_switched.worktree.id, Some("branch-a"))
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
        assert_eq!(manager.deletable_branch(&forget_ws.worktree.path).as_deref(), Some("topic-a"));
        let archived = manager.archive_worktree(&forget_ws.worktree.id, true).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(!jj_local_bookmarks(&repo_path).contains(&"topic-a".to_owned()));

        let keep_ws = manager.create_worktree(&repo.id, "keep-me", None, false).unwrap();
        sh(Path::new(&keep_ws.worktree.path), "jj --quiet bookmark create topic-b -r @");
        let archived = manager.archive_worktree(&keep_ws.worktree.id, false).unwrap();
        assert_eq!(archived.branch_delete_error, None);
        assert!(jj_local_bookmarks(&repo_path).contains(&"topic-b".to_owned()));
    }
}
