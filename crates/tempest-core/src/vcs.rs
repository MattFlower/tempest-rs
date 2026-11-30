//! Version control. For now only detection; the Git and Jujutsu providers
//! arrive with workspace management.

use std::path::Path;

use crate::types::VcsType;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Not a repository: {0}")]
pub struct NotARepository(pub String);

/// Which VCS manages a directory. Jujutsu wins when both are present, as in
/// a colocated repository.
pub fn detect_vcs_type(repo_path: &Path) -> Result<VcsType, NotARepository> {
    if repo_path.join(".jj").exists() {
        Ok(VcsType::Jj)
    } else if repo_path.join(".git").exists() {
        Ok(VcsType::Git)
    } else {
        Err(NotARepository(repo_path.to_string_lossy().into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jj_is_preferred_over_git() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_vcs_type(dir.path()).is_err());
        // A worktree has a `.git` file rather than a directory.
        std::fs::write(dir.path().join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(detect_vcs_type(dir.path()), Ok(VcsType::Git));
        std::fs::create_dir(dir.path().join(".jj")).unwrap();
        assert_eq!(detect_vcs_type(dir.path()), Ok(VcsType::Jj));
    }
}
