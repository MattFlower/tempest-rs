//! Claude Code's past sessions: listing, searching and reading them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tempest_core::config::PathResolver;

use crate::claude::parse_file;
use crate::claude_cache::{CachedSession, MetadataCache, encode_workspace_path};
use crate::lru::Lru;
use crate::message::{MessageKind, ParsedMessage};
use crate::provider::{
    HistoryProvider, ProviderId, Scope, SessionMessage, SessionSummary, newest_first,
};
use crate::ripgrep::Ripgrep;

const MAX_PARSED_SESSIONS: usize = 300;
const MAX_EDIT_INDEXES: usize = 1000;

/// A session's parsed messages, as of a `(mtime, size)` file stamp.
type Parsed = ((u64, u64), Arc<Vec<ParsedMessage>>);

/// The files a session edited or wrote, as of a `(mtime, size)` file stamp.
struct EditIndex {
    stamp: (u64, u64),
    full_paths: HashSet<String>,
    base_names: HashSet<String>,
    summaries: Vec<String>,
}

impl EditIndex {
    fn build(stamp: (u64, u64), messages: &[ParsedMessage]) -> Self {
        let mut index = Self {
            stamp,
            full_paths: HashSet::new(),
            base_names: HashSet::new(),
            summaries: Vec::new(),
        };
        let edits = messages
            .iter()
            .filter(|message| message.kind == MessageKind::Assistant)
            .flat_map(|message| &message.tool_calls)
            .filter(|call| call.name == "Edit" || call.name == "Write");
        for call in edits {
            index.summaries.push(call.input_summary.clone());
            let path = call
                .full_input
                .as_deref()
                .and_then(|input| serde_json::from_str::<Value>(input).ok())
                .and_then(|input| input.get("file_path")?.as_str().map(str::to_owned));
            if let Some(path) = path {
                if let Some(base) = path.rsplit('/').next().filter(|base| !base.is_empty()) {
                    index.base_names.insert(base.to_owned());
                }
                index.full_paths.insert(path);
            }
        }
        index
    }

    fn touches(&self, file_path: &str, file_name: &str) -> bool {
        self.full_paths.contains(file_path)
            || self.base_names.contains(file_name)
            || self
                .summaries
                .iter()
                .any(|summary| summary.contains(file_path) || summary.contains(file_name))
    }
}

struct ClaudeState {
    cache: MetadataCache,
    initialized: bool,
    cache_loaded: bool,
    /// Monotonically incremented whenever a scan begins.
    next_scan_seq: u64,
    /// Sequence number of the newest scan whose results have been applied.
    applied_scan_seq: u64,
}

struct ClaudeDerived {
    parsed: Lru<Parsed>,
    edit_indexes: Lru<Arc<EditIndex>>,
}

impl ClaudeDerived {
    /// Forget what was derived from sessions that are gone.
    fn retain_live(&mut self, cache: &MetadataCache) {
        let live: HashSet<&str> = cache.file_paths().collect();
        self.parsed.retain(|path| live.contains(path));
        self.edit_indexes.retain(|path| live.contains(path));
    }
}

pub struct ClaudeStore {
    claude_dir: PathBuf,
    projects_root: PathBuf,
    cache_file: PathBuf,
    searcher: Ripgrep,
    state: RwLock<ClaudeState>,
    derived: Mutex<ClaudeDerived>,
    save_lock: Mutex<()>,
}

