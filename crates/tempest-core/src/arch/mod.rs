//! Source dependency analysis and the repository-owned structural ratchet.
pub mod check;
pub mod config;
pub mod gardener;
pub mod gates;
pub mod graph;
mod history;
pub mod init;
pub mod move_item;
pub mod review_page;
mod rust_modules;
pub mod scan;
mod syntax;
pub mod triage;
pub mod workbench;
pub(crate) use syntax::quoted_comment;

use std::path::{Component, Path};

use sha2::{Digest, Sha256};

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| matches!(part, Component::Normal(_)))
}

// Serialize Tempest writers without adding a lock file to the checkout.
fn lock_workspace(root: &Path) -> Result<std::fs::File, String> {
    let dir = std::fs::File::open(root).map_err(|e| e.to_string())?;
    dir.lock().map_err(|e| format!("Locking {}: {e}", root.display()))?;
    Ok(dir)
}

#[cfg(test)]
mod tests;

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(crate::redact::without_secrets_in_output(&String::from_utf8_lossy(
            &output.stderr,
        ))
        .trim()
        .to_owned());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}
