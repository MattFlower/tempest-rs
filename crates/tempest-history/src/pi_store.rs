//! Pi's past sessions: found under `~/.pi/agent/sessions`, one directory
//! per project, with what is known about each kept between runs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tempest_core::config::PathResolver;
use tempest_core::time::iso8601;

use crate::cache_file;
use crate::claude_cache::{UNTITLED, file_stamp, read_head};
use crate::message::MessageKind;
use crate::pi::{Parsed, parse_file, parse_line};
use crate::provider::{
    HistoryProvider, ProviderId, Scope, SessionMessage, SessionSummary, edits_file,
    matching_first_prompt, newest_first,
};
use crate::ripgrep::{Options, Ripgrep};

/// How much of a session is read to find its first prompt.
const HEAD_BYTES: u64 = 256 * 1024;
const HEAD_LINES: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiCachedSession {
    /// The project directory and the file's name without `.jsonl`.
    pub session_id: String,
    /// The directory under the sessions root that holds the file.
    pub project_dir: String,
    /// Where the session ran, from its header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub file_path: String,
    pub file_mtime: u64,
    pub file_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
}

impl PiCachedSession {
    fn summary(&self) -> SessionSummary {
        SessionSummary {
            file_path: self.file_path.clone(),
            first_prompt: self.first_prompt.clone().unwrap_or_else(|| UNTITLED.to_owned()),
            created_at: self.created_at.clone(),
            modified_at: self.modified_at.clone(),
            git_branch: None,
            cwd: self.workspace_path.clone(),
        }
    }
}

#[derive(Default)]
struct HeadMetadata {
    first_prompt: Option<String>,
    created_at: Option<String>,
    workspace_path: Option<String>,
}

fn head_metadata(path: &Path) -> HeadMetadata {
    let mut found = HeadMetadata::default();
    let Some(text) = read_head(path, HEAD_BYTES) else {
        return found;
    };
    for parsed in text.split('\n').take(HEAD_LINES).filter_map(parse_line) {
        match parsed {
            Parsed::Header(header) => {
                found.workspace_path = found.workspace_path.or(header.cwd);
                found.created_at = found.created_at.or(header.timestamp);
            }
            Parsed::Message(message) => {
                found.created_at = found.created_at.or(message.timestamp);
                if found.first_prompt.is_none()
                    && message.kind == MessageKind::User
                    && let Some(text) = message.text_content.as_deref().map(str::trim)
                    && !text.is_empty()
                    && !text.starts_with('<')
                {
                    found.first_prompt = Some(text.to_owned());
                }
            }
        }
        if found.first_prompt.is_some()
            && found.created_at.is_some()
            && found.workspace_path.is_some()
        {
            break;
        }
    }
    found
}

/// Immutable indexed snapshot of cached Pi sessions, built outside locks
/// and swapped in under a short write lock.
#[derive(Default)]
struct PiSnapshot {
    entries: BTreeMap<String, PiCachedSession>,
    by_path: HashMap<String, String>,
}

impl PiSnapshot {
    fn from_entries(entries: BTreeMap<String, PiCachedSession>) -> Arc<Self> {
        let by_path =
            entries.iter().map(|(id, entry)| (entry.file_path.clone(), id.clone())).collect();
        Arc::new(Self { entries, by_path })
    }

    fn entries(&self) -> &BTreeMap<String, PiCachedSession> {
        &self.entries
    }

    fn in_scope<'a>(
        &'a self,
        scope: Scope,
        workspace: Option<&'a str>,
    ) -> impl Iterator<Item = &'a PiCachedSession> {
        self.entries.values().filter(move |entry| match scope {
            Scope::All => true,
            Scope::Project => workspace.is_some() && entry.workspace_path.as_deref() == workspace,
        })
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        let mut sessions: Vec<SessionSummary> =
            self.in_scope(scope, workspace).map(PiCachedSession::summary).collect();
        newest_first(&mut sessions);
        sessions
    }

    fn session_by_file_path(&self, path: &str) -> Option<&PiCachedSession> {
        self.entries.get(self.by_path.get(path)?)
    }

    fn project_dirs_for_workspace(&self, sessions_dir: &Path, workspace: &str) -> Vec<PathBuf> {
        let dirs: BTreeSet<&str> = self
            .in_scope(Scope::Project, Some(workspace))
            .map(|entry| entry.project_dir.as_str())
            .collect();
        dirs.into_iter().map(|dir| sessions_dir.join(dir)).collect()
    }
}