impl ClaudeStore {
    /// `claude_dir` is `~/.claude`; `cache_file` is where metadata is kept
    /// between runs.
    pub fn new(claude_dir: PathBuf, cache_file: PathBuf, resolver: &PathResolver) -> Self {
        let projects_root = claude_dir.join("projects");
        let cache = MetadataCache::new(claude_dir.clone(), cache_file.clone());
        Self {
            claude_dir,
            projects_root,
            cache_file,
            searcher: Ripgrep::new(resolver),
            state: RwLock::new(ClaudeState {
                cache,
                initialized: false,
                cache_loaded: false,
                next_scan_seq: 0,
                applied_scan_seq: 0,
            }),
            derived: Mutex::new(ClaudeDerived {
                parsed: Lru::new(MAX_PARSED_SESSIONS),
                edit_indexes: Lru::new(MAX_EDIT_INDEXES),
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
        let entries = self.state.read().cache.entries_cloned();
        // The cache is a convenience: failing to save it loses nothing.
        let _ = MetadataCache::save_entries(&self.cache_file, &entries);
    }

    /// Scan on disk outside the store lock and swap the result in under a
    /// short lock, ignoring stale results when a newer scan already committed.
    fn scan_and_commit_inner(&self, for_init: bool, after_scan: impl FnOnce()) {
        let (seq, load_from_disk, seed) = {
            let mut state = self.state.write();
            if for_init && state.initialized {
                return;
            }
            state.next_scan_seq += 1;
            (state.next_scan_seq, !state.cache_loaded, state.cache.entries_cloned())
        };

        let disk_entries =
            if load_from_disk { MetadataCache::load_entries(&self.cache_file) } else { None };
        let merged_seed = match &disk_entries {
            Some(disk) if !seed.is_empty() => {
                let mut merged = disk.clone();
                merged.extend(seed);
                merged
            }
            Some(disk) => disk.clone(),
            None => seed,
        };
        let found = MetadataCache::scan_entries(&self.claude_dir, &merged_seed);
        after_scan();

        let should_save = {
            let mut state = self.state.write();
            state.cache_loaded = true;
            state.initialized = true;
            if seq > state.applied_scan_seq {
                if let Some(found) = found {
                    state.cache.replace_entries(found);
                } else if let Some(disk) = disk_entries
                    && state.applied_scan_seq == 0
                {
                    state.cache.replace_entries(disk);
                }
                state.applied_scan_seq = seq;
                let mut derived = self.derived.lock();
                derived.retain_live(&state.cache);
                true
            } else {
                false
            }
        };

        if should_save {
            self.save_latest();
        }
    }

    fn parsed(&self, session: &CachedSession) -> Arc<Vec<ParsedMessage>> {
        let stamp = (session.file_mtime, session.file_size);
        {
            let mut derived = self.derived.lock();
            if let Some((cached_stamp, messages)) = derived.parsed.get(&session.file_path)
                && *cached_stamp == stamp
            {
                return messages.clone();
            }
        }
        let messages = Arc::new(parse_file(Path::new(&session.file_path)).unwrap_or_default());
        let state = self.state.read();
        let still_current = state
            .cache
            .session_by_file_path(&session.file_path)
            .is_some_and(|known| (known.file_mtime, known.file_size) == stamp);
        if still_current {
            let mut derived = self.derived.lock();
            let keep_existing = derived
                .parsed
                .peek(&session.file_path)
                .is_some_and(|(existing, _)| existing.0 > stamp.0 || *existing == stamp);
            if !keep_existing {
                derived.parsed.insert(session.file_path.clone(), (stamp, messages.clone()));
            }
        }
        messages
    }

    fn edit_index(&self, session: &CachedSession) -> Arc<EditIndex> {
        let stamp = (session.file_mtime, session.file_size);
        {
            let mut derived = self.derived.lock();
            if let Some(index) = derived.edit_indexes.get(&session.file_path)
                && index.stamp == stamp
            {
                return index.clone();
            }
        }
        let messages = self.parsed(session);
        let index = Arc::new(EditIndex::build(stamp, &messages));
        let state = self.state.read();
        let still_current = state
            .cache
            .session_by_file_path(&session.file_path)
            .is_some_and(|known| (known.file_mtime, known.file_size) == stamp);
        if still_current {
            let mut derived = self.derived.lock();
            let keep_existing = derived
                .edit_indexes
                .peek(&session.file_path)
                .is_some_and(|existing| existing.stamp.0 > stamp.0 || existing.stamp == stamp);
            if !keep_existing {
                derived.edit_indexes.insert(session.file_path.clone(), index.clone());
            }
        }
        index
    }
}

impl HistoryProvider for ClaudeStore {
    fn id(&self) -> ProviderId {
        ProviderId::Claude
    }

    fn search_available(&self) -> bool {
        self.searcher.is_available()
    }

    fn initialize(&self) {
        if self.state.read().initialized {
            return;
        }
        self.scan_and_commit_inner(true, || {});
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        self.state.read().cache.sessions(scope, workspace)
    }

    fn search(&self, query: &str, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        if !self.searcher.is_available() {
            // Without ripgrep, only the first prompts can be searched.
            let query = query.to_lowercase();
            let sessions = self.state.read().cache.sessions(scope, workspace);
            return sessions
                .into_iter()
                .filter(|session| session.first_prompt.to_lowercase().contains(&query))
                .collect();
        }
        let dir = match (scope, workspace) {
            (Scope::All, _) => self.projects_root.clone(),
            (Scope::Project, Some(workspace)) => {
                self.projects_root.join(encode_workspace_path(workspace))
            }
            (Scope::Project, None) => return Vec::new(),
        };
        let matches = self.searcher.search(query, &dir, "*.jsonl");
        let state = self.state.read();
        let mut found: Vec<SessionSummary> = matches
            .iter()
            .filter_map(|path| state.cache.session_by_file_path(path))
            .map(CachedSession::summary)
            .collect();
        drop(state);
        newest_first(&mut found);
        found
    }

    fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
        let cached = self.state.read().cache.session_by_file_path(session_file).cloned();
        let parsed = match cached {
            Some(session) => self.parsed(&session),
            // Not a session the scan found: read it all the same.
            None => Arc::new(parse_file(Path::new(session_file)).unwrap_or_default()),
        };
        parsed.iter().map(SessionMessage::from).collect()
    }

    fn owns(&self, session_file: &str) -> bool {
        Path::new(session_file).starts_with(&self.projects_root)
    }

    fn sessions_touching_file(
        &self,
        file_path: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary> {
        self.initialize();
        let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
        // Already newest first.
        let candidates: Vec<(SessionSummary, CachedSession)> = {
            let state = self.state.read();
            state
                .cache
                .sessions(scope, workspace)
                .into_iter()
                .filter_map(|summary| {
                    let session = state.cache.session_by_file_path(&summary.file_path)?.clone();
                    Some((summary, session))
                })
                .collect()
        };
        candidates
            .into_iter()
            .filter(|(_, session)| self.edit_index(session).touches(file_path, file_name))
            .map(|(summary, _)| summary)
            .collect()
    }

    fn may_have_edited(&self, session_file: &str, file_paths: &[String]) -> bool {
        let Some(session) = self.state.read().cache.session_by_file_path(session_file).cloned()
        else {
            return false;
        };
        let index = self.edit_index(&session);
        file_paths.iter().any(|file_path| {
            index.touches(file_path, file_path.rsplit('/').next().unwrap_or(file_path))
        })
    }

    fn refresh(&self) {
        self.scan_and_commit_inner(false, || {});
    }

    fn resume_id(&self, session_file: &str) -> Option<String> {
        let name = session_file.rsplit('/').next()?;
        name.strip_suffix(".jsonl").filter(|id| !id.is_empty()).map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_cache::tests::{Fixture, user};
    use serde_json::json;

    fn store(fixture: &Fixture) -> ClaudeStore {
        ClaudeStore::new(fixture.claude_dir(), fixture.cache_file(), &PathResolver::default())
    }

    fn edit(tool: &str, file: &str) -> Value {
        json!({"type": "assistant", "timestamp": "2026-01-01T10:01:00Z", "message": {"content": [
            {"type": "text", "text": "Editing."},
            {"type": "tool_use", "name": tool, "input": {"file_path": file, "content": "x"}},
        ]}})
    }

    fn prompts(sessions: &[SessionSummary]) -> Vec<&str> {
        let mut prompts: Vec<&str> = sessions.iter().map(|s| s.first_prompt.as_str()).collect();
        prompts.sort_unstable();
        prompts
    }

    #[test]
    fn sessions_are_listed_read_and_owned() {
        let fixture = Fixture::new();
        let path = fixture.session(
            "-ws-app",
            "s1",
            &[user("Fix it"), edit("Edit", "/ws/app/src/main.rs")],
        );
        let store = store(&fixture);
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["Fix it"]);
        assert!(fixture.cache_file().exists(), "the scan is saved");

        let messages = store.messages(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!((messages[0].kind.as_str(), messages[0].text.as_str()), ("user", "Fix it"));
        let call = &messages[1].tool_calls[0];
        assert_eq!((call.tool.as_str(), call.summary.as_str()), ("Edit", "/ws/app/src/main.rs"));
        assert_eq!(call.input_param_count, 2);
        assert_eq!(messages[1].timestamp.as_deref(), Some("2026-01-01T10:01:00Z"));

        assert!(store.owns(&path));
        assert!(!store.owns("/elsewhere/s.jsonl"));
        // A file outside the projects directory is still read; one that is missing is empty.
        let loose = fixture.dir.path().join("loose.jsonl");
        std::fs::write(&loose, user("loose").to_string()).unwrap();
        assert_eq!(store.messages(&loose.to_string_lossy()).len(), 1);
        assert!(store.messages("/missing.jsonl").is_empty());
    }

    #[test]
    fn sessions_that_touched_a_file_are_found() {
        let fixture = Fixture::new();
        fixture.session(
            "-ws-app",
            "edits",
            &[user("Edits main"), edit("Edit", "/ws/app/src/main.rs")],
        );
        fixture.session(
            "-ws-app",
            "writes",
            &[user("Writes main"), edit("Write", "/other/copy/main.rs")],
        );
        fixture.session(
            "-ws-app",
            "reads",
            &[user("Reads main"), edit("Read", "/ws/app/src/main.rs")],
        );
        fixture.session(
            "-ws-other",
            "elsewhere",
            &[user("Elsewhere"), edit("Edit", "/ws/app/src/main.rs")],
        );
        let store = store(&fixture);
        // The same file name counts, as the path may have been given differently.
        let found = store.sessions_touching_file("/ws/app/src/main.rs", Scope::All, None);
        assert_eq!(prompts(&found), ["Edits main", "Elsewhere", "Writes main"]);
        let found =
            store.sessions_touching_file("/ws/app/src/main.rs", Scope::Project, Some("/ws/app"));
        assert_eq!(prompts(&found), ["Edits main", "Writes main"]);
        assert!(store.sessions_touching_file("/ws/app/src/lib.rs", Scope::All, None).is_empty());
    }

    #[test]
    fn search_looks_inside_sessions_or_at_first_prompts() {
        let fixture = Fixture::new();
        fixture.session(
            "-ws-app",
            "a",
            &[user("Fix the login"), edit("Edit", "/ws/app/auth/session.rs")],
        );
        fixture.session("-ws-other", "b", &[user("Something else")]);

        // Without ripgrep: first prompts only, whatever the case.
        let plain = store(&fixture).with_searcher(Ripgrep::unavailable());
        assert!(!plain.search_available());
        assert_eq!(prompts(&plain.search("LOGIN", Scope::All, None)), ["Fix the login"]);
        assert!(plain.search("session.rs", Scope::All, None).is_empty());

        let store = store(&fixture);
        if !store.search_available() {
            eprintln!("skipped: rg is not installed");
            return;
        }
        assert_eq!(prompts(&store.search("session.rs", Scope::All, None)), ["Fix the login"]);
        assert_eq!(
            prompts(&store.search("something", Scope::Project, Some("/ws/other"))),
            ["Something else"]
        );
        assert!(store.search("something", Scope::Project, Some("/ws/app")).is_empty());
        assert!(store.search("something", Scope::Project, None).is_empty());
    }

    #[test]
    fn what_was_derived_from_a_session_goes_when_it_does() {
        let fixture = Fixture::new();
        let kept = fixture.session("-ws-app", "kept", &[user("Kept"), edit("Edit", "/a.rs")]);
        let gone = fixture.session("-ws-app", "gone", &[user("Gone"), edit("Edit", "/a.rs")]);
        let store = store(&fixture);
        assert_eq!(store.sessions_touching_file("/a.rs", Scope::All, None).len(), 2);
        {
            let derived = store.derived.lock();
            assert!(derived.parsed.contains(&kept) && derived.parsed.contains(&gone));
            assert_eq!(derived.edit_indexes.len(), 2);
        }

        std::fs::remove_file(&gone).unwrap();
        store.refresh();
        {
            let derived = store.derived.lock();
            assert!(derived.parsed.contains(&kept) && !derived.parsed.contains(&gone));
            assert!(derived.edit_indexes.contains(&kept) && !derived.edit_indexes.contains(&gone));
        }

        // A session that changed is parsed again.
        fixture.session(
            "-ws-app",
            "kept",
            &[user("Kept"), edit("Edit", "/a.rs"), edit("Write", "/b.rs")],
        );
        store.refresh();
        assert_eq!(store.messages(&kept).len(), 3);
        assert_eq!(store.sessions_touching_file("/b.rs", Scope::All, None).len(), 1);
    }

    #[test]
    fn readers_are_not_blocked_while_first_scan_or_refresh_runs() {
        let fixture = Fixture::new();
        let first = fixture.session("-ws-app", "s1", &[user("First"), edit("Edit", "/a.rs")]);
        let store = Arc::new(store(&fixture));

        // Pause a real first scan outside the store lock and verify readers
        // on the same store proceed immediately.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_store = store.clone();
        let handle = std::thread::spawn(move || {
            worker_store.scan_and_commit_inner(true, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            });
        });
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("first scan paused");
        assert!(store.owns(&first));
        assert_eq!(store.resume_id(&first).as_deref(), Some("s1"));
        assert_eq!(store.messages(&first).len(), 2);
        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["First"]);

        // Now pause a refresh scan after a second session appears; `sessions()`
        // must immediately serve the already-cached snapshot without blocking.
        fixture.session("-ws-app", "s2", &[user("Second"), edit("Edit", "/b.rs")]);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_store = store.clone();
        let handle = std::thread::spawn(move || {
            worker_store.scan_and_commit_inner(false, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            });
        });
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("refresh paused");
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["First"]);
        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["First", "Second"]);
    }

    #[test]
    fn a_stale_scan_does_not_overwrite_newer_state() {
        let fixture = Fixture::new();
        fixture.session("-ws-app", "s1", &[user("Old version")]);
        let gone = fixture.session("-ws-app", "gone", &[user("Will vanish")]);
        let store = Arc::new(store(&fixture));

        // Start a first scan that sees the old state on disk, then pause
        // right before it swaps its result into the store.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_store = store.clone();
        let handle = std::thread::spawn(move || {
            worker_store.scan_and_commit_inner(true, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            });
        });
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("first scan paused");

        // While the first scan is paused, disk changes and a newer refresh commits.
        fixture.session("-ws-app", "s1", &[user("A much longer newer version")]);
        std::fs::remove_file(&gone).unwrap();
        fixture.session("-ws-app", "s2", &[user("Added later")]);
        store.refresh();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer version", "Added later"]
        );

        // Letting the older first scan finish must not roll the store or the
        // saved cache file back to the stale snapshot.
        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer version", "Added later"]
        );
        let mut reloaded = fixture.cache();
        reloaded.load();
        assert_eq!(
            prompts(&reloaded.sessions(Scope::All, None)),
            ["A much longer newer version", "Added later"]
        );
    }
}
