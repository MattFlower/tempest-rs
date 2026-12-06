//! Codex's past sessions: found by walking `~/.codex/sessions`, with
//! what is known about each kept between runs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tempest_core::config::PathResolver;
use tempest_core::time::iso8601;

use crate::cache_file;
use crate::claude_cache::{UNTITLED, file_stamp};
use crate::codex::{
    Parsed, ROLLOUT_GLOB, is_compressed_rollout, is_rollout_file, parse_file, parse_line,
    read_rollout_head, rollout_stem,
};
use crate::message::MessageKind;
use crate::provider::{
    HistoryProvider, ProviderId, Scope, SessionMessage, SessionSummary, edits_file,
    matching_first_prompt, newest_first,
};
use crate::ripgrep::{Options, Ripgrep};

/// How much of a rollout is read to find its first prompt.
const HEAD_BYTES: u64 = 256 * 1024;

/// How long one scan spends on compressed rollouts it has not seen
/// before. The rest wait for the next scan.
const COMPRESSED_SCAN_BUDGET: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexCachedSession {
    /// The rollout's path below the sessions directory.
    pub session_id: String,
    /// Codex's own id for the session, from its header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_session_id: Option<String>,
    /// The directory the session ran in.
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

impl CodexCachedSession {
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

/// The session id at the end of a rollout's name:
/// `rollout-<time>-<uuid>.jsonl`.
pub fn session_id_from_file_name(file_path: &str) -> Option<String> {
    let stem = rollout_stem(file_path);
    let rest = stem.strip_prefix("rollout-")?;
    let split = rest.len().checked_sub(36)?;
    let (before, id) = (rest.get(..split)?, rest.get(split..)?);
    // Something, a dash, then 8-4-4-4-12 hex digits.
    if before.len() < 2 || !before.ends_with('-') {
        return None;
    }
    let shaped = id.char_indices().all(|(index, c)| match index {
        8 | 13 | 18 | 23 => c == '-',
        _ => c.is_ascii_hexdigit(),
    });
    shaped.then(|| id.to_ascii_lowercase())
}

/// Immutable indexed snapshot of cached Codex rollouts, built outside locks
/// and swapped in under a short write lock.
#[derive(Clone, Default)]
pub(crate) struct CodexSnapshot {
    entries: BTreeMap<String, CodexCachedSession>,
    by_path: HashMap<String, String>,
}

impl CodexSnapshot {
    fn from_entries(entries: BTreeMap<String, CodexCachedSession>) -> Arc<Self> {
        let by_path =
            entries.iter().map(|(id, entry)| (entry.file_path.clone(), id.clone())).collect();
        Arc::new(Self { entries, by_path })
    }

    fn entries(&self) -> &BTreeMap<String, CodexCachedSession> {
        &self.entries
    }

    fn in_scope<'a>(
        &'a self,
        scope: Scope,
        workspace: Option<&'a str>,
    ) -> impl Iterator<Item = &'a CodexCachedSession> {
        self.entries.values().filter(move |entry| match scope {
            Scope::All => true,
            Scope::Project => workspace.is_some() && entry.workspace_path.as_deref() == workspace,
        })
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        let mut sessions: Vec<SessionSummary> =
            self.in_scope(scope, workspace).map(CodexCachedSession::summary).collect();
        newest_first(&mut sessions);
        sessions
    }

    fn session_by_file_path(&self, path: &str) -> Option<&CodexCachedSession> {
        self.entries.get(self.by_path.get(path)?)
    }

    fn project_dirs_for_workspace(&self, sessions_dir: &Path, workspace: &str) -> Vec<PathBuf> {
        let dirs: BTreeSet<PathBuf> = self
            .in_scope(Scope::Project, Some(workspace))
            .filter_map(|entry| Path::new(&entry.session_id).parent().map(Path::to_path_buf))
            .collect();
        dirs.into_iter().map(|dir| sessions_dir.join(dir)).collect()
    }
}

