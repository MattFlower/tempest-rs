//! What is known about each Claude session without reading all of it:
//! found by scanning `~/.claude/projects`, kept between runs in a file.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use tempest_core::time::iso8601;

use crate::claude::parse_line;
use crate::message::MessageKind;
use crate::provider::{Scope, SessionSummary, newest_first};

/// A session's first prompt, when it has none.
pub const UNTITLED: &str = "Untitled Session";

/// How much of a session is read to find its first prompt.
const HEAD_BYTES: u64 = 256 * 1024;
const HEAD_LINES: usize = 50;

/// What a cached entry's head was read for: raised when more is taken
/// from it, so entries kept from before are read again once.
/// 1: the folder Claude ran in.
const HEAD_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedSession {
    pub session_id: String,
    /// The project's directory name: its path, encoded.
    pub project_path: String,
    pub file_path: String,
    /// Milliseconds since the epoch.
    pub file_mtime: u64,
    pub file_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// The file's modification time, as ISO 8601.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// The folder Claude ran in, from the session's first lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Which [`HEAD_VERSION`] its head was read for; 0 before there was one.
    #[serde(default)]
    pub head_version: u32,
}

impl CachedSession {
    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            file_path: self.file_path.clone(),
            first_prompt: self.first_prompt.clone().unwrap_or_else(|| UNTITLED.to_owned()),
            created_at: self.created_at.clone(),
            modified_at: self.modified_at.clone(),
            git_branch: self.git_branch.clone(),
            cwd: self.cwd.clone(),
        }
    }
}

/// A workspace path as Claude Code names its directory under
/// `~/.claude/projects`.
pub fn encode_workspace_path(workspace_path: &str) -> String {
    tempest_core::agents::claude_project_dir_name(workspace_path)
}

/// A file's modification time in milliseconds, and its size.
pub(crate) fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((modified.as_millis() as u64, metadata.len()))
}

/// The start of a file as text, cut at a line end so that no record and
/// no character is split.
pub(crate) fn read_head(path: &Path, limit: u64) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 == limit
        && let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n')
    {
        bytes.truncate(end);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Immutable indexed snapshot of cached Claude sessions, built outside locks
/// and swapped in under a short write lock.
#[derive(Default)]
pub(crate) struct ClaudeSnapshot {
    /// By session id.
    entries: BTreeMap<String, CachedSession>,
    /// File path to session id.
    by_path: HashMap<String, String>,
}

impl ClaudeSnapshot {
    pub(crate) fn from_entries(entries: BTreeMap<String, CachedSession>) -> Arc<Self> {
        let by_path =
            entries.iter().map(|(id, entry)| (entry.file_path.clone(), id.clone())).collect();
        Arc::new(Self { entries, by_path })
    }

    pub(crate) fn entries(&self) -> &BTreeMap<String, CachedSession> {
        &self.entries
    }

    pub(crate) fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        let project = workspace.map(encode_workspace_path);
        let mut sessions: Vec<SessionSummary> = self
            .entries
            .values()
            .filter(|entry| match scope {
                Scope::All => true,
                Scope::Project => project.as_deref() == Some(entry.project_path.as_str()),
            })
            .map(CachedSession::summary)
            .collect();
        newest_first(&mut sessions);
        sessions
    }

    pub(crate) fn session_by_file_path(&self, path: &str) -> Option<&CachedSession> {
        self.entries.get(self.by_path.get(path)?)
    }

    pub(crate) fn contains_file_path(&self, path: &str) -> bool {
        self.by_path.contains_key(path)
    }
}

pub struct MetadataCache {
    claude_dir: PathBuf,
    cache_file: PathBuf,
    snapshot: Arc<ClaudeSnapshot>,
}

impl MetadataCache {
    /// `claude_dir` is `~/.claude`; `cache_file` is where the cache is kept.
    pub fn new(claude_dir: PathBuf, cache_file: PathBuf) -> Self {
        Self { claude_dir, cache_file, snapshot: Arc::default() }
    }

