//! Pull requests on GitHub: opening one for a worktree's work, pushing
//! more to it, and finding the one a branch already has.
//!
//! Everything here runs `git`, `jj` or `gh` and blocks.

pub(crate) use crate::time::{now_ms as pr_now_ms, parse_iso8601 as pr_parse_iso8601};
pub use host::{HostBranchState, read_branch_and_push_target as read_host_branch_and_push_target};
pub(crate) use review::{
    CheckState, ChecksRollup, Detail, DetailState, DiffSide, ListScope, ListedPr, LocalRepo,
    Mergeable, PendingReviewComment, ReviewEvent, ReviewerState, critique_comment_line,
    fetch_bare_detail, fetch_diff, fetch_head_oid, fetch_review_threads, gh as pr_gh,
    gh_error as pr_gh_error, invalid_comment_path, invalid_ref, is_commit_oid,
    parse_mergeable_fields, probe_rest_mergeable, search as pr_search, submit_pinned_review,
    summarize_checks, viewer_login,
};
pub(crate) use review_state::sanitize_part;
pub use understanding::{AgentContext, CancellableProcessRunner};
#[cfg(test)]
pub(crate) use understanding::{AgentInvocation, CommandRunner};
pub(crate) use understanding::{
    ReviewAgentKind, extract_json_object, run_process_cancellable, strip_nulls,
};
pub(crate) use unified_diff::{DiffFile, parse_unified_diff_raw};
pub mod blast_radius;
pub mod channel;
pub mod checks;
pub mod context;
pub mod detail;
pub mod host;
pub mod monitor;
pub mod review;
pub mod review_sessions;
pub mod review_state;
pub mod signals;
pub mod socket_server;
pub mod triage;
pub mod understanding;
pub mod unified_diff;
pub mod watch;

use std::path::{Path, PathBuf};

use crate::config::{AppConfig, PathResolver};
use crate::types::VcsType;
use crate::vcs::{Output, Tool, VcsError, detect_vcs_type};

/// The tools pull requests are made with, found as the config says.
#[derive(Clone, Debug)]
pub struct Tools {
    pub git: Tool,
    pub jj: Tool,
    pub gh: Tool,
}

impl Tools {
    pub fn new(config: &AppConfig, resolver: &PathResolver) -> Self {
        Self {
            git: Tool::new("git", config.git_path.clone(), resolver.clone()),
            jj: Tool::new("jj", config.jj_path.clone(), resolver.clone()),
            gh: Tool::new("gh", config.gh_path.clone(), resolver.clone()),
        }
    }

    pub(crate) fn has_git_uncommitted_changes(&self, worktree: &Path) -> Result<bool, VcsError> {
        crate::vcs::has_git_uncommitted_changes(&self.git, worktree)
    }
}

