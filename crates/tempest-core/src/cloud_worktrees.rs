//! Claude Code Cloud sessions kept in the sidebar as worktrees of a
//! repository.
//!
//! A session has no directory on this Mac. Wherever a worktree path is
//! used (pane trees, saved state, terminal labels) it is named
//! `claude-cloud://<session id>`, as a folder on another machine is named
//! `ssh://…`. Code that mistakes one for a local path finds no such file.
//!
//! Which sessions are kept is in `cloud-worktrees.json`: those started or
//! added in Tempest, not every session of the account.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agents::is_attachable_cloud_session_id;
use crate::config::{Paths, write_atomic};

const PREFIX: &str = "claude-cloud://";

/// Whether a worktree path names a Claude Code Cloud session.
pub fn is_cloud_path(path: &str) -> bool {
    path.starts_with(PREFIX)
}

/// Whether a worktree path is a directory on this Mac: neither a folder on
/// a host nor a cloud session.
pub fn is_local_path(path: &str) -> bool {
    !is_cloud_path(path) && !crate::hosts::is_host_path(path)
}

/// The worktree path of a session; none for an id that cannot be one.
pub fn cloud_path(session_id: &str) -> Option<String> {
    is_attachable_cloud_session_id(session_id).then(|| format!("{PREFIX}{session_id}"))
}

/// The session a worktree path names.
pub fn session_id_of(path: &str) -> Option<&str> {
    path.strip_prefix(PREFIX).filter(|id| is_attachable_cloud_session_id(id))
}

/// A session kept in the sidebar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudWorktree {
    pub session_id: String,
    /// The repository here that it is listed under.
    pub repo_path: String,
    /// What claude.ai calls the session.
    #[serde(default)]
    pub name: String,
    /// What the user calls it here, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    /// It finished a turn that the user has not looked at.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unseen: bool,
}

impl CloudWorktree {
    pub fn worktree_path(&self) -> String {
        format!("{PREFIX}{}", self.session_id)
    }

    /// What to call it in the sidebar.
    pub fn label(&self) -> &str {
        self.title
            .as_deref()
            .into_iter()
            .chain([self.name.as_str()])
            .map(str::trim)
            .find(|text| !text.is_empty())
            .unwrap_or(&self.session_id)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CloudWorktrees {
    pub sessions: Vec<CloudWorktree>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.root().join("cloud-worktrees.json")
}

impl CloudWorktrees {
    /// Read the file. Missing, there are none. One that cannot be read is
    /// set aside as `cloud-worktrees.json.bad`, so that the next save does
    /// not write over it.
    pub fn load(paths: &Paths) -> CloudWorktrees {
        Self::load_file(&file(paths))
    }

    fn load_file(path: &Path) -> CloudWorktrees {
        let Ok(raw) = std::fs::read(path) else {
            return CloudWorktrees::default();
        };
        let mut kept: CloudWorktrees = match serde_json::from_slice(&raw) {
            Ok(kept) => kept,
            Err(error) => {
                eprintln!("tempest: could not read {}: {error}", path.display());
                let _ = std::fs::rename(path, path.with_extension("json.bad"));
                return CloudWorktrees::default();
            }
        };
        let mut seen = std::collections::HashSet::new();
        kept.sessions.retain(|session| {
            is_attachable_cloud_session_id(&session.session_id)
                && seen.insert(session.session_id.clone())
        });
        kept
    }

    /// Write the file. Blocks: keep it off the main thread.
    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&file(paths), text.as_bytes())
    }

    /// Keep a session, and return its worktree path. One kept already stays
    /// where it is, under the title the user gave it.
    pub fn add(&mut self, session: CloudWorktree) -> Option<String> {
        let path = cloud_path(&session.session_id)?;
        if self.find(&path).is_none() {
            self.sessions.push(session);
        }
        Some(path)
    }

    pub fn find(&self, worktree_path: &str) -> Option<&CloudWorktree> {
        let id = session_id_of(worktree_path)?;
        self.sessions.iter().find(|session| session.session_id == id)
    }

    pub fn find_mut(&mut self, worktree_path: &str) -> Option<&mut CloudWorktree> {
        let id = session_id_of(worktree_path)?;
        self.sessions.iter_mut().find(|session| session.session_id == id)
    }

    /// The sessions listed under a repository.
    pub fn of_repo<'a>(&'a self, repo_path: &'a str) -> impl Iterator<Item = &'a CloudWorktree> {
        self.sessions.iter().filter(move |session| session.repo_path == repo_path)
    }

    /// Stop keeping a session. Whether it was kept.
    pub fn remove(&mut self, worktree_path: &str) -> bool {
        let Some(id) = session_id_of(worktree_path) else {
            return false;
        };
        let before = self.sessions.len();
        self.sessions.retain(|session| session.session_id != id);
        self.sessions.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, repo: &str) -> CloudWorktree {
        CloudWorktree {
            session_id: id.into(),
            repo_path: repo.into(),
            name: "Fix the login".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_path_names_one_session_and_is_not_local() {
        let path = cloud_path("session_01AbC").unwrap();
        assert!(is_cloud_path(&path));
        assert!(!is_local_path(&path));
        assert!(!is_local_path("ssh://box/srv"));
        assert!(is_local_path("/Users/me/code"));
        assert_eq!(session_id_of(&path), Some("session_01AbC"));
        // Not ids `claude --cloud` would take for a session: anything else
        // it would take for the description of a new one.
        for bad in ["", "fix the login", "session_../x", "sesn_01managed", "--flag"] {
            assert_eq!(cloud_path(bad), None, "{bad:?}");
        }
        assert_eq!(session_id_of("claude-cloud://nope"), None);
    }

    #[test]
    fn kept_sessions_round_trip_and_keep_their_titles() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut kept = CloudWorktrees::default();
        let path = kept.add(session("session_01a", "/repo/a")).unwrap();
        kept.add(session("session_01b", "/repo/b")).unwrap();
        kept.find_mut(&path).unwrap().title = Some("Login".into());
        // Added again, it keeps what the user called it.
        kept.add(session("session_01a", "/repo/a")).unwrap();
        kept.save(&paths).unwrap();

        let mut kept = CloudWorktrees::load(&paths);
        assert_eq!(kept.sessions.len(), 2);
        assert_eq!(kept.find(&path).unwrap().label(), "Login");
        assert_eq!(kept.of_repo("/repo/b").count(), 1);
        assert!(kept.remove(&path));
        assert!(!kept.remove(&path));
        assert!(kept.find(&path).is_none());
    }

    #[test]
    fn a_label_falls_back_to_the_name_then_the_id() {
        let mut kept = session("session_01a", "/repo");
        assert_eq!(kept.label(), "Fix the login");
        kept.name = " ".into();
        assert_eq!(kept.label(), "session_01a");
    }

    #[test]
    fn a_session_listed_twice_in_the_file_is_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let twice = CloudWorktrees {
            sessions: vec![session("session_01a", "/repo"), session("session_01a", "/repo")],
        };
        twice.save(&paths).unwrap();
        assert_eq!(CloudWorktrees::load(&paths).sessions.len(), 1);
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::fs::write(file(&paths), "{not json").unwrap();
        assert_eq!(CloudWorktrees::load(&paths), CloudWorktrees::default());
        assert!(dir.path().join("cloud-worktrees.json.bad").exists());
    }
}