    /// Read what was saved. A missing or damaged file means starting afresh.
    pub fn load(&mut self) {
        if let Some(entries) = Self::load_entries(&self.cache_file) {
            self.snapshot = ClaudeSnapshot::from_entries(entries);
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        Self::save_entries(&self.cache_file, &self.snapshot.entries)
    }

    pub(crate) fn load_entries(cache_file: &Path) -> Option<BTreeMap<String, CachedSession>> {
        std::fs::read(cache_file).ok().and_then(|bytes| {
            serde_json::from_slice::<BTreeMap<String, CachedSession>>(&bytes).ok()
        })
    }

    pub(crate) fn save_entries(
        cache_file: &Path,
        entries: &BTreeMap<String, CachedSession>,
    ) -> std::io::Result<()> {
        if let Some(dir) = cache_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(entries).map_err(std::io::Error::other)?;
        tempest_core::config::write_atomic(cache_file, text.as_bytes())
    }

    pub(crate) fn snapshot(&self) -> Arc<ClaudeSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub(crate) fn swap_snapshot(&mut self, snapshot: Arc<ClaudeSnapshot>) -> Arc<ClaudeSnapshot> {
        std::mem::replace(&mut self.snapshot, snapshot)
    }

    /// Look for sessions on disk without mutating a cache. Returns `None`
    /// when the projects directory cannot be read.
    pub(crate) fn scan_entries(
        claude_dir: &Path,
        known_entries: &BTreeMap<String, CachedSession>,
    ) -> Option<BTreeMap<String, CachedSession>> {
        let projects = claude_dir.join("projects");
        let project_dirs = std::fs::read_dir(&projects).ok()?;
        let mut found = BTreeMap::new();
        for project in project_dirs.flatten().filter(|entry| entry.path().is_dir()) {
            let encoded = project.file_name().to_string_lossy().into_owned();
            let Ok(files) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(session_id) =
                    path.file_stem().map(|stem| stem.to_string_lossy().into_owned())
                else {
                    continue;
                };
                let Some((mtime, size)) = file_stamp(&path) else {
                    continue;
                };
                let file_path = path.to_string_lossy().into_owned();
                let unchanged = known_entries.get(&session_id).filter(|known| {
                    known.file_mtime == mtime
                        && known.file_size == size
                        && known.file_path == file_path
                        && known.head_version == HEAD_VERSION
                });
                let entry = match unchanged {
                    Some(known) => known.clone(),
                    None => {
                        let head = head_metadata(&path);
                        CachedSession {
                            session_id: session_id.clone(),
                            project_path: encoded.clone(),
                            file_path,
                            file_mtime: mtime,
                            file_size: size,
                            first_prompt: head.first_prompt,
                            created_at: head.created_at,
                            modified_at: Some(iso8601(mtime)),
                            git_branch: head.git_branch,
                            cwd: head.cwd,
                            head_version: HEAD_VERSION,
                        }
                    }
                };
                found.insert(session_id, entry);
            }
        }
        Some(found)
    }

    /// Look for sessions on disk. A file whose time and size are as they
    /// were keeps what was known about it; the rest are read again.
    pub fn scan(&mut self) {
        if let Some(found) = Self::scan_entries(&self.claude_dir, &self.snapshot.entries) {
            self.snapshot = ClaudeSnapshot::from_entries(found);
        }
    }

    /// Sessions, newest first.
    pub fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.snapshot.sessions(scope, workspace)
    }

    pub fn session_by_file_path(&self, path: &str) -> Option<&CachedSession> {
        self.snapshot.session_by_file_path(path)
    }

    pub fn file_path_for_session(&self, session_id: &str) -> Option<&str> {
        self.snapshot.entries.get(session_id).map(|entry| entry.file_path.as_str())
    }

    pub fn file_paths(&self) -> impl Iterator<Item = &str> {
        self.snapshot.by_path.keys().map(String::as_str)
    }
}

#[derive(Default)]
struct HeadMetadata {
    first_prompt: Option<String>,
    created_at: Option<String>,
    git_branch: Option<String>,
    cwd: Option<String>,
}

