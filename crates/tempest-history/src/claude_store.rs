//! Claude Code's past sessions: listing, searching and reading them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tempest_core::config::PathResolver;

use crate::claude::parse_file;
use crate::claude_cache::{CachedSession, ClaudeSnapshot, MetadataCache, encode_workspace_path};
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

struct DroppedDerived {
    _parsed: Vec<Parsed>,
    _edit_indexes: Vec<Arc<EditIndex>>,
}

impl ClaudeDerived {
    /// Forget what was derived from sessions that are gone, returning displaced
    /// entries so they can be dropped outside the locks.
    fn retain_live(&mut self, snapshot: &ClaudeSnapshot) -> DroppedDerived {
        DroppedDerived {
            _parsed: self.parsed.retain_returning_dropped(|path| snapshot.contains_file_path(path)),
            _edit_indexes: self
                .edit_indexes
                .retain_returning_dropped(|path| snapshot.contains_file_path(path)),
        }
    }
}

pub struct ClaudeStore {
    claude_dir: PathBuf,
    projects_root: PathBuf,
    cache_file: PathBuf,
    searcher: Ripgrep,
    /// Coalesces simultaneous cold initializations without blocking direct reads
    /// or explicit refreshes.
    init_lock: Mutex<()>,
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
            init_lock: Mutex::new(()),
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
        let snapshot = self.state.read().cache.snapshot();
        // The cache is a convenience: failing to save it loses nothing.
        let _ = MetadataCache::save_entries(&self.cache_file, snapshot.entries());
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

