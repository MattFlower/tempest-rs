//! Safe, bounded file-diff loaders for local and remote Git worktrees and
//! local Jujutsu worktrees.

use std::path::{Component, Path};

use tempest_core::diff_comments::{ContainedFileRead, read_contained_regular_file};
use tempest_core::files::infer_language;
use tempest_core::vcs::Tool;
use tempest_core::vcs::git_changes::{FileDiff, GitHost as _};
use tempest_core::vcs::jj_changes::exact_file;

use crate::{HostFs, RemoteGit};

/// Maximum per-file byte limit for checked diff and session diff reads (2 MiB).
pub const MAX_SESSION_DIFF_BYTES: u64 = 2 * 1024 * 1024;

pub fn validate_safe_rel_path(rel_path: &str) -> Result<(), String> {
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
    Err(if stderr.is_empty() {
        format!("git show {} failed.", tempest_core::redact::without_secrets_in_path(spec))
    } else {
        tempest_core::redact::without_secrets_in_output(&out.stderr).trim().to_owned()
    })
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
    Err(if stderr.is_empty() {
        format!("git show {} failed.", tempest_core::redact::without_secrets_in_path(spec))
    } else {
        tempest_core::redact::without_secrets_in_output(&out.stderr).trim().to_owned()
    })
}

pub fn jj_show_bounded(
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
        format!(
            "Could not read {} at {}.",
            tempest_core::redact::without_secrets_in_path(file_path),
            tempest_core::redact::without_secrets_in_path(revision)
        )
    } else {
        tempest_core::redact::without_secrets_in_output(&out.stderr).trim().to_owned()
    })
}

/// Safely load both sides of a Git file diff on a remote SSH host using
/// descriptor-relative contained working reads, bounded blob reads, and raw
/// commit parent verification (shared by diff preview and pre-send validation).
pub fn load_checked_git_file_diff_remote(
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
        let (merge_base, _) = tempest_core::vcs::git_changes::GitChanges::on_host(remote)
            .trunk_merge_base()
            .map_err(|e| e.0)?;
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
pub fn load_checked_git_file_diff_local(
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
        let (merge_base, _) =
            tempest_core::vcs::git_changes::GitChanges::new(git_tool, worktree_path)
                .trunk_merge_base()
                .map_err(|e| e.0)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn silent_show_fallbacks_hide_sign_ins_in_specs_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("silent-fail");
        std::fs::write(&shim, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolver = tempest_core::config::PathResolver::default();
        let git = Tool::new("git", Some(shim.display().to_string()), resolver.clone());
        let jj = Tool::new("jj", Some(shim.display().to_string()), resolver);

        let git_err = git_show_bounded(
            &git,
            dir.path(),
            "HEAD:docs/https:/build:s3cret@forge.test/readme",
            1024,
        )
        .unwrap_err();
        assert!(!git_err.contains("s3cret"), "{git_err}");
        assert!(git_err.contains("https:/…@forge.test/readme"), "{git_err}");

        let jj_err = jj_show_bounded(
            &jj,
            dir.path(),
            "https://revuser:revpass@forge.test/r",
            "docs/https:/build:s3cret@forge.test/readme",
            1024,
        )
        .unwrap_err();
        assert!(!jj_err.contains("s3cret"), "{jj_err}");
        assert!(!jj_err.contains("revpass"), "{jj_err}");
        assert!(jj_err.contains("https:/…@forge.test/readme"), "{jj_err}");
        assert!(jj_err.contains("https://…@forge.test/r"), "{jj_err}");
    }
}
