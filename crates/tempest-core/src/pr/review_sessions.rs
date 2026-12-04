//! Which agent session Code Review started for a pull request, so that
//! asking again goes to that session: typed into it while it runs, or
//! resumed when its tab has been closed.
//!
//! Kept in `review-sessions.json`: one link for each pull request and
//! agent kind, the most recent. Loading and saving block; callers run
//! them off the main thread.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::write_atomic;
use crate::types::PaneTabKind;

const VERSION: u32 = 1;
/// Links beyond this many, the oldest first, are forgotten.
const MAX_LINKS: usize = 200;

/// The key a pull request is linked under: `owner/repo#number`.
pub fn pr_key(owner: &str, repo: &str, number: u64) -> String {
    format!("{owner}/{repo}#{number}")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSessionLink {
    /// `owner/repo#number`, as [`pr_key`] makes it.
    pub pr: String,
    pub kind: PaneTabKind,
    /// The worktree the agent runs in.
    pub worktree: String,
    /// The terminal of the tab the agent was last started in.
    pub terminal_id: String,
    /// The agent's own session id (for Pi, its session file), once it
    /// has said what it is.
    #[serde(default)]
    pub session_id: Option<String>,
    /// When the link was last made or used, in milliseconds.
    #[serde(default)]
    pub updated_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    links: Vec<ReviewSessionLink>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewSessions {
    links: Vec<ReviewSessionLink>,
}

impl ReviewSessions {
    /// Where they are kept under Tempest's data directory.
    pub fn file(paths: &crate::config::Paths) -> PathBuf {
        paths.review_sessions_file()
    }

    /// Read them. A missing or unreadable file is no links.
    pub fn load(path: &Path) -> Self {
        let links = std::fs::read(path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<File>(&raw).ok())
            .map(|file| file.links)
            .unwrap_or_default();
        Self { links }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let file = File { version: VERSION, links: self.links.clone() };
        serde_json::to_vec_pretty(&file).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_atomic(path, &self.to_bytes())
    }

    pub fn links(&self) -> &[ReviewSessionLink] {
        &self.links
    }

    /// The session asked about this pull request with this kind of agent
    /// in this worktree, if there is one.
    pub fn find(&self, pr: &str, kind: PaneTabKind, worktree: &str) -> Option<&ReviewSessionLink> {
        self.links
            .iter()
            .find(|link| link.pr == pr && link.kind == kind && link.worktree == worktree)
    }

    /// The kinds of agent that have a session for this pull request in
    /// this worktree.
    pub fn kinds_for(&self, pr: &str, worktree: &str) -> Vec<PaneTabKind> {
        self.links
            .iter()
            .filter(|link| link.pr == pr && link.worktree == worktree)
            .map(|link| link.kind)
            .collect()
    }

    /// The agent for this pull request now runs in `terminal_id`. A
    /// session id it is known to be resuming is kept; otherwise the
    /// session is new and its id is not known yet.
    pub fn link(
        &mut self,
        pr: &str,
        kind: PaneTabKind,
        worktree: &str,
        terminal_id: &str,
        session_id: Option<String>,
        now_ms: u64,
    ) {
        self.links
            .retain(|link| !(link.pr == pr && link.kind == kind && link.worktree == worktree));
        self.links.push(ReviewSessionLink {
            pr: pr.to_owned(),
            kind,
            worktree: worktree.to_owned(),
            terminal_id: terminal_id.to_owned(),
            session_id,
            updated_ms: now_ms,
        });
        if self.links.len() > MAX_LINKS {
            self.links.sort_by_key(|link| std::cmp::Reverse(link.updated_ms));
            self.links.truncate(MAX_LINKS);
        }
    }

    /// The agent in `terminal_id` said which session it is. Returns
    /// whether a link changed.
    pub fn record_session(&mut self, terminal_id: &str, worktree: &str, session: &str) -> bool {
        let mut changed = false;
        for link in &mut self.links {
            if link.terminal_id == terminal_id
                && link.worktree == worktree
                && link.session_id.as_deref() != Some(session)
            {
                link.session_id = Some(session.to_owned());
                changed = true;
            }
        }
        changed
    }

    /// Take in what was on disk, keeping any link made since (this
    /// session's links are newer than the file's).
    pub fn merge_from_disk(&mut self, disk: ReviewSessions) {
        for link in disk.links {
            if self.find(&link.pr, link.kind, &link.worktree).is_none() {
                self.links.push(link);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_found_by_pull_request_kind_and_worktree() {
        let mut sessions = ReviewSessions::default();
        let pr = pr_key("me", "project", 12);
        assert_eq!(pr, "me/project#12");
        sessions.link(&pr, PaneTabKind::Claude, "/w", "t1", None, 1);
        assert!(sessions.find(&pr, PaneTabKind::Claude, "/w").is_some());
        assert!(sessions.find(&pr, PaneTabKind::Codex, "/w").is_none());
        assert!(sessions.find(&pr, PaneTabKind::Claude, "/other").is_none());
        assert!(sessions.find("me/project#13", PaneTabKind::Claude, "/w").is_none());
        assert_eq!(sessions.kinds_for(&pr, "/w"), vec![PaneTabKind::Claude]);
    }

    #[test]
    fn relinking_replaces_the_link_and_a_reported_session_is_kept() {
        let mut sessions = ReviewSessions::default();
        let pr = pr_key("me", "project", 12);
        sessions.link(&pr, PaneTabKind::Claude, "/w", "t1", None, 1);
        assert!(sessions.record_session("t1", "/w", "sess-a"));
        assert!(!sessions.record_session("t1", "/w", "sess-a"));
        // Another worktree's terminal of the same id is not this one.
        assert!(!sessions.record_session("t1", "/elsewhere", "sess-b"));
        let link = sessions.find(&pr, PaneTabKind::Claude, "/w").unwrap();
        assert_eq!(link.session_id.as_deref(), Some("sess-a"));

        // Resumed in a new tab: the session goes with it.
        sessions.link(&pr, PaneTabKind::Claude, "/w", "t2", Some("sess-a".into()), 2);
        assert_eq!(sessions.links().len(), 1);
        let link = sessions.find(&pr, PaneTabKind::Claude, "/w").unwrap();
        assert_eq!((link.terminal_id.as_str(), link.session_id.as_deref()), ("t2", Some("sess-a")));
    }

    #[test]
    fn links_survive_a_round_trip_and_the_oldest_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review-sessions.json");
        assert_eq!(ReviewSessions::load(&path), ReviewSessions::default());

        let mut sessions = ReviewSessions::default();
        for n in 0..(MAX_LINKS as u64 + 5) {
            sessions.link(&pr_key("me", "p", n), PaneTabKind::Codex, "/w", "t", None, n);
        }
        assert_eq!(sessions.links().len(), MAX_LINKS);
        assert!(sessions.find(&pr_key("me", "p", 0), PaneTabKind::Codex, "/w").is_none());
        sessions.save(&path).unwrap();
        assert_eq!(ReviewSessions::load(&path), sessions);
    }

    #[test]
    fn links_made_before_the_file_was_read_win() {
        let pr = pr_key("me", "project", 1);
        let mut disk = ReviewSessions::default();
        disk.link(&pr, PaneTabKind::Claude, "/w", "old", Some("s-old".into()), 1);
        disk.link(&pr, PaneTabKind::Pi, "/w", "pi", None, 1);
        let mut memory = ReviewSessions::default();
        memory.link(&pr, PaneTabKind::Claude, "/w", "new", None, 2);
        memory.merge_from_disk(disk);
        assert_eq!(memory.find(&pr, PaneTabKind::Claude, "/w").unwrap().terminal_id, "new");
        assert!(memory.find(&pr, PaneTabKind::Pi, "/w").is_some());
    }
}