/// Run a tool and return what it printed, trimmed. A failure carries
/// what the tool said went wrong.
fn run(tool: &Tool, args: &[&str], cwd: &Path) -> Result<String, VcsError> {
    let output = tool.output(args, cwd)?;
    if output.code != 0 {
        let said = output.stderr.trim();
        return Err(VcsError::new(if said.is_empty() {
            format!(
                "Command failed: {}",
                args.iter()
                    .map(|arg| crate::redact::without_secrets_in_path(arg))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        } else {
            said.to_owned()
        }));
    }
    Ok(output.stdout.trim().to_owned())
}

/// An owner or repository name: letters, digits, `.`, `_`, `-`, not
/// starting with punctuation.
pub(super) fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(super) fn is_safe_slug(part: &str) -> bool {
    !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `owner/repo` in lower case, if `slug` is a repository's name. A
/// repository's name may start with `.`, as `.github` does.
pub fn repo_key(slug: &str) -> Option<String> {
    let (owner, repo) = slug.trim().split_once('/')?;
    (is_name(owner) && is_safe_slug(repo) && repo != "." && repo != "..")
        .then(|| format!("{owner}/{repo}").to_ascii_lowercase())
}

/// Extract a pull request's head repository owner and full `owner/repo` slug
/// (lower case) from `gh pr view`/`gh pr list` JSON.
///
/// Prefers `headRepository.nameWithOwner`, falling back to
/// `headRepositoryOwner.login` + `headRepository.name` for older `gh` versions
/// that do not include `nameWithOwner`. Returns `None` for the slug when GitHub
/// omits `headRepository` (for example, after a fork is deleted).
pub(super) fn parse_head_repo(raw: &serde_json::Value) -> (String, Option<String>) {
    let owner =
        raw["headRepositoryOwner"]["login"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let name_with_owner = raw["headRepository"]["nameWithOwner"].as_str().and_then(repo_key);
    let repo_name = raw["headRepository"]["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let head_repo = name_with_owner.or_else(|| {
        let owner = owner?;
        let name = repo_name?;
        repo_key(&format!("{owner}/{name}"))
    });
    let head_owner = owner
        .map(str::to_owned)
        .or_else(|| {
            head_repo.as_deref().and_then(|slug| slug.split_once('/').map(|(o, _)| o.to_owned()))
        })
        .unwrap_or_default();
    (head_owner, head_repo)
}

/// Whether `slug` is a valid `owner/repo` GitHub repository slug (each part
/// starts with an ASCII alphanumeric character and contains only ASCII
/// alphanumeric characters, `.`, `_`, or `-`). Rejects URLs, credentials,
/// leading dashes, whitespace, and extra path segments before passing to `gh`.
pub fn is_valid_repo_slug(slug: &str) -> bool {
    let Some((owner, repo)) = slug.split_once('/') else {
        return false;
    };
    let valid_part = |part: &str| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    valid_part(owner) && valid_part(repo)
}

/// `owner/repo` from a GitHub remote, in either spelling:
/// `git@github.com:owner/repo.git` or `https://github.com/owner/repo`.
/// `None` for a remote that is not on github.com.
pub fn parse_github_remote(remote: &str) -> Option<String> {
    let remote = remote.trim();
    if let Some(path) = remote.strip_prefix("git@github.com:") {
        if path.contains(':') {
            return None;
        }
        return Some(path.strip_suffix(".git").unwrap_or(path).to_owned());
    }
    let (_, rest) = remote.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (owner, repo) = (parts.next()?, parts.next()?);
    Some(format!("{owner}/{}", repo.strip_suffix(".git").unwrap_or(repo)))
}

/// Pick a bounded `GIT_DIR` value for `repo_path` so Git never walks up to an
/// enclosing repository (even when a parent path contains `:`, which splits
/// `GIT_CEILING_DIRECTORIES`). Returns `None` when `args` already names an
/// explicit `--git-dir`.
fn bounded_git_dir(args: &[&str], repo_path: &Path) -> Option<&'static str> {
    if args.iter().any(|arg| *arg == "--git-dir" || arg.starts_with("--git-dir=")) {
        return None;
    }
    if std::fs::symlink_metadata(repo_path.join(".git")).is_ok() {
        Some(".git")
    } else if repo_path.join("HEAD").is_file() && repo_path.join("objects").is_dir() {
        Some(".")
    } else {
        // Not a repository root: pinning `GIT_DIR=.git` fails closed instead of
        // walking up to an enclosing repository.
        Some(".git")
    }
}

/// Run `git` inside `repo_path` pinned to that directory's own Git metadata so
/// Git never silently discovers an enclosing repository.
pub(crate) fn run_git_bounded(
    git: &Tool,
    args: &[&str],
    repo_path: &Path,
) -> Result<Output, VcsError> {
    match bounded_git_dir(args, repo_path) {
        Some(git_dir) => git.output_with_env(args, repo_path, &[("GIT_DIR", git_dir)]),
        None => git.output(args, repo_path),
    }
}

/// Like [`run_git_bounded`], returning raw stdout bytes without lossy UTF-8
/// conversion.
pub(crate) fn run_git_bounded_raw(
    git: &Tool,
    args: &[&str],
    repo_path: &Path,
) -> Result<(i32, Vec<u8>, String), VcsError> {
    match bounded_git_dir(args, repo_path) {
        Some(git_dir) => git.output_raw_with_os_env_and_stdin(
            args,
            repo_path,
            &[("GIT_DIR", std::ffi::OsStr::new(git_dir))],
            None,
        ),
        None => git.output_raw_with_os_env_and_stdin(args, repo_path, &[], None),
    }
}

/// True when `repo_path` is a non-colocated Jujutsu repository (`.jj` without `.git`).
pub(crate) fn is_non_colocated_jj(repo_path: &Path) -> bool {
    detect_vcs_type(repo_path) == Ok(VcsType::Jj) && !repo_path.join(".git").exists()
}

/// For a non-colocated Jujutsu repository, return the path to its backing Git
/// store (`jj git root`). Returns `Ok(None)` for standard Git and colocated
/// Jujutsu repositories.
pub(crate) fn repo_git_dir(tools: &Tools, repo_path: &Path) -> Result<Option<PathBuf>, String> {
    if !is_non_colocated_jj(repo_path) {
        return Ok(None);
    }
    let output = tools
        .jj
        .output(&["--no-pager", "--color=never", "git", "root"], repo_path)
        .map_err(|error| format!("Could not locate Jujutsu Git store: {error}"))?;
    if output.code != 0 {
        let said = output.stderr.trim();
        return Err(if said.is_empty() {
            "Could not locate Jujutsu Git store (jj git root failed).".to_owned()
        } else {
            format!("Could not locate Jujutsu Git store: {said}")
        });
    }
    let trimmed = output.stdout.trim();
    if trimmed.is_empty() {
        return Err("Jujutsu repository has no backing Git store.".to_owned());
    }
    let path = PathBuf::from(trimmed);
    Ok(Some(if path.is_absolute() { path } else { repo_path.join(path) }))
}

/// List `(remote_name, url)` pairs for a Git or Jujutsu repository (colocated
/// or non-colocated).
pub fn list_repo_remotes(tools: &Tools, repo_path: &Path) -> Result<Vec<(String, String)>, String> {
    if is_non_colocated_jj(repo_path) {
        let output = tools
            .jj
            .output(&["--no-pager", "--color=never", "git", "remote", "list"], repo_path)
            .map_err(|error| format!("Could not list Jujutsu Git remotes: {error}"))?;
        if output.code != 0 {
            let said = output.stderr.trim();
            return Err(if said.is_empty() {
                "Could not list Jujutsu Git remotes.".to_owned()
            } else {
                format!("Could not list Jujutsu Git remotes: {said}")
            });
        }
        let mut remotes = Vec::new();
        for line in output.stdout.lines() {
            let mut parts = line.split_whitespace();
            let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
                continue;
            };
            if !remotes.iter().any(|(existing, _)| existing == name) {
                remotes.push((name.to_owned(), url.to_owned()));
            }
        }
        return Ok(remotes);
    }

    let output = run_git_bounded(&tools.git, &["remote", "-v"], repo_path)
        .map_err(|error| format!("Could not list git remotes: {error}"))?;
    if output.code != 0 {
        let said = output.stderr.trim();
        return Err(if said.is_empty() {
            "Could not list git remotes.".to_owned()
        } else {
            format!("Could not list git remotes: {said}")
        });
    }
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in output.stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let kind = parts.next();
        if kind == Some("(push)") && remotes.iter().any(|(existing, _)| existing == name) {
            continue;
        }
        if let Some(existing) = remotes.iter_mut().find(|(existing, _)| existing == name) {
            if kind == Some("(fetch)") {
                existing.1 = url.to_owned();
            }
        } else {
            remotes.push((name.to_owned(), url.to_owned()));
        }
    }
    Ok(remotes)
}