    /// Scan on disk outside the store lock and swap the indexed snapshot in
    /// under a short lock, ignoring stale results when a newer scan already
    /// committed.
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
            if load_from_disk { MetadataCache::load_entries(&self.cache_file) } else { None };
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
            MetadataCache::scan_entries(&self.claude_dir, seed_ref)
                .map(ClaudeSnapshot::from_entries)
        };
        let disk_snapshot = disk_entries.map(ClaudeSnapshot::from_entries);
        drop(seed_snapshot);
        after_scan();

        let (should_save, displaced_snapshot, displaced_derived) = {
            let mut state = self.state.write();
            let was_loaded = state.cache_loaded;
            state.cache_loaded = true;
            state.initialized = true;
            match found_snapshot {
                Some(new_snapshot) if seq > state.applied_scan_seq => {
                    let old = state.cache.swap_snapshot(new_snapshot);
                    state.applied_scan_seq = seq;
                    let live = state.cache.snapshot();
                    let dropped = self.derived.lock().retain_live(&live);
                    (true, Some(old), Some(dropped))
                }
                Some(stale) => (false, Some(stale), None),
                None => {
                    // Root directory was missing/unreadable: leave `applied_scan_seq`
                    // untouched so a concurrent scan that read the root can still commit,
                    // and avoid overwriting the cache file with an empty snapshot.
                    let old = if !was_loaded && state.applied_scan_seq == 0 {
                        disk_snapshot
                            .as_ref()
                            .map(|disk| state.cache.swap_snapshot(Arc::clone(disk)))
                    } else {
                        None
                    };
                    (false, old, None)
                }
            }
        };
        drop(displaced_snapshot);
        drop(displaced_derived);
        drop(disk_snapshot);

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
            let already_same = derived
                .parsed
                .peek(&session.file_path)
                .is_some_and(|(existing, _)| *existing == stamp);
            if !already_same {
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
            let already_same = derived
                .edit_indexes
                .peek(&session.file_path)
                .is_some_and(|existing| existing.stamp == stamp);
            if !already_same {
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
        self.initialize_with_hook(|| {});
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        let snapshot = self.state.read().cache.snapshot();
        snapshot.sessions(scope, workspace)
    }

    fn search(&self, query: &str, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        if !self.searcher.is_available() {
            // Without ripgrep, only the first prompts can be searched.
            let query = query.to_lowercase();
            let snapshot = self.state.read().cache.snapshot();
            return snapshot
                .sessions(scope, workspace)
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
        let snapshot = self.state.read().cache.snapshot();
        let mut found: Vec<SessionSummary> = matches
            .iter()
            .filter_map(|path| snapshot.session_by_file_path(path))
            .map(CachedSession::summary)
            .collect();
        newest_first(&mut found);
        found
    }

    fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
        let snapshot = self.state.read().cache.snapshot();
        let cached = snapshot.session_by_file_path(session_file).cloned();
        drop(snapshot);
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
        let snapshot = self.state.read().cache.snapshot();
        let candidates: Vec<(SessionSummary, CachedSession)> = snapshot
            .sessions(scope, workspace)
            .into_iter()
            .filter_map(|summary| {
                let session = snapshot.session_by_file_path(&summary.file_path)?.clone();
                Some((summary, session))
            })
            .collect();
        drop(snapshot);
        candidates
            .into_iter()
            .filter(|(_, session)| self.edit_index(session).touches(file_path, file_name))
            .map(|(summary, _)| summary)
            .collect()
    }

    fn may_have_edited(&self, session_file: &str, file_paths: &[String]) -> bool {
        let snapshot = self.state.read().cache.snapshot();
        let Some(session) = snapshot.session_by_file_path(session_file).cloned() else {
            return false;
        };
        drop(snapshot);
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

    #[test]
    fn simultaneous_cold_lists_coalesce_to_one_scan_without_blocking_direct_reads() {
        let fixture = Fixture::new();
        let path = fixture.session("-ws-app", "s1", &[user("Cold prompt"), edit("Edit", "/a.rs")]);
        let store = Arc::new(store(&fixture));

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_worker = store.clone();
        let first = std::thread::spawn(move || {
            first_worker.initialize_with_hook(|| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            });
            first_worker.sessions(Scope::All, None)
        });
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("cold scan started");

        // A second concurrent cold `sessions()` waits on `init_lock` instead of
        // duplicating the disk scan, while direct reads proceed immediately.
        let second_worker = store.clone();
        let second = std::thread::spawn(move || second_worker.sessions(Scope::All, None));
        assert_eq!(store.messages(&path).len(), 2);
        assert_eq!(store.resume_id(&path).as_deref(), Some("s1"));

        release_tx.send(()).unwrap();
        assert_eq!(prompts(&first.join().unwrap()), ["Cold prompt"]);
        assert_eq!(prompts(&second.join().unwrap()), ["Cold prompt"]);
        assert_eq!(store.state.read().next_scan_seq, 1, "cold scans must coalesce");
    }

    #[test]
    fn a_temporarily_unreadable_root_does_not_discard_an_earlier_valid_scan() {
        let fixture = Fixture::new();
        fixture.session("-ws-app", "s1", &[user("Valid session")]);
        let store = Arc::new(store(&fixture));

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = store.clone();
        let handle = std::thread::spawn(move || {
            worker.scan_and_commit_inner(true, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            });
        });
        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("valid scan paused");

        // Temporarily rename the projects root away and run a refresh that sees None.
        let projects = fixture.claude_dir().join("projects");
        let away = fixture.claude_dir().join("projects.away");
        std::fs::rename(&projects, &away).unwrap();
        store.refresh();
        assert!(!fixture.cache_file().exists(), "empty unavailable scan must not write cache");
        std::fs::rename(&away, &projects).unwrap();

        // The earlier valid scan must still commit because the failed refresh did
        // not advance `applied_scan_seq`.
        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["Valid session"]);
    }

    #[test]
    fn restoring_a_file_with_an_older_mtime_replaces_cached_derived_entries() {
        use std::time::{Duration, UNIX_EPOCH};
        let fixture = Fixture::new();
        let path = fixture.session("-ws-app", "s1", &[user("Newer"), edit("Edit", "/a.rs")]);
        let set_time = |seconds: u64| {
            let time = UNIX_EPOCH + Duration::from_secs(seconds);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        };
        set_time(1_800_000_000);
        let store = store(&fixture);
        assert_eq!(store.messages(&path).len(), 2);
        assert_eq!(store.sessions_touching_file("/a.rs", Scope::All, None).len(), 1);

        // Restore an older version of the file with a smaller mtime and refresh.
        fixture.session(
            "-ws-app",
            "s1",
            &[user("Restored"), edit("Edit", "/a.rs"), edit("Write", "/b.rs")],
        );
        set_time(1_700_000_000);
        store.refresh();
        let expected_stamp = {
            let snapshot = store.state.read().cache.snapshot();
            let entry = snapshot.session_by_file_path(&path).unwrap();
            (entry.file_mtime, entry.file_size)
        };
        assert_eq!(store.messages(&path).len(), 3);
        assert_eq!(store.sessions_touching_file("/b.rs", Scope::All, None).len(), 1);
        let derived = store.derived.lock();
        assert_eq!(derived.parsed.peek(&path).map(|(stamp, _)| *stamp), Some(expected_stamp));
        assert_eq!(derived.edit_indexes.peek(&path).map(|index| index.stamp), Some(expected_stamp));
    }
}