pub struct PiMetadataCache {
    sessions_dir: PathBuf,
    cache_file: PathBuf,
    snapshot: Arc<PiSnapshot>,
}

impl PiMetadataCache {
    /// `sessions_dir` is `~/.pi/agent/sessions`.
    pub fn new(sessions_dir: PathBuf, cache_file: PathBuf) -> Self {
        Self { sessions_dir, cache_file, snapshot: Arc::default() }
    }

    pub fn load(&mut self) {
        if let Some(entries) = Self::load_entries(&self.cache_file) {
            self.snapshot = PiSnapshot::from_entries(entries);
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        Self::save_entries(&self.cache_file, &self.snapshot.entries)
    }

    pub(crate) fn load_entries(cache_file: &Path) -> Option<BTreeMap<String, PiCachedSession>> {
        cache_file::load(cache_file)
    }

    pub(crate) fn save_entries(
        cache_file: &Path,
        entries: &BTreeMap<String, PiCachedSession>,
    ) -> std::io::Result<()> {
        cache_file::save(cache_file, entries)
    }

    fn snapshot(&self) -> Arc<PiSnapshot> {
        Arc::clone(&self.snapshot)
    }

    fn swap_snapshot(&mut self, snapshot: Arc<PiSnapshot>) -> Arc<PiSnapshot> {
        std::mem::replace(&mut self.snapshot, snapshot)
    }

    /// Look for sessions on disk without mutating a cache. Returns `None`
    /// when `sessions_dir` cannot be read.
    pub(crate) fn scan_entries(
        sessions_dir: &Path,
        known_entries: &BTreeMap<String, PiCachedSession>,
    ) -> Option<BTreeMap<String, PiCachedSession>> {
        let project_dirs = std::fs::read_dir(sessions_dir).ok()?;
        let mut found = BTreeMap::new();
        for project in project_dirs.flatten().filter(|entry| entry.path().is_dir()) {
            let project_dir = project.file_name().to_string_lossy().into_owned();
            let Ok(files) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(stem) = path.file_stem().map(|stem| stem.to_string_lossy().into_owned())
                else {
                    continue;
                };
                let Some((mtime, size)) = file_stamp(&path) else {
                    continue;
                };
                let session_id = format!("{project_dir}/{stem}");
                let unchanged = known_entries
                    .get(&session_id)
                    .filter(|known| known.file_mtime == mtime && known.file_size == size);
                let entry = match unchanged {
                    Some(known) => known.clone(),
                    None => {
                        let head = head_metadata(&path);
                        PiCachedSession {
                            session_id: session_id.clone(),
                            project_dir: project_dir.clone(),
                            workspace_path: head.workspace_path,
                            file_path: path.to_string_lossy().into_owned(),
                            file_mtime: mtime,
                            file_size: size,
                            first_prompt: head.first_prompt,
                            created_at: head.created_at,
                            modified_at: Some(iso8601(mtime)),
                        }
                    }
                };
                found.insert(session_id, entry);
            }
        }
        Some(found)
    }

    /// Look for sessions. One whose time and size are as they were keeps
    /// what was known about it.
    pub fn scan(&mut self) {
        if let Some(found) = Self::scan_entries(&self.sessions_dir, &self.snapshot.entries) {
            self.snapshot = PiSnapshot::from_entries(found);
        }
    }

    /// Sessions, newest first. A project's are those that ran in it.
    pub fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.snapshot.sessions(scope, workspace)
    }

    pub fn session_by_file_path(&self, path: &str) -> Option<&PiCachedSession> {
        self.snapshot.session_by_file_path(path)
    }

    /// The directories that hold a workspace's sessions.
    pub fn project_dirs_for_workspace(&self, workspace: &str) -> Vec<PathBuf> {
        self.snapshot.project_dirs_for_workspace(&self.sessions_dir, workspace)
    }
}

struct PiState {
    cache: PiMetadataCache,
    initialized: bool,
    cache_loaded: bool,
    next_scan_seq: u64,
    applied_scan_seq: u64,
}

pub struct PiStore {
    sessions_dir: PathBuf,
    cache_file: PathBuf,
    searcher: Ripgrep,
    init_lock: Mutex<()>,
    state: RwLock<PiState>,
    save_lock: Mutex<()>,
}