/// `owner/repo` of a repository's `origin`, supporting Git as well as colocated
/// and non-colocated Jujutsu repositories.
pub(crate) fn origin_slug_result(tools: &Tools, repo_path: &Path) -> Result<String, String> {
    let remotes = list_repo_remotes(tools, repo_path)?;
    let (_, remote_url) = remotes
        .into_iter()
        .find(|(name, _)| name == "origin")
        .ok_or_else(|| "Could not get git remote 'origin'.".to_owned())?;
    parse_github_remote(&remote_url).ok_or_else(|| {
        format!(
            "Could not parse GitHub remote from '{}'",
            crate::host_worktrees::shown_address(&remote_url)
        )
    })
}

/// `owner/repo` of a repository's `origin`.
pub fn origin_slug(tools: &Tools, repo_path: &Path) -> Option<String> {
    origin_slug_result(tools, repo_path).ok()
}

/// `owner/repo` of a repository's `origin`.
fn origin(tools: &Tools, repo_path: &Path) -> Result<String, VcsError> {
    origin_slug_result(tools, repo_path).map_err(VcsError::new)
}

/// The `gh` arguments that show a branch's pull request as JSON. Most
/// branches are simply named; one that `gh pr view` would take for
/// something else (`123` is pull request 123, `-x` an option) is looked
/// up as the head of a pull request instead. Either way the answer is one
/// object, or nothing.
pub(crate) fn view_by_branch<'a>(
    branch: &'a str,
    owner_repo: &'a str,
    fields: &'a str,
) -> Vec<String> {
    let ambiguous = branch.starts_with('-')
        || branch.chars().all(|c| c.is_ascii_digit())
        || branch.contains("://");
    let arguments: Vec<String> = if ambiguous {
        vec![
            "pr".into(),
            "list".into(),
            format!("--head={branch}"),
            "--state=all".into(),
            "--limit=1".into(),
            "--repo".into(),
            owner_repo.into(),
            "--json".into(),
            fields.into(),
            // One object, as `pr view` gives; nothing when there is none.
            "--jq".into(),
            ".[0] // empty".into(),
        ]
    } else {
        vec![
            "pr".into(),
            "view".into(),
            branch.into(),
            "--repo".into(),
            owner_repo.into(),
            "--json".into(),
            fields.into(),
        ]
    };
    arguments
}

