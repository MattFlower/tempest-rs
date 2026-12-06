//! Local diff comments: persistence (`diff-comments.json`), recipient agent
//! discovery, sending batches through `tempest-control` (or starting a new
//! agent tab), and dispatching the diff-comment commands.

use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path};
use std::sync::Arc;

use gpui_kit::{Context, Window};
use tempest_core::browser::pick::{Candidate, default_target};
use tempest_core::config::{PathResolver, write_atomic};
use tempest_core::diff;
use tempest_core::diff_comments::{
    ContainedFileRead, DiffComment, DiffCommentStore, ReconciledComment, SubmittedComment,
    format_comments_prompt, read_contained_regular_file, reconcile_file_comments,
};
use tempest_core::files::infer_language;
use tempest_core::hosts;
use tempest_core::pane::{PaneNode, PaneTab, default_worktree_tab};
use tempest_core::time::now_ms;
use tempest_core::types::{PaneTabKind, VcsType};
use tempest_core::vcs::Tool;
use tempest_core::vcs::git_changes::{FileDiff, GitHost as _};
use tempest_core::vcs::jj_changes::exact_file;
use tempest_history::insights::service::{AgentKind, Request as InsightsRequest};

use super::core::AppCore;
use super::{AppView, SessionWrite};
use crate::browser_view::PickAgent;
use crate::diff_comments_ui::{
    CommentRecipient, DiffCommentAction, MAX_SESSION_DIFF_BYTES, SessionScopeSource,
    agent_kind_label, load_session_file_diff, parse_session_scope_key,
};
use crate::host_fs::{HostFs, RemoteGit};

/// A batch of comments waiting for a newly launched agent tab to start and
/// receive its initial prompt before being marked Sent.
pub(super) struct PendingLaunchComments {
    pub worktree: String,
    pub submitted: Vec<SubmittedComment>,
    pub recipient_label: String,
    pub started: bool,
}

struct ReconcileEnv {
    worktree: String,
    vcs_type: VcsType,
    git_path: Option<String>,
    jj_path: Option<String>,
    remote_client: Option<tempest_hc::HcClient>,
    session_source: SessionScopeSource,
}

fn validate_safe_rel_path(rel_path: &str) -> Result<(), String> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err("Invalid file path.".to_owned());
    }
    let mut has_component = false;
    for component in Path::new(rel_path).components() {
        match component {
            Component::Normal(_) => has_component = true,
            _ => return Err(format!("Path '{rel_path}' escapes the worktree.")),
        }
    }
    if !has_component {
        return Err("Invalid file path.".to_owned());
    }
    Ok(())
}

/// Match ONLY missing-path errors inside an already-verified tree/index — never
/// `"invalid object name"` (which indicates a missing historical commit/ref).
fn is_git_missing_path_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("exists on disk, but not in")
        || lower.contains("does not exist in")
        || lower.contains("path '")
}

fn git_rev_exists(tool: &Tool, worktree: &Path, spec: &str) -> Result<bool, String> {
    let out = tool
        .output_bounded(&["rev-parse", "--verify", "--quiet", spec], worktree, 4096)
        .map_err(|e| e.0)?;
    Ok(out.code == 0)
}

fn git_is_unborn_head(tool: &Tool, worktree: &Path) -> Result<bool, String> {
    if git_rev_exists(tool, worktree, "HEAD^{tree}")? {
        return Ok(false);
    }
    let sym = tool
        .output_bounded(&["symbolic-ref", "--quiet", "HEAD"], worktree, 4096)
        .map_err(|e| e.0)?;
    Ok(sym.code == 0)
}

