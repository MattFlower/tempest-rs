//! Mistral Vibe's past sessions: found under `$VIBE_HOME/logs/session`
//! (default `~/.vibe/logs/session`), supporting both Vibe 3.x unified sessions
//! (`unified/<uuid>/`) and Vibe 2.x legacy directories (`session_<ts>_<id>/`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::cache_file;
use crate::claude_cache::{UNTITLED, file_stamp};
use crate::message::MessageKind;
use crate::provider::{
    HistoryProvider, ProviderId, Scope, SessionMessage, SessionSummary, edits_file,
    matching_first_prompt, newest_first,
};
use crate::vibe::{iso8601_utc, parse_session_path, read_session_meta};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VibeCachedSession {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub file_path: String,
    pub file_mtime: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
}

impl VibeCachedSession {
    fn summary(&self) -> SessionSummary {
        SessionSummary {
            file_path: self.file_path.clone(),
            first_prompt: self.first_prompt.clone().unwrap_or_else(|| UNTITLED.to_owned()),
            created_at: self.created_at.clone(),
            modified_at: self.modified_at.clone(),
            git_branch: self.git_branch.clone(),
            cwd: self.workspace_path.clone(),
        }
    }
}

#[derive(Default)]
struct VibeSnapshot {
    entries: BTreeMap<String, VibeCachedSession>,
    by_path: HashMap<String, String>,
}

impl VibeSnapshot {
    fn from_entries(entries: BTreeMap<String, VibeCachedSession>) -> Arc<Self> {
        let by_path =
            entries.iter().map(|(id, entry)| (entry.file_path.clone(), id.clone())).collect();
        Arc::new(Self { entries, by_path })
    }

    fn in_scope<'a>(
        &'a self,
        scope: Scope,
        workspace: Option<&'a str>,
    ) -> impl Iterator<Item = &'a VibeCachedSession> {
        self.entries.values().filter(move |entry| match scope {
            Scope::All => true,
            Scope::Project => workspace.is_some() && entry.workspace_path.as_deref() == workspace,
        })
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        let mut sessions: Vec<SessionSummary> =
            self.in_scope(scope, workspace).map(VibeCachedSession::summary).collect();
        newest_first(&mut sessions);
        sessions
    }
}

fn dir_latest_mtime(session_dir: &Path) -> u64 {
    let mut best = file_stamp(session_dir).map_or(0, |(mtime, _)| mtime);
    for candidate in [
        session_dir.join("meta.json"),
        session_dir.join("listing-summary.json"),
        session_dir.join("messages.jsonl"),
        session_dir.join("CURRENT"),
    ] {
        if let Some((mtime, _)) = file_stamp(&candidate) {
            best = best.max(mtime);
        }
    }
    best
}

fn discover_session_dirs(sessions_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // Vibe 3.x unified sessions under `<sessions_dir>/unified/<uuid>/`.
    let unified = sessions_dir.join("unified");
    if let Ok(entries) = std::fs::read_dir(&unified) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && (path.join("meta.json").is_file() || path.join("listing-summary.json").is_file())
            {
                dirs.push(path);
            }
        }
    }
    // Vibe 2.x legacy sessions under `<sessions_dir>/session_*/`.
    if let Ok(entries) = std::fs::read_dir(sessions_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            if name.starts_with("session_")
                && path.is_dir()
                && (path.join("meta.json").is_file() || path.join("messages.jsonl").is_file())
            {
                dirs.push(path);
            }
        }
    }
    dirs
}