/// Metadata returned by a single branch pull-request lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookedUpPr {
    pub url: String,
    pub head_ref_name: String,
    pub is_cross_repository: bool,
    pub head_owner: String,
    pub head_repo: Option<String>,
}

/// Look up the pull request `branch` has in `owner_repo`, together with its
/// head repository metadata in one `gh` call so callers validate the exact PR
/// they open.
pub fn lookup_pr_in(
    tools: &Tools,
    owner_repo: &str,
    branch: &str,
    cwd: &Path,
) -> Result<LookedUpPr, String> {
    let fields = "url,headRefName,headRepositoryOwner,headRepository,isCrossRepository";
    let args = view_by_branch(branch, owner_repo, fields);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = tools
        .gh
        .output(&arg_refs, cwd)
        .map_err(|_| "gh CLI not found. Install it with: brew install gh".to_owned())?;
    if output.code != 0 {
        let said = output.stderr.trim();
        return Err(if said.is_empty() { "No pull request found for this branch." } else { said }
            .to_owned());
    }
    if output.stdout.trim().is_empty() {
        return Err("No pull request found for this branch.".to_owned());
    }
    let parsed = serde_json::from_str::<serde_json::Value>(&output.stdout)
        .map_err(|_| "Could not read this branch's pull request from GitHub.".to_owned())?;
    let url = parsed
        .get("url")
        .and_then(|url| url.as_str())
        .and_then(checks::safe_http_url)
        .ok_or_else(|| "Could not read this branch's pull request from GitHub.".to_owned())?
        .to_owned();
    let (head_owner, head_repo) = parse_head_repo(&parsed);
    Ok(LookedUpPr {
        url,
        head_ref_name: parsed["headRefName"].as_str().unwrap_or_default().to_owned(),
        is_cross_repository: parsed["isCrossRepository"].as_bool().unwrap_or(false),
        head_owner,
        head_repo,
    })
}

/// Look up the pull request `branch` has in `repo_path`'s `origin`, returning
/// `(origin_slug, pr)` from a single `gh` call.
pub fn lookup_pr(
    tools: &Tools,
    repo_path: &Path,
    branch: &str,
) -> Result<(String, LookedUpPr), String> {
    let owner_repo = origin_slug_result(tools, repo_path)?;
    let pr = lookup_pr_in(tools, &owner_repo, branch, repo_path)?;
    Ok((owner_repo, pr))
}

/// The address of the pull request a branch has, or why there is none
/// to give, in words for the user.
pub fn lookup_pr_url(tools: &Tools, repo_path: &Path, branch: &str) -> Result<String, String> {
    let owner_repo = origin_slug_result(tools, repo_path)?;
    lookup_pr_url_in(tools, &owner_repo, branch, repo_path)
}

/// The address of the pull request `branch` has in `owner_repo`, asked
/// with `gh` run in `cwd`, which need not be a checkout.
pub fn lookup_pr_url_in(
    tools: &Tools,
    owner_repo: &str,
    branch: &str,
    cwd: &Path,
) -> Result<String, String> {
    let repo_path = cwd;
    let output = tools
        .gh
        .output(
            &view_by_branch(branch, owner_repo, "url")
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            repo_path,
        )
        .map_err(|_| "gh CLI not found. Install it with: brew install gh".to_owned())?;
    if output.code != 0 {
        let said = output.stderr.trim();
        return Err(if said.is_empty() { "No pull request found for this branch." } else { said }
            .to_owned());
    }
    serde_json::from_str::<serde_json::Value>(&output.stdout)
        .ok()
        .and_then(|parsed| parsed.get("url")?.as_str().map(str::to_owned))
        .ok_or_else(|| "Could not parse PR URL from GitHub CLI output.".to_owned())
}

/// What a new pull request starts out saying.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Defaults {
    pub title: String,
    pub body: String,
    /// jj: the bookmark the pull request is opened from, if the change has one.
    pub bookmark_name: Option<String>,
}

/// The revision a jj workspace's work is in: the working copy, or its
/// parent when the working copy is still empty.
fn jj_revision(tools: &Tools, worktree: &Path) -> Result<&'static str, VcsError> {
    let empty = run(&tools.jj, &["log", "-r", "@", "--no-graph", "-T", "empty"], worktree)?;
    Ok(if empty == "true" { "@-" } else { "@" })
}