/// Result of a detached Codex disk scan: indexed entries plus any compressed
/// rollouts skipped only because the scan's budget ran out.
struct CodexScanResult {
    snapshot: Arc<CodexSnapshot>,
    /// `(session_id, file_mtime, file_size)` for budget-deferred compressed rollouts.
    deferred: Vec<(String, u64, u64)>,
}

pub struct CodexMetadataCache {
    sessions_dir: PathBuf,
    cache_file: PathBuf,
    snapshot: Arc<CodexSnapshot>,
}

#[derive(Default)]
struct HeadMetadata {
    first_prompt: Option<String>,
    created_at: Option<String>,
    workspace_path: Option<String>,
    codex_session_id: Option<String>,
}

fn head_metadata(path: &Path) -> HeadMetadata {
    let mut found = HeadMetadata::default();
    let Ok(text) = read_rollout_head(path, HEAD_BYTES) else {
        return found;
    };
    for parsed in text.split('\n').filter_map(parse_line) {
        match parsed {
            Parsed::Header(header) => {
                found.workspace_path = found.workspace_path.or(header.cwd);
                found.created_at = found.created_at.or(header.timestamp);
                found.codex_session_id = found.codex_session_id.or(header.id);
            }
            Parsed::Message(message) => {
                found.created_at = found.created_at.or(message.timestamp);
                if found.first_prompt.is_none()
                    && message.kind == MessageKind::User
                    && let Some(text) = message.text_content.as_deref().map(str::trim)
                    // Instructions the harness adds are wrapped in tags.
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
            && found.codex_session_id.is_some()
        {
            break;
        }
    }
    found
}

/// Every rollout below a directory. Symbolic links are not followed.
fn walk_for_rollouts(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            walk_for_rollouts(&entry.path(), found);
        } else if kind.is_file() && is_rollout_file(&entry.file_name().to_string_lossy()) {
            found.push(entry.path());
        }
    }
}

impl CodexMetadataCache {
    /// `sessions_dir` is `~/.codex/sessions`.
    pub fn new(sessions_dir: PathBuf, cache_file: PathBuf) -> Self {
        Self { sessions_dir, cache_file, snapshot: Arc::default() }
    }

    pub fn load(&mut self) {
        if let Some(entries) = Self::load_entries(&self.cache_file) {
            self.snapshot = CodexSnapshot::from_entries(entries);
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        Self::save_entries(&self.cache_file, &self.snapshot.entries)
    }

    pub(crate) fn load_entries(cache_file: &Path) -> Option<BTreeMap<String, CodexCachedSession>> {
        cache_file::load(cache_file)
    }

    pub(crate) fn save_entries(
        cache_file: &Path,
        entries: &BTreeMap<String, CodexCachedSession>,
    ) -> std::io::Result<()> {
        cache_file::save(cache_file, entries)
    }

    fn snapshot(&self) -> Arc<CodexSnapshot> {
        Arc::clone(&self.snapshot)
    }

    fn swap_snapshot(&mut self, snapshot: Arc<CodexSnapshot>) -> Arc<CodexSnapshot> {
        std::mem::replace(&mut self.snapshot, snapshot)
    }

    pub fn scan(&mut self) {
        self.scan_within(COMPRESSED_SCAN_BUDGET);
    }

    /// Look for rollouts on disk without mutating a cache. Returns `None`
    /// when `sessions_dir` does not exist.
    fn scan_entries(
        sessions_dir: &Path,
        known_entries: &BTreeMap<String, CodexCachedSession>,
        compressed_budget: Duration,
    ) -> Option<CodexScanResult> {
        if !sessions_dir.exists() {
            return None;
        }
        let mut rollouts = Vec::new();
        walk_for_rollouts(sessions_dir, &mut rollouts);
        // The directories are dates, so this is newest first.
        rollouts.sort();
        rollouts.reverse();
        let deadline = Instant::now() + compressed_budget;
        let mut found = BTreeMap::new();
        let mut deferred = Vec::new();
        for path in rollouts {
            let Ok(relative) = path.strip_prefix(sessions_dir) else {
                continue;
            };
            let session_id = relative.to_string_lossy().into_owned();
            let Some((mtime, size)) = file_stamp(&path) else {
                continue;
            };
            let unchanged = known_entries
                .get(&session_id)
                .filter(|known| known.file_mtime == mtime && known.file_size == size);
            if let Some(known) = unchanged {
                found.insert(session_id, known.clone());
                continue;
            }
            let file_path = path.to_string_lossy().into_owned();
            if is_compressed_rollout(&file_path) && Instant::now() > deadline {
                deferred.push((session_id, mtime, size));
                continue;
            }
            let head = head_metadata(&path);
            found.insert(
                session_id.clone(),
                CodexCachedSession {
                    session_id,
                    codex_session_id: head.codex_session_id,
                    workspace_path: head.workspace_path,
                    file_path,
                    file_mtime: mtime,
                    file_size: size,
                    first_prompt: head.first_prompt,
                    created_at: head.created_at,
                    modified_at: Some(iso8601(mtime)),
                },
            );
        }
        Some(CodexScanResult { snapshot: CodexSnapshot::from_entries(found), deferred })
    }

    /// Look for rollouts. One whose time and size are as they were keeps
    /// what was known about it. New compressed ones are read, newest
    /// first, until the budget runs out.
    fn scan_within(&mut self, compressed_budget: Duration) {
        if let Some(result) =
            Self::scan_entries(&self.sessions_dir, &self.snapshot.entries, compressed_budget)
        {
            self.snapshot = result.snapshot;
        }
    }

    /// Sessions, newest first. A project's are those that ran in it.
    pub fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.snapshot.sessions(scope, workspace)
    }