fn scan_entries(
    sessions_dir: &Path,
    known: &BTreeMap<String, VibeCachedSession>,
) -> BTreeMap<String, VibeCachedSession> {
    let mut entries = BTreeMap::new();
    for dir in discover_session_dirs(sessions_dir) {
        let dir_path = dir.to_string_lossy().into_owned();
        let mtime = dir_latest_mtime(&dir);
        let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();

        // Reuse cached entry when directory mtime has not advanced.
        if let Some(cached) =
            known.values().find(|e| e.file_path == dir_path && e.file_mtime == mtime)
        {
            entries.insert(cached.session_id.clone(), cached.clone());
            continue;
        }

        let meta = read_session_meta(&dir);
        // Skip child subagent sessions while keeping user-forked sessions.
        if meta.is_subagent {
            continue;
        }
        let session_id = meta.session_id.unwrap_or(dir_name);
        if session_id.is_empty() {
            continue;
        }
        let mut first_prompt = meta.title.or(meta.first_prompt);
        if first_prompt.is_none() {
            first_prompt = parse_session_path(&dir)
                .into_iter()
                .find(|m| m.kind == MessageKind::User)
                .and_then(|m| m.text_content)
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty());
        }
        let modified_at = meta.modified_at.or_else(|| (mtime > 0).then(|| iso8601_utc(mtime)));
        let created_at = meta.created_at.or_else(|| modified_at.clone());
        entries.insert(
            session_id.clone(),
            VibeCachedSession {
                session_id,
                workspace_path: meta.cwd,
                file_path: dir_path,
                file_mtime: mtime,
                first_prompt,
                created_at,
                modified_at,
                git_branch: meta.git_branch,
            },
        );
    }
    entries
}

pub struct VibeStore {
    sessions_dir: PathBuf,
    cache_file: PathBuf,
    snapshot: RwLock<Arc<VibeSnapshot>>,
    scan_lock: Mutex<()>,
}

impl VibeStore {
    /// `sessions_dir` is `$VIBE_HOME/logs/session` (default `~/.vibe/logs/session`).
    pub fn new(sessions_dir: PathBuf, cache_file: PathBuf) -> Self {
        Self {
            sessions_dir,
            cache_file,
            snapshot: RwLock::new(Arc::default()),
            scan_lock: Mutex::new(()),
        }
    }

    fn current(&self) -> Arc<VibeSnapshot> {
        Arc::clone(&self.snapshot.read())
    }

    fn reload(&self, load_cache: bool) {
        let _guard = self.scan_lock.lock();
        let known = if load_cache {
            cache_file::load::<VibeCachedSession>(&self.cache_file)
                .unwrap_or_else(|| self.current().entries.clone())
        } else {
            self.current().entries.clone()
        };
        let scanned = scan_entries(&self.sessions_dir, &known);
        let _ = cache_file::save(&self.cache_file, &scanned);
        *self.snapshot.write() = VibeSnapshot::from_entries(scanned);
    }
}

impl HistoryProvider for VibeStore {
    fn id(&self) -> ProviderId {
        ProviderId::Vibe
    }

    fn search_available(&self) -> bool {
        true
    }

    fn initialize(&self) {
        self.reload(true);
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.current().sessions(scope, workspace)
    }