/// The title and body a pull request for this worktree would start with.
/// git: the last commit's subject and body. jj: the change's bookmark as
/// words, and its description.
pub fn default_title_and_body(
    tools: &Tools,
    worktree: &Path,
    vcs: VcsType,
) -> Result<Defaults, VcsError> {
    match vcs {
        VcsType::Jj => {
            let revision = jj_revision(tools, worktree)?;
            let bookmarks = run(
                &tools.jj,
                &["log", "-r", revision, "--no-graph", "-T", "bookmarks"],
                worktree,
            )?;
            // A bookmark that is ahead of its remote is listed with a `*`.
            let bookmark_name = bookmarks
                .split_whitespace()
                .map(|name| name.trim_end_matches('*'))
                .find(|name| !matches!(*name, "main" | "master"))
                .map(str::to_owned);
            let title = bookmark_name.as_deref().unwrap_or_default().replace(['-', '_'], " ");
            let body = run(
                &tools.jj,
                &["log", "-r", revision, "--no-graph", "-T", "description"],
                worktree,
            )?;
            Ok(Defaults { title, body, bookmark_name })
        }
        VcsType::Git => Ok(Defaults {
            title: run(&tools.git, &["log", "--format=%s", "-1"], worktree)?,
            body: run(&tools.git, &["log", "--format=%b", "-1"], worktree)?,
            bookmark_name: None,
        }),
    }
}

/// The branch (git) or bookmark (jj) the worktree's work is on, which is
/// what its pull request is opened from. `None` with a detached HEAD or
/// a change that has no bookmark.
pub fn current_head(tools: &Tools, worktree: &Path, vcs: VcsType) -> Option<String> {
    current_head_checked(tools, worktree, vcs).ok().flatten()
}

/// Like [`current_head`], but distinguishes a confirmed detached HEAD /
/// bookmarkless change (`Ok(None)`) from a tool error (`Err`).
pub fn current_head_checked(
    tools: &Tools,
    worktree: &Path,
    vcs: VcsType,
) -> Result<Option<String>, String> {
    match vcs {
        VcsType::Jj => {
            default_title_and_body(tools, worktree, vcs).map(|d| d.bookmark_name).map_err(|e| e.0)
        }
        VcsType::Git => run(&tools.git, &["rev-parse", "--abbrev-ref", "HEAD"], worktree)
            .map(|branch| (!branch.is_empty() && branch != "HEAD").then_some(branch))
            .map_err(|e| e.0),
    }
}

/// Push the worktree's work to `origin`: the jj bookmark, moved to the
/// work first, or git's current branch.
fn push(
    tools: &Tools,
    worktree: &Path,
    vcs: VcsType,
    bookmark: Option<&str>,
) -> Result<(), VcsError> {
    match (vcs, bookmark) {
        (VcsType::Jj, Some(bookmark)) => {
            let revision = jj_revision(tools, worktree)?;
            run(&tools.jj, &["bookmark", "set", bookmark, "-r", revision], worktree)?;
            // Tracking is needed once; a bookmark the remote does not have
            // yet cannot be tracked and need not be.
            let tracked =
                run(&tools.jj, &["bookmark", "track", &format!("{bookmark}@origin")], worktree);
            if let Err(error) = tracked {
                let said = error.0.to_lowercase();
                let harmless =
                    ["already tracked", "no such", "not found", "doesn't exist", "no matching"];
                if !harmless.iter().any(|phrase| said.contains(phrase)) {
                    return Err(error);
                }
            }
            run(&tools.jj, &["git", "push", "-b", bookmark], worktree).map(|_| ())
        }
        _ => run(&tools.git, &["push", "-u", "origin", "HEAD"], worktree).map(|_| ()),
    }
}

/// What a pull request is opened with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPr {
    pub title: String,
    pub body: String,
    pub draft: bool,
    /// jj: the bookmark to open it from.
    pub bookmark_name: Option<String>,
}

/// Push the work and open a pull request for it. Returns its address.
pub fn open_pr(
    tools: &Tools,
    worktree: &Path,
    repo_path: &Path,
    vcs: VcsType,
    new: &NewPr,
) -> Result<String, VcsError> {
    let bookmark = new.bookmark_name.as_deref().filter(|_| vcs == VcsType::Jj);
    // Resolve the target GitHub repository before pushing so a missing or
    // non-GitHub origin fails before mutating the remote, and non-colocated
    // Jujutsu repos resolve through `jj git remote list` rather than climbing
    // into an enclosing Git repository.
    let owner_repo = origin(tools, repo_path)?;
    let head = match bookmark {
        Some(bookmark) => bookmark.to_owned(),
        None => run(&tools.git, &["rev-parse", "--abbrev-ref", "HEAD"], worktree)?,
    };
    push(tools, worktree, vcs, bookmark)?;
    create_on_github(tools, &owner_repo, &head, new, repo_path)
}