    pub fn session_by_file_path(&self, path: &str) -> Option<&CodexCachedSession> {
        self.snapshot.session_by_file_path(path)
    }

    /// The date directories that hold a workspace's sessions.
    pub fn project_dirs_for_workspace(&self, workspace: &str) -> Vec<PathBuf> {
        self.snapshot.project_dirs_for_workspace(&self.sessions_dir, workspace)
    }
}

struct CodexState {
    cache: CodexMetadataCache,
    initialized: bool,
    cache_loaded: bool,
    next_scan_seq: u64,
    applied_scan_seq: u64,
}

pub struct CodexStore {
    sessions_dir: PathBuf,
    cache_file: PathBuf,
    searcher: Ripgrep,
    init_lock: Mutex<()>,
    state: RwLock<CodexState>,
    save_lock: Mutex<()>,
}

impl CodexStore {
    /// `sessions_dir` is `~/.codex/sessions`.
    pub fn new(sessions_dir: PathBuf, cache_file: PathBuf, resolver: &PathResolver) -> Self {
        let cache = CodexMetadataCache::new(sessions_dir.clone(), cache_file.clone());
        Self {
            sessions_dir,
            cache_file,
            searcher: Ripgrep::new(resolver),
            init_lock: Mutex::new(()),
            state: RwLock::new(CodexState {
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

    /// The id to give `codex resume` for a session file.
    pub fn resolve_codex_session_id(&self, file_path: &str) -> Option<String> {
        let snapshot = self.state.read().cache.snapshot();
        snapshot
            .session_by_file_path(file_path)
            .and_then(|session| session.codex_session_id.clone())
            .or_else(|| session_id_from_file_name(file_path))
    }

    fn save_latest(&self) {
        let _guard = self.save_lock.lock();
        let snapshot = self.state.read().cache.snapshot();
        let _ = CodexMetadataCache::save_entries(&self.cache_file, snapshot.entries());
    }

    fn initialize_with_hook(&self, after_scan: impl FnOnce()) {
        if self.state.read().initialized {
            return;
        }
        let _init = self.init_lock.lock();
        if self.state.read().initialized {
            return;
        }
        self.scan_and_commit_with_budget(true, COMPRESSED_SCAN_BUDGET, after_scan);
    }

    fn scan_and_commit_inner(&self, for_init: bool, after_scan: impl FnOnce()) {
        self.scan_and_commit_with_budget(for_init, COMPRESSED_SCAN_BUDGET, after_scan);
    }

    fn scan_and_commit_with_budget(
        &self,
        for_init: bool,
        compressed_budget: Duration,
        after_scan: impl FnOnce(),
    ) {
        let (seq, start_applied_seq, load_from_disk, seed_snapshot) = {
            let mut state = self.state.write();
            if for_init && state.initialized {
                return;
            }
            state.next_scan_seq += 1;
            (
                state.next_scan_seq,
                state.applied_scan_seq,
                !state.cache_loaded,
                state.cache.snapshot(),
            )
        };

        let disk_entries =
            if load_from_disk { CodexMetadataCache::load_entries(&self.cache_file) } else { None };
        let scan_result = {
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
            CodexMetadataCache::scan_entries(&self.sessions_dir, seed_ref, compressed_budget)
        };
        let disk_snapshot = disk_entries.map(CodexSnapshot::from_entries);
        drop(seed_snapshot);
        after_scan();

        let (should_save, displaced_snapshot) = {
            let mut state = self.state.write();
            let was_loaded = state.cache_loaded;
            state.cache_loaded = true;
            state.initialized = true;
            match scan_result {
                Some(mut result) if seq > state.applied_scan_seq => {
                    // Preserve unchanged compressed rollouts indexed by an overlapping
                    // scan that committed while our scan hit its decompression budget.
                    if !result.deferred.is_empty() && state.applied_scan_seq != start_applied_seq {
                        let current = state.cache.snapshot();
                        let next = Arc::make_mut(&mut result.snapshot);
                        for (session_id, mtime, size) in result.deferred {
                            if let Some(known) = current.entries.get(&session_id)
                                && known.file_mtime == mtime
                                && known.file_size == size
                            {
                                next.by_path.insert(known.file_path.clone(), session_id.clone());
                                next.entries.insert(session_id, known.clone());
                            }
                        }
                    }
                    let old = state.cache.swap_snapshot(result.snapshot);
                    state.applied_scan_seq = seq;
                    (true, Some(old))
                }
                Some(stale) => (false, Some(stale.snapshot)),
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

impl HistoryProvider for CodexStore {
    fn id(&self) -> ProviderId {
        ProviderId::Codex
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
            &Options { globs: &[ROLLOUT_GLOB], search_zip: true, hidden: false },
        );
        let snapshot = self.state.read().cache.snapshot();
        let mut found: Vec<SessionSummary> = matches
            .iter()
            .filter_map(|path| snapshot.session_by_file_path(path))
            // A date directory holds other workspaces' sessions too.
            .filter(|session| scope == Scope::All || session.workspace_path.as_deref() == workspace)
            .map(CodexCachedSession::summary)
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
        self.resolve_codex_session_id(session_file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::tests::COMPRESSED;
    use serde_json::{Value, json};

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }

        fn sessions_dir(&self) -> PathBuf {
            self.dir.path().join("codex/sessions")
        }

        fn cache_file(&self) -> PathBuf {
            self.dir.path().join("data/codex-history-cache.json")
        }

        fn cache(&self) -> CodexMetadataCache {
            CodexMetadataCache::new(self.sessions_dir(), self.cache_file())
        }

        fn store(&self) -> CodexStore {
            CodexStore::new(self.sessions_dir(), self.cache_file(), &PathResolver::default())
        }

        /// Write a rollout under a date directory and return its path.
        fn rollout(&self, date: &str, name: &str, records: &[Value]) -> String {
            let dir = self.sessions_dir().join(date);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            let lines: Vec<String> = records.iter().map(Value::to_string).collect();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            path.to_string_lossy().into_owned()
        }
    }

    fn header(id: &str, cwd: &str) -> Value {
        json!({"type": "session_meta", "timestamp": "2026-01-01T09:00:00Z", "payload": {"id": id, "cwd": cwd}})
    }

    fn user(text: &str) -> Value {
        json!({"type": "response_item", "timestamp": "2026-01-01T09:00:05Z",
               "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}})
    }

    fn patch(file: &str) -> Value {
        let input =
            format!("*** Begin Patch\n*** Update File: {file}\n@@\n-a\n+b\n*** End Patch\n");
        json!({"type": "response_item", "payload": {"type": "custom_tool_call", "name": "apply_patch", "input": input}})
    }

    fn prompts(sessions: &[SessionSummary]) -> Vec<&str> {
        let mut prompts: Vec<&str> = sessions.iter().map(|s| s.first_prompt.as_str()).collect();
        prompts.sort_unstable();
        prompts
    }

    const UUID: &str = "0199aabb-ccdd-7eef-8011-223344556677";

    #[test]
    fn the_session_id_is_read_from_the_file_name() {
        let name = format!("/x/rollout-2026-01-01T09-00-00-{UUID}.jsonl");
        assert_eq!(session_id_from_file_name(&name).as_deref(), Some(UUID));
        let upper = format!("rollout-2026-{}.jsonl.zst", UUID.to_uppercase());
        assert_eq!(session_id_from_file_name(&upper).as_deref(), Some(UUID));
        assert_eq!(session_id_from_file_name("rollout-2026-01-01-not-a-uuid.jsonl"), None);
        assert_eq!(session_id_from_file_name(&format!("rollout-{UUID}.jsonl")), None);
        assert_eq!(session_id_from_file_name(&format!("session-x-{UUID}.jsonl")), None);
    }

    #[test]
    fn a_scan_finds_rollouts_and_what_their_first_lines_say() {
        let fixture = Fixture::new();
        let path = fixture.rollout(
            "2026/01/01",
            "rollout-a.jsonl",
            &[
                header("id-a", "/ws/app"),
                user("<environment_context>\n  <cwd>/ws/app</cwd>\n</environment_context>"),
                user("  Fix the parser  "),
            ],
        );
        fixture.rollout(
            "2026/01/02",
            "rollout-b.jsonl",
            &[header("id-b", "/ws/other"), user("Other work")],
        );
        fixture.rollout("2026/01/02", "notes.jsonl", &[user("not a rollout")]);
        let packed = fixture.sessions_dir().join("2026/01/03/rollout-c.jsonl.zst");
        std::fs::create_dir_all(packed.parent().unwrap()).unwrap();
        std::fs::write(&packed, COMPRESSED).unwrap();

        let mut cache = fixture.cache();
        cache.scan();
        assert_eq!(
            prompts(&cache.sessions(Scope::All, None)),
            ["Compressed hello", "Fix the parser", "Other work"]
        );
        let session = cache.session_by_file_path(&path).unwrap();
        assert_eq!(session.session_id, "2026/01/01/rollout-a.jsonl");
        assert_eq!(session.codex_session_id.as_deref(), Some("id-a"));
        assert_eq!(session.workspace_path.as_deref(), Some("/ws/app"));
        assert_eq!(session.created_at.as_deref(), Some("2026-01-01T09:00:00Z"));
        assert!(session.modified_at.is_some());

        // A project's sessions are those that ran in it.
        assert_eq!(
            prompts(&cache.sessions(Scope::Project, Some("/ws/app"))),
            ["Compressed hello", "Fix the parser"]
        );
        assert!(cache.sessions(Scope::Project, Some("/ws/none")).is_empty());
        assert!(cache.sessions(Scope::Project, None).is_empty());
        let dirs = cache.project_dirs_for_workspace("/ws/app");
        assert_eq!(
            dirs,
            [fixture.sessions_dir().join("2026/01/01"), fixture.sessions_dir().join("2026/01/03")]
        );

        // Kept between runs.
        cache.save().unwrap();
        let mut restored = fixture.cache();
        restored.load();
        assert_eq!(restored.sessions(Scope::All, None), cache.sessions(Scope::All, None));
    }

    #[test]
    fn new_compressed_rollouts_wait_when_the_budget_is_spent() {
        let fixture = Fixture::new();
        fixture.rollout("2026/01/01", "rollout-plain.jsonl", &[header("p", "/ws"), user("Plain")]);
        let packed = fixture.sessions_dir().join("2026/01/02/rollout-packed.jsonl.zst");
        std::fs::create_dir_all(packed.parent().unwrap()).unwrap();
        std::fs::write(&packed, COMPRESSED).unwrap();

        let mut cache = fixture.cache();
        cache.scan_within(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(
            prompts(&cache.sessions(Scope::All, None)),
            ["Plain"],
            "no time for compressed ones"
        );
        cache.scan_within(Duration::from_secs(5));
        assert_eq!(cache.sessions(Scope::All, None).len(), 2);
        // Once known, it stays known whatever the budget.
        cache.scan_within(Duration::ZERO);
        assert_eq!(cache.sessions(Scope::All, None).len(), 2);
    }

    #[test]
    fn the_store_lists_reads_and_finds_edits() {
        let fixture = Fixture::new();
        let name = format!("rollout-2026-01-01T09-00-00-{UUID}.jsonl");
        let path = fixture.rollout(
            "2026/01/01",
            &name,
            &[header("id-a", "/ws/app"), user("Edit main"), patch("src/main.rs")],
        );
        let headless =
            fixture.rollout("2026/01/01", &format!("rollout-x-{UUID}.jsonl"), &[user("No header")]);
        fixture.rollout(
            "2026/01/02",
            "rollout-b.jsonl",
            &[header("id-b", "/ws/other"), user("Edit lib"), patch("src/lib.rs")],
        );
        let store = fixture.store();
        assert_eq!(store.sessions(Scope::All, None).len(), 3);
        assert!(fixture.cache_file().exists());

        let messages = store.messages(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!((messages[0].kind.as_str(), messages[0].text.as_str()), ("user", "Edit main"));
        assert_eq!(
            (messages[1].tool_calls[0].tool.as_str(), messages[1].tool_calls[0].summary.as_str()),
            ("Edit", "src/main.rs")
        );
        assert!(store.messages("/missing/rollout-x.jsonl").is_empty());
        assert!(store.owns(&path) && !store.owns("/elsewhere/rollout-x.jsonl"));

        // The id for `codex resume`: from the header, else from the name.
        assert_eq!(store.resolve_codex_session_id(&path).as_deref(), Some("id-a"));
        assert_eq!(store.resolve_codex_session_id(&headless).as_deref(), Some(UUID));
        assert_eq!(store.resolve_codex_session_id("/x/rollout-b.jsonl"), None);

        assert_eq!(
            prompts(&store.sessions_touching_file("/ws/app/src/main.rs", Scope::All, None)),
            ["Edit main"]
        );
        assert_eq!(
            prompts(&store.sessions_touching_file(
                "/ws/other/src/lib.rs",
                Scope::Project,
                Some("/ws/other")
            )),
            ["Edit lib"]
        );
        assert!(
            store
                .sessions_touching_file("/ws/app/src/lib.rs", Scope::Project, Some("/ws/app"))
                .is_empty()
        );
    }

    #[test]
    fn search_looks_inside_rollouts_or_at_first_prompts() {
        let fixture = Fixture::new();
        fixture.rollout(
            "2026/01/01",
            "rollout-a.jsonl",
            &[header("a", "/ws/app"), user("Fix the login"), patch("auth/session.rs")],
        );
        // The same day, another workspace.
        fixture.rollout(
            "2026/01/01",
            "rollout-b.jsonl",
            &[header("b", "/ws/other"), user("Tidy up"), patch("auth/session.rs")],
        );

        let plain = fixture.store().with_searcher(Ripgrep::unavailable());
        assert_eq!(prompts(&plain.search("LOGIN", Scope::All, None)), ["Fix the login"]);
        assert!(plain.search("session.rs", Scope::All, None).is_empty());

        let store = fixture.store();
        if !store.search_available() {
            eprintln!("skipped: rg is not installed");
            return;
        }
        assert_eq!(
            prompts(&store.search("session.rs", Scope::All, None)),
            ["Fix the login", "Tidy up"]
        );
        assert_eq!(
            prompts(&store.search("session.rs", Scope::Project, Some("/ws/app"))),
            ["Fix the login"]
        );
        assert!(store.search("session.rs", Scope::Project, Some("/ws/none")).is_empty());
        assert!(store.search("session.rs", Scope::Project, None).is_empty());
    }

    #[test]
    fn readers_stay_unblocked_and_stale_scan_does_not_overwrite_newer_state() {
        use std::sync::Arc;
        let fixture = Fixture::new();
        let old_path = fixture.rollout(
            "2026/01/01",
            "rollout-a.jsonl",
            &[header("id-a", "/ws/app"), user("Old prompt")],
        );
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
        fixture.rollout(
            "2026/01/01",
            "rollout-a.jsonl",
            &[header("id-a", "/ws/app"), user("A much longer newer prompt")],
        );
        fixture.rollout(
            "2026/01/02",
            "rollout-b.jsonl",
            &[header("id-b", "/ws/app"), user("Second rollout")],
        );
        store.refresh();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer prompt", "Second rollout"]
        );

        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer prompt", "Second rollout"]
        );
        let mut reloaded = fixture.cache();
        reloaded.load();
        assert_eq!(
            prompts(&reloaded.sessions(Scope::All, None)),
            ["A much longer newer prompt", "Second rollout"]
        );
    }

    #[test]
    fn overlapping_budget_exhausted_scan_keeps_newly_indexed_compressed_rollouts() {
        use std::sync::Arc;
        let fixture = Fixture::new();
        fixture.rollout("2026/01/01", "rollout-plain.jsonl", &[header("p", "/ws"), user("Plain")]);
        let packed = fixture.sessions_dir().join("2026/01/02/rollout-packed.jsonl.zst");
        std::fs::create_dir_all(packed.parent().unwrap()).unwrap();
        std::fs::write(&packed, COMPRESSED).unwrap();
        let store = Arc::new(fixture.store());

        // Scan A (seq 1) starts with generous budget and indexes the compressed rollout.
        let (a_entered_tx, a_entered_rx) = std::sync::mpsc::channel();
        let (a_release_tx, a_release_rx) = std::sync::mpsc::channel();
        let worker_a = store.clone();
        let handle_a = std::thread::spawn(move || {
            worker_a.scan_and_commit_with_budget(false, Duration::from_secs(5), || {
                a_entered_tx.send(()).unwrap();
                a_release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        });
        a_entered_rx.recv_timeout(Duration::from_secs(5)).expect("scan A paused");

        // Scan B (seq 2) starts before A commits, hits a zero decompression budget,
        // and pauses before committing.
        let (b_entered_tx, b_entered_rx) = std::sync::mpsc::channel();
        let (b_release_tx, b_release_rx) = std::sync::mpsc::channel();
        let worker_b = store.clone();
        let handle_b = std::thread::spawn(move || {
            worker_b.scan_and_commit_with_budget(false, Duration::ZERO, || {
                b_entered_tx.send(()).unwrap();
                b_release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        });
        b_entered_rx.recv_timeout(Duration::from_secs(5)).expect("scan B paused");

        // A commits first, publishing the compressed rollout; B then commits with
        // higher seq and must retain A's unchanged compressed rollout.
        a_release_tx.send(()).unwrap();
        handle_a.join().unwrap();
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["Compressed hello", "Plain"]);

        b_release_tx.send(()).unwrap();
        handle_b.join().unwrap();
        assert_eq!(prompts(&store.sessions(Scope::All, None)), ["Compressed hello", "Plain"]);
        let mut reloaded = fixture.cache();
        reloaded.load();
        assert_eq!(prompts(&reloaded.sessions(Scope::All, None)), ["Compressed hello", "Plain"]);
    }
}