/// What the first lines of a session say about it.
fn head_metadata(path: &Path) -> HeadMetadata {
    let mut found = HeadMetadata::default();
    let Some(text) = read_head(path, HEAD_BYTES) else {
        return found;
    };
    for line in text.split('\n').take(HEAD_LINES) {
        if found.cwd.is_none() && line.contains("\"cwd\"") {
            found.cwd = serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|record| record.get("cwd")?.as_str().map(str::to_owned));
        }
        let Some(message) = parse_line(line) else {
            continue;
        };
        if found.created_at.is_none() {
            found.created_at = message.timestamp.clone();
        }
        if found.git_branch.is_none() {
            found.git_branch = message.git_branch.clone();
        }
        if found.first_prompt.is_none()
            && message.kind == MessageKind::User
            && let Some(text) = message.text_content.as_deref().map(str::trim)
            // Hooks, commands and tool results are wrapped in tags; a
            // person's prompt is not.
            && !text.is_empty()
            && !text.starts_with('<')
        {
            found.first_prompt = Some(text.to_owned());
        }
        if found.first_prompt.is_some()
            && found.created_at.is_some()
            && found.git_branch.is_some()
            && found.cwd.is_some()
        {
            break;
        }
    }
    found
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    pub(crate) struct Fixture {
        pub dir: tempfile::TempDir,
    }

    impl Fixture {
        pub fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }

        pub fn claude_dir(&self) -> PathBuf {
            self.dir.path().join("claude")
        }

        pub fn cache_file(&self) -> PathBuf {
            self.dir.path().join("data/history-cache.json")
        }

        pub fn cache(&self) -> MetadataCache {
            MetadataCache::new(self.claude_dir(), self.cache_file())
        }

        /// Write a session file and return its path.
        pub fn session(&self, project: &str, id: &str, records: &[Value]) -> String {
            let dir = self.claude_dir().join("projects").join(project);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{id}.jsonl"));
            let lines: Vec<String> = records.iter().map(Value::to_string).collect();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            path.to_string_lossy().into_owned()
        }
    }

    pub(crate) fn user(text: &str) -> Value {
        json!({"type": "user", "timestamp": "2026-01-01T10:00:00Z", "gitBranch": "main", "message": {"content": text}})
    }

    #[test]
    fn workspace_paths_are_encoded_as_claude_does() {
        assert_eq!(encode_workspace_path("/Users/me/code/app"), "-Users-me-code-app");
        assert_eq!(
            encode_workspace_path("/Users/me/.config/my_app v2"),
            "-Users-me--config-my-app-v2"
        );
    }

    #[test]
    fn an_entry_kept_from_before_the_folder_was_read_is_read_again_once() {
        let fixture = Fixture::new();
        let mut first = user("Fix it");
        first["cwd"] = json!("/ws/copy");
        let path = fixture.session("-ws-copy", "s1", &[first]);
        let (mtime, size) = file_stamp(Path::new(&path)).unwrap();
        // As an older build saved it: no folder, no head version.
        let saved = json!({ "s1": {
            "sessionId": "s1", "projectPath": "-ws-copy", "filePath": path,
            "fileMtime": mtime, "fileSize": size, "firstPrompt": "Fix it",
        }});
        std::fs::create_dir_all(fixture.cache_file().parent().unwrap()).unwrap();
        std::fs::write(fixture.cache_file(), saved.to_string()).unwrap();
        let mut cache = fixture.cache();
        cache.load();
        assert_eq!(cache.session_by_file_path(&path).unwrap().cwd, None);
        cache.scan();
        let entry = cache.session_by_file_path(&path).unwrap().clone();
        assert_eq!(entry.cwd.as_deref(), Some("/ws/copy"));
        assert_eq!(entry.head_version, HEAD_VERSION);
        // Saved and loaded again, it is kept as it is.
        cache.save().unwrap();
        let mut again = fixture.cache();
        again.load();
        assert_eq!(again.session_by_file_path(&path), Some(&entry));
    }

    #[test]
    fn a_scan_finds_sessions_and_what_their_first_lines_say() {
        let fixture = Fixture::new();
        let path = fixture.session(
            "-ws-app",
            "s1",
            &[
                json!({"type": "progress"}),
                json!({"type": "user", "timestamp": "2026-01-01T09:00:00Z", "message": {"content": "<command-name>/clear</command-name>"}}),
                json!({"type": "user", "timestamp": "2026-01-01T09:05:00Z", "gitBranch": "feature", "message": {"content": "  Fix the login bug  "}}),
                user("A later prompt"),
            ],
        );
        fixture.session("-ws-app", "empty", &[json!({"type": "progress"})]);
        std::fs::write(fixture.claude_dir().join("projects/-ws-app/sessions-index.json"), "{}")
            .unwrap();
        std::fs::write(fixture.claude_dir().join("projects/stray.jsonl"), "").unwrap();

        let mut cache = fixture.cache();
        cache.scan();
        let sessions = cache.sessions(Scope::All, None);
        assert_eq!(sessions.len(), 2);
        let found = sessions.iter().find(|session| session.file_path == path).unwrap();
        assert_eq!(found.first_prompt, "Fix the login bug");
        assert_eq!(found.created_at.as_deref(), Some("2026-01-01T09:00:00Z"));
        assert_eq!(found.git_branch.as_deref(), Some("feature"));
        // The file's own time, as ISO 8601.
        let (mtime, _) = file_stamp(Path::new(&path)).unwrap();
        assert_eq!(found.modified_at.as_deref(), Some(iso8601(mtime).as_str()));
        let untitled = sessions.iter().find(|session| session.file_path != path).unwrap();
        assert_eq!((untitled.first_prompt.as_str(), &untitled.created_at), (UNTITLED, &None));

        assert_eq!(cache.session_by_file_path(&path).unwrap().session_id, "s1");
        assert_eq!(cache.file_path_for_session("s1"), Some(path.as_str()));
        assert!(cache.session_by_file_path("/elsewhere.jsonl").is_none());
        // Nothing to scan is not an error.
        MetadataCache::new(fixture.dir.path().join("none"), fixture.cache_file()).scan();
    }

    #[test]
    fn sessions_are_listed_by_project_newest_first() {
        let fixture = Fixture::new();
        let old = fixture.session("-ws-app", "old", &[user("old")]);
        let new = fixture.session("-ws-app", "new", &[user("new")]);
        let other = fixture.session("-ws-other", "other", &[user("other")]);
        let set_time = |path: &str, seconds: u64| {
            let time = UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
        };
        set_time(&old, 1_700_000_000);
        set_time(&new, 1_800_000_000);
        set_time(&other, 1_750_000_000);
        let mut cache = fixture.cache();
        cache.scan();
        let prompts = |sessions: Vec<SessionSummary>| -> Vec<String> {
            sessions.into_iter().map(|session| session.first_prompt).collect()
        };
        assert_eq!(prompts(cache.sessions(Scope::All, None)), ["new", "other", "old"]);
        assert_eq!(prompts(cache.sessions(Scope::Project, Some("/ws/app"))), ["new", "old"]);
        assert!(cache.sessions(Scope::Project, Some("/ws/none")).is_empty());
        assert!(cache.sessions(Scope::Project, None).is_empty());
    }

    #[test]
    fn changed_files_are_read_again_and_others_are_not() {
        let fixture = Fixture::new();
        let path = fixture.session("-ws-app", "s1", &[user("First version")]);
        let mut cache = fixture.cache();
        cache.scan();
        assert_eq!(cache.sessions(Scope::All, None)[0].first_prompt, "First version");

        // Same time and size: what was known is kept, whatever the file says.
        let (mtime, _) = file_stamp(Path::new(&path)).unwrap();
        let keep_time = || {
            let time = UNIX_EPOCH + std::time::Duration::from_millis(mtime);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        };
        fixture.session("-ws-app", "s1", &[user("Other version")]);
        keep_time();
        cache.scan();
        assert_eq!(cache.sessions(Scope::All, None)[0].first_prompt, "First version");

        // A different size: read again.
        fixture.session("-ws-app", "s1", &[user("A much longer second version")]);
        keep_time();
        cache.scan();
        assert_eq!(
            cache.sessions(Scope::All, None)[0].first_prompt,
            "A much longer second version"
        );

        // A file that is gone is forgotten.
        std::fs::remove_file(&path).unwrap();
        cache.scan();
        assert!(cache.sessions(Scope::All, None).is_empty());
        assert!(cache.session_by_file_path(&path).is_none());
    }

    #[test]
    fn the_cache_is_kept_between_runs() {
        let fixture = Fixture::new();
        let path = fixture.session("-ws-app", "s1", &[user("Remember me")]);
        let mut cache = fixture.cache();
        cache.scan();
        cache.save().unwrap();

        let mut restored = fixture.cache();
        restored.load();
        assert_eq!(restored.sessions(Scope::All, None), cache.sessions(Scope::All, None));
        assert_eq!(restored.session_by_file_path(&path).unwrap().session_id, "s1");
        // The saved file is keyed by session id, in tempest2's shape.
        let saved: Value =
            serde_json::from_slice(&std::fs::read(fixture.cache_file()).unwrap()).unwrap();
        assert_eq!(saved["s1"]["projectPath"], "-ws-app");
        assert_eq!(saved["s1"]["firstPrompt"], "Remember me");

        // A damaged file is ignored.
        std::fs::write(fixture.cache_file(), "{not json").unwrap();
        let mut damaged = fixture.cache();
        damaged.load();
        assert!(damaged.sessions(Scope::All, None).is_empty());
    }

    #[test]
    fn only_the_start_of_a_long_session_is_read() {
        let fixture = Fixture::new();
        let mut records: Vec<Value> = (0..60).map(|_| json!({"type": "progress"})).collect();
        records.push(user("Too far down"));
        fixture.session("-ws-app", "late", &records);
        let mut cache = fixture.cache();
        cache.scan();
        assert_eq!(cache.sessions(Scope::All, None)[0].first_prompt, UNTITLED);

        let file = fixture.dir.path().join("head.txt");
        std::fs::write(&file, "first line\nsecond line\nthird").unwrap();
        assert_eq!(read_head(&file, 15).as_deref(), Some("first line"));
        assert_eq!(read_head(&file, 1000).as_deref(), Some("first line\nsecond line\nthird"));
    }
}