/// Ask GitHub for a pull request from `head`, already pushed, in
/// `owner_repo`, with `gh` run in `cwd`. Returns its address.
pub(crate) fn create_on_github(
    tools: &Tools,
    owner_repo: &str,
    head: &str,
    new: &NewPr,
    cwd: &Path,
) -> Result<String, VcsError> {
    let mut args = vec!["pr", "create"];
    if new.draft {
        args.push("--draft");
    }
    args.extend(["--repo", owner_repo, "--head", head, "--title", &new.title, "--body", &new.body]);
    run(&tools.gh, &args, cwd)
}

/// The remote a Git branch is configured to push to: `branch.<name>.pushRemote`,
/// `remote.pushDefault`, or `branch.<name>.remote` when tracking the same branch
/// name on that remote.
fn git_configured_push_remote(tools: &Tools, worktree: &Path) -> Option<String> {
    let branch = current_head(tools, worktree, VcsType::Git)?;
    let get = |key: &str| {
        run(&tools.git, &["config", "--get", key], worktree)
            .ok()
            .filter(|v| !v.is_empty() && !v.starts_with('-'))
    };
    if let Some(remote) = get(&format!("branch.{branch}.pushRemote")) {
        return Some(remote);
    }
    if let Some(remote) = get("remote.pushDefault") {
        return Some(remote);
    }
    let merge = get(&format!("branch.{branch}.merge"));
    if merge.as_deref().and_then(|m| m.strip_prefix("refs/heads/")) == Some(branch.as_str())
        && let Some(remote) = get(&format!("branch.{branch}.remote")).filter(|r| r != ".")
    {
        return Some(remote);
    }
    None
}