    fn search(&self, query: &str, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        let query_lower = query.trim().to_lowercase();
        if query_lower.is_empty() {
            return self.sessions(scope, workspace);
        }
        let snapshot = self.current();
        let candidates = snapshot.sessions(scope, workspace);
        let prompt_hits = matching_first_prompt(candidates.clone(), &query_lower);
        let mut seen: HashMap<String, SessionSummary> =
            prompt_hits.into_iter().map(|s| (s.file_path.clone(), s)).collect();
        for summary in candidates {
            if seen.contains_key(&summary.file_path) {
                continue;
            }
            let matched = parse_session_path(Path::new(&summary.file_path)).iter().any(|m| {
                m.searchable_text
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&query_lower))
            });
            if matched {
                seen.insert(summary.file_path.clone(), summary);
            }
        }
        let mut results: Vec<SessionSummary> = seen.into_values().collect();
        newest_first(&mut results);
        results
    }

    fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
        parse_session_path(Path::new(session_file)).iter().map(SessionMessage::from).collect()
    }

    fn owns(&self, session_file: &str) -> bool {
        if self.current().by_path.contains_key(session_file) {
            return true;
        }
        let path = Path::new(session_file);
        path.starts_with(&self.sessions_dir)
    }

    fn sessions_touching_file(
        &self,
        file_path: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary> {
        let mut matches: Vec<SessionSummary> = self
            .sessions(scope, workspace)
            .into_iter()
            .filter(|summary| {
                let messages = parse_session_path(Path::new(&summary.file_path));
                edits_file(&messages, file_path)
            })
            .collect();
        newest_first(&mut matches);
        matches
    }

    fn refresh(&self) {
        self.reload(false);
    }

    fn resume_id(&self, session_file: &str) -> Option<String> {
        let snapshot = self.current();
        if let Some(id) = snapshot.by_path.get(session_file) {
            return Some(id.clone());
        }
        let path = Path::new(session_file);
        let dir = if path.is_file() { path.parent()? } else { path };
        read_session_meta(dir).session_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discovers_unified_forked_and_legacy_sessions_and_skips_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let unified = sessions.join("unified/57e276fc-eb9e-24b1-ad2f-dc6bbfbebf65");
        let forked = sessions.join("unified/22222222-3333-4444-5555-666666666666");
        let summary_only = sessions.join("unified/33333333-4444-5555-6666-777777777777");
        let subagent = sessions.join("unified/11111111-2222-3333-4444-555555555555");
        let legacy = sessions.join("session_20261219_abcdef12");
        for d in [&unified, &forked, &summary_only, &subagent, &legacy] {
            std::fs::create_dir_all(d).unwrap();
        }

        std::fs::write(
            unified.join("meta.json"),
            json!({
                "session_id": "57e276fc-eb9e-24b1-ad2f-dc6bbfbebf65",
                "parent_session_id": null,
                "start_time": "2026-12-19T12:00:00Z",
                "end_time": "2026-12-19T12:05:00Z",
                "environment": { "working_directory": "/ws/app" },
                "title": "Unified Vibe session"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            forked.join("meta.json"),
            json!({
                "session_id": "22222222-3333-4444-5555-666666666666",
                "parent_session_id": "57e276fc-eb9e-24b1-ad2f-dc6bbfbebf65",
                "spawned_by_session_id": null,
                "start_time": "2026-12-19T13:00:00Z",
                "end_time": "2026-12-19T13:05:00Z",
                "environment": { "working_directory": "/ws/app" },
                "title": "Forked Vibe session"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            summary_only.join("listing-summary.json"),
            json!({
                "entry": {
                    "session_id": "33333333-4444-5555-6666-777777777777",
                    "session": {
                        "id": "33333333-4444-5555-6666-777777777777",
                        "preview": "Summary-only session",
                        "createdAt": 1_700_000_000_000u64,
                        "updatedAt": 1_700_086_400_000u64
                    },
                    "metadata": { "cwd": "/ws/summary" },
                    "identity": { "kind": "root" }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            subagent.join("meta.json"),
            json!({
                "session_id": "11111111-2222-3333-4444-555555555555",
                "parent_session_id": "57e276fc-eb9e-24b1-ad2f-dc6bbfbebf65",
                "spawned_by_session_id": "57e276fc-eb9e-24b1-ad2f-dc6bbfbebf65",
                "environment": { "working_directory": "/ws/app" },
                "title": "Child subagent"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            legacy.join("meta.json"),
            json!({
                "session_id": "abcdef12-0000-0000-0000-000000000000",
                "start_time": "2026-12-18T12:00:00Z",
                "end_time": "2026-12-18T12:05:00Z",
                "environment": { "working_directory": "/ws/other" }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            legacy.join("messages.jsonl"),
            json!({ "role": "user", "content": "Legacy prompt" }).to_string(),
        )
        .unwrap();

        let store = VibeStore::new(sessions, dir.path().join("cache.json"));
        store.initialize();

        let all = store.sessions(Scope::All, None);
        assert_eq!(all.len(), 4);
        assert!(all.iter().any(|s| s.first_prompt == "Forked Vibe session"));
        assert!(!all.iter().any(|s| s.first_prompt == "Child subagent"));

        let summary = all.iter().find(|s| s.first_prompt == "Summary-only session").unwrap();
        assert_eq!(summary.created_at.as_deref(), Some("2023-11-14T22:13:20.000Z"));
        assert_eq!(summary.modified_at.as_deref(), Some("2023-11-15T22:13:20.000Z"));

        let proj = store.sessions(Scope::Project, Some("/ws/app"));
        assert_eq!(proj.len(), 2);
        assert_eq!(
            store.resume_id(&proj[0].file_path).as_deref(),
            Some("22222222-3333-4444-5555-666666666666")
        );
        assert!(store.owns(&proj[0].file_path));

        let found = store.search("Legacy", Scope::All, None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].first_prompt, "Legacy prompt");
    }
}