impl PiStore {
    /// `sessions_dir` is `~/.pi/agent/sessions`.
    pub fn new(sessions_dir: PathBuf, cache_file: PathBuf, resolver: &PathResolver) -> Self {
        let cache = PiMetadataCache::new(sessions_dir.clone(), cache_file.clone());
        Self {
            sessions_dir,
            cache_file,
            searcher: Ripgrep::new(resolver),
            init_lock: Mutex::new(()),
            state: RwLock::new(PiState {
                cache,
                initialized: false,
                cache_loaded: false,
                next_scan_seq: 0,
                applied_scan_seq: 0,
            }),
            save_lock: Mutex::new(()),
        }
    }

    /// Use this searcher, in place of the one found at construction.
    pub fn with_searcher(mut self, searcher: Ripgrep) -> Self {
        self.searcher = searcher;
        self
    }

    fn save_latest(&self) {
        let _guard = self.save_lock.lock();
        let snapshot = self.state.read().cache.snapshot();
        let _ = PiMetadataCache::save_entries(&self.cache_file, snapshot.entries());
    }

    fn initialize_with_hook(&self, after_scan: impl FnOnce()) {
        if self.state.read().initialized {
            return;
        }
        let _init = self.init_lock.lock();
        if self.state.read().initialized {
            return;
        }
        self.scan_and_commit_inner(true, after_scan);
    }

    fn scan_and_commit_inner(&self, for_init: bool, after_scan: impl FnOnce()) {
        let (seq, load_from_disk, seed_snapshot) = {
            let mut state = self.state.write();
            if for_init && state.initialized {
                return;
            }
            state.next_scan_seq += 1;
            (state.next_scan_seq, !state.cache_loaded, state.cache.snapshot())
        };

        let disk_entries =
            if load_from_disk { PiMetadataCache::load_entries(&self.cache_file) } else { None };
        let found_snapshot = {
            let known = match &disk_entries {
                Some(disk) if !seed_snapshot.entries().is_empty() => {
                    let mut merged = disk.clone();
                    merged.extend(
                        seed_snapshot.entries().iter().map(|(k, v)| (k.clone(), v.clone())),
                    );
                    Some(merged)
                }
                _ => None,
            };
            let seed_ref =
                known.as_ref().or(disk_entries.as_ref()).unwrap_or_else(|| seed_snapshot.entries());
            PiMetadataCache::scan_entries(&self.sessions_dir, seed_ref)
                .map(PiSnapshot::from_entries)
        };
        let disk_snapshot = disk_entries.map(PiSnapshot::from_entries);
        drop(seed_snapshot);
        after_scan();

        let (should_save, displaced_snapshot) = {
            let mut state = self.state.write();
            let was_loaded = state.cache_loaded;
            state.cache_loaded = true;
            state.initialized = true;
            match found_snapshot {
                Some(new_snapshot) if seq > state.applied_scan_seq => {
                    let old = state.cache.swap_snapshot(new_snapshot);
                    state.applied_scan_seq = seq;
                    (true, Some(old))
                }
                Some(stale) => (false, Some(stale)),
                None => {
                    let old = if !was_loaded && state.applied_scan_seq == 0 {
                        disk_snapshot
                            .as_ref()
                            .map(|disk| state.cache.swap_snapshot(Arc::clone(disk)))
                    } else {
                        None
                    };
                    (false, old)
                }
            }
        };
        drop(displaced_snapshot);
        drop(disk_snapshot);

        if should_save {
            self.save_latest();
        }
    }
}

impl HistoryProvider for PiStore {
    fn id(&self) -> ProviderId {
        ProviderId::Pi
    }

    fn search_available(&self) -> bool {
        self.searcher.is_available()
    }

    fn initialize(&self) {
        self.initialize_with_hook(|| {});
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        self.state.read().cache.snapshot().sessions(scope, workspace)
    }