/// Push more work to the pull request the worktree already has.
pub fn update_pr(
    tools: &Tools,
    worktree: &Path,
    vcs: VcsType,
    bookmark_name: Option<&str>,
) -> Result<(), VcsError> {
    if vcs == VcsType::Git
        && let Some(remote) = git_configured_push_remote(tools, worktree)
    {
        return run(&tools.git, &["push", &remote, "HEAD"], worktree).map(|_| ());
    }
    push(tools, worktree, vcs, bookmark_name.filter(|_| vcs == VcsType::Jj))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;

    #[test]
    fn github_remotes_are_read_in_either_spelling() {
        let parse = |remote: &str| parse_github_remote(remote);
        let expected = Some("owner/repo".to_owned());
        assert_eq!(parse("git@github.com:owner/repo.git"), expected);
        assert_eq!(parse("git@github.com:owner/repo\n"), expected);
        assert_eq!(parse("https://github.com/owner/repo.git"), expected);
        assert_eq!(parse("https://github.com/owner/repo/"), expected);
        assert_eq!(parse("https://user:token@github.com/owner/repo"), expected);
        assert_eq!(parse("ssh://git@github.com:22/owner/repo.git"), expected);
        assert_eq!(parse("https://GitHub.com/owner/repo/pull/3?x=1"), expected);
        assert_eq!(parse("https://gitlab.com/owner/repo.git"), None);
        assert_eq!(parse("git@gitlab.com:owner/repo.git"), None);
        assert_eq!(parse("https://github.com/owner"), None);
        assert_eq!(parse("git@github.com:a:b"), None);
        assert_eq!(parse("/local/path/repo.git"), None);
        assert_eq!(parse(""), None);
    }

    /// A git repository with a GitHub-looking `origin` that is really a
    /// bare repository next to it, and a stand-in for `gh` that records
    /// how it was called.
    struct Fixture {
        dir: tempfile::TempDir,
        tools: Tools,
    }

    impl Fixture {
        fn new(gh_script: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = &dir.path().to_path_buf();
            let gh = root.join("gh");
            let log = root.join("gh.log");
            let script =
                format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n{gh_script}\n", log.display());
            std::fs::write(&gh, script).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let config = AppConfig {
                gh_path: Some(gh.to_string_lossy().into_owned()),
                ..Default::default()
            };
            let fixture = Self { tools: Tools::new(&config, &PathResolver::default()), dir };

            let bare = root.join("origin.git");
            fixture.git(root, &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()]);
            let work = fixture.work();
            std::fs::create_dir_all(&work).unwrap();
            fixture.git(&work, &["init", "-q", "-b", "main"]);
            for (key, value) in [
                ("user.name", "Tester"),
                ("user.email", "t@example.com"),
                ("commit.gpgsign", "false"),
            ] {
                fixture.git(&work, &["config", key, value]);
            }
            // The address says GitHub; pushes go to the bare repository.
            fixture.git(&work, &["remote", "add", "origin", "https://github.com/owner/repo.git"]);
            fixture.git(&work, &["remote", "set-url", "--push", "origin", &bare.to_string_lossy()]);
            fixture
        }

        fn work(&self) -> PathBuf {
            self.dir.path().join("work")
        }

        fn git(&self, cwd: &Path, args: &[&str]) -> String {
            let done = Command::new("git").args(args).current_dir(cwd).output().unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).trim().to_owned()
        }

        fn commit(&self, file: &str, message: &str) {
            std::fs::write(self.work().join(file), message).unwrap();
            self.git(&self.work(), &["add", "-A"]);
            self.git(&self.work(), &["commit", "-q", "-m", message]);
        }

        /// The arguments `gh` was last run with.
        fn gh_args(&self) -> Vec<String> {
            let log = std::fs::read_to_string(self.dir.path().join("gh.log")).unwrap_or_default();
            log.lines().map(str::to_owned).collect()
        }
    }

    #[test]
    fn a_git_pull_request_is_pushed_and_opened() {
        let fixture = Fixture::new("echo https://github.com/owner/repo/pull/7");
        let work = fixture.work();
        fixture.commit("a.txt", "base");
        fixture.git(&work, &["checkout", "-q", "-b", "feature/login"]);
        fixture.commit("b.txt", "Fix the login\n\nIt failed on empty passwords.\nNow it does not.");

        let defaults = default_title_and_body(&fixture.tools, &work, VcsType::Git).unwrap();
        assert_eq!(
            defaults,
            Defaults {
                title: "Fix the login".into(),
                body: "It failed on empty passwords.\nNow it does not.".into(),
                bookmark_name: None,
            }
        );

        let new = NewPr {
            title: "Fix the login".into(),
            body: "Why.\n\nHow.".into(),
            draft: true,
            bookmark_name: None,
        };
        let url = open_pr(&fixture.tools, &work, &work, VcsType::Git, &new).unwrap();
        assert_eq!(url, "https://github.com/owner/repo/pull/7");
        assert_eq!(
            fixture.gh_args(),
            [
                "pr",
                "create",
                "--draft",
                "--repo",
                "owner/repo",
                "--head",
                "feature/login",
                "--title",
                "Fix the login",
                "--body",
                "Why.",
                "",
                "How."
            ]
        );
        // The branch was pushed before the pull request was asked for.
        let pushed = |branch: &str| {
            fixture.git(&fixture.dir.path().join("origin.git"), &["rev-parse", branch])
        };
        assert_eq!(pushed("feature/login"), fixture.git(&work, &["rev-parse", "HEAD"]));

        assert_eq!(
            current_head(&fixture.tools, &work, VcsType::Git).as_deref(),
            Some("feature/login")
        );
        // More work is pushed to the same branch.
        fixture.commit("c.txt", "More");
        update_pr(&fixture.tools, &work, VcsType::Git, None).unwrap();
        assert_eq!(pushed("feature/login"), fixture.git(&work, &["rev-parse", "HEAD"]));

        // When a branch is configured to push to a fork, update_pr pushes to that
        // fork rather than origin and preserves the branch's existing upstream.
        let fork_bare = fixture.dir.path().join("fork.git");
        fixture.git(
            fixture.dir.path(),
            &["init", "-q", "--bare", "-b", "main", &fork_bare.to_string_lossy()],
        );
        fixture.git(&work, &["remote", "add", "fork", &fork_bare.to_string_lossy()]);
        fixture.git(&work, &["config", "branch.feature/login.pushRemote", "fork"]);
        let origin_before = pushed("feature/login");
        fixture.commit("d.txt", "Fork commit");
        update_pr(&fixture.tools, &work, VcsType::Git, None).unwrap();
        assert_eq!(
            fixture.git(&fork_bare, &["rev-parse", "feature/login"]),
            fixture.git(&work, &["rev-parse", "HEAD"]),
            "update_pr should push to configured pushRemote"
        );
        assert_eq!(pushed("feature/login"), origin_before, "origin must not be updated");
        fixture.git(&work, &["config", "--unset", "branch.feature/login.pushRemote"]);

        // Not a draft: no flag.
        let ready = NewPr { draft: false, ..new };
        open_pr(&fixture.tools, &work, &work, VcsType::Git, &ready).unwrap();
        assert_eq!(fixture.gh_args()[..3], ["pr", "create", "--repo"]);
    }

    #[test]
    fn failures_say_what_went_wrong() {
        let fixture = Fixture::new("echo 'a pull request already exists' >&2; exit 1");
        let work = fixture.work();
        fixture.commit("a.txt", "base");
        let new =
            NewPr { title: "T".into(), body: String::new(), draft: true, bookmark_name: None };
        let error = open_pr(&fixture.tools, &work, &work, VcsType::Git, &new).unwrap_err();
        assert_eq!(error.0, "a pull request already exists");
        assert_eq!(
            lookup_pr_url(&fixture.tools, &work, "main").unwrap_err(),
            "a pull request already exists"
        );

        // A remote that is not GitHub.
        fixture.git(&work, &["remote", "set-url", "origin", "https://example.com/owner/repo.git"]);
        let error = open_pr(&fixture.tools, &work, &work, VcsType::Git, &new).unwrap_err();
        assert_eq!(
            error.0,
            "Could not parse GitHub remote from 'https://example.com/owner/repo.git'"
        );
        assert!(
            lookup_pr_url(&fixture.tools, &work, "main")
                .unwrap_err()
                .starts_with("Could not parse GitHub remote")
        );
        // No remote at all.
        fixture.git(&work, &["remote", "remove", "origin"]);
        assert!(
            lookup_pr_url(&fixture.tools, &work, "main")
                .unwrap_err()
                .starts_with("Could not get git remote")
        );
    }

    #[test]
    fn a_branchs_pull_request_is_looked_up() {
        let fixture = Fixture::new("echo '{\"url\": \"https://github.com/owner/repo/pull/12\"}'");
        let work = fixture.work();
        assert_eq!(
            lookup_pr_url(&fixture.tools, &work, "feature/x").unwrap(),
            "https://github.com/owner/repo/pull/12"
        );
        assert_eq!(
            fixture.gh_args(),
            ["pr", "view", "feature/x", "--repo", "owner/repo", "--json", "url"]
        );

        let silent = Fixture::new("exit 1");
        assert_eq!(
            lookup_pr_url(&silent.tools, &silent.work(), "x").unwrap_err(),
            "No pull request found for this branch."
        );
        let garbled = Fixture::new("echo not json");
        assert_eq!(
            lookup_pr_url(&garbled.tools, &garbled.work(), "x").unwrap_err(),
            "Could not parse PR URL from GitHub CLI output."
        );
    }

    #[test]
    fn a_jj_pull_request_goes_out_from_its_bookmark() {
        if PathResolver::default().resolve("jj", None).is_err() {
            eprintln!("skipped: jj is not installed");
            return;
        }
        let fixture = Fixture::new("echo https://github.com/owner/repo/pull/8");
        let work = fixture.work();
        let jj = |args: &[&str]| {
            let done = Command::new("jj")
                .args(args)
                .current_dir(&work)
                .env("JJ_USER", "Tester")
                .env("JJ_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        fixture.commit("a.txt", "base");
        fixture.git(&work, &["push", "-q", "-u", "origin", "main"]);
        jj(&["git", "init", "--colocate"]);
        std::fs::write(work.join("b.txt"), "work").unwrap();
        jj(&["describe", "-m", "Add the feature\n\nBecause."]);
        jj(&["bookmark", "create", "add_the-feature", "-r", "@"]);

        let defaults = default_title_and_body(&fixture.tools, &work, VcsType::Jj).unwrap();
        assert_eq!(defaults.bookmark_name.as_deref(), Some("add_the-feature"));
        assert_eq!(defaults.title, "add the feature");
        assert_eq!(defaults.body, "Add the feature\n\nBecause.");

        // A new, empty change on top: the work is its parent.
        jj(&["new"]);
        assert_eq!(default_title_and_body(&fixture.tools, &work, VcsType::Jj).unwrap(), defaults);

        let new = NewPr {
            title: "Add the feature".into(),
            body: "Because.".into(),
            draft: false,
            bookmark_name: defaults.bookmark_name,
        };
        let url = open_pr(&fixture.tools, &work, &work, VcsType::Jj, &new).unwrap();
        assert_eq!(url, "https://github.com/owner/repo/pull/8");
        assert_eq!(
            fixture.gh_args(),
            [
                "pr",
                "create",
                "--repo",
                "owner/repo",
                "--head",
                "add_the-feature",
                "--title",
                "Add the feature",
                "--body",
                "Because."
            ]
        );
        let bare = fixture.dir.path().join("origin.git");
        assert!(
            !fixture.git(&bare, &["rev-parse", "add_the-feature"]).is_empty(),
            "the bookmark was pushed"
        );
        update_pr(&fixture.tools, &work, VcsType::Jj, Some("add_the-feature")).unwrap();
    }
}