/// Inspect the raw commit object headers (`git cat-file commit <hash>`) so a
/// shallow-clone boundary commit (which still declares `parent <sha>` headers
/// even when the parent object is not fetched locally) is never mistaken for a
/// genuine root commit (which has zero `parent` headers).
fn first_parent_from_raw_commit(raw_commit: &str) -> Option<String> {
    for line in raw_commit.lines() {
        if line.is_empty() {
            break;
        }
        if let Some(parent) = line.strip_prefix("parent ") {
            let trimmed = parent.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn git_raw_commit_first_parent(
    tool: &Tool,
    worktree: &Path,
    hash: &str,
) -> Result<Option<String>, String> {
    let out = tool
        .output_bounded(&["cat-file", "commit", hash], worktree, 256 * 1024)
        .map_err(|e| e.0)?;
    if out.code != 0 {
        return Err(format!("Commit '{hash}' does not exist in this repository."));
    }
    Ok(first_parent_from_raw_commit(&out.stdout))
}

fn remote_git_raw_commit_first_parent(
    remote: &RemoteGit,
    hash: &str,
) -> Result<Option<String>, String> {
    let out = remote.run_git(&["cat-file", "commit", hash]).map_err(|e| e.0)?;
    if out.code != 0 {
        return Err(format!("Commit '{hash}' does not exist in this repository."));
    }
    Ok(first_parent_from_raw_commit(&out.stdout))
}

fn git_show_bounded(
    tool: &Tool,
    worktree: &Path,
    spec: &str,
    max_bytes: u64,
) -> Result<Option<String>, String> {
    let out = tool.output_bounded(&["show", spec], worktree, max_bytes).map_err(|e| e.0)?;
    if out.code == 0 {
        return Ok(Some(out.stdout));
    }
    let stderr = out.stderr.trim();
    if is_git_missing_path_error(stderr) {
        return Ok(None);
    }
    Err(if stderr.is_empty() { format!("git show {spec} failed.") } else { stderr.to_owned() })
}

fn remote_git_rev_exists(remote: &RemoteGit, spec: &str) -> Result<bool, String> {
    let out = remote.run_git(&["rev-parse", "--verify", "--quiet", spec]).map_err(|e| e.0)?;
    Ok(out.code == 0)
}

fn remote_git_is_unborn_head(remote: &RemoteGit) -> Result<bool, String> {
    if remote_git_rev_exists(remote, "HEAD^{tree}")? {
        return Ok(false);
    }
    let sym = remote.run_git(&["symbolic-ref", "--quiet", "HEAD"]).map_err(|e| e.0)?;
    Ok(sym.code == 0)
}

fn remote_git_show_bounded(
    remote: &RemoteGit,
    spec: &str,
    max_bytes: u64,
) -> Result<Option<String>, String> {
    let out = remote.run_git(&["show", spec]).map_err(|e| e.0)?;
    if out.code == 0 {
        if out.stdout.len() as u64 > max_bytes {
            return Err(format!("File content exceeds {} MB limit.", max_bytes / (1024 * 1024)));
        }
        return Ok(Some(out.stdout));
    }
    let stderr = out.stderr.trim();
    if is_git_missing_path_error(stderr) {
        return Ok(None);
    }
    Err(if stderr.is_empty() { format!("git show {spec} failed.") } else { stderr.to_owned() })
}

fn jj_show_bounded(
    tool: &Tool,
    worktree: &Path,
    revision: &str,
    file_path: &str,
    max_bytes: u64,
) -> Result<String, String> {
    let out = tool
        .output_bounded(
            &["file", "show", "-r", revision, "--", &exact_file(file_path)],
            worktree,
            max_bytes,
        )
        .map_err(|e| e.0)?;
    if out.code == 0 {
        return Ok(out.stdout);
    }
    let stderr = out.stderr.trim();
    if stderr.contains("No such path") {
        return Ok(String::new());
    }
    Err(if stderr.is_empty() {
        format!("Could not read {file_path} at {revision}.")
    } else {
        stderr.to_owned()
    })
}

/// Safely load both sides of a Git file diff on a remote SSH host using
/// descriptor-relative contained working reads, bounded blob reads, and raw
/// commit parent verification (shared by diff preview and pre-send validation).
pub(crate) fn load_checked_git_file_diff_remote(
    remote: &RemoteGit,
    scope_key: &str,
    file_path: &str,
) -> Result<FileDiff, String> {
    validate_safe_rel_path(file_path)?;
    let (original, modified) = if scope_key == "working" {
        let host_fs = HostFs::new(remote.client(), remote.machine());
        let modified = match host_fs.read_contained_regular_file(
            remote.worktree(),
            file_path,
            MAX_SESSION_DIFF_BYTES,
        )? {
            ContainedFileRead::Contents(text) => text,
            ContainedFileRead::NotFound => String::new(),
        };
        let original = match remote_git_show_bounded(
            remote,
            &format!(":{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )? {
            Some(text) => text,
            None => {
                if remote_git_rev_exists(remote, "HEAD^{tree}")? {
                    remote_git_show_bounded(
                        remote,
                        &format!("HEAD:{file_path}"),
                        MAX_SESSION_DIFF_BYTES,
                    )?
                    .unwrap_or_default()
                } else if remote_git_is_unborn_head(remote)? {
                    String::new()
                } else {
                    return Err("Remote repository HEAD is unavailable.".to_owned());
                }
            }
        };
        (original, modified)
    } else if scope_key == "staged" {
        let original = if remote_git_rev_exists(remote, "HEAD^{tree}")? {
            match remote_git_show_bounded(
                remote,
                &format!("HEAD:{file_path}"),
                MAX_SESSION_DIFF_BYTES,
            )? {
                Some(text) => text,
                None => {
                    let status = tempest_core::vcs::git_changes::GitChanges::on_host(remote)
                        .status()
                        .map_err(|e| e.0)?;
                    let rename_old = status
                        .files
                        .into_iter()
                        .find(|f| f.staged && f.path == file_path)
                        .and_then(|f| f.old_path);
                    if let Some(old) = rename_old
                        && validate_safe_rel_path(&old).is_ok()
                    {
                        remote_git_show_bounded(
                            remote,
                            &format!("HEAD:{old}"),
                            MAX_SESSION_DIFF_BYTES,
                        )?
                        .unwrap_or_default()
                    } else {
                        String::new()
                    }
                }
            }
        } else if remote_git_is_unborn_head(remote)? {
            String::new()
        } else {
            return Err("Remote repository HEAD is unavailable.".to_owned());
        };
        let modified =
            remote_git_show_bounded(remote, &format!(":{file_path}"), MAX_SESSION_DIFF_BYTES)?
                .unwrap_or_default();
        (original, modified)
    } else if scope_key == "since-trunk" {
        let base = match remote.run_git(&["rev-parse", "--verify", "main"]) {
            Ok(out) if out.code == 0 => "main",
            Ok(_) => "master",
            Err(e) => return Err(e.0),
        };
        let merge_base = remote.run_git(&["merge-base", "HEAD", base]).map_err(|e| e.0)?;
        if merge_base.code != 0 {
            let err = merge_base.stderr.trim();
            return Err(if err.is_empty() {
                format!("Could not find merge-base with {base}.")
            } else {
                err.to_owned()
            });
        }
        let merge_base = merge_base.stdout.trim();
        let original = remote_git_show_bounded(
            remote,
            &format!("{merge_base}:{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )?
        .unwrap_or_default();
        let modified =
            remote_git_show_bounded(remote, &format!("HEAD:{file_path}"), MAX_SESSION_DIFF_BYTES)?
                .unwrap_or_default();
        (original, modified)
    } else if let Some(hash) = scope_key.strip_prefix("commit:")
        && !hash.is_empty()
    {
        let parent_hash = remote_git_raw_commit_first_parent(remote, hash)?;
        let original = match parent_hash {
            None => String::new(),
            Some(parent) => {
                if !remote_git_rev_exists(remote, &format!("{parent}^{{tree}}"))? {
                    return Err(format!(
                        "Parent commit of '{hash}' is unavailable (shallow history)."
                    ));
                }
                remote_git_show_bounded(
                    remote,
                    &format!("{parent}:{file_path}"),
                    MAX_SESSION_DIFF_BYTES,
                )?
                .unwrap_or_default()
            }
        };
        let modified = remote_git_show_bounded(
            remote,
            &format!("{hash}:{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )?
        .unwrap_or_default();
        (original, modified)
    } else {
        return Err(format!("Unsupported comment scope '{scope_key}' for remote worktree."));
    };
    Ok(FileDiff {
        original_content: original,
        modified_content: modified,
        file_path: file_path.to_owned(),
        language: infer_language(file_path),
    })
}

/// Safely load both sides of a local Git file diff using fd-anchored contained
/// working reads, bounded `git show` reads, and raw commit parent verification
/// (shared by diff preview / tray jumps and pre-send validation).
pub(crate) fn load_checked_git_file_diff_local(
    git_tool: &Tool,
    worktree_path: &Path,
    scope_key: &str,
    file_path: &str,
) -> Result<FileDiff, String> {
    validate_safe_rel_path(file_path)?;
    let (original, modified) = if scope_key == "working" {
        let modified =
            match read_contained_regular_file(worktree_path, file_path, MAX_SESSION_DIFF_BYTES)? {
                ContainedFileRead::Contents(text) => text,
                ContainedFileRead::NotFound => String::new(),
            };
        let original = match git_show_bounded(
            git_tool,
            worktree_path,
            &format!(":{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )? {
            Some(text) => text,
            None => {
                if git_rev_exists(git_tool, worktree_path, "HEAD^{tree}")? {
                    git_show_bounded(
                        git_tool,
                        worktree_path,
                        &format!("HEAD:{file_path}"),
                        MAX_SESSION_DIFF_BYTES,
                    )?
                    .unwrap_or_default()
                } else if git_is_unborn_head(git_tool, worktree_path)? {
                    String::new()
                } else {
                    return Err("Repository HEAD is unavailable.".to_owned());
                }
            }
        };
        (original, modified)
    } else if scope_key == "staged" {
        let original = if git_rev_exists(git_tool, worktree_path, "HEAD^{tree}")? {
            match git_show_bounded(
                git_tool,
                worktree_path,
                &format!("HEAD:{file_path}"),
                MAX_SESSION_DIFF_BYTES,
            )? {
                Some(text) => text,
                None => {
                    let status =
                        tempest_core::vcs::git_changes::GitChanges::new(git_tool, worktree_path)
                            .status()
                            .map_err(|e| e.0)?;
                    let rename_old = status
                        .files
                        .into_iter()
                        .find(|f| f.staged && f.path == file_path)
                        .and_then(|f| f.old_path);
                    if let Some(old) = rename_old
                        && validate_safe_rel_path(&old).is_ok()
                    {
                        git_show_bounded(
                            git_tool,
                            worktree_path,
                            &format!("HEAD:{old}"),
                            MAX_SESSION_DIFF_BYTES,
                        )?
                        .unwrap_or_default()
                    } else {
                        String::new()
                    }
                }
            }
        } else if git_is_unborn_head(git_tool, worktree_path)? {
            String::new()
        } else {
            return Err("Repository HEAD is unavailable.".to_owned());
        };
        let modified = git_show_bounded(
            git_tool,
            worktree_path,
            &format!(":{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )?
        .unwrap_or_default();
        (original, modified)
    } else if scope_key == "since-trunk" {
        let base = match git_tool.output_bounded(
            &["rev-parse", "--verify", "main"],
            worktree_path,
            4096,
        ) {
            Ok(out) if out.code == 0 => "main",
            Ok(_) => "master",
            Err(e) => return Err(e.0),
        };
        let merge_base = git_tool
            .output_bounded(&["merge-base", "HEAD", base], worktree_path, 4096)
            .map_err(|e| e.0)?;
        if merge_base.code != 0 {
            let err = merge_base.stderr.trim();
            return Err(if err.is_empty() {
                "could not find trunk merge-base".to_owned()
            } else {
                err.to_owned()
            });
        }
        let merge_base = merge_base.stdout.trim();
        let original = git_show_bounded(
            git_tool,
            worktree_path,
            &format!("{merge_base}:{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )?
        .unwrap_or_default();
        let modified = git_show_bounded(
            git_tool,
            worktree_path,
            &format!("HEAD:{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )?
        .unwrap_or_default();
        (original, modified)
    } else if let Some(hash) = scope_key.strip_prefix("commit:")
        && !hash.is_empty()
    {
        let parent_hash = git_raw_commit_first_parent(git_tool, worktree_path, hash)?;
        let original = match parent_hash {
            None => String::new(),
            Some(parent) => {
                if !git_rev_exists(git_tool, worktree_path, &format!("{parent}^{{tree}}"))? {
                    return Err(format!(
                        "Parent commit of '{hash}' is unavailable (shallow history)."
                    ));
                }
                git_show_bounded(
                    git_tool,
                    worktree_path,
                    &format!("{parent}:{file_path}"),
                    MAX_SESSION_DIFF_BYTES,
                )?
                .unwrap_or_default()
            }
        };
        let modified = git_show_bounded(
            git_tool,
            worktree_path,
            &format!("{hash}:{file_path}"),
            MAX_SESSION_DIFF_BYTES,
        )?
        .unwrap_or_default();
        (original, modified)
    } else {
        return Err(format!("Unsupported comment scope '{scope_key}'."));
    };
    Ok(FileDiff {
        original_content: original,
        modified_content: modified,
        file_path: file_path.to_owned(),
        language: infer_language(file_path),
    })
}

fn reconcile_remote_git_pair(
    client: &tempest_hc::HcClient,
    machine: &str,
    remote_root: &str,
    scope_key: &str,
    file_path: &str,
) -> Result<(String, String), String> {
    let remote = RemoteGit::new(client.clone(), machine, remote_root);
    let diff = load_checked_git_file_diff_remote(&remote, scope_key, file_path)?;
    Ok((diff.original_content, diff.modified_content))
}

/// Reconcile every pending comment in `pending` against its saved diff scope
/// off the main thread before formatting and sending a batch prompt.
///
/// Any path-containment violation, size overflow, unreadable baseline, missing
/// commit, unbound legacy session note, or unreachable host fails the batch so
/// stale quotes are never silently sent.
fn reconcile_pending_batch(
    env: &ReconcileEnv,
    pending: &[DiffComment],
) -> Result<Vec<ReconciledComment>, String> {
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let groups: BTreeSet<(String, String)> = pending
        .iter()
        .map(|c| (c.file_path.clone(), c.scope.clone().unwrap_or_else(|| "working".to_owned())))
        .collect();
    let resolver = PathResolver::default();
    let remote_target = hosts::parse_host_path(&env.worktree);
    let git_tool = (remote_target.is_none() && env.vcs_type == VcsType::Git)
        .then(|| Tool::new("git", env.git_path.clone(), resolver.clone()));
    let jj_tool = (remote_target.is_none() && env.vcs_type == VcsType::Jj)
        .then(|| Tool::new("jj", env.jj_path.clone(), resolver));
    let worktree_path = Path::new(&env.worktree);

    let mut all_updates = Vec::new();
    for (file_path, scope_key) in groups {
        validate_safe_rel_path(&file_path)
            .map_err(|reason| format!("Could not verify {file_path} before sending: {reason}"))?;

        let (original, modified) = if scope_key == "session" {
            return Err(format!(
                "Comment on {file_path} uses a legacy session scope. Open the diff and click \"Bind to this session\" (or delete it) before sending."
            ));
        } else if scope_key.starts_with("session:") {
            if remote_target.is_some() {
                return Err(format!(
                    "Could not verify {file_path} before sending: session diffs are not supported on remote hosts."
                ));
            }
            let Some(req) = parse_session_scope_key(&env.worktree, &scope_key) else {
                return Err(format!(
                    "Could not verify {file_path} before sending: invalid session scope '{scope_key}'."
                ));
            };
            let sfd = load_session_file_diff(&env.session_source, &req, &env.worktree, &file_path)
                .map_err(|reason| {
                    format!("Could not verify {file_path} before sending: {reason}")
                })?;
            (sfd.diff.original_content, sfd.diff.modified_content)
        } else if let Some((machine, remote_root)) = remote_target {
            let Some(client) = &env.remote_client else {
                return Err(format!(
                    "Cannot verify remote diff comments on {machine} while herdr-core is not connected."
                ));
            };
            reconcile_remote_git_pair(client, machine, remote_root, &scope_key, &file_path)
                .map_err(|reason| {
                    format!("Could not verify {file_path} before sending: {reason}")
                })?
        } else if let Some(jj_tool) = &jj_tool {
            if let Some(rev) = scope_key.strip_prefix("jj:") {
                let original = jj_show_bounded(
                    jj_tool,
                    worktree_path,
                    &format!("{rev}-"),
                    &file_path,
                    MAX_SESSION_DIFF_BYTES,
                )
                .map_err(|reason| {
                    format!("Could not verify {file_path} before sending: {reason}")
                })?;
                let modified = jj_show_bounded(
                    jj_tool,
                    worktree_path,
                    rev,
                    &file_path,
                    MAX_SESSION_DIFF_BYTES,
                )
                .map_err(|reason| {
                    format!("Could not verify {file_path} before sending: {reason}")
                })?;
                (original, modified)
            } else if let Some(range) = scope_key.strip_prefix("jj-range:")
                && let Some((from, to)) = range.split_once("..")
            {
                let original = jj_show_bounded(
                    jj_tool,
                    worktree_path,
                    from,
                    &file_path,
                    MAX_SESSION_DIFF_BYTES,
                )
                .map_err(|reason| {
                    format!("Could not verify {file_path} before sending: {reason}")
                })?;
                let modified =
                    jj_show_bounded(jj_tool, worktree_path, to, &file_path, MAX_SESSION_DIFF_BYTES)
                        .map_err(|reason| {
                            format!("Could not verify {file_path} before sending: {reason}")
                        })?;
                (original, modified)
            } else {
                return Err(format!(
                    "Could not verify {file_path} before sending: unsupported scope '{scope_key}'."
                ));
            }
        } else if let Some(git_tool) = &git_tool {
            let diff =
                load_checked_git_file_diff_local(git_tool, worktree_path, &scope_key, &file_path)
                    .map_err(|reason| {
                    format!("Could not verify {file_path} before sending: {reason}")
                })?;
            (diff.original_content, diff.modified_content)
        } else {
            return Err(format!(
                "Could not verify {file_path} before sending: no VCS backend available."
            ));
        };

        let rows = diff::unified(&original, &modified, diff::CONTEXT);
        all_updates.extend(reconcile_file_comments(pending, &file_path, &rows, &scope_key));
    }
    Ok(all_updates)
}

fn agent_kind_id(kind: PaneTabKind) -> Option<&'static str> {
    match kind {
        PaneTabKind::Claude => Some("claude"),
        PaneTabKind::Codex => Some("codex"),
        PaneTabKind::Pi => Some("pi"),
        PaneTabKind::Antigravity => Some("antigravity"),
        _ => None,
    }
}

pub(super) fn hosted_matches_worktree_agent(
    running: &super::agents::Hosted,
    worktree: &str,
    expected_kind: Option<&str>,
    expected_address: Option<&str>,
) -> bool {
    if running.worktree != worktree {
        return false;
    }
    if expected_kind.is_some_and(|kind| running.kind != kind) {
        return false;
    }
    if expected_address.is_some_and(|addr| running.address != addr) {
        return false;
    }
    let expected_remote = hosts::is_host_path(worktree);
    if tempest_term::hosted::is_remote(&running.address) != expected_remote {
        return false;
    }
    if let Some((machine, _)) = hosts::parse_host_path(worktree) {
        let prefix = format!("{machine}/");
        if !running.address.starts_with(&prefix) {
            return false;
        }
    }
    true
}

/// Live coding agents in a worktree's pane tree, ranked so an agent visible
/// in the focused or adjacent pane is preferred, then `last_agent_id`, then
/// any other running agent in the worktree.
pub(super) fn worktree_agent_candidates(
    worktree: &str,
    tree: &PaneNode,
    focused_pane: Option<&str>,
    hosted: &std::collections::HashMap<String, super::agents::Hosted>,
    local_alive: &HashSet<String>,
    remote_machine: Option<(String, Option<String>)>,
) -> Vec<(PickAgent, Candidate)> {
    let panes = tree.all_panes();
    let here = focused_pane.and_then(|id| panes.iter().position(|pane| pane.id == id)).unwrap_or(0);
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    for (index, pane) in panes.iter().enumerate() {
        let shown = pane.selected_tab().map(|tab| tab.id.as_str());
        for tab in pane.tabs.iter().filter(|tab| tab.kind.is_agent()) {
            let Some(terminal) = tab.terminal_id.as_deref() else {
                continue;
            };
            let Some(expected_kind) = agent_kind_id(tab.kind) else {
                continue;
            };
            if !seen.insert(terminal.to_owned()) {
                continue;
            }
            let (label, remote, address, machine_target, machine_id, instance, created_ms) =
                if let Some(running) = hosted.get(terminal).filter(|running| {
                    hosted_matches_worktree_agent(running, worktree, Some(expected_kind), None)
                }) {
                    let mut label = tab.label.trim().to_owned();
                    if label.is_empty() {
                        label = running.kind.clone();
                    }
                    if running.state.as_deref() == Some("blocked") {
                        label.push_str(" (waiting at a prompt)");
                    }
                    let remote = tempest_term::hosted::is_remote(&running.address);
                    let (machine_target, machine_id) = if remote {
                        let Some((target, id)) = remote_machine.clone() else {
                            continue;
                        };
                        (Some(target), id)
                    } else {
                        (None, None)
                    };
                    (
                        label,
                        remote,
                        Some(running.address.clone()),
                        machine_target,
                        machine_id,
                        running.instance.clone(),
                        Some(running.created_ms),
                    )
                } else if !hosts::is_host_path(worktree) && local_alive.contains(terminal) {
                    let mut label = tab.label.trim().to_owned();
                    if label.is_empty() {
                        label = agent_kind_label(tab.kind).to_owned();
                    }
                    (label, false, None, None, None, None, None)
                } else {
                    continue;
                };
            let beside = (shown == Some(tab.id.as_str())).then(|| here.abs_diff(index));
            found.push((
                PickAgent {
                    id: terminal.to_owned(),
                    label,
                    remote,
                    worktree: Some(worktree.to_owned()),
                    kind: Some(expected_kind.to_owned()),
                    address,
                    machine_target,
                    machine_id,
                    instance,
                    created_ms,
                },
                Candidate { id: terminal.to_owned(), beside },
            ));
        }
    }
    found
}

impl AppCore {
    fn numbered_comments_write(
        number: u64,
        written: Arc<parking_lot::Mutex<u64>>,
        snapshot: Arc<DiffCommentStore>,
    ) -> SessionWrite {
        Box::new(move || {
            let mut written = written.lock();
            if *written > number {
                return Ok(());
            }
            let bytes = snapshot.to_bytes();
            write_atomic(snapshot.path(), &bytes)?;
            *written = number;
            Ok(())
        })
    }

    /// Allocate an ordered atomic write for the current `diff-comments.json`
    /// snapshot so an older background write can never overwrite a newer state.
    /// Clones the store once into an `Arc` and serializes off the main thread.
    fn diff_comments_write(&mut self) -> Option<(u64, SessionWrite)> {
        if self.diff_comments.is_write_blocked() {
            return None;
        }
        self.diff_comments_snapshot += 1;
        let number = self.diff_comments_snapshot;
        let snapshot = Arc::new(self.diff_comments.clone());
        self.diff_comments_unwritten = Some((number, Arc::clone(&snapshot)));
        Some((
            number,
            Self::numbered_comments_write(number, self.diff_comments_written.clone(), snapshot),
        ))
    }

    /// Flush the latest diff-comments snapshot during app quit, waiting for
    /// any older in-flight write on the shared generation lock.
    pub(super) fn diff_comments_for_quit(&mut self) -> Option<SessionWrite> {
        if self.diff_comments.is_write_blocked() {
            return None;
        }
        if std::mem::take(&mut self.diff_comments_dirty) {
            return self.diff_comments_write().map(|(_, write)| write);
        }
        self.diff_comments_unwritten.clone().map(|(number, snapshot)| {
            Self::numbered_comments_write(number, self.diff_comments_written.clone(), snapshot)
        })
    }

    /// Persist `diff-comments.json` off the main thread with ordered generations,
    /// coalescing rapid edits while a background write is already in flight.
    pub(super) fn save_diff_comments(&mut self, cx: &mut Context<Self>) {
        if !self.diff_comments_loaded || self.diff_comments_writing {
            self.diff_comments_dirty = true;
            return;
        }
        if self.diff_comments.is_write_blocked() {
            return;
        }
        let Some((number, write)) = self.diff_comments_write() else {
            return;
        };
        self.diff_comments_writing = true;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { write() }).await;
            let _ = this.update(cx, |this, cx| {
                this.diff_comments_writing = false;
                match result {
                    Ok(()) => {
                        if this.diff_comments_unwritten.as_ref().is_some_and(|(n, _)| *n == number)
                        {
                            this.diff_comments_unwritten = None;
                        }
                        if std::mem::take(&mut this.diff_comments_dirty) {
                            this.save_diff_comments(cx);
                        }
                    }
                    Err(error) => {
                        this.diff_comments_dirty = true;
                        this.show_notice(format!("Could not save diff comments: {error}"), cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn broadcast_vcs_comments(&self, worktree: &str, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let worktree = worktree.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, cx| app.sync_vcs_comments(&worktree, cx));
            }
        });
    }

    pub(super) fn broadcast_vcs_sending(
        &self,
        worktree: &str,
        sending: bool,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let worktree = worktree.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, cx| {
                    app.set_vcs_sending(&worktree, sending, error.clone(), cx);
                });
            }
        });
    }

    pub(super) fn broadcast_vcs_unconfirmed_launch(
        &self,
        worktree: &str,
        launch: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let worktree = worktree.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, cx| {
                    app.set_vcs_unconfirmed_launch(&worktree, launch.clone(), cx);
                });
            }
        });
    }

    pub(super) fn broadcast_vcs_in_flight(&self, worktree: &str, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let worktree = worktree.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, cx| app.sync_vcs_in_flight(&worktree, cx));
            }
        });
    }

    /// Record that a newly created terminal process / hosted PTY has started.
    /// Consumes the stored `first_prompts` entry now that creation succeeded,
    /// keeps pending launch comments Pending, and surfaces an explicit
    /// unconfirmed-delivery resolution banner in the comments tray so hookless
    /// interactive agents can be resolved deliberately while hosted agents
    /// auto-confirm on hook readiness (never on arbitrary keystrokes).
    pub(super) fn on_launch_terminal_started(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.first_prompts.remove(&(worktree_path.to_owned(), terminal_id.to_owned()));
        self.on_check_fix_terminal_started(worktree_path, terminal_id, cx);
        self.on_pending_move_handover_started(worktree_path, terminal_id, cx);
        let started = if let Some(pending) = self
            .pending_launch_comments
            .get_mut(terminal_id)
            .filter(|pending| pending.worktree == worktree_path)
        {
            pending.started = true;
            Some((pending.worktree.clone(), pending.recipient_label.clone()))
        } else {
            None
        };
        if let Some((worktree, label)) = started {
            self.broadcast_vcs_unconfirmed_launch(
                &worktree,
                Some((terminal_id.to_owned(), label.clone())),
                cx,
            );
            self.show_notice(
                format!(
                    "Started {label} — delivery unconfirmed. Resolve in the comments tray once ready."
                ),
                cx,
            );
            cx.notify();
        }
    }

    /// Confirm delivery once a hosted agent reports real hook/session activity
    /// (state, turn, or session ID).
    pub(super) fn confirm_hosted_agent_ready(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.confirm_pending_move_handover_ready(worktree_path, terminal_id, cx);
        if self
            .pending_launch_comments
            .get(terminal_id)
            .is_some_and(|p| p.worktree == worktree_path)
        {
            self.succeed_pending_launch_comments(terminal_id, cx);
        }
        self.confirm_check_fix_launch_ready(worktree_path, terminal_id, cx);
    }

    /// Deliberately dismiss an unconfirmed launch and keep its comments Pending
    /// (unlocking editing and retrying) without marking anything Sent.
    pub(super) fn dismiss_pending_launch_comments(
        &mut self,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_launch_comments.remove(terminal_id) else {
            return;
        };
        self.first_prompts.remove(&(pending.worktree.clone(), terminal_id.to_owned()));
        self.diff_comments_sending.remove(&pending.worktree);
        self.diff_comments_in_flight.remove(&pending.worktree);
        self.broadcast_vcs_sending(&pending.worktree, false, None, cx);
        self.broadcast_vcs_unconfirmed_launch(&pending.worktree, None, cx);
        self.broadcast_vcs_comments(&pending.worktree, cx);
        self.show_notice(
            "Kept diff comments pending so you can edit or resend them.".to_owned(),
            cx,
        );
        cx.notify();
    }

    /// Handle an early exit from a newly launched agent tab before startup
    /// confirmation: exit code 0 completes delivery (e.g. one-shot or test
    /// binaries), whereas any non-zero/signal exit keeps the comments Pending.
    pub(super) fn on_launch_terminal_exited(
        &mut self,
        terminal_id: &str,
        code: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        if !self.pending_launch_comments.contains_key(terminal_id) {
            return;
        }
        if code == Some(0) {
            self.succeed_pending_launch_comments(terminal_id, cx);
        } else {
            let reason = match code {
                Some(c) => format!("Agent failed to start (exited with status {c})."),
                None => "Agent terminated before starting.".to_owned(),
            };
            self.fail_pending_launch_comments(terminal_id, reason, cx);
        }
    }

    /// Complete a comment batch that was waiting for a newly started agent tab
    /// once the agent has confirmed startup or exited cleanly.
    pub(super) fn succeed_pending_launch_comments(
        &mut self,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_launch_comments.remove(terminal_id) else {
            return;
        };
        self.first_prompts.remove(&(pending.worktree.clone(), terminal_id.to_owned()));
        self.diff_comments_sending.remove(&pending.worktree);
        self.diff_comments_in_flight.remove(&pending.worktree);
        let marked = self.diff_comments.mark_sent_matching(
            &pending.worktree,
            &pending.submitted,
            Some(terminal_id),
            &pending.recipient_label,
            now_ms(),
        );
        self.save_diff_comments(cx);
        self.broadcast_vcs_sending(&pending.worktree, false, None, cx);
        self.broadcast_vcs_unconfirmed_launch(&pending.worktree, None, cx);
        self.broadcast_vcs_comments(&pending.worktree, cx);
        let plural = if marked == 1 { "comment" } else { "comments" };
        self.show_notice(
            format!("Started {} with {marked} diff {plural}.", pending.recipient_label),
            cx,
        );
        cx.notify();
    }

    /// Abort a comment batch waiting on a newly started agent tab when command
    /// construction, PTY/host startup, or tab lifetime fails, keeping comments
    /// Pending so nothing is lost.
    pub(super) fn fail_pending_launch_comments(
        &mut self,
        terminal_id: &str,
        error: String,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_launch_comments.remove(terminal_id) else {
            return;
        };
        self.first_prompts.remove(&(pending.worktree.clone(), terminal_id.to_owned()));
        self.diff_comments_sending.remove(&pending.worktree);
        self.diff_comments_in_flight.remove(&pending.worktree);
        self.broadcast_vcs_sending(&pending.worktree, false, Some(error.clone()), cx);
        self.broadcast_vcs_unconfirmed_launch(&pending.worktree, None, cx);
        self.broadcast_vcs_comments(&pending.worktree, cx);
        self.show_notice(error, cx);
        cx.notify();
    }
}

impl AppView {
    /// Resolve the live agents in `worktree` and the default recipient id
    /// (visible beside/in front, else last sent to in this worktree, else any).
    pub(super) fn resolve_worktree_agents(
        &self,
        worktree: &str,
        cx: &gpui_kit::App,
    ) -> (Vec<PickAgent>, Option<String>, PaneTabKind) {
        let core = self.core.read(cx);
        let default_new_agent = core
            .config
            .default_pane_kind
            .filter(|kind| kind.is_agent())
            .unwrap_or(PaneTabKind::Claude);
        let mut local_alive = HashSet::new();
        if core.host.is_none() {
            for ((wt, id), tv) in &core.terminals {
                if wt == worktree && tv.read(cx).exit_code().is_none() {
                    local_alive.insert(id.clone());
                }
            }
        }
        let focused = self.focused_panes.get(worktree).map(String::as_str);
        let remote_machine = hosts::parse_host_path(worktree).and_then(|(machine, _)| {
            let target = core.machine_target(machine)?.to_owned();
            let id = core.machine_id(machine).map(str::to_owned);
            Some((target, id))
        });
        let mut found = Vec::new();
        let mut seen_ids = HashSet::new();
        if let Some(tree) = core.trees.get(worktree) {
            for (agent, cand) in worktree_agent_candidates(
                worktree,
                tree,
                focused,
                &core.hosted,
                &local_alive,
                remote_machine.clone(),
            ) {
                if seen_ids.insert(agent.id.clone()) {
                    found.push((agent, cand));
                }
            }
        }
        for win in &core.windows {
            if win.detached
                && win.worktree.as_deref() == Some(worktree)
                && let Some(tree) = &win.detached_tree
            {
                for (agent, cand) in worktree_agent_candidates(
                    worktree,
                    tree,
                    None,
                    &core.hosted,
                    &local_alive,
                    remote_machine.clone(),
                ) {
                    if seen_ids.insert(agent.id.clone()) {
                        found.push((agent, cand));
                    }
                }
            }
        }
        if found.is_empty() {
            return (Vec::new(), None, default_new_agent);
        }
        let candidates: Vec<Candidate> = found.iter().map(|(_, c)| c.clone()).collect();
        let last = core.diff_comments.last_agent_id(worktree);
        let default_id = default_target(&candidates, last).map(str::to_owned);
        let agents = found.into_iter().map(|(agent, _)| agent).collect();
        (agents, default_id, default_new_agent)
    }

    /// Build the current session-insights request for `worktree` (for the
    /// "This Session" diff scope in GitView and JjView).
    pub(super) fn session_request_for(
        &self,
        worktree: &str,
        cx: &gpui_kit::App,
    ) -> Option<InsightsRequest> {
        let agent_kind = |kind: PaneTabKind| match kind {
            PaneTabKind::Claude => Some(AgentKind::Claude),
            PaneTabKind::Codex => Some(AgentKind::Codex),
            PaneTabKind::Pi => Some(AgentKind::Pi),
            PaneTabKind::Antigravity => Some(AgentKind::Antigravity),
            _ => None,
        };
        let core = self.core.read(cx);
        let tree = core.trees.get(worktree)?;
        let agents: Vec<&PaneTab> = tree
            .all_panes()
            .into_iter()
            .flat_map(|pane| &pane.tabs)
            .filter(|tab| agent_kind(tab.kind).is_some())
            .collect();
        let focused = self
            .focused_panes
            .get(worktree)
            .and_then(|id| tree.find_pane(id))
            .or_else(|| tree.all_panes().into_iter().next());
        let in_front = focused.and_then(|pane| pane.selected_tab()).map(|tab| tab.id.as_str());
        let last = self.session_panel_tabs.get(worktree).map(String::as_str);
        let tab = agents
            .iter()
            .find(|tab| Some(tab.id.as_str()) == in_front)
            .or_else(|| agents.iter().find(|tab| Some(tab.id.as_str()) == last))
            .or(agents.first())
            .copied()?;
        Some(InsightsRequest {
            workspace_path: worktree.to_owned(),
            agent_kind: agent_kind(tab.kind),
            session_id: tab.session_id.clone(),
        })
    }

    /// Push the latest persisted comments, in-flight lock set, agent list and
    /// session target into any open Git or jj view for `worktree`.
    pub(super) fn sync_vcs_comments(&self, worktree: &str, cx: &mut Context<Self>) {
        let (comments, in_flight, unconfirmed) = {
            let core = self.core.read(cx);
            (
                core.diff_comments.comments(worktree).to_vec(),
                core.diff_comments_in_flight.get(worktree).cloned().unwrap_or_default(),
                self.unconfirmed_launch_for(worktree, cx),
            )
        };
        let (agents, default_id, default_new_agent) = self.resolve_worktree_agents(worktree, cx);
        let session_request = self.session_request_for(worktree, cx);
        if let Some(view) = self.git_views.get(worktree).cloned() {
            view.update(cx, |view, cx| {
                view.set_comments(comments.clone(), cx);
                view.set_in_flight(in_flight.clone(), cx);
                view.set_agents(agents.clone(), default_id.clone(), default_new_agent, cx);
                view.set_session_request(session_request.clone(), cx);
                view.set_unconfirmed_launch(unconfirmed.clone(), cx);
            });
        }
        if let Some(view) = self.jj_views.get(worktree).cloned() {
            view.update(cx, |view, cx| {
                view.set_comments(comments, cx);
                view.set_in_flight(in_flight, cx);
                view.set_agents(agents, default_id, default_new_agent, cx);
                view.set_session_request(session_request, cx);
                view.set_unconfirmed_launch(unconfirmed, cx);
            });
        }
    }

    fn unconfirmed_launch_for(
        &self,
        worktree: &str,
        cx: &gpui_kit::App,
    ) -> Option<(String, String)> {
        self.core.read(cx).pending_launch_comments.iter().find_map(|(id, pending)| {
            (pending.worktree == worktree && pending.started)
                .then(|| (id.clone(), pending.recipient_label.clone()))
        })
    }

    pub(super) fn set_vcs_unconfirmed_launch(
        &self,
        worktree: &str,
        launch: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.git_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_unconfirmed_launch(launch.clone(), cx));
        }
        if let Some(view) = self.jj_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_unconfirmed_launch(launch, cx));
        }
    }

    pub(super) fn sync_vcs_in_flight(&self, worktree: &str, cx: &mut Context<Self>) {
        let in_flight =
            self.core.read(cx).diff_comments_in_flight.get(worktree).cloned().unwrap_or_default();
        if let Some(view) = self.git_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_in_flight(in_flight.clone(), cx));
        }
        if let Some(view) = self.jj_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_in_flight(in_flight, cx));
        }
    }

    /// Push an updated active session target into any open Git or jj view for `worktree`.
    pub(super) fn sync_vcs_session(&self, worktree: &str, cx: &mut Context<Self>) {
        let session_request = self.session_request_for(worktree, cx);
        if let Some(view) = self.git_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_session_request(session_request.clone(), cx));
        }
        if let Some(view) = self.jj_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_session_request(session_request, cx));
        }
    }

    /// Refresh only the candidate agents list for `worktree`'s open VCS view.
    pub(super) fn sync_vcs_agents(&self, worktree: &str, cx: &mut Context<Self>) {
        let (agents, default_id, default_new_agent) = self.resolve_worktree_agents(worktree, cx);
        if let Some(view) = self.git_views.get(worktree).cloned() {
            view.update(cx, |view, cx| {
                view.set_agents(agents.clone(), default_id.clone(), default_new_agent, cx);
            });
        }
        if let Some(view) = self.jj_views.get(worktree).cloned() {
            view.update(cx, |view, cx| {
                view.set_agents(agents, default_id, default_new_agent, cx);
            });
        }
    }

    pub(super) fn set_vcs_sending(
        &self,
        worktree: &str,
        sending: bool,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.git_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_sending(sending, error.clone(), cx));
        }
        if let Some(view) = self.jj_views.get(worktree).cloned() {
            view.update(cx, |view, cx| view.set_sending(sending, error, cx));
        }
    }

    #[cfg(test)]
    pub(super) fn diff_comments_for_quit(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<SessionWrite> {
        self.core.update(cx, |core, _| core.diff_comments_for_quit())
    }

    #[cfg(test)]
    pub(super) fn save_diff_comments(&mut self, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| core.save_diff_comments(cx));
    }

    #[cfg(test)]
    pub(super) fn confirm_hosted_agent_ready(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| {
            core.confirm_hosted_agent_ready(worktree_path, terminal_id, cx);
        });
    }

    /// Handle a comment action emitted by `GitView` or `JjView`.
    pub(super) fn handle_diff_comment_action(
        &mut self,
        worktree: String,
        action: DiffCommentAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            DiffCommentAction::Add(new) => {
                self.core.update(cx, |core, cx| {
                    core.diff_comments.add_comment(&worktree, new, now_ms());
                    core.save_diff_comments(cx);
                    core.broadcast_vcs_comments(&worktree, cx);
                    cx.notify();
                });
            }
            DiffCommentAction::Edit { id, body } => {
                self.core.update(cx, |core, cx| {
                    if core
                        .diff_comments_in_flight
                        .get(&worktree)
                        .is_some_and(|ids| ids.contains(&id))
                    {
                        return;
                    }
                    if core.diff_comments.edit_comment(&worktree, &id, body, now_ms()) {
                        core.save_diff_comments(cx);
                        core.broadcast_vcs_comments(&worktree, cx);
                        cx.notify();
                    }
                });
            }
            DiffCommentAction::Delete { id } => {
                self.core.update(cx, |core, cx| {
                    if core
                        .diff_comments_in_flight
                        .get(&worktree)
                        .is_some_and(|ids| ids.contains(&id))
                    {
                        return;
                    }
                    if core.diff_comments.delete_comment(&worktree, &id) {
                        core.save_diff_comments(cx);
                        core.broadcast_vcs_comments(&worktree, cx);
                        cx.notify();
                    }
                });
            }
            DiffCommentAction::RebindScope { id, scope } => {
                self.core.update(cx, |core, cx| {
                    if core
                        .diff_comments_in_flight
                        .get(&worktree)
                        .is_some_and(|ids| ids.contains(&id))
                    {
                        return;
                    }
                    if core.diff_comments.rebind_scope(&worktree, &id, scope, now_ms()) {
                        core.save_diff_comments(cx);
                        core.broadcast_vcs_comments(&worktree, cx);
                        cx.notify();
                    }
                });
            }
            DiffCommentAction::Reconciled(updates) => {
                self.core.update(cx, |core, cx| {
                    let locked = core.diff_comments_in_flight.get(&worktree);
                    let allowed: Vec<ReconciledComment> = updates
                        .into_iter()
                        .filter(|u| locked.is_none_or(|ids| !ids.contains(&u.id)))
                        .collect();
                    if !allowed.is_empty()
                        && core.diff_comments.apply_reconciled(&worktree, &allowed)
                    {
                        core.save_diff_comments(cx);
                        core.broadcast_vcs_comments(&worktree, cx);
                        cx.notify();
                    }
                });
            }
            DiffCommentAction::RequestAgents => {
                self.sync_vcs_agents(&worktree, cx);
            }
            DiffCommentAction::ClearSent => {
                self.core.update(cx, |core, cx| {
                    if core.diff_comments.clear_sent(&worktree) > 0 {
                        core.save_diff_comments(cx);
                        core.broadcast_vcs_comments(&worktree, cx);
                        cx.notify();
                    }
                });
            }
            DiffCommentAction::SendPending { recipient } => {
                self.send_diff_comments(worktree, recipient, window, cx);
            }
            DiffCommentAction::ConfirmLaunchSent { terminal_id } => {
                self.core.update(cx, |core, cx| {
                    core.succeed_pending_launch_comments(&terminal_id, cx);
                });
            }
            DiffCommentAction::DismissLaunchPending { terminal_id } => {
                self.core.update(cx, |core, cx| {
                    core.dismiss_pending_launch_comments(&terminal_id, cx);
                });
            }
        }
    }

    /// Reconcile every pending diff comment in `worktree` against its saved
    /// scope off the main thread, then send the batch as one prompt to `recipient`.
    pub(super) fn send_diff_comments(
        &mut self,
        worktree: String,
        recipient: CommentRecipient,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial_pending: Vec<DiffComment> = {
            let core = self.core.read(cx);
            if core.diff_comments_sending.contains(&worktree) {
                return;
            }
            core.diff_comments.pending_comments(&worktree).into_iter().cloned().collect()
        };
        if initial_pending.is_empty() {
            self.notice = Some("No pending diff comments to send.".to_owned());
            cx.notify();
            return;
        }
        let locked_ids: HashSet<String> = initial_pending.iter().map(|c| c.id.clone()).collect();
        self.core.update(cx, |core, cx| {
            core.diff_comments_sending.insert(worktree.clone());
            core.diff_comments_in_flight.insert(worktree.clone(), locked_ids.clone());
            core.broadcast_vcs_sending(&worktree, true, None, cx);
            core.broadcast_vcs_in_flight(&worktree, cx);
        });

        let reconcile_env = {
            let core = self.core.read(cx);
            ReconcileEnv {
                worktree: worktree.clone(),
                vcs_type: core.worktree_vcs(&worktree),
                git_path: core.config.git_path.clone(),
                jj_path: core.config.jj_path.clone(),
                remote_client: core.host.as_ref().map(|host| host.client().clone()),
                session_source: SessionScopeSource {
                    history: core.history.clone(),
                    service: core.insights_service.clone(),
                    config: core.config.clone(),
                },
            }
        };

        cx.spawn_in(window, async move |this, cx| {
            let reconciled = cx
                .background_executor()
                .spawn(async move { reconcile_pending_batch(&reconcile_env, &initial_pending) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let updates = match reconciled {
                    Ok(updates) => updates,
                    Err(reason) => {
                        this.core.update(cx, |core, cx| {
                            core.diff_comments_sending.remove(&worktree);
                            core.diff_comments_in_flight.remove(&worktree);
                            core.broadcast_vcs_sending(&worktree, false, Some(reason.clone()), cx);
                            core.broadcast_vcs_in_flight(&worktree, cx);
                        });
                        this.notice = Some(reason);
                        cx.notify();
                        return;
                    }
                };
                if !updates.is_empty() {
                    this.core.update(cx, |core, cx| {
                        if core.diff_comments.apply_reconciled(&worktree, &updates) {
                            core.save_diff_comments(cx);
                            core.broadcast_vcs_comments(&worktree, cx);
                        }
                    });
                }
                let pending: Vec<DiffComment> = this
                    .core
                    .read(cx)
                    .diff_comments
                    .pending_comments(&worktree)
                    .into_iter()
                    .filter(|c| locked_ids.contains(&c.id))
                    .cloned()
                    .collect();
                let pending_refs: Vec<&DiffComment> = pending.iter().collect();
                let Some(prompt) = format_comments_prompt(&pending_refs) else {
                    this.core.update(cx, |core, cx| {
                        core.diff_comments_sending.remove(&worktree);
                        core.diff_comments_in_flight.remove(&worktree);
                        core.broadcast_vcs_sending(&worktree, false, None, cx);
                        core.broadcast_vcs_in_flight(&worktree, cx);
                    });
                    this.notice = Some("No pending diff comments to send.".to_owned());
                    cx.notify();
                    return;
                };
                let submitted: Vec<SubmittedComment> =
                    pending.iter().map(SubmittedComment::from_comment).collect();
                let count = submitted.len();
                let plural = if count == 1 { "comment" } else { "comments" };

                match recipient {
                    CommentRecipient::StartNew(kind) => {
                        let kind = if kind.is_agent() { kind } else { PaneTabKind::Claude };
                        let label = agent_kind_label(kind);
                        if hosts::is_host_path(&worktree) && this.core.read(cx).host.is_none() {
                            let err = "Starting an agent on another machine needs herdr-core (hc), which is not running here.".to_owned();
                            this.core.update(cx, |core, cx| {
                                core.diff_comments_sending.remove(&worktree);
                                core.diff_comments_in_flight.remove(&worktree);
                                core.broadcast_vcs_sending(&worktree, false, Some(err.clone()), cx);
                                core.broadcast_vcs_in_flight(&worktree, cx);
                            });
                            this.notice = Some(err);
                            cx.notify();
                            return;
                        }
                        if this.selected.as_deref() != Some(worktree.as_str()) {
                            this.select_worktree(&worktree, window, cx);
                        }
                        let Some(pane_id) = this.current_pane(cx).map(|pane| pane.id.clone()) else {
                            let err = "No pane is open to start an agent in.".to_owned();
                            this.core.update(cx, |core, cx| {
                                core.diff_comments_sending.remove(&worktree);
                                core.diff_comments_in_flight.remove(&worktree);
                                core.broadcast_vcs_sending(&worktree, false, Some(err.clone()), cx);
                                core.broadcast_vcs_in_flight(&worktree, cx);
                            });
                            this.notice = Some(err);
                            cx.notify();
                            return;
                        };
                        let mut tab = PaneTab::new(kind, label);
                        tab.terminal_id = default_worktree_tab(Some(kind)).terminal_id;
                        let Some(terminal_id) = tab.terminal_id.clone() else {
                            let err = "Could not allocate a terminal for the new agent.".to_owned();
                            this.core.update(cx, |core, cx| {
                                core.diff_comments_sending.remove(&worktree);
                                core.diff_comments_in_flight.remove(&worktree);
                                core.broadcast_vcs_sending(&worktree, false, Some(err.clone()), cx);
                                core.broadcast_vcs_in_flight(&worktree, cx);
                            });
                            this.notice = Some(err);
                            cx.notify();
                            return;
                        };
                        // Keep the comments Pending and locked until the newly
                        // launched agent confirms readiness or exits cleanly.
                        this.core.update(cx, |core, _| {
                            core.first_prompts
                                .insert((worktree.clone(), terminal_id.clone()), prompt);
                            core.pending_launch_comments.insert(
                                terminal_id,
                                PendingLaunchComments {
                                    worktree: worktree.clone(),
                                    submitted,
                                    recipient_label: label.to_owned(),
                                    started: false,
                                },
                            );
                        });
                        this.vcs_mode.remove(&worktree);
                        this.add_tab(&pane_id, tab, window, cx);
                        cx.notify();
                    }
                    CommentRecipient::Running(mut agent) => {
                        let fail_running = |this: &mut Self, err: String, cx: &mut Context<Self>| {
                            this.core.update(cx, |core, cx| {
                                core.diff_comments_sending.remove(&worktree);
                                core.diff_comments_in_flight.remove(&worktree);
                                core.broadcast_vcs_sending(&worktree, false, Some(err.clone()), cx);
                                core.broadcast_vcs_comments(&worktree, cx);
                            });
                            this.notice = Some(err);
                            cx.notify();
                        };
                        if agent.worktree.as_deref().is_some_and(|wt| wt != worktree) {
                            fail_running(
                                this,
                                format!("{} belongs to another worktree.", agent.label),
                                cx,
                            );
                            return;
                        }
                        let Some(post) = this.core.read(cx).agent_post() else {
                            // Unhosted local terminals cannot confirm delivery:
                            // copy to clipboard and leave the comments Pending.
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(prompt));
                            this.core.update(cx, |core, cx| {
                                core.diff_comments_sending.remove(&worktree);
                                core.diff_comments_in_flight.remove(&worktree);
                                core.broadcast_vcs_sending(&worktree, false, None, cx);
                                core.broadcast_vcs_in_flight(&worktree, cx);
                            });
                            this.notice = Some(format!(
                                "Terminals are not hosted by herdr-core here, so {count} diff {plural} were copied to the clipboard and kept pending."
                            ));
                            cx.notify();
                            return;
                        };
                        // Re-validate the target's exact hosted identity after
                        // async reconciliation so an agent that disappeared or
                        // was replaced (or collided across worktrees) can never
                        // receive another worktree's diff comments.
                        let running = this
                            .core
                            .read(cx)
                            .hosted
                            .get(&agent.id)
                            .filter(|running| {
                                hosted_matches_worktree_agent(
                                    running,
                                    &worktree,
                                    agent.kind.as_deref(),
                                    agent.address.as_deref(),
                                ) && agent
                                    .instance
                                    .as_deref()
                                    .is_none_or(|inst| running.instance.as_deref() == Some(inst))
                                    && agent.created_ms.is_none_or(|ts| running.created_ms == ts)
                            })
                            .cloned();
                        let Some(running) = running else {
                            fail_running(
                                this,
                                format!("{} is no longer running.", agent.label),
                                cx,
                            );
                            return;
                        };
                        let (live_machine_target, live_machine_id) =
                            if let Some((machine, _)) = hosts::parse_host_path(&worktree) {
                                let (live_target, live_id) = {
                                    let core = this.core.read(cx);
                                    (
                                        core.machine_target(machine).map(str::to_owned),
                                        core.machine_id(machine).map(str::to_owned),
                                    )
                                };
                                let Some(live_target) = live_target else {
                                    fail_running(
                                        this,
                                        format!("SSH host {machine} is not connected."),
                                        cx,
                                    );
                                    return;
                                };
                                if agent
                                    .machine_target
                                    .as_deref()
                                    .is_some_and(|want| want != live_target)
                                    || agent
                                        .machine_id
                                        .as_deref()
                                        .is_some_and(|want| live_id.as_deref() != Some(want))
                                {
                                    fail_running(
                                        this,
                                        format!(
                                            "SSH target for {machine} changed; send refused."
                                        ),
                                        cx,
                                    );
                                    return;
                                }
                                (Some(live_target), live_id)
                            } else {
                                (None, None)
                            };
                        agent.worktree = Some(running.worktree.clone());
                        agent.kind = Some(running.kind.clone());
                        agent.address = Some(running.address.clone());
                        agent.machine_target = live_machine_target;
                        agent.machine_id = live_machine_id;
                        agent.instance = running.instance.clone();
                        agent.created_ms = Some(running.created_ms);
                        cx.spawn_in(window, async move |this, cx| {
                            let (id, label) = (agent.id.clone(), agent.label.clone());
                            let posted = cx
                                .background_executor()
                                .spawn(async move { post.post_agent(&agent, &prompt, true) })
                                .await;
                            let _ = this.update_in(cx, |this, window, cx| {
                                match posted {
                                    Ok(()) => {
                                        let marked = this.core.update(cx, |core, cx| {
                                            core.diff_comments_sending.remove(&worktree);
                                            core.diff_comments_in_flight.remove(&worktree);
                                            let marked = core.diff_comments.mark_sent_matching(
                                                &worktree,
                                                &submitted,
                                                Some(&id),
                                                &label,
                                                now_ms(),
                                            );
                                            core.save_diff_comments(cx);
                                            core.broadcast_vcs_sending(&worktree, false, None, cx);
                                            core.broadcast_vcs_comments(&worktree, cx);
                                            marked
                                        });
                                        this.vcs_mode.remove(&worktree);
                                        if this.selected.as_deref() == Some(worktree.as_str()) {
                                            this.select_agent_tab(&id, window, cx);
                                        }
                                        let sent_plural =
                                            if marked == 1 { "comment" } else { "comments" };
                                        this.notice = Some(if marked < submitted.len() {
                                            format!(
                                                "Sent {marked} diff {sent_plural} to {label}; edited comments were kept pending."
                                            )
                                        } else {
                                            format!("Sent {marked} diff {sent_plural} to {label}.")
                                        });
                                    }
                                    Err(why) => {
                                        this.core.update(cx, |core, cx| {
                                            core.diff_comments_sending.remove(&worktree);
                                            core.diff_comments_in_flight.remove(&worktree);
                                            core.broadcast_vcs_sending(
                                                &worktree,
                                                false,
                                                Some(why.clone()),
                                                cx,
                                            );
                                            core.broadcast_vcs_comments(&worktree, cx);
                                        });
                                        this.notice = Some(why);
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }
                }
            });
        })
        .detach();
    }

    // --- Command handlers ---

    pub(super) fn command_add_diff_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if !self.vcs_mode.contains(&path) {
            self.show_vcs_view(&path, window, cx);
        }
        match self.core.read(cx).worktree_vcs(&path) {
            VcsType::Git => {
                if let Some(view) = self.git_views.get(&path).cloned() {
                    view.update(cx, |view, cx| view.add_comment_command(window, cx));
                }
            }
            VcsType::Jj => {
                if let Some(view) = self.jj_views.get(&path).cloned() {
                    view.update(cx, |view, cx| view.add_comment_command(window, cx));
                }
            }
        }
    }

    pub(super) fn command_toggle_comments_tray(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if !self.vcs_mode.contains(&path) {
            self.show_vcs_view(&path, window, cx);
        }
        match self.core.read(cx).worktree_vcs(&path) {
            VcsType::Git => {
                if let Some(view) = self.git_views.get(&path).cloned() {
                    view.update(cx, |view, cx| view.toggle_comments_tray(cx));
                }
            }
            VcsType::Jj => {
                if let Some(view) = self.jj_views.get(&path).cloned() {
                    view.update(cx, |view, cx| view.toggle_comments_tray(cx));
                }
            }
        }
    }

    pub(super) fn command_send_diff_comments(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if self.core.read(cx).diff_comments.pending_count(&path) == 0 {
            self.notice = Some("No pending diff comments to send.".to_owned());
            cx.notify();
            return;
        }
        self.sync_vcs_agents(&path, cx);
        let existing_view = match self.core.read(cx).worktree_vcs(&path) {
            VcsType::Git => self
                .git_views
                .get(&path)
                .cloned()
                .map(|view| view.update(cx, |view, cx| view.send_comments_command(cx))),
            VcsType::Jj => self
                .jj_views
                .get(&path)
                .cloned()
                .map(|view| view.update(cx, |view, cx| view.send_comments_command(cx))),
        };
        if let Some(result) = existing_view {
            if let Err(err) = result {
                self.notice = Some(err.to_owned());
                cx.notify();
            }
            return;
        }
        let (agents, default_id, default_new_agent) = self.resolve_worktree_agents(&path, cx);
        let recipient = default_id
            .as_deref()
            .and_then(|id| agents.iter().find(|a| a.id == id))
            .or_else(|| agents.first())
            .cloned()
            .map(CommentRecipient::Running)
            .unwrap_or(CommentRecipient::StartNew(default_new_agent));
        self.send_diff_comments(path, recipient, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use parking_lot::Mutex;
    use serde_json::json;
    use tempest_core::agents::claude_project_dir_name;
    use tempest_core::commands::{KeyOutcome, KeybindingOverrides, Keymap, get_command};
    use tempest_core::config::Paths;
    use tempest_core::diff_comments::CommentStatus;
    use tempest_core::pane::{DiffScope, PaneTab};
    use tempest_core::pr::review::DiffSide;
    use tempest_core::types::PaneTabKind;
    use tempest_history::insights::service::Service;

    use super::*;
    use crate::app_view::AVAILABLE_COMMANDS;
    use crate::app_view::agents::Hosted;
    use crate::app_view::browser::AgentPost;
    use crate::app_view::test_support::{app_on_repo, eventually, git};

    #[derive(Default)]
    struct Recorder {
        posted: Mutex<Vec<(String, String, bool)>>,
        refuse: Mutex<Option<String>>,
    }

    impl AgentPost for Recorder {
        fn post(&self, id: &str, _: &str, text: &str, submit: bool) -> Result<(), String> {
            if let Some(why) = self.refuse.lock().clone() {
                return Err(why);
            }
            self.posted.lock().push((id.to_owned(), text.to_owned(), submit));
            Ok(())
        }
    }

    fn hosted_agent(address: &str, kind: &str, state: &str) -> Hosted {
        Hosted {
            address: address.to_owned(),
            worktree: String::new(),
            kind: kind.to_owned(),
            pid: None,
            state: Some(state.to_owned()),
            labelled_at: 0,
            turn: 0,
            seen_turn: 0,
            session: None,
            instance: None,
            created_ms: 1,
        }
    }

    fn active_notice(app: &AppView, cx: &gpui_kit::App) -> Option<String> {
        app.notice.clone().or_else(|| app.core.read(cx).notice.clone())
    }

    fn clear_notice(app: &mut AppView, cx: &mut Context<AppView>) {
        app.notice = None;
        app.core.update(cx, |core, _| core.notice = None);
    }

    fn install_recorder(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Arc<Recorder> {
        let rec = Arc::new(Recorder::default());
        let post: Arc<dyn AgentPost> = rec.clone();
        view.update(cx, |app, cx| app.core.update(cx, |core, _| core.pick_post = Some(post)));
        rec
    }

    /// Add hidden agent tabs behind the shell tab so they are never launched
    /// locally, with matching entries in `core.hosted`.
    fn add_hosted_agents(
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
        agents: &[(PaneTabKind, &str, &str)],
    ) {
        let agents: Vec<(PaneTabKind, String, String)> = agents
            .iter()
            .map(|(k, id, label)| (*k, (*id).to_owned(), (*label).to_owned()))
            .collect();
        view.update(cx, |app, cx| {
            let (path, tree) =
                app.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone())).unwrap();
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                for (kind, id, label) in &agents {
                    let mut tab = PaneTab::new(*kind, label.clone());
                    tab.terminal_id = Some(id.clone());
                    pane.tabs.push(tab);
                }
                pane
            });
            app.core.update(cx, |core, _| {
                core.trees.insert(path.clone(), tree);
                for (kind, id, _) in &agents {
                    let mut h = hosted_agent(
                        &format!("t-{id}"),
                        agent_kind_id(*kind).unwrap_or("claude"),
                        "idle",
                    );
                    h.worktree = path.clone();
                    core.hosted.insert(id.clone(), h);
                }
            });
        });
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str, mods: Modifiers) {
        let pos = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug bounds for {selector}"))
            .center();
        cx.simulate_click(pos, mods);
    }

    fn open_git_view(
        view: &Entity<AppView>,
        worktree: &str,
        cx: &mut VisualTestContext,
    ) -> Entity<crate::vcs_view::GitView> {
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        eventually(cx, "git view is open", |cx| {
            view.read_with(cx, |app, _| app.git_views.contains_key(worktree))
        });
        view.read_with(cx, |app, _| app.git_views.get(worktree).cloned().unwrap())
    }

    #[gpui_kit::test]
    fn comment_range_split_tray_edit_delete_and_batch_send(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(
            &view,
            cx,
            &[
                (PaneTabKind::Claude, "agent-claude", "Claude"),
                (PaneTabKind::Codex, "agent-codex", "Codex"),
                (PaneTabKind::Pi, "agent-pi", "Pi"),
                (PaneTabKind::Antigravity, "agent-agy", "Antigravity"),
            ],
        );

        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\nTHREE\n").unwrap();
        std::fs::write(scratch.repo.join("alpha.txt"), "first line\nsecond line\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "working files listed", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("notes.txt", false)
                    && gv.has_status_file_for_test("alpha.txt", false)
            })
        });

        // Select notes.txt and wait for its diff.
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        // Click `+` on added line 2 (row index 2: 0=Context "one", 1=Removed "two", 2=Added "TWO", 3=Added "THREE"),
        // then Shift+click `+` on line 3 (row index 3) to select a multi-line range 2..=3.
        let add_row_2 = cx.debug_bounds("local-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add_row_2, Modifiers::none());
        cx.run_until_parked();
        let add_row_3 = cx.debug_bounds("local-add-3-RIGHT").unwrap().center();
        cx.simulate_click(add_row_3, Modifiers::shift());
        cx.run_until_parked();

        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 2, 3))
            );
        });

        // Type note and submit.
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test(
                "Keep casing consistent",
                window,
                cx,
            );
        });
        let submit = cx.debug_bounds("local-composer-3-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, Modifiers::none());
        cx.run_until_parked();

        // Nothing sent yet; comment is pending and inline card is shown.
        assert!(rec.posted.lock().is_empty());
        assert!(cx.debug_bounds("local-comment-0").is_some());
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );

        // Switch to Split layout and comment on the LEFT (old) side!
        git_view.update(cx, |gv, cx| gv.set_side_by_side_for_test(true, cx));
        cx.run_until_parked();
        let add_left = cx.debug_bounds("local-add-1-LEFT").unwrap().center();
        cx.simulate_click(add_left, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Why remove two?", window, cx);
        });
        let submit_left = cx.debug_bounds("local-composer-1-LEFT-submit").unwrap().center();
        cx.simulate_click(submit_left, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            2
        );

        // Add a comment on alpha.txt (which sorts before notes.txt in file order) via vcs.add-comment command.
        git_view.update(cx, |gv, cx| gv.select_file_for_test("alpha.txt", false, cx));
        eventually(cx, "alpha.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("alpha.txt"))
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.add-comment", window, cx));
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Document alpha", window, cx);
        });
        let submit_alpha = cx.debug_bounds("local-composer-0-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit_alpha, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            3
        );

        // Open the pending-comments tray via command; verify all 4 agents are available.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.comments-tray", window, cx));
        cx.run_until_parked();
        assert!(git_view.read_with(cx, |gv, _| gv.comments_for_test().is_tray_open()));
        assert!(cx.debug_bounds("diff-comments-tray").is_some());
        git_view.read_with(cx, |gv, _| {
            assert_eq!(gv.comments_for_test().agents_for_test().len(), 4);
        });

        // Edit comment 0 in the tray (alpha.txt), delete comment 1 (notes.txt old line 2).
        let edit_btn = cx.debug_bounds("tray-edit-0").unwrap().center();
        cx.simulate_click(edit_btn, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test(
                "Document alpha clearly",
                window,
                cx,
            );
        });
        let save_btn = cx.debug_bounds("tray-edit-composer-0-submit").unwrap().center();
        cx.simulate_click(save_btn, Modifiers::none());
        cx.run_until_parked();

        let del_btn = cx.debug_bounds("tray-delete-1").unwrap().center();
        cx.simulate_click(del_btn, Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            2
        );

        // If delivery fails (agent blocked at prompt), comments stay pending!
        *rec.refuse.lock() = Some("Claude is waiting at a prompt.".to_owned());
        let send_btn = cx.debug_bounds("diff-comments-send").unwrap().center();
        cx.simulate_click(send_btn, Modifiers::none());
        eventually(cx, "failed send clears sending flag", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            2
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );

        // Now allow send: one batch prompt arrives in file order (alpha.txt then notes.txt)!
        *rec.refuse.lock() = None;
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "comments delivered", |_| !rec.posted.lock().is_empty());

        let posted = rec.posted.lock().clone();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].0, "agent-claude");
        assert!(posted[0].2, "should submit with Enter");
        let prompt = &posted[0].1;
        let alpha_pos = prompt.find("1. `alpha.txt` (line 1)").expect(prompt);
        let notes_pos = prompt.find("2. `notes.txt` (lines 2-3)").expect(prompt);
        assert!(alpha_pos < notes_pos, "must be in file order: {prompt}");
        assert!(prompt.contains("Quoted diff:\n> ```diff\n"), "{prompt}");
        assert!(prompt.contains("Document alpha clearly"), "{prompt}");
        assert!(prompt.contains("Keep casing consistent"), "{prompt}");

        // After sending, comments are kept as Sent, and can be cleared.
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            0
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            2
        );
        assert_eq!(
            view.read_with(cx, |app, cx| {
                app.core.read(cx).diff_comments.last_agent_id(&scratch.worktree).map(str::to_owned)
            }),
            Some("agent-claude".to_owned())
        );

        // Clear sent comments.
        view.update_in(cx, |app, window, cx| {
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::ClearSent,
                window,
                cx,
            );
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );
    }

    #[gpui_kit::test]
    fn pending_comments_persist_across_tab_switches_and_restart(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        let add = cx.debug_bounds("local-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Survives restart", window, cx);
        });
        let submit = cx.debug_bounds("local-composer-2-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, Modifiers::none());

        let file = Paths::new(&scratch.config).diff_comments_file();
        eventually(cx, "diff-comments.json written", |_| file.is_file());

        // Toggle VCS view off and back on (tab/view switch): comment persists.
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        view.update_in(cx, |app, window, cx| app.run_command("vcs-view", window, cx));
        cx.run_until_parked();
        assert_eq!(git_view.read_with(cx, |gv, _| gv.comments_for_test().pending_count()), 1);

        // Simulate app restart with a fresh AppView reading the same data directory.
        let paths = Paths::new(&scratch.config);
        let (restarted, cx2) =
            cx.add_window_view(|window, cx| AppView::with_paths(paths, false, window, cx));
        eventually(cx2, "restarted app loads diff-comments.json", |cx| {
            restarted.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.diff_comments_loaded
                    && core.diff_comments.pending_count(&scratch.worktree) == 1
            })
        });
        restarted.read_with(cx2, |app, cx| {
            let comments = app.core.read(cx).diff_comments.comments(&scratch.worktree);
            assert_eq!(comments.len(), 1);
            assert_eq!(comments[0].body, "Survives restart");
            assert_eq!(comments[0].status, CommentStatus::Pending);
        });
    }

    #[gpui_kit::test]
    fn reanchors_and_marks_outdated_when_file_changes_under_comment(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\nthree\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        let add = cx.debug_bounds("local-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Watch line TWO", window, cx);
        });
        let submit = cx.debug_bounds("local-composer-2-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, Modifiers::none());
        cx.run_until_parked();

        // Agent inserts two lines above: TWO shifts from line 2 to line 4 and re-anchors cleanly.
        std::fs::write(scratch.repo.join("notes.txt"), "// a\n// b\none\nTWO\nthree\n").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("vcs.refresh", window, cx));
        eventually(cx, "comment re-anchored to line 4", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .diff_comments
                    .comments(&scratch.worktree)
                    .first()
                    .is_some_and(|c| c.start_line == 4 && c.end_line == 4 && !c.outdated)
            })
        });

        // Agent rewrites TWO -> CHANGED: comment becomes outdated and renders above hunks.
        std::fs::write(scratch.repo.join("notes.txt"), "// a\n// b\none\nCHANGED\nthree\n")
            .unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("vcs.refresh", window, cx));
        eventually(cx, "comment marked outdated", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .diff_comments
                    .comments(&scratch.worktree)
                    .first()
                    .is_some_and(|c| c.outdated)
            })
        });
        cx.run_until_parked();
        // Outdated comment still renders in the diff view (above the hunks).
        assert!(cx.debug_bounds("local-comment-0").is_some());
    }

    #[gpui_kit::test]
    fn no_running_agent_offers_starting_new_agent_and_passes_prompt(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        // Missing binary keeps comments pending and reports an error.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.codex_path = Some("/nonexistent/tempest-test-codex".into());
            });
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        // Default recipient with no running agents is StartNew(Claude).
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().recipient_for_test(),
                Some(CommentRecipient::StartNew(PaneTabKind::Claude))
            );
        });

        let add = cx.debug_bounds("local-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Fix typo", window, cx);
        });
        let submit = cx.debug_bounds("local-composer-2-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, Modifiers::none());
        cx.run_until_parked();

        // Trying to start missing Codex keeps the comment pending.
        git_view.update(cx, |gv, cx| {
            gv.comments_mut_for_test()
                .select_recipient(CommentRecipient::StartNew(PaneTabKind::Codex));
            gv.send_comments_command(cx).unwrap();
        });
        eventually(cx, "missing binary notice shown", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );

        // Point codex_path at a stand-in executable: starting Codex succeeds and marks sent.
        let fake_codex = scratch.config.join("fake-codex");
        let args_out = scratch.config.join("codex-args.txt");
        let args_tmp = scratch.config.join("codex-args.tmp");
        std::fs::write(
            &fake_codex,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}' && mv '{}' '{}'\n",
                args_tmp.display(),
                args_tmp.display(),
                args_out.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let zdotdir = scratch.config.join("empty-zdotdir");
        std::fs::create_dir_all(&zdotdir).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.test_zdotdir = Some(zdotdir);
                core.config.codex_path = Some(fake_codex.to_string_lossy().into_owned());
            });
        });

        git_view.update(cx, |gv, cx| gv.send_comments_command(cx)).unwrap();
        eventually(cx, "codex tab started and marked comment sent", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                app.current_pane(cx)
                    .and_then(|p| p.selected_tab())
                    .is_some_and(|t| t.kind == PaneTabKind::Codex)
                    && core.pending_launch_comments.is_empty()
                    && !core.diff_comments_sending.contains(&scratch.worktree)
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            0
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            1
        );
        eventually(cx, "stand-in codex received the batch prompt", |_| args_out.is_file());
        let received = std::fs::read_to_string(&args_out).unwrap();
        assert!(received.contains("notes.txt"), "{received}");
        assert!(received.contains("Fix typo"), "{received}");
    }

    #[gpui_kit::test]
    fn this_session_scope_shows_session_baseline_diff(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let session_id = "cccccccc-1111-2222-3333-dddddddddddd";
        // Commit an intermediate edit, then let the session edit it further so
        // the session baseline differs from HEAD!
        let file_path = scratch.repo.join("notes.txt");
        std::fs::write(&file_path, "one\nsession-edit\n").unwrap();
        git(&scratch.repo, &["add", "-A"]);
        git(&scratch.repo, &["commit", "-q", "-m", "committed by agent"]);

        let claude = scratch._dir.path().join("claude");
        let backup_dir = claude.join("file-history").join(session_id);
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("notes-v1"), "one\noriginal-before-session\n").unwrap();
        let project = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{session_id}.jsonl"));
        let lines = [
            json!({
                "type": "file-history-snapshot",
                "snapshot": {
                    "trackedFileBackups": {
                        file_path.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "notes-v1"
                        }
                    }
                }
            })
            .to_string(),
            json!({
                "type": "assistant",
                "message": {
                    "content": [{
                        "type": "tool_use",
                        "id": "call-1",
                        "name": "Edit",
                        "input": {
                            "file_path": file_path.to_string_lossy().as_ref(),
                            "old_string": "original-before-session",
                            "new_string": "session-edit"
                        }
                    }]
                }
            })
            .to_string(),
        ];
        std::fs::write(&transcript, format!("{}\n", lines.join("\n"))).unwrap();

        // Point AppView's insights_service at the scratch claude dir and attach an agent tab
        // behind the shell tab with this session_id.
        let service = Arc::new(Mutex::new(Service::new(
            claude.clone(),
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("agy"),
        )));
        view.update(cx, |app, cx| {
            let (path, tree) =
                app.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone())).unwrap();
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some("session-agent".to_owned());
                tab.session_id = Some(session_id.to_owned());
                pane.tabs.push(tab);
                pane
            });
            app.core.update(cx, |core, _| {
                core.insights_service = service;
                core.trees.insert(path, tree);
            });
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        git_view.update(cx, |gv, cx| gv.set_scope_for_test(DiffScope::SessionChanges, cx));
        eventually(cx, "session scope lists notes.txt and loads baseline diff", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.scoped_files_for_test() == vec!["notes.txt".to_owned()]
                    && gv.diff_loaded_path_for_test() == Some("notes.txt")
            })
        });
        git_view.read_with(cx, |gv, _| {
            assert_eq!(gv.diff_scope_key_for_test(), format!("session:claude:{session_id}"));
            assert!(gv.diff_error_for_test().is_none());
            assert!(gv.baseline_note_for_test().is_none());
        });

        // Switching to another agent session updates the scope key and invalidates
        // the previous session's diff so session B cannot mutate session A's comments.
        git_view.update(cx, |gv, cx| {
            gv.set_session_request(
                Some(InsightsRequest {
                    workspace_path: scratch.worktree.clone(),
                    agent_kind: Some(AgentKind::Claude),
                    session_id: Some("other-session-id".to_owned()),
                }),
                cx,
            );
        });
        eventually(cx, "other session clears previous file list", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_scope_key_for_test() == "session:claude:other-session-id"
                    && gv.scoped_files_for_test().is_empty()
                    && gv.diff_loaded_path_for_test().is_none()
            })
        });
    }

    #[test]
    fn diff_comment_commands_are_registered_available_and_rebindable() {
        for (id, default) in [
            ("vcs.add-comment", "cmd+alt+c"),
            ("vcs.comments-tray", "cmd+alt+l"),
            ("vcs.send-comments", "cmd+alt+enter"),
        ] {
            let cmd = get_command(id).expect("registered");
            assert_eq!(cmd.default_keybinding, Some(default));
            assert!(AVAILABLE_COMMANDS.contains(&id), "{id} not available");
        }
        let mut keymap = Keymap::new(None);
        assert_eq!(keymap.press("cmd+alt+c"), KeyOutcome::Run("vcs.add-comment"));
        assert_eq!(keymap.press("cmd+alt+l"), KeyOutcome::Run("vcs.comments-tray"));
        assert_eq!(keymap.press("cmd+alt+enter"), KeyOutcome::Run("vcs.send-comments"));

        let mut overrides = KeybindingOverrides::new();
        overrides.insert("vcs.add-comment".into(), Some("cmd+shift+c".into()));
        let mut custom = Keymap::new(Some(&overrides));
        assert_eq!(custom.press("cmd+alt+c"), KeyOutcome::Unbound);
        assert_eq!(custom.press("cmd+shift+c"), KeyOutcome::Run("vcs.add-comment"));
    }

    #[gpui_kit::test]
    fn starting_agent_that_fails_to_spawn_keeps_comments_pending(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        // A locally resolvable executable with a nonexistent interpreter fails at
        // PTY spawn time (after PathResolver and AgentLauncher succeed).
        let broken_bin = scratch.config.join("broken-claude");
        std::fs::write(&broken_bin, "#!/nonexistent/tempest-missing-interpreter\n").unwrap();
        std::fs::set_permissions(&broken_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let zdotdir = scratch.config.join("empty-zdotdir");
        std::fs::create_dir_all(&zdotdir).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.test_zdotdir = Some(zdotdir);
                core.config.claude_path = Some(broken_bin.to_string_lossy().into_owned());
            });
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt diff ready", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        let add = cx.debug_bounds("local-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Keep on failure", window, cx);
        });
        let submit = cx.debug_bounds("local-composer-2-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, Modifiers::none());
        cx.run_until_parked();

        git_view.update(cx, |gv, cx| {
            gv.comments_mut_for_test()
                .select_recipient(CommentRecipient::StartNew(PaneTabKind::Claude));
            gv.send_comments_command(cx).unwrap();
        });
        eventually(cx, "spawn failure clears sending and surfaces error", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.diff_comments_sending.contains(&scratch.worktree)
                    && core.pending_launch_comments.is_empty()
                    && active_notice(app, cx).is_some()
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );
    }

    #[gpui_kit::test]
    fn host_folder_start_new_agent_does_not_preflight_local_binary_and_keeps_pending_without_host(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let remote = "ssh://devbox/srv/project".to_owned();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.claude_path = Some("/nonexistent/local-claude".to_owned());
                core.diff_comments.add_comment(
                    &remote,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "lib.rs".to_owned(),
                        side: DiffSide::Right,
                        start_line: 1,
                        end_line: 1,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["fn main() {}".to_owned()],
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                        body: "Remote review".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                remote.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        eventually(cx, "remote send finishes without host", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&remote)
                    && active_notice(app, cx).is_some()
            })
        });
        let notice = view.read_with(cx, |app, cx| active_notice(app, cx).unwrap());
        assert!(
            notice.contains("herdr-core"),
            "should fail on missing host, not local binary: {notice}"
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).diff_comments.pending_count(&remote)),
            1
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).diff_comments.sent_count(&remote)),
            0
        );
    }

    #[gpui_kit::test]
    fn unhosted_clipboard_fallback_keeps_comments_pending_for_retry(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        let add = cx.debug_bounds("local-add-2-RIGHT").unwrap().center();
        cx.simulate_click(add, Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Needs retry", window, cx);
        });
        let submit = cx.debug_bounds("local-composer-2-RIGHT-submit").unwrap().center();
        cx.simulate_click(submit, Modifiers::none());
        cx.run_until_parked();

        // With no herdr-core host and no pick_post, send copies to clipboard and
        // leaves the comment Pending so Clear Sent cannot discard an undelivered note.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "clipboard fallback finishes", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );
        let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        assert!(copied.contains("Needs retry"), "{copied}");

        // Retrying once delivery is available sends and marks it Sent.
        let rec = install_recorder(&view, cx);
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "retry delivers comment", |_| !rec.posted.lock().is_empty());
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            0
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            1
        );
    }

    #[gpui_kit::test]
    fn in_flight_send_locks_editing_and_preserves_intervening_edits_as_pending(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);

        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\nTHREE\n").unwrap();
        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        // Add two pending comments.
        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("First note", window, cx);
        });
        click(cx, "local-composer-2-RIGHT-submit", Modifiers::none());
        cx.run_until_parked();

        click(cx, "local-add-3-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Second note", window, cx);
        });
        click(cx, "local-composer-3-RIGHT-submit", Modifiers::none());
        cx.run_until_parked();

        let (id1, id2) = view.read_with(cx, |app, cx| {
            let cs = app.core.read(cx).diff_comments.comments(&scratch.worktree);
            (cs[0].id.clone(), cs[1].id.clone())
        });

        // Start a send: while in flight (before the async task settles), both
        // UI editing and AppView edit/delete actions on locked IDs are refused.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        view.read_with(cx, |app, cx| {
            let locked = app.core.read(cx).diff_comments_in_flight.get(&scratch.worktree).unwrap();
            assert!(locked.contains(&id1) && locked.contains(&id2));
        });
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().start_edit(None, false, id1.clone(), None, window, cx);
            assert!(gv.comments_for_test().active_composer_range().is_none());
        });
        view.update_in(cx, |app, window, cx| {
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::Edit { id: id1.clone(), body: "Blocked edit".to_owned() },
                window,
                cx,
            );
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::Delete { id: id2.clone() },
                window,
                cx,
            );
        });
        view.read_with(cx, |app, cx| {
            let cs = app.core.read(cx).diff_comments.comments(&scratch.worktree);
            assert_eq!(cs.len(), 2);
            assert_eq!(cs[0].body, "First note");
        });

        // Finish delivery and verify both comments were delivered as originally written.
        eventually(cx, "send finishes", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
            })
        });
        assert_eq!(rec.posted.lock().len(), 1);
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            2
        );

        // Now test an intervening mutation during an in-flight StartNew launch:
        // a stand-in agent runs until the test opens its gate, while
        // pending_launch_comments holds the submitted snapshot; mutating id3
        // mid-flight must leave id3 Pending while unmodified id4 is marked Sent.
        // A gate rather than a short sleep: on a busy machine the agent could
        // exit before the test ever saw the batch registered.
        let slow_claude = scratch.config.join("slow-claude");
        let gate = scratch.config.join("slow-claude-gate");
        std::fs::write(
            &slow_claude,
            format!(
                "#!/bin/sh\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 3000 ]; do sleep 0.02; i=$((i+1)); done\n",
                gate.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&slow_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let zdotdir = scratch.config.join("empty-zdotdir-inflight");
        std::fs::create_dir_all(&zdotdir).unwrap();
        let (id3, id4) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.test_zdotdir = Some(zdotdir);
                core.config.claude_path = Some(slow_claude.to_string_lossy().into_owned());
                let make = |line: usize, body: &str| tempest_core::diff_comments::NewDiffComment {
                    file_path: "notes.txt".to_owned(),
                    side: DiffSide::Right,
                    start_line: line,
                    end_line: line,
                    quoted_lines: Vec::new(),
                    anchor_lines: vec![if line == 2 { "TWO" } else { "THREE" }.to_owned()],
                    context_before: Vec::new(),
                    context_after: Vec::new(),
                    body: body.to_owned(),
                    scope: Some("working".to_owned()),
                };
                let c3 =
                    core.diff_comments.add_comment(&scratch.worktree, make(2, "Before edit"), 100);
                let c4 =
                    core.diff_comments.add_comment(&scratch.worktree, make(3, "Unchanged"), 101);
                (c3.id, c4.id)
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        // Wait until the launch batch has snapshotted `submitted` and is waiting
        // on the new terminal to finish starting.
        eventually(cx, "launch batch registered in pending_launch_comments", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).pending_launch_comments.is_empty())
        });
        // Simulate an intervening edit to id3 before launch acknowledgement arrives.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                assert!(core.diff_comments.edit_comment(
                    &scratch.worktree,
                    &id3,
                    "Edited mid-flight".into(),
                    999,
                ));
            });
        });
        std::fs::write(&gate, "").unwrap();
        eventually(cx, "launch batch completes", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.pending_launch_comments.is_empty()
                    && !core.diff_comments_sending.contains(&scratch.worktree)
            })
        });
        view.read_with(cx, |app, cx| {
            let cs = app.core.read(cx).diff_comments.comments(&scratch.worktree);
            let c3 = cs.iter().find(|c| c.id == id3).unwrap();
            let c4 = cs.iter().find(|c| c.id == id4).unwrap();
            assert_eq!(c3.status, CommentStatus::Pending);
            assert_eq!(c3.body, "Edited mid-flight");
            assert_eq!(c4.status, CommentStatus::Sent);
        });
    }

    #[gpui_kit::test]
    fn quit_flush_writes_newest_snapshot_while_older_write_is_held_in_flight(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let new_comment = |body: &str| tempest_core::diff_comments::NewDiffComment {
            file_path: "notes.txt".to_owned(),
            side: DiffSide::Right,
            start_line: 1,
            end_line: 1,
            quoted_lines: Vec::new(),
            anchor_lines: vec!["one".to_owned()],
            context_before: Vec::new(),
            context_after: Vec::new(),
            body: body.to_owned(),
            scope: Some("working".to_owned()),
        };

        // Hold the shared generation lock to simulate an older slow write in flight.
        let lock = view.read_with(cx, |app, cx| app.core.read(cx).diff_comments_written.clone());
        let guard = lock.lock();

        // Schedule snapshot #1 then immediately add comment #2 (snapshot #2)
        // and request the quit flush while snapshot #1 is still blocked.
        let quit_write = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments.add_comment(&scratch.worktree, new_comment("first"), 10);
            });
            app.save_diff_comments(cx);
            app.core.update(cx, |core, _| {
                core.diff_comments.add_comment(&scratch.worktree, new_comment("second"), 20);
            });
            app.save_diff_comments(cx);
            app.diff_comments_for_quit(cx).expect("quit flush write")
        });

        let handle = std::thread::spawn(quit_write);
        drop(guard);
        handle.join().unwrap().unwrap();
        cx.run_until_parked();

        let disk = tempest_core::diff_comments::DiffCommentStore::load(
            tempest_core::diff_comments::DiffCommentStore::file(&Paths::new(
                scratch.config.clone(),
            )),
        );
        let bodies: Vec<&str> =
            disk.comments(&scratch.worktree).iter().map(|c| c.body.as_str()).collect();
        assert_eq!(bodies, vec!["first", "second"]);
    }

    #[gpui_kit::test]
    fn explicit_recipient_selection_survives_refresh_and_disappeared_agent_refuses_fallback(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(
            &view,
            cx,
            &[
                (PaneTabKind::Claude, "agent-claude", "Claude"),
                (PaneTabKind::Codex, "agent-codex", "Codex"),
            ],
        );
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Check explicit", window, cx);
        });
        click(cx, "local-composer-2-RIGHT-submit", Modifiers::none());
        cx.run_until_parked();

        // Explicitly choose "Start Codex" even though Claude and Codex are running.
        git_view.update(cx, |gv, cx| {
            gv.comments_mut_for_test()
                .select_recipient(CommentRecipient::StartNew(PaneTabKind::Codex));
            cx.notify();
        });
        // Refreshing agents (as editing a note or triggering the send shortcut does)
        // must keep StartNew(Codex) instead of switching back to running Claude.
        view.update(cx, |app, cx| app.sync_vcs_agents(&scratch.worktree, cx));
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().recipient_for_test(),
                Some(CommentRecipient::StartNew(PaneTabKind::Codex))
            );
        });

        // Explicitly choose running Codex, then have Codex disappear before send.
        git_view.update(cx, |gv, cx| {
            gv.comments_mut_for_test().select_recipient(CommentRecipient::Running(PickAgent {
                id: "agent-codex".into(),
                label: "Codex".into(),
                remote: false,
                worktree: Some(scratch.worktree.clone()),
                kind: Some("codex".into()),
                address: Some("t-agent-codex".into()),
                ..Default::default()
            }));
            cx.notify();
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.remove("agent-codex");
            });
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        cx.run_until_parked();

        // Must NOT silently send to running Claude!
        assert!(rec.posted.lock().is_empty());
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
        git_view.read_with(cx, |gv, _| {
            assert_eq!(gv.comments_for_test().recipient_for_test(), None);
        });

        // Closing VCS view and running the global `vcs.send-comments` shortcut
        // must STILL respect the cached view's explicit selection (both disappeared
        // running agent refusal AND explicit StartNew choice).
        view.update(cx, |app, cx| {
            app.vcs_mode.remove(&scratch.worktree);
            clear_notice(app, cx);
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        cx.run_until_parked();
        assert!(rec.posted.lock().is_empty(), "closed VCS must not fall back to Claude");
        assert!(
            view.read_with(cx, |app, cx| active_notice(app, cx)
                .as_deref()
                .is_some_and(|n| n.contains("no longer running"))),
            "closed VCS refusal must surface notice"
        );

        // Explicitly choose StartNew(Codex), close VCS view, point codex_path at
        // a missing binary, and press global send: must attempt StartNew(Codex)
        // instead of silently sending to running Claude!
        git_view.update(cx, |gv, cx| {
            gv.comments_mut_for_test()
                .select_recipient(CommentRecipient::StartNew(PaneTabKind::Codex));
            cx.notify();
        });
        view.update(cx, |app, cx| {
            app.vcs_mode.remove(&scratch.worktree);
            app.core.update(cx, |core, _| {
                core.config.codex_path = Some("/nonexistent/tempest-missing-codex-closed".into());
            });
            clear_notice(app, cx);
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(
            cx,
            "closed VCS StartNew(Codex) finishes without falling back to Claude",
            |cx| {
                view.read_with(cx, |app, cx| {
                    !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                        && active_notice(app, cx).is_some()
                })
            },
        );
        assert!(rec.posted.lock().is_empty(), "StartNew(Codex) must not post to Claude");
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
    }

    #[gpui_kit::test]
    fn tray_jump_restores_saved_scope_and_inline_cards_filter_by_scope(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        // Make mixed.txt have distinct staged and unstaged diffs!
        let mixed = scratch.repo.join("mixed.txt");
        std::fs::write(&mixed, "base\noriginal\n").unwrap();
        git(&scratch.repo, &["add", "mixed.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "add mixed"]);
        std::fs::write(&mixed, "base\nstaged-change\n").unwrap();
        git(&scratch.repo, &["add", "mixed.txt"]);
        std::fs::write(&mixed, "base\nworking-change\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "both staged and unstaged mixed.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("mixed.txt", true)
                    && gv.has_status_file_for_test("mixed.txt", false)
            })
        });

        // Select STAGED mixed.txt and leave a comment.
        git_view.update(cx, |gv, cx| gv.select_file_for_test("mixed.txt", true, cx));
        eventually(cx, "staged diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_loaded_path_for_test() == Some("mixed.txt")
                    && gv.diff_scope_key_for_test() == "staged"
            })
        });
        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Staged note", window, cx);
        });
        click(cx, "local-composer-2-RIGHT-submit", Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("local-comment-0").is_some());

        // Switch to WORKING mixed.txt: the staged comment must NOT render inline here!
        git_view.update(cx, |gv, cx| gv.select_file_for_test("mixed.txt", false, cx));
        eventually(cx, "working diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_loaded_path_for_test() == Some("mixed.txt")
                    && gv.diff_scope_key_for_test() == "working"
            })
        });
        assert!(cx.debug_bounds("local-comment-0").is_none());

        // Open tray and click jump on the staged comment -> switches back to staged!
        view.update_in(cx, |app, window, cx| app.run_command("vcs.comments-tray", window, cx));
        cx.run_until_parked();
        let jump = cx.debug_bounds("tray-comment-jump-0").unwrap().center();
        cx.simulate_click(jump, Modifiers::none());
        eventually(cx, "tray jump switches back to staged scope", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_scope_key_for_test() == "staged"
                    && gv.diff_loaded_path_for_test() == Some("mixed.txt")
            })
        });
        assert!(cx.debug_bounds("local-comment-0").is_some());
    }

    #[gpui_kit::test]
    fn range_selection_reversing_gestures_and_split_to_unified_composer(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(
            scratch.repo.join("notes.txt"),
            "one\nline2\nline3\nline4\nline5\nline6\nline7\n",
        )
        .unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt diff loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        // Row indices in unified diff: 0=Context(1), 1=Removed(2), 2=Added(2), 3=Added(3),
        // 4=Added(4), 5=Added(5), 6=Added(6), 7=Added(7).
        // Click line 5 (row 5), Shift+click line 3 (row 3) -> 3..=5, then Shift+click
        // line 7 (row 7) -> must pivot around immutable origin 5 to produce 5..=7!
        click(cx, "local-add-5-RIGHT", Modifiers::none());
        cx.run_until_parked();
        click(cx, "local-add-3-RIGHT", Modifiers::shift());
        cx.run_until_parked();
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 3, 5))
            );
        });
        click(cx, "local-add-7-RIGHT", Modifiers::shift());
        cx.run_until_parked();
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 5, 7))
            );
        });

        // Type draft text, cancel, then start a drag from 4 -> 6 -> back to 4:
        // textarea must be cleared and range must collapse back to 4..=4!
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("stale draft", window, cx);
            let shown = gv.diff_loaded_path_for_test().map(|_| ());
            assert!(shown.is_some());
            gv.comments_mut_for_test().close_composer(None, false);
        });
        cx.run_until_parked();
        let shown = git_view.read_with(cx, |gv, _| gv.diff_for_test().cloned().unwrap());
        git_view.update_in(cx, |gv, window, cx| {
            let scope = gv.diff_scope_key_for_test();
            gv.comments_mut_for_test().start_gutter_drag(&shown, &scope, DiffSide::Right, 4);
            assert!(gv.comments_mut_for_test().move_gutter_drag(
                &shown,
                false,
                DiffSide::Right,
                6,
                window,
                cx,
            ));
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 4, 6))
            );
            assert_eq!(gv.comments_for_test().composer_text_for_test(cx), "");
            assert!(gv.comments_mut_for_test().move_gutter_drag(
                &shown,
                false,
                DiffSide::Right,
                4,
                window,
                cx,
            ));
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 4, 4))
            );
            gv.comments_mut_for_test().finish_gutter_drag(window, cx);
        });

        // Open a Split LEFT draft on context row 0 (line 1), switch to Unified:
        // composer must remain visible and submittable!
        git_view.update(cx, |gv, cx| gv.set_side_by_side_for_test(true, cx));
        cx.run_until_parked();
        click(cx, "local-add-0-LEFT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Left context note", window, cx);
        });
        git_view.update(cx, |gv, cx| gv.set_side_by_side_for_test(false, cx));
        cx.run_until_parked();
        click(cx, "local-composer-0-LEFT-submit", Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );

        // Open a draft on line 2, then modify line 2 on disk and refresh:
        // draft must be invalidated instead of silently capturing different code!
        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        assert!(
            git_view
                .read_with(cx, |gv, _| gv.comments_for_test().active_composer_range().is_some())
        );
        std::fs::write(
            scratch.repo.join("notes.txt"),
            "one\nCOMPLETELY DIFFERENT\nline3\nline4\nline5\nline6\nline7\n",
        )
        .unwrap();
        git_view.update(cx, |gv, cx| gv.refresh(cx));
        eventually(cx, "draft invalidated when selected line changes", |cx| {
            git_view.read_with(cx, |gv, _| gv.comments_for_test().active_composer_range().is_none())
        });
    }

    #[gpui_kit::test]
    fn pre_send_reconciles_off_screen_edited_and_reverted_files(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);

        // Commit base versions of a.txt and b.txt.
        std::fs::write(scratch.repo.join("a.txt"), "top\nold_a\nbottom\n").unwrap();
        std::fs::write(scratch.repo.join("b.txt"), "b1\nold_b\nb3\n").unwrap();
        git(&scratch.repo, &["add", "a.txt", "b.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "base a and b"]);

        // Modify both files in working tree.
        std::fs::write(scratch.repo.join("a.txt"), "top\ntarget_a\nbottom\n").unwrap();
        std::fs::write(scratch.repo.join("b.txt"), "b1\ntarget_b\nb3\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "a.txt and b.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("a.txt", false)
                    && gv.has_status_file_for_test("b.txt", false)
            })
        });

        // Comment on a.txt line 2.
        git_view.update(cx, |gv, cx| gv.select_file_for_test("a.txt", false, cx));
        eventually(cx, "a.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("a.txt"))
        });
        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Note on a", window, cx);
        });
        click(cx, "local-composer-2-RIGHT-submit", Modifiers::none());
        cx.run_until_parked();

        // Switch to b.txt and comment on line 2 (a.txt is now off screen).
        git_view.update(cx, |gv, cx| gv.select_file_for_test("b.txt", false, cx));
        eventually(cx, "b.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("b.txt"))
        });
        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.update_in(cx, |gv, window, cx| {
            gv.comments_mut_for_test().set_composer_text_for_test("Note on b", window, cx);
        });
        click(cx, "local-composer-2-RIGHT-submit", Modifiers::none());
        cx.run_until_parked();

        // Behind the scenes: shift a.txt down by 2 lines AND revert b.txt to clean HEAD!
        std::fs::write(scratch.repo.join("a.txt"), "extra1\nextra2\ntop\ntarget_a\nbottom\n")
            .unwrap();
        std::fs::write(scratch.repo.join("b.txt"), "b1\nold_b\nb3\n").unwrap();

        // Send WITHOUT refreshing either file on screen.
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "batch delivered", |_| !rec.posted.lock().is_empty());

        let prompt = rec.posted.lock()[0].1.clone();
        assert!(
            prompt.contains("1. `a.txt` (line 4)"),
            "off-screen shifted file must be re-anchored before send: {prompt}"
        );
        assert!(
            prompt.contains("2. `b.txt` (line 2, outdated"),
            "reverted-to-clean file must be marked outdated before send: {prompt}"
        );
    }

    #[gpui_kit::test]
    fn delayed_launch_failure_and_hosted_hook_confirmation_control_sent_state(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        // A script that starts cleanly, runs shell init for 300ms (longer than the
        // removed 150ms timer), and then exits nonzero must keep comments Pending!
        let slow_fail = scratch.config.join("slow-fail-claude");
        std::fs::write(&slow_fail, "#!/bin/sh\nsleep 0.3\nexit 1\n").unwrap();
        std::fs::set_permissions(&slow_fail, std::fs::Permissions::from_mode(0o755)).unwrap();
        let zdotdir = scratch.config.join("empty-zdotdir-delayed");
        std::fs::create_dir_all(&zdotdir).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.test_zdotdir = Some(zdotdir);
                core.config.claude_path = Some(slow_fail.to_string_lossy().into_owned());
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 2,
                        end_line: 2,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["TWO".to_owned()],
                        context_before: vec!["one".to_owned()],
                        context_after: Vec::new(),
                        body: "Must survive delayed failure".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        eventually(cx, "delayed failure completes and clears sending", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.pending_launch_comments.is_empty()
                    && !core.diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );

        // Now verify hosted agent readiness confirmation:
        // 1) Started consumes first_prompts and sets started = true, but keeps comments Pending.
        // 2) Hosted agent hook confirmation marks the batch Sent without waiting for exit.
        let sleeping = scratch.config.join("stay-alive-claude");
        std::fs::write(&sleeping, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&sleeping, std::fs::Permissions::from_mode(0o755)).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.claude_path = Some(sleeping.to_string_lossy().into_owned());
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        eventually(cx, "stay-alive launch starts", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).pending_launch_comments.values().any(|p| p.started)
            })
        });
        let term_id = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let (id, pending) = core.pending_launch_comments.iter().next().unwrap();
            assert!(pending.started);
            assert!(
                !core.first_prompts.contains_key(&(scratch.worktree.clone(), id.clone())),
                "Started must consume first_prompts"
            );
            assert_eq!(core.diff_comments.pending_count(&scratch.worktree), 1);
            assert_eq!(core.diff_comments.sent_count(&scratch.worktree), 0);
            id.clone()
        });
        view.update(cx, |app, cx| app.confirm_hosted_agent_ready(&scratch.worktree, &term_id, cx));
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            0
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            1
        );
    }

    #[gpui_kit::test]
    fn pre_send_rejects_file_replaced_by_external_symlink_or_fifo_and_keeps_pending(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 2,
                        end_line: 2,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["TWO".to_owned()],
                        context_before: vec!["one".to_owned()],
                        context_after: Vec::new(),
                        body: "Check notes".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
            });
        });

        // 1) Replace notes.txt with a symlink pointing outside the worktree.
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "secret-outside-worktree\n").unwrap();
        std::fs::remove_file(scratch.repo.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(&secret, scratch.repo.join("notes.txt")).unwrap();

        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "external symlink rejected before send", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert!(rec.posted.lock().is_empty());
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );

        // 2) Replace notes.txt with a named pipe (FIFO): must fail without blocking!
        std::fs::remove_file(scratch.repo.join("notes.txt")).unwrap();
        let fifo_status = std::process::Command::new("mkfifo")
            .arg(scratch.repo.join("notes.txt"))
            .status()
            .unwrap();
        assert!(fifo_status.success());
        view.update(cx, clear_notice);

        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "fifo rejected without blocking", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert!(rec.posted.lock().is_empty());
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
    }

    #[gpui_kit::test]
    fn switching_scope_or_file_clears_shown_diff_and_tags_producing_scope(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let mixed = scratch.repo.join("mixed.txt");
        std::fs::write(&mixed, "base\noriginal\n").unwrap();
        git(&scratch.repo, &["add", "mixed.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "add mixed"]);
        std::fs::write(&mixed, "base\nstaged-change\n").unwrap();
        git(&scratch.repo, &["add", "mixed.txt"]);
        std::fs::write(&mixed, "base\nworking-change\n").unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "mixed.txt staged and working listed", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.has_status_file_for_test("mixed.txt", true)
                    && gv.has_status_file_for_test("mixed.txt", false)
            })
        });

        git_view.update(cx, |gv, cx| gv.select_file_for_test("mixed.txt", true, cx));
        eventually(cx, "staged loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_some_and(|d| d.path == "mixed.txt" && d.scope == "staged")
            })
        });

        // Switching to working must immediately clear the old staged ShownDiff so
        // no click or paint can capture staged rows under the working scope.
        git_view.update(cx, |gv, cx| {
            gv.select_file_for_test("mixed.txt", false, cx);
            assert!(
                gv.diff_for_test().is_none(),
                "old staged ShownDiff must be cleared immediately on scope switch"
            );
        });
        eventually(cx, "working loaded", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_some_and(|d| d.path == "mixed.txt" && d.scope == "working")
            })
        });
    }

    #[gpui_kit::test]
    fn pre_send_fails_when_session_baseline_becomes_unavailable_or_remote_disconnected(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);

        // Set up a valid session baseline initially, then delete the backup and
        // disable git so the baseline becomes unreadable before sending.
        let session_id = "eeeeeeee-1111-2222-3333-ffffffffffff";
        let claude = scratch._dir.path().join("claude-unavail");
        let backup_dir = claude.join("file-history").join(session_id);
        std::fs::create_dir_all(&backup_dir).unwrap();
        let backup_file = backup_dir.join("notes-v1");
        std::fs::write(&backup_file, "one\noriginal\n").unwrap();
        let project = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project).unwrap();
        let file_path = scratch.repo.join("notes.txt");
        std::fs::write(&file_path, "one\nedited\n").unwrap();
        let transcript = project.join(format!("{session_id}.jsonl"));
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({
                    "type": "file-history-snapshot",
                    "snapshot": {
                        "trackedFileBackups": {
                            file_path.to_string_lossy().as_ref(): {
                                "version": 1,
                                "backupFileName": "notes-v1"
                            }
                        }
                    }
                })
            ),
        )
        .unwrap();

        let service = Arc::new(Mutex::new(Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("agy"),
        )));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.insights_service = service;
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 2,
                        end_line: 2,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["edited".to_owned()],
                        context_before: vec!["one".to_owned()],
                        context_after: Vec::new(),
                        body: "Session note".to_owned(),
                        scope: Some(format!("session:claude:{session_id}")),
                    },
                    1,
                );
                // Make baseline unreadable/unavailable before sending.
                let _ = std::fs::remove_file(&backup_file);
                core.config.git_path = Some("/nonexistent/tempest-no-git".to_owned());
            });
        });

        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "unavailable session baseline fails send", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert!(rec.posted.lock().is_empty(), "must not silently send stale session quotes");
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );

        // Remote SSH worktree with no herdr-core connection also refuses to send
        // unverified comments even when a Running recipient is targeted.
        let remote = "ssh://devbox/srv/app".to_owned();
        view.update(cx, |app, cx| {
            clear_notice(app, cx);
            app.core.update(cx, |core, _| {
                core.diff_comments.add_comment(
                    &remote,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "src/lib.rs".to_owned(),
                        side: DiffSide::Right,
                        start_line: 1,
                        end_line: 1,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["fn a() {}".to_owned()],
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                        body: "Remote note".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    2,
                );
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                remote.clone(),
                CommentRecipient::Running(PickAgent {
                    id: "agent-claude".into(),
                    label: "Claude".into(),
                    remote: true,
                    worktree: Some(remote.clone()),
                    kind: Some("claude".into()),
                    address: Some("devbox/t-agent-claude".into()),
                    ..Default::default()
                }),
                window,
                cx,
            );
        });
        eventually(cx, "disconnected remote worktree fails validation", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&remote)
                    && active_notice(app, cx).is_some()
            })
        });
        assert!(rec.posted.lock().is_empty());
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).diff_comments.pending_count(&remote)),
            1
        );
    }

    #[gpui_kit::test]
    fn remember_session_updates_open_this_session_and_pinned_historical_session_survives_edits(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let sess_a = "11111111-aaaa-bbbb-cccc-111111111111";
        let sess_b = "22222222-aaaa-bbbb-cccc-222222222222";
        let file_path = scratch.repo.join("notes.txt");
        std::fs::write(&file_path, "one\nsession-edit\n").unwrap();

        let claude = scratch._dir.path().join("claude-sync");
        let project = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project).unwrap();
        for (sid, backup_name, before) in
            [(sess_a, "notes-a", "one\nbefore-a\n"), (sess_b, "notes-b", "one\nbefore-b\n")]
        {
            let bdir = claude.join("file-history").join(sid);
            std::fs::create_dir_all(&bdir).unwrap();
            std::fs::write(bdir.join(backup_name), before).unwrap();
            let lines = [
                json!({
                    "type": "file-history-snapshot",
                    "snapshot": {
                        "trackedFileBackups": {
                            file_path.to_string_lossy().as_ref(): {
                                "version": 1,
                                "backupFileName": backup_name
                            }
                        }
                    }
                })
                .to_string(),
                json!({
                    "type": "assistant",
                    "message": {
                        "content": [{
                            "type": "tool_use",
                            "id": "call-1",
                            "name": "Edit",
                            "input": {
                                "file_path": file_path.to_string_lossy().as_ref(),
                                "old_string": "before",
                                "new_string": "session-edit"
                            }
                        }]
                    }
                })
                .to_string(),
            ];
            std::fs::write(project.join(format!("{sid}.jsonl")), format!("{}\n", lines.join("\n")))
                .unwrap();
        }

        let service = Arc::new(Mutex::new(Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("agy"),
        )));
        view.update(cx, |app, cx| {
            let (path, tree) =
                app.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone())).unwrap();
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some("live-agent".to_owned());
                // Session ID not discovered yet!
                tab.session_id = None;
                pane.tabs.push(tab);
                pane
            });
            app.core.update(cx, |core, _| {
                core.insights_service = service;
                core.trees.insert(path, tree);
            });
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        git_view.update(cx, |gv, cx| gv.set_scope_for_test(DiffScope::SessionChanges, cx));
        cx.run_until_parked();

        // When herdr-core discovers session A for the running agent, remember_session
        // must push it straight into the already-open This Session view!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.remember_session("live-agent", &scratch.worktree, "claude", sess_a, cx)
            });
        });
        eventually(cx, "remember_session populates open This Session view", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_scope_key_for_test() == format!("session:claude:{sess_a}")
                    && gv.scoped_files_for_test() == vec!["notes.txt".to_owned()]
            })
        });

        // Add a comment on historical session B and jump to it from the tray.
        let id_b = view.update(cx, |app, cx| {
            let id = app.core.update(cx, |core, _| {
                core.diff_comments
                    .add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "notes.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: 2,
                            end_line: 2,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec!["session-edit".to_owned()],
                            context_before: vec!["one".to_owned()],
                            context_after: Vec::new(),
                            body: "Historical B note".to_owned(),
                            scope: Some(format!("session:claude:{sess_b}")),
                        },
                        10,
                    )
                    .id
            });
            app.sync_vcs_comments(&scratch.worktree, cx);
            id
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.comments-tray", window, cx));
        cx.run_until_parked();
        click(cx, "tray-comment-jump-0", Modifiers::none());
        eventually(cx, "tray jump pins historical session B", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_scope_key_for_test() == format!("session:claude:{sess_b}")
                    && gv.diff_loaded_path_for_test() == Some("notes.txt")
            })
        });

        // Editing a comment triggers sync_vcs_comments (which sends active session A);
        // the view must remain pinned to historical session B!
        view.update_in(cx, |app, window, cx| {
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::Edit { id: id_b, body: "Edited B note".to_owned() },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.diff_scope_key_for_test(),
                format!("session:claude:{sess_b}"),
                "comment edit must not reset a pinned historical session back to active session A"
            );
        });
    }

    #[gpui_kit::test]
    fn precomputed_placement_survives_reconciled_sync_and_scales_with_large_sent_history(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let mut base = String::new();
        let mut modified = String::new();
        for i in 1..=250 {
            base.push_str(&format!("line_{i}\n"));
            if i % 10 == 0 {
                modified.push_str(&format!("line_{i}_changed\n"));
            } else {
                modified.push_str(&format!("line_{i}\n"));
            }
        }
        std::fs::write(scratch.repo.join("big.txt"), &base).unwrap();
        git(&scratch.repo, &["add", "big.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "add big"]);
        std::fs::write(scratch.repo.join("big.txt"), &modified).unwrap();

        // Seed 25 pending comments on big.txt + 200 retained Sent comments on another file.
        let mut unrelated_id = String::new();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                for i in 1..=25 {
                    let line = i * 10;
                    core.diff_comments.add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "big.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: line,
                            end_line: line,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec![format!("line_{line}_changed")],
                            context_before: vec![format!("line_{}", line - 1)],
                            context_after: Vec::new(),
                            body: format!("Pending note {i}"),
                            scope: Some("working".to_owned()),
                        },
                        i as u64,
                    );
                }
                let c_other = core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "other.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 1,
                        end_line: 1,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["other".to_owned()],
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                        body: "Unrelated pending".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    50,
                );
                unrelated_id = c_other.id;
                for j in 0..200 {
                    let c = core.diff_comments.add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "archive.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: j + 1,
                            end_line: j + 1,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec![format!("sent_{j}")],
                            context_before: Vec::new(),
                            context_after: Vec::new(),
                            body: format!("Sent history {j}"),
                            scope: Some("working".to_owned()),
                        },
                        100 + j as u64,
                    );
                    let submitted = vec![SubmittedComment::from_comment(&c)];
                    core.diff_comments.mark_sent_matching(
                        &scratch.worktree,
                        &submitted,
                        Some("a1"),
                        "Claude",
                        500,
                    );
                }
            });
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "big.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("big.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("big.txt", false, cx));
        eventually(cx, "big.txt diff loaded with precomputed placement", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_some_and(|shown| {
                    shown.path == "big.txt"
                        && gv.comments_for_test().has_fresh_placement(shown, &shown.scope)
                })
            })
        });

        // Editing an unrelated file's comment must NOT invalidate big.txt's precomputed placement!
        view.update_in(cx, |app, window, cx| {
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::Edit {
                    id: unrelated_id,
                    body: "Edited unrelated note".to_owned(),
                },
                window,
                cx,
            );
        });
        git_view.read_with(cx, |gv, _| {
            let shown = gv.diff_for_test().unwrap();
            assert!(
                gv.comments_for_test().has_fresh_placement(shown, &shown.scope),
                "unrelated file edit must keep big.txt's precomputed placement fresh"
            );
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("local-comment-0").is_some());

        // Repainting must perform ZERO comment fingerprint scans on the UI thread!
        let (before_scans, before_renders) = git_view.read_with(cx, |gv, _| {
            (
                gv.comments_for_test().fingerprint_scans_for_test(),
                gv.comments_for_test().cached_placed_calls_for_test(),
            )
        });
        git_view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        let (after_scans, after_renders) = git_view.read_with(cx, |gv, _| {
            (
                gv.comments_for_test().fingerprint_scans_for_test(),
                gv.comments_for_test().cached_placed_calls_for_test(),
            )
        });
        assert!(after_renders > before_renders, "expected repaint to invoke cached_placed");
        assert_eq!(
            after_scans, before_scans,
            "repainting must not scan comments or recompute fingerprints on the UI thread"
        );

        // Coalesced writes: hold the generation lock while firing 5 rapid saves;
        // only 1 in-flight snapshot is allocated while the rest coalesce into dirty.
        let lock = view.read_with(cx, |app, cx| app.core.read(cx).diff_comments_written.clone());
        let start_snap = view.read_with(cx, |app, cx| app.core.read(cx).diff_comments_snapshot);
        let guard = lock.lock();
        view.update(cx, |app, cx| {
            for k in 0..5 {
                app.core.update(cx, |core, _| {
                    core.diff_comments.add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "coalesce.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: k + 1,
                            end_line: k + 1,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec![format!("c_{k}")],
                            context_before: Vec::new(),
                            context_after: Vec::new(),
                            body: format!("rapid {k}"),
                            scope: Some("working".to_owned()),
                        },
                        900 + k as u64,
                    );
                });
                app.save_diff_comments(cx);
            }
            let core = app.core.read(cx);
            assert_eq!(
                core.diff_comments_snapshot,
                start_snap + 1,
                "rapid edits while a write is in flight must coalesce instead of allocating N snapshots"
            );
            assert!(core.diff_comments_dirty);
        });
        drop(guard);
        eventually(cx, "coalesced trailing write flushes", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.diff_comments_writing && !core.diff_comments_dirty
            })
        });
        let end_snap = view.read_with(cx, |app, cx| app.core.read(cx).diff_comments_snapshot);
        assert_eq!(end_snap, start_snap + 2, "5 rapid edits must produce at most 2 total writes");
    }

    #[gpui_kit::test]
    fn in_flight_reconciled_action_is_ignored_while_send_is_active(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        let id1 = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments
                    .add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "notes.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: 2,
                            end_line: 2,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec!["TWO".to_owned()],
                            context_before: vec!["one".to_owned()],
                            context_after: Vec::new(),
                            body: "Locked during send".to_owned(),
                            scope: Some("working".to_owned()),
                        },
                        1,
                    )
                    .id
            })
        });

        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        // While locked in-flight, a Reconciled action for id1 must be dropped so
        // Sent never records coordinates different from the submitted prompt.
        view.update_in(cx, |app, window, cx| {
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::Reconciled(vec![ReconciledComment {
                    id: id1.clone(),
                    start_line: 99,
                    end_line: 99,
                    outdated: true,
                    quoted_lines: Vec::new(),
                }]),
                window,
                cx,
            );
        });
        eventually(cx, "send finishes", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
            })
        });
        assert_eq!(rec.posted.lock().len(), 1);
        view.read_with(cx, |app, cx| {
            let c = app
                .core
                .read(cx)
                .diff_comments
                .comments(&scratch.worktree)
                .iter()
                .find(|c| c.id == id1)
                .unwrap();
            assert_eq!(c.status, CommentStatus::Sent);
            assert_eq!(c.start_line, 2);
            assert!(!c.outdated);
        });
    }

    #[gpui_kit::test]
    fn open_draft_over_generic_line_is_invalidated_when_neighbors_change(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let generic = scratch.repo.join("generic.rs");
        std::fs::write(&generic, "fn a() {\n    old_top();\n}\n").unwrap();
        git(&scratch.repo, &["add", "generic.rs"]);
        git(&scratch.repo, &["commit", "-q", "-m", "add generic"]);
        std::fs::write(
            &generic,
            "fn a() {\n    before_alpha();\n    return;\n    after_alpha();\n}\n",
        )
        .unwrap();

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "generic.rs listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("generic.rs", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("generic.rs", false, cx));
        eventually(cx, "generic.rs loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("generic.rs"))
        });

        // Row indices: 0=Context("fn a() {"), 1=Removed("old_top();"),
        // 2=Added(line 2 "before_alpha();"), 3=Added(line 3 "return;"), 4=Added(line 4 "after_alpha();").
        click(cx, "local-add-3-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 3, 3))
            );
        });

        // Replace BOTH neighbors around line 3 while keeping `"    return;"` at line 3!
        std::fs::write(
            &generic,
            "fn a() {\n    completely_new_before();\n    return;\n    completely_new_after();\n}\n",
        )
        .unwrap();
        git_view.update(cx, |gv, cx| gv.refresh(cx));
        eventually(cx, "draft over generic line invalidated when both neighbors change", |cx| {
            git_view.read_with(cx, |gv, _| gv.comments_for_test().active_composer_range().is_none())
        });
    }

    #[gpui_kit::test]
    fn legacy_session_comment_renders_as_unplaced_jumps_and_rebinds_to_current_session(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let session_id = "99999999-1111-2222-3333-444444444444";
        let file_path = scratch.repo.join("notes.txt");
        std::fs::write(&file_path, "one\nsession-edit\n").unwrap();

        let claude = scratch._dir.path().join("claude-legacy");
        let backup_dir = claude.join("file-history").join(session_id);
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("notes-v1"), "one\noriginal\n").unwrap();
        let project = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project).unwrap();
        let lines = [
            json!({
                "type": "file-history-snapshot",
                "snapshot": {
                    "trackedFileBackups": {
                        file_path.to_string_lossy().as_ref(): {
                            "version": 1,
                            "backupFileName": "notes-v1"
                        }
                    }
                }
            })
            .to_string(),
            json!({
                "type": "assistant",
                "message": {
                    "content": [{
                        "type": "tool_use",
                        "id": "call-1",
                        "name": "Edit",
                        "input": {
                            "file_path": file_path.to_string_lossy().as_ref(),
                            "old_string": "original",
                            "new_string": "session-edit"
                        }
                    }]
                }
            })
            .to_string(),
        ];
        std::fs::write(
            project.join(format!("{session_id}.jsonl")),
            format!("{}\n", lines.join("\n")),
        )
        .unwrap();

        let service = Arc::new(Mutex::new(Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("agy"),
        )));
        let legacy_id = view.update(cx, |app, cx| {
            let (path, tree) =
                app.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone())).unwrap();
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some("legacy-agent".to_owned());
                tab.session_id = Some(session_id.to_owned());
                pane.tabs.push(tab);
                pane
            });
            app.core.update(cx, |core, _| {
                core.insights_service = service;
                core.trees.insert(path, tree);
                // Seed a Round-1 legacy `"session"` comment.
                core.diff_comments
                    .add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "notes.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: 2,
                            end_line: 2,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec!["session-edit".to_owned()],
                            context_before: vec!["one".to_owned()],
                            context_after: Vec::new(),
                            body: "Legacy round-1 note".to_owned(),
                            scope: Some("session".to_owned()),
                        },
                        1,
                    )
                    .id
            })
        });

        let _git_view = open_git_view(&view, &scratch.worktree, cx);
        // Jump from the tray to the legacy `"session"` comment -> opens This Session
        // and surfaces the comment as unplaced with a "Bind to this session" button!
        view.update_in(cx, |app, window, cx| app.run_command("vcs.comments-tray", window, cx));
        cx.run_until_parked();
        click(cx, "tray-comment-jump-0", Modifiers::none());
        eventually(cx, "legacy session comment shown with rebind action", |cx| {
            cx.debug_bounds("local-comment-rebind-0").is_some()
        });

        // Click "Bind to this session" -> rebinds scope to concrete session ID and places inline.
        click(cx, "local-comment-rebind-0", Modifiers::none());
        eventually(cx, "rebound comment moved inline", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .diff_comments
                    .comments(&scratch.worktree)
                    .iter()
                    .find(|c| c.id == legacy_id)
                    .is_some_and(|c| {
                        c.scope.as_deref() == Some(&format!("session:claude:{session_id}"))
                    })
            }) && cx.debug_bounds("local-comment-rebind-0").is_none()
                && cx.debug_bounds("local-comment-0").is_some()
        });
    }

    #[gpui_kit::test]
    fn ctrl_c_during_delayed_startup_does_not_confirm_and_hookless_agent_has_explicit_resolution(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();

        // Part A: Ctrl-C / Enter during delayed startup must NEVER falsely mark Sent!
        let slow_fail = scratch.config.join("slow-ctrlc-claude");
        std::fs::write(&slow_fail, "#!/bin/sh\nsleep 0.3\nexit 1\n").unwrap();
        std::fs::set_permissions(&slow_fail, std::fs::Permissions::from_mode(0o755)).unwrap();
        let zdotdir = scratch.config.join("empty-zdotdir-ctrlc");
        std::fs::create_dir_all(&zdotdir).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.test_zdotdir = Some(zdotdir);
                core.config.claude_path = Some(slow_fail.to_string_lossy().into_owned());
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 2,
                        end_line: 2,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["TWO".to_owned()],
                        context_before: vec!["one".to_owned()],
                        context_after: Vec::new(),
                        body: "Ctrl-C must not confirm".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        eventually(cx, "slow launch started", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).pending_launch_comments.values().any(|p| p.started)
            })
        });
        let term_id = view.read_with(cx, |app, cx| {
            app.core.read(cx).pending_launch_comments.keys().next().unwrap().clone()
        });
        // Simulate Ctrl-C / Enter (`PromptAnswered`) while slow startup is running.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.on_terminal_event(
                    &scratch.worktree,
                    &term_id,
                    &crate::terminal_view::TerminalViewEvent::PromptAnswered,
                    cx,
                );
            });
        });
        // Must STILL be Pending and still tracked in pending_launch_comments!
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.pending_launch_comments.contains_key(&term_id));
            assert_eq!(core.diff_comments.pending_count(&scratch.worktree), 1);
            assert_eq!(core.diff_comments.sent_count(&scratch.worktree), 0);
        });
        // When the delayed process exits 1, failure clears sending and retains Pending.
        eventually(cx, "slow launch fails cleanly", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.pending_launch_comments.is_empty()
                    && !core.diff_comments_sending.contains(&scratch.worktree)
            })
        });
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );

        // Part B: An interactive hookless agent receives the prompt without further
        // user input; the tray exposes explicit "Keep pending" and "Mark sent" actions
        // so the worktree is never permanently locked.
        let out_file = scratch.config.join("hookless-received.txt");
        let tmp_file = scratch.config.join("hookless-received.tmp");
        let hookless = scratch.config.join("hookless-agent");
        std::fs::write(
            &hookless,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}' && mv '{}' '{}'\nsleep 30\n",
                tmp_file.display(),
                tmp_file.display(),
                out_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hookless, std::fs::Permissions::from_mode(0o755)).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.claude_path = Some(hookless.to_string_lossy().into_owned());
            });
        });

        let _git_view = open_git_view(&view, &scratch.worktree, cx);
        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        eventually(cx, "hookless agent received batch without input", |_| out_file.is_file());
        let received = std::fs::read_to_string(&out_file).unwrap();
        assert!(received.contains("Ctrl-C must not confirm"), "{received}");

        // Reopen VCS view + tray: explicit resolution banner is visible with both actions!
        view.update_in(cx, |app, window, cx| {
            app.show_vcs_view(&scratch.worktree, window, cx);
            app.run_command("vcs.comments-tray", window, cx);
        });
        eventually(cx, "unconfirmed launch resolution buttons visible in tray", |cx| {
            cx.debug_bounds("diff-comments-confirm-launch").is_some()
                && cx.debug_bounds("diff-comments-dismiss-launch").is_some()
        });
        // Clicking "Keep pending" unlocks the worktree while retaining the comment Pending.
        click(cx, "diff-comments-dismiss-launch", Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.pending_launch_comments.is_empty());
            assert!(!core.diff_comments_sending.contains(&scratch.worktree));
            assert_eq!(core.diff_comments.pending_count(&scratch.worktree), 1);
            assert_eq!(core.diff_comments.sent_count(&scratch.worktree), 0);
        });

        // Launch again and click "Mark sent" -> deliberately marks the batch Sent.
        let _ = std::fs::remove_file(&out_file);
        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::StartNew(PaneTabKind::Claude),
                window,
                cx,
            );
        });
        eventually(cx, "second hookless launch started", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).pending_launch_comments.values().any(|p| p.started)
            })
        });
        view.update_in(cx, |app, window, cx| {
            app.show_vcs_view(&scratch.worktree, window, cx);
        });
        eventually(cx, "confirm button visible", |cx| {
            cx.debug_bounds("diff-comments-confirm-launch").is_some()
        });
        click(cx, "diff-comments-confirm-launch", Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.pending_launch_comments.is_empty());
            assert!(!core.diff_comments_sending.contains(&scratch.worktree));
            assert_eq!(core.diff_comments.pending_count(&scratch.worktree), 0);
            assert_eq!(core.diff_comments.sent_count(&scratch.worktree), 1);
        });
    }

    #[test]
    fn connected_remote_host_pre_send_rejects_external_symlink_fifo_and_oversized_file() {
        let Some(host) = crate::host_fs::test_support::ScratchHost::start("dcr3") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("remote-secret.txt");
        std::fs::write(&secret, "top-secret-remote\n").unwrap();

        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("notes.txt"), "top\nold\nbottom\n").unwrap();
        git(&repo, &["add", "notes.txt"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);

        // Shift notes.txt down by 2 lines on the remote host: normal reconciliation succeeds!
        std::fs::write(repo.join("notes.txt"), "extra1\nextra2\ntop\ntarget\nbottom\n").unwrap();
        let remote_worktree = format!("ssh://{}{}", host.machine, repo.display());
        let comment = DiffComment {
            id: "r1".into(),
            file_path: "notes.txt".into(),
            side: DiffSide::Right,
            start_line: 2,
            end_line: 2,
            original_start_line: 2,
            original_end_line: 2,
            quoted_lines: Vec::new(),
            anchor_lines: vec!["target".into()],
            context_before: vec!["top".into()],
            context_after: vec!["bottom".into()],
            body: "Remote note".into(),
            scope: Some("working".into()),
            status: CommentStatus::Pending,
            outdated: false,
            created_at: 1,
            updated_at: 1,
            sent_at: None,
            sent_to: None,
        };
        let env = ReconcileEnv {
            worktree: remote_worktree,
            vcs_type: VcsType::Git,
            git_path: None,
            jj_path: None,
            remote_client: Some(host.client.clone()),
            session_source: SessionScopeSource {
                history: crate::ai_context_view::History::from(
                    tempest_history::Aggregator::default(),
                ),
                service: Arc::new(Mutex::new(Service::new(
                    dir.path().join("c"),
                    dir.path().join("x"),
                    dir.path().join("a"),
                ))),
                config: tempest_core::config::AppConfig::default(),
            },
        };
        let updates = reconcile_pending_batch(&env, std::slice::from_ref(&comment)).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].start_line, 4);
        assert!(!updates[0].outdated);

        // 1) Replace remote notes.txt with an external symlink -> rejected!
        std::fs::remove_file(repo.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(&secret, repo.join("notes.txt")).unwrap();
        let err_link = reconcile_pending_batch(&env, std::slice::from_ref(&comment)).unwrap_err();
        assert!(err_link.contains("symbolic link"), "{err_link}");

        // 2) Replace remote notes.txt with a FIFO -> rejected immediately without blocking!
        std::fs::remove_file(repo.join("notes.txt")).unwrap();
        let fifo_status =
            std::process::Command::new("mkfifo").arg(repo.join("notes.txt")).status().unwrap();
        assert!(fifo_status.success());
        let err_fifo = reconcile_pending_batch(&env, std::slice::from_ref(&comment)).unwrap_err();
        assert!(err_fifo.contains("non-regular"), "{err_fifo}");

        // 3) Replace remote notes.txt with an oversized file (> 2 MiB) -> rejected during read!
        std::fs::remove_file(repo.join("notes.txt")).unwrap();
        std::fs::write(
            repo.join("notes.txt"),
            vec![b'A'; (MAX_SESSION_DIFF_BYTES as usize) + 8192],
        )
        .unwrap();
        let err_big = reconcile_pending_batch(&env, std::slice::from_ref(&comment)).unwrap_err();
        assert!(err_big.contains("too large"), "{err_big}");

        // 4) Unreadable regular file (mode 000) returns a permission error distinct
        // from NotFound (skip if running as root where mode 000 is still readable).
        std::fs::write(repo.join("notes.txt"), "top\ntarget\nbottom\n").unwrap();
        std::fs::set_permissions(repo.join("notes.txt"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let unreadable_enforced = std::fs::read(repo.join("notes.txt")).is_err();
        let perm_res = reconcile_pending_batch(&env, std::slice::from_ref(&comment));
        let _ = std::fs::set_permissions(
            repo.join("notes.txt"),
            std::fs::Permissions::from_mode(0o644),
        );
        if unreadable_enforced {
            let err_perm = perm_res.unwrap_err();
            assert!(err_perm.contains("Permission denied"), "{err_perm}");
        }

        // 5) Synchronized parent-directory swap over the connected remote host:
        // swapping `sub` to an external symlink right after opening its directory fd
        // must still read the original in-worktree file and never escape.
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("swap.txt"), "remote-inside\n").unwrap();
        std::fs::write(outside.path().join("swap.txt"), "remote-outside-secret\n").unwrap();
        let swap_script = tempest_core::hosts::CONTAINED_READ_PYTHON.replace(
            "# __AFTER_DIR_OPEN__",
            &format!(
                "os.rename({:?}, {:?}); os.symlink({:?}, {:?})",
                sub.to_string_lossy().as_ref(),
                repo.join("sub_moved").to_string_lossy().as_ref(),
                outside.path().to_string_lossy().as_ref(),
                sub.to_string_lossy().as_ref(),
            ),
        );
        let host_fs = HostFs::new(host.client.clone(), &host.machine);
        let repo_str = repo.to_string_lossy().into_owned();
        let swap_read = host_fs
            .read_contained_regular_file_script(
                &swap_script,
                &repo_str,
                "sub/swap.txt",
                MAX_SESSION_DIFF_BYTES,
            )
            .unwrap();
        assert_eq!(swap_read, ContainedFileRead::Contents("remote-inside\n".to_owned()));
        let after_swap = host_fs
            .read_contained_regular_file(&repo_str, "sub/swap.txt", MAX_SESSION_DIFF_BYTES)
            .unwrap_err();
        assert!(after_swap.contains("symbolic link"), "{after_swap}");
    }

    #[gpui_kit::test]
    fn pre_send_rejects_missing_historical_commit_while_accepting_root_added_and_deleted_paths(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, "agent-claude", "Claude")]);

        // Identify the root commit hash (adds notes.txt with no parent), then add a
        // second commit that deletes a file.
        let root_hash = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&scratch.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        std::fs::write(scratch.repo.join("gone.txt"), "bye\n").unwrap();
        git(&scratch.repo, &["add", "gone.txt"]);
        git(&scratch.repo, &["commit", "-q", "-m", "add gone"]);
        std::fs::remove_file(scratch.repo.join("gone.txt")).unwrap();
        git(&scratch.repo, &["add", "-A"]);
        git(&scratch.repo, &["commit", "-q", "-m", "delete gone"]);
        let delete_hash = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&scratch.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();

        // 1) A comment on a nonexistent historical commit must FAIL verification and stay Pending.
        let missing_id = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments
                    .add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "notes.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: 1,
                            end_line: 1,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec!["one".to_owned()],
                            context_before: Vec::new(),
                            context_after: Vec::new(),
                            body: "Missing commit note".to_owned(),
                            scope: Some("commit:deadbeefdeadbeefdeadbeef".to_owned()),
                        },
                        1,
                    )
                    .id
            })
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "missing commit rejected", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert!(rec.posted.lock().is_empty(), "missing commit must abort send");
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1
        );

        // 2) Delete the invalid-commit comment and add comments on the legitimate
        // root commit (no parent) and the deletion commit (missing path in child tree):
        // both must verify cleanly and deliver!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments.delete_comment(&scratch.worktree, &missing_id);
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 1,
                        end_line: 1,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["one".to_owned()],
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                        body: "Root commit note".to_owned(),
                        scope: Some(format!("commit:{root_hash}")),
                    },
                    2,
                );
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "gone.txt".to_owned(),
                        side: DiffSide::Left,
                        start_line: 1,
                        end_line: 1,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["bye".to_owned()],
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                        body: "Deleted file note".to_owned(),
                        scope: Some(format!("commit:{delete_hash}")),
                    },
                    3,
                );
            });
        });
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "root and delete commit comments delivered", |_| {
            !rec.posted.lock().is_empty()
        });
        let prompt = rec.posted.lock()[0].1.clone();
        assert!(prompt.contains("Root commit note"), "{prompt}");
        assert!(prompt.contains("Deleted file note"), "{prompt}");
        assert!(
            !prompt.contains("outdated"),
            "valid historical commits must not be outdated: {prompt}"
        );

        // 3) Shallow-clone boundary commit: the commit exists locally and has a
        // `parent` header in its raw commit object, but the parent object is absent.
        // Must report an unavailable parent (shallow history), NEVER pretend it is a
        // root commit!
        let shallow_dir = scratch._dir.path().join("shallow-clone");
        let clone_url = format!("file://{}", scratch.repo.display());
        let cloned = std::process::Command::new("git")
            .args(["clone", "--depth", "1", &clone_url, &shallow_dir.to_string_lossy()])
            .output()
            .unwrap();
        assert!(cloned.status.success(), "{}", String::from_utf8_lossy(&cloned.stderr));
        let shallow_head = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&shallow_dir)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let tool = Tool::new("git", None, PathResolver::default());
        let shallow_err = load_checked_git_file_diff_local(
            &tool,
            &shallow_dir,
            &format!("commit:{shallow_head}"),
            "gone.txt",
        )
        .unwrap_err();
        assert!(
            shallow_err.contains("shallow") || shallow_err.contains("unavailable"),
            "shallow boundary commit must report unavailable parent: {shallow_err}"
        );
    }

    #[gpui_kit::test]
    fn pre_send_refuses_unbound_legacy_session_note_even_with_multiple_active_sessions(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        let sess_a = "aaaa0000-1111-2222-3333-444444444444";
        let sess_b = "bbbb0000-1111-2222-3333-555555555555";
        let file_path = scratch.repo.join("notes.txt");
        std::fs::write(&file_path, "one\nsession-edit\n").unwrap();

        let claude = scratch._dir.path().join("claude-legacy-send");
        let project = claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&project).unwrap();
        for (sid, backup, before) in
            [(sess_a, "notes-a", "one\noriginal-a\n"), (sess_b, "notes-b", "one\noriginal-b\n")]
        {
            let bdir = claude.join("file-history").join(sid);
            std::fs::create_dir_all(&bdir).unwrap();
            std::fs::write(bdir.join(backup), before).unwrap();
            std::fs::write(
                project.join(format!("{sid}.jsonl")),
                format!(
                    "{}\n",
                    json!({
                        "type": "file-history-snapshot",
                        "snapshot": {
                            "trackedFileBackups": {
                                file_path.to_string_lossy().as_ref(): {
                                    "version": 1,
                                    "backupFileName": backup
                                }
                            }
                        }
                    })
                ),
            )
            .unwrap();
        }

        let service = Arc::new(Mutex::new(Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("agy"),
        )));
        let legacy_id = view.update(cx, |app, cx| {
            // Attach TWO active agent tabs with two different session IDs.
            let (path, tree) =
                app.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone())).unwrap();
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                for (tid, sid, label) in
                    [("agent-a", sess_a, "Claude A"), ("agent-b", sess_b, "Claude B")]
                {
                    let mut tab = PaneTab::new(PaneTabKind::Claude, label);
                    tab.terminal_id = Some(tid.to_owned());
                    tab.session_id = Some(sid.to_owned());
                    pane.tabs.push(tab);
                }
                pane
            });
            app.core.update(cx, |core, _| {
                core.insights_service = service;
                core.trees.insert(path.clone(), tree);
                for tid in ["agent-a", "agent-b"] {
                    let mut h = hosted_agent(tid, "claude", "idle");
                    h.worktree = path.clone();
                    core.hosted.insert(tid.to_owned(), h);
                }
                core.diff_comments
                    .add_comment(
                        &scratch.worktree,
                        tempest_core::diff_comments::NewDiffComment {
                            file_path: "notes.txt".to_owned(),
                            side: DiffSide::Right,
                            start_line: 2,
                            end_line: 2,
                            quoted_lines: Vec::new(),
                            anchor_lines: vec!["session-edit".to_owned()],
                            context_before: vec!["one".to_owned()],
                            context_after: Vec::new(),
                            body: "Unbound legacy note".to_owned(),
                            scope: Some("session".to_owned()),
                        },
                        1,
                    )
                    .id
            })
        });

        // Sending while unbound must refuse to guess between active session A and B!
        view.update_in(cx, |app, window, cx| app.run_command("vcs.send-comments", window, cx));
        eventually(cx, "unbound legacy note rejected", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });
        assert!(rec.posted.lock().is_empty(), "must not silently pick an active session");
        assert!(view.read_with(cx, |app, cx| {
            active_notice(app, cx).as_deref().is_some_and(|n| n.contains("Bind to this session"))
        }));

        // Explicitly bind it to session A -> now sends cleanly!
        view.update_in(cx, |app, window, cx| {
            app.handle_diff_comment_action(
                scratch.worktree.clone(),
                DiffCommentAction::RebindScope {
                    id: legacy_id,
                    scope: format!("session:claude:{sess_a}"),
                },
                window,
                cx,
            );
            app.run_command("vcs.send-comments", window, cx);
        });
        eventually(cx, "bound legacy note delivered", |_| !rec.posted.lock().is_empty());
        assert!(rec.posted.lock()[0].1.contains("Unbound legacy note"));
    }

    #[gpui_kit::test]
    fn tray_jump_working_preview_rejects_external_symlink_fifo_and_oversized_file(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\n").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("outside-secret.txt");
        std::fs::write(&secret, "TOP-SECRET-EXTERNAL-CONTENT\n").unwrap();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 2,
                        end_line: 2,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["TWO".to_owned()],
                        context_before: vec!["one".to_owned()],
                        context_after: Vec::new(),
                        body: "Saved working note".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
            });
        });

        let git_view = open_git_view(&view, &scratch.worktree, cx);
        view.update_in(cx, |app, window, cx| app.run_command("vcs.comments-tray", window, cx));
        cx.run_until_parked();

        // 1) Replace notes.txt with an external symlink and jump from the tray:
        // must surface an error and NEVER load external contents into ShownDiff.
        std::fs::remove_file(scratch.repo.join("notes.txt")).unwrap();
        std::os::unix::fs::symlink(&secret, scratch.repo.join("notes.txt")).unwrap();
        click(cx, "tray-comment-jump-0", Modifiers::none());
        eventually(cx, "tray jump rejects external symlink", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_none()
                    && gv.diff_error_for_test().is_some_and(|e| e.contains("symbolic link"))
            })
        });

        // 2) Replace notes.txt with a FIFO and jump again: must fail without blocking.
        std::fs::remove_file(scratch.repo.join("notes.txt")).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(scratch.repo.join("notes.txt"))
            .status()
            .unwrap();
        assert!(fifo.success());
        click(cx, "tray-comment-jump-0", Modifiers::none());
        eventually(cx, "tray jump rejects FIFO without blocking", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_none()
                    && gv.diff_error_for_test().is_some_and(|e| e.contains("non-regular"))
            })
        });

        // 3) Replace notes.txt with an oversized file (> 2 MiB) and jump again:
        // must fail cleanly with size-limit error.
        std::fs::remove_file(scratch.repo.join("notes.txt")).unwrap();
        std::fs::write(
            scratch.repo.join("notes.txt"),
            vec![b'X'; (MAX_SESSION_DIFF_BYTES as usize) + 4096],
        )
        .unwrap();
        click(cx, "tray-comment-jump-0", Modifiers::none());
        eventually(cx, "tray jump rejects oversized file", |cx| {
            git_view.read_with(cx, |gv, _| {
                gv.diff_for_test().is_none()
                    && gv.diff_error_for_test().is_some_and(|e| e.contains("too large"))
            })
        });
    }

    #[gpui_kit::test]
    fn hiding_hosted_tab_during_creation_reconciles_with_host_and_surfaces_resolution(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let term_id = "hosted-hookless-1".to_owned();
        let comment = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let c = core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 1,
                        end_line: 1,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["one".to_owned()],
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                        body: "Hidden during creation".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
                let submitted = vec![SubmittedComment::from_comment(&c)];
                // Simulate a launch where client.run is still outstanding and the user
                // switched tabs (so no TerminalView exists to receive Started).
                core.first_prompts
                    .insert((scratch.worktree.clone(), term_id.clone()), "prompt text".to_owned());
                core.diff_comments_sending.insert(scratch.worktree.clone());
                core.diff_comments_in_flight
                    .insert(scratch.worktree.clone(), HashSet::from([c.id.clone()]));
                core.pending_launch_comments.insert(
                    term_id.clone(),
                    PendingLaunchComments {
                        worktree: scratch.worktree.clone(),
                        submitted,
                        recipient_label: "Pi".to_owned(),
                        started: false,
                    },
                );
                c
            })
        });

        // Authoritative snapshot from herdr-core reports the live hookless process
        // (no hook state, turn 0, no session ID). AppCore must mark it started,
        // consume first_prompts, and surface manual resolution in the tray!
        let mut labels = std::collections::BTreeMap::new();
        labels.insert(tempest_term::hosted::LABEL_TERMINAL.to_owned(), term_id.clone());
        labels.insert(tempest_term::hosted::LABEL_WORKTREE.to_owned(), scratch.worktree.clone());
        labels.insert(tempest_term::hosted::LABEL_KIND.to_owned(), "pi".to_owned());
        let live_terminal = tempest_hc::HcTerminal {
            address: "t9".to_owned(),
            pid: Some(4242),
            state: "live".to_owned(),
            labels,
            cwd: scratch.worktree.clone(),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_snapshot(vec![live_terminal], cx));
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.first_prompts.contains_key(&(scratch.worktree.clone(), term_id.clone())));
            assert!(core.pending_launch_comments[&term_id].started);
            assert_eq!(core.diff_comments.pending_count(&scratch.worktree), 1);
            assert_eq!(core.diff_comments.comments(&scratch.worktree)[0].id, comment.id);
        });

        // Opening VCS view + tray exposes explicit resolution buttons!
        let _git_view = open_git_view(&view, &scratch.worktree, cx);
        view.update_in(cx, |app, window, cx| app.run_command("vcs.comments-tray", window, cx));
        eventually(cx, "reconciled hookless launch shows resolution banner", |cx| {
            cx.debug_bounds("diff-comments-confirm-launch").is_some()
                && cx.debug_bounds("diff-comments-dismiss-launch").is_some()
        });
    }

    #[gpui_kit::test]
    fn delayed_draft_validation_does_not_clobber_replacement_draft(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nline2\nline3\nline4\n").unwrap();
        let git_view = open_git_view(&view, &scratch.worktree, cx);
        eventually(cx, "notes.txt listed", |cx| {
            git_view.read_with(cx, |gv, _| gv.has_status_file_for_test("notes.txt", false))
        });
        git_view.update(cx, |gv, cx| gv.select_file_for_test("notes.txt", false, cx));
        eventually(cx, "notes.txt loaded", |cx| {
            git_view.read_with(cx, |gv, _| gv.diff_loaded_path_for_test() == Some("notes.txt"))
        });

        // Open draft A on line 2 and snapshot its probe + comments_gen.
        click(cx, "local-add-2-RIGHT", Modifiers::none());
        cx.run_until_parked();
        let (shown, probe_a, comments_gen) = git_view.read_with(cx, |gv, _| {
            let shown = gv.diff_for_test().cloned().unwrap();
            let probe = gv.comments_for_test().active_draft_probe("notes.txt", "working").unwrap();
            let (_, cgen) = gv.comments_for_test().snapshot_for_bg();
            (shown, probe, cgen)
        });

        // Simulate a delayed worker that validated draft A against a changed diff
        // and decided draft A was Invalidated.
        let stale_pre = crate::diff_comments_ui::PrecomputedComments {
            scope: "working".to_owned(),
            comments_gen,
            post_fingerprint: crate::diff_comments_ui::file_scope_fingerprint(
                &[],
                "notes.txt",
                "working",
            ),
            updates: Vec::new(),
            unified: tempest_core::diff_comments::PlacedComments::default(),
            split: tempest_core::diff_comments::PlacedComments::default(),
            draft_validation: Some((
                probe_a.0,
                crate::diff_comments_ui::DraftValidation::Invalidated,
            )),
        };

        // Before the delayed worker returns, the user replaces draft A with draft B
        // on line 3 (same diff, same comments_gen!).
        click(cx, "local-add-3-RIGHT", Modifiers::none());
        cx.run_until_parked();
        git_view.read_with(cx, |gv, _| {
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 3, 3))
            );
        });

        // Installing the stale worker result for draft A must NOT discard draft B!
        git_view.update(cx, |gv, _| {
            let (_, notice) = gv.comments_mut_for_test().install_precomputed(&shown, stale_pre);
            assert!(notice.is_none());
            assert_eq!(
                gv.comments_for_test().active_composer_range(),
                Some((DiffSide::Right, 3, 3)),
                "stale validation for draft A must not discard replacement draft B"
            );
        });
    }

    #[gpui_kit::test]
    fn colliding_local_and_remote_agent_ids_and_replacement_between_selection_and_send_fail_closed(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let rec = install_recorder(&view, cx);
        std::fs::write(scratch.repo.join("notes.txt"), "one\nTWO\nthree\n").unwrap();

        let shared_id = "shared-agent-id";
        let remote_worktree = "ssh://devbox/srv/app".to_owned();

        // 1. Both the local worktree and a remote worktree have a Claude tab
        //    with the same terminal ID; `core.hosted` holds the local entry.
        add_hosted_agents(&view, cx, &[(PaneTabKind::Claude, shared_id, "Claude")]);
        view.update(cx, |app, cx| {
            let mut remote_tab = PaneTab::new(PaneTabKind::Claude, "Remote Claude");
            remote_tab.terminal_id = Some(shared_id.to_owned());
            app.core.update(cx, |core, _| {
                core.trees.insert(
                    remote_worktree.clone(),
                    PaneNode::Leaf(tempest_core::pane::Pane::new(Some(remote_tab))),
                );
            });
        });

        // Remote worktree must NOT offer the colliding local hosted agent!
        let (remote_agents, _, _) =
            view.read_with(cx, |app, cx| app.resolve_worktree_agents(&remote_worktree, cx));
        assert!(
            remote_agents.is_empty(),
            "remote worktree must not offer a local hosted agent with a colliding id: {remote_agents:?}"
        );

        // Local worktree offers its own agent with concrete worktree, kind, and address.
        let (local_agents, _, _) =
            view.read_with(cx, |app, cx| app.resolve_worktree_agents(&scratch.worktree, cx));
        assert_eq!(local_agents.len(), 1);
        let picked = local_agents[0].clone();
        assert_eq!(picked.id, shared_id);
        assert_eq!(picked.worktree.as_deref(), Some(scratch.worktree.as_str()));
        assert_eq!(picked.kind.as_deref(), Some("claude"));
        assert_eq!(picked.address.as_deref(), Some("t-shared-agent-id"));

        // 2. Add a pending comment on the local worktree, then replace the hosted
        //    terminal behind `shared_id` with a DIFFERENT address/instance before
        //    sending the previously selected `picked` recipient.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.diff_comments.add_comment(
                    &scratch.worktree,
                    tempest_core::diff_comments::NewDiffComment {
                        file_path: "notes.txt".to_owned(),
                        side: DiffSide::Right,
                        start_line: 2,
                        end_line: 2,
                        quoted_lines: Vec::new(),
                        anchor_lines: vec!["TWO".to_owned()],
                        context_before: vec!["one".to_owned()],
                        context_after: vec!["three".to_owned()],
                        body: "Must not go to replacement".to_owned(),
                        scope: Some("working".to_owned()),
                    },
                    1,
                );
                let mut replacement = hosted_agent("t-replacement-99", "claude", "idle");
                replacement.worktree = scratch.worktree.clone();
                core.hosted.insert(shared_id.to_owned(), replacement);
            });
        });

        view.update_in(cx, |app, window, cx| {
            app.send_diff_comments(
                scratch.worktree.clone(),
                CommentRecipient::Running(picked.clone()),
                window,
                cx,
            );
        });
        eventually(cx, "replacement-target send settles with refusal", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).diff_comments_sending.contains(&scratch.worktree)
                    && active_notice(app, cx).is_some()
            })
        });

        assert!(rec.posted.lock().is_empty(), "must never deliver to a replaced hosted instance");
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .pending_count(&scratch.worktree)),
            1,
            "comments must stay Pending when selected agent was replaced"
        );
        assert_eq!(
            view.read_with(cx, |app, cx| app
                .core
                .read(cx)
                .diff_comments
                .sent_count(&scratch.worktree)),
            0
        );

        // 3. Same-address, same-label remote host replacement after recipient
        //    selection (SSH alias rebound to a new host/core ID while address,
        //    worktree, kind, and terminal ID all stay identical) must drop the
        //    stale explicit selection and refuse delivery.
        let remote_id = "remote-same-addr";
        let remote_wt = "ssh://rebindbox/srv/app".to_owned();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines.push(tempest_hc::Machine {
                    name: "rebindbox".to_owned(),
                    target: "me@host-1".to_owned(),
                    id: "core-uuid-1".to_owned(),
                    state: "connected".to_owned(),
                    ..Default::default()
                });
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Remote Claude");
                tab.terminal_id = Some(remote_id.to_owned());
                core.trees.insert(
                    remote_wt.clone(),
                    PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                let mut h = hosted_agent("rebindbox/t1", "claude", "idle");
                h.worktree = remote_wt.clone();
                h.instance = Some("inst-original-1".to_owned());
                h.created_ms = 1000;
                core.hosted.insert(remote_id.to_owned(), h);
            });
        });
        let (remote_list, _, _) =
            view.read_with(cx, |app, cx| app.resolve_worktree_agents(&remote_wt, cx));
        assert_eq!(remote_list.len(), 1);
        let remote_picked = remote_list[0].clone();
        assert_eq!(remote_picked.machine_target.as_deref(), Some("me@host-1"));
        assert_eq!(remote_picked.machine_id.as_deref(), Some("core-uuid-1"));
        assert_eq!(remote_picked.instance.as_deref(), Some("inst-original-1"));
        assert_eq!(remote_picked.created_ms, Some(1000));

        // Rebind `rebindbox` to `me@host-2` (`core-uuid-2`) with the EXACT SAME
        // short address `rebindbox/t1` and identical worktree/kind/id!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines.retain(|m| m.name != "rebindbox");
                core.machines.push(tempest_hc::Machine {
                    name: "rebindbox".to_owned(),
                    target: "me@host-2".to_owned(),
                    id: "core-uuid-2".to_owned(),
                    state: "connected".to_owned(),
                    ..Default::default()
                });
                let mut decoy = hosted_agent("rebindbox/t1", "claude", "idle");
                decoy.worktree = remote_wt.clone();
                decoy.instance = Some("inst-decoy-2".to_owned());
                decoy.created_ms = 2000;
                core.hosted.insert(remote_id.to_owned(), decoy);
            });
        });
        let (rebound_list, _, _) =
            view.read_with(cx, |app, cx| app.resolve_worktree_agents(&remote_wt, cx));
        view.update_in(cx, |_, window, cx| {
            let mut comments_ui = crate::diff_comments_ui::LocalDiffComments::new(window, cx);
            comments_ui.select_recipient(CommentRecipient::Running(remote_picked));
            comments_ui.set_agents(rebound_list, None, PaneTabKind::Claude);
            assert_eq!(
                comments_ui.recipient_for_test(),
                None,
                "explicit selection must not silently rebind to a replacement host with same address"
            );
        });
    }
}