    fn search(&self, query: &str, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        if !self.searcher.is_available() {
            let sessions = self.state.read().cache.snapshot().sessions(scope, workspace);
            return matching_first_prompt(sessions, query);
        }
        let dirs = match (scope, workspace) {
            (Scope::All, _) => vec![self.sessions_dir.clone()],
            (Scope::Project, Some(workspace)) => {
                let snapshot = self.state.read().cache.snapshot();
                snapshot.project_dirs_for_workspace(&self.sessions_dir, workspace)
            }
            (Scope::Project, None) => Vec::new(),
        };
        let matches = self.searcher.search_in(
            query,
            &dirs,
            &Options { globs: &["*.jsonl"], ..Options::default() },
        );
        let snapshot = self.state.read().cache.snapshot();
        let mut found: Vec<SessionSummary> = matches
            .iter()
            .filter_map(|path| snapshot.session_by_file_path(path))
            .map(PiCachedSession::summary)
            .collect();
        newest_first(&mut found);
        found
    }

    fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
        let parsed = parse_file(Path::new(session_file)).unwrap_or_default();
        parsed.iter().map(SessionMessage::from).collect()
    }

    fn owns(&self, session_file: &str) -> bool {
        Path::new(session_file).starts_with(&self.sessions_dir)
    }

    fn sessions_touching_file(
        &self,
        file_path: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary> {
        self.initialize();
        let sessions = self.state.read().cache.snapshot().sessions(scope, workspace);
        sessions
            .into_iter()
            .filter(|session| {
                let messages = parse_file(Path::new(&session.file_path)).unwrap_or_default();
                edits_file(&messages, file_path)
            })
            .collect()
    }

    fn refresh(&self) {
        self.scan_and_commit_inner(false, || {});
    }

    fn resume_id(&self, session_file: &str) -> Option<String> {
        Some(session_file.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }

        fn sessions_dir(&self) -> PathBuf {
            self.dir.path().join("pi/agent/sessions")
        }

        fn cache_file(&self) -> PathBuf {
            self.dir.path().join("data/pi-history-cache.json")
        }

        fn store(&self) -> PiStore {
            PiStore::new(self.sessions_dir(), self.cache_file(), &PathResolver::default())
        }

        fn session(&self, project: &str, name: &str, records: &[Value]) -> String {
            let dir = self.sessions_dir().join(project);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{name}.jsonl"));
            let lines: Vec<String> = records.iter().map(Value::to_string).collect();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            path.to_string_lossy().into_owned()
        }
    }

    fn header(cwd: &str) -> Value {
        json!({"type": "session", "id": "s", "timestamp": "2026-01-01T09:00:00Z", "cwd": cwd})
    }

    fn user(text: &str) -> Value {
        json!({"type": "message", "timestamp": "2026-01-01T09:00:05Z", "message": {"role": "user", "content": text}})
    }

    fn edit(path: &str) -> Value {
        json!({"type": "message", "message": {"role": "assistant", "content": [
            {"type": "toolCall", "name": "edit", "arguments": {"path": path, "oldText": "a", "newText": "b"}},
        ]}})
    }

    fn prompts(sessions: &[SessionSummary]) -> Vec<&str> {
        let mut prompts: Vec<&str> = sessions.iter().map(|s| s.first_prompt.as_str()).collect();
        prompts.sort_unstable();
        prompts
    }

    #[test]
    fn a_scan_finds_sessions_by_where_they_ran() {
        let fixture = Fixture::new();
        let path = fixture.session(
            "--ws-app--",
            "2026-01-01_a",
            &[header("/ws/app"), user("<skill>loaded</skill>"), user("  Fix the parser ")],
        );
        fixture.session("--ws-app--", "2026-01-02_b", &[header("/ws/app"), user("More work")]);
        fixture.session("--ws-other--", "2026-01-03_c", &[header("/ws/other"), user("Other work")]);
        fixture.session("--ws-other--", "headless", &[user("No header")]);
        std::fs::write(fixture.sessions_dir().join("--ws-app--/notes.txt"), "x").unwrap();

        let mut cache = PiMetadataCache::new(fixture.sessions_dir(), fixture.cache_file());
        cache.scan();
        assert_eq!(cache.sessions(Scope::All, None).len(), 4);
        let session = cache.session_by_file_path(&path).unwrap();
        assert_eq!(session.session_id, "--ws-app--/2026-01-01_a");
        assert_eq!(session.project_dir, "--ws-app--");
        assert_eq!(session.workspace_path.as_deref(), Some("/ws/app"));
        assert_eq!(session.first_prompt.as_deref(), Some("Fix the parser"));
        assert_eq!(session.created_at.as_deref(), Some("2026-01-01T09:00:00Z"));

        assert_eq!(
            prompts(&cache.sessions(Scope::Project, Some("/ws/app"))),
            ["Fix the parser", "More work"]
        );
        assert!(cache.sessions(Scope::Project, Some("/ws/none")).is_empty());
        assert!(cache.sessions(Scope::Project, None).is_empty());
        assert_eq!(
            cache.project_dirs_for_workspace("/ws/app"),
            [fixture.sessions_dir().join("--ws-app--")]
        );

        cache.save().unwrap();
        let mut restored = PiMetadataCache::new(fixture.sessions_dir(), fixture.cache_file());
        restored.load();
        assert_eq!(restored.sessions(Scope::All, None), cache.sessions(Scope::All, None));
        // A session that is gone is forgotten.
        std::fs::remove_file(&path).unwrap();
        restored.scan();
        assert_eq!(restored.sessions(Scope::All, None).len(), 3);
    }

    #[test]
    fn the_store_lists_reads_searches_and_finds_edits() {
        let fixture = Fixture::new();
        let path = fixture.session(
            "--ws-app--",
            "a",
            &[header("/ws/app"), user("Edit main"), edit("/ws/app/src/main.rs")],
        );
        fixture.session(
            "--ws-other--",
            "b",
            &[header("/ws/other"), user("Edit lib"), edit("/ws/other/src/lib.rs")],
        );
        let store = fixture.store();
        assert_eq!(store.id(), ProviderId::Pi);
        assert_eq!(store.sessions(Scope::All, None).len(), 2);
        assert!(fixture.cache_file().exists());

        let messages = store.messages(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            (messages[1].tool_calls[0].tool.as_str(), messages[1].tool_calls[0].summary.as_str()),
            ("Edit", "/ws/app/src/main.rs")
        );
        assert!(store.messages("/missing.jsonl").is_empty());
        assert!(store.owns(&path) && !store.owns("/elsewhere/a.jsonl"));

        assert_eq!(
            prompts(&store.sessions_touching_file("/ws/app/src/main.rs", Scope::All, None)),
            ["Edit main"]
        );
        assert!(
            store
                .sessions_touching_file("/ws/app/src/main.rs", Scope::Project, Some("/ws/other"))
                .is_empty()
        );

        let plain = fixture.store().with_searcher(Ripgrep::unavailable());
        assert_eq!(prompts(&plain.search("edit MAIN", Scope::All, None)), ["Edit main"]);
        if !store.search_available() {
            eprintln!("skipped: rg is not installed");
            return;
        }
        assert_eq!(prompts(&store.search("src/lib.rs", Scope::All, None)), ["Edit lib"]);
        assert!(store.search("src/lib.rs", Scope::Project, Some("/ws/app")).is_empty());
        assert_eq!(
            prompts(&store.search("src/lib.rs", Scope::Project, Some("/ws/other"))),
            ["Edit lib"]
        );
        assert!(store.search("src/lib.rs", Scope::Project, None).is_empty());
    }

    #[test]
    fn readers_stay_unblocked_and_stale_scan_does_not_overwrite_newer_state() {
        use std::sync::Arc;
        use std::time::Duration;
        let fixture = Fixture::new();
        let old_path = fixture.session("--ws-app--", "a", &[header("/ws/app"), user("Old prompt")]);
        let store = Arc::new(fixture.store());

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = store.clone();
        let handle = std::thread::spawn(move || {
            worker.scan_and_commit_inner(true, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("first scan paused");

        // Readers proceed immediately while the first scan is running.
        assert!(store.owns(&old_path));
        assert_eq!(store.messages(&old_path).len(), 1);

        // Disk updates and a newer refresh completes before the first scan commits.
        fixture.session(
            "--ws-app--",
            "a",
            &[header("/ws/app"), user("A much longer newer prompt")],
        );
        fixture.session("--ws-app--", "b", &[header("/ws/app"), user("Second session")]);
        store.refresh();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer prompt", "Second session"]
        );

        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer prompt", "Second session"]
        );
        let mut reloaded = PiMetadataCache::new(fixture.sessions_dir(), fixture.cache_file());
        reloaded.load();
        assert_eq!(
            prompts(&reloaded.sessions(Scope::All, None)),
            ["A much longer newer prompt", "Second session"]
        );
    }
}
