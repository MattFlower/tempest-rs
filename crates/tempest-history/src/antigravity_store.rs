//! Antigravity's past sessions: one directory per conversation under
//! `~/.gemini/antigravity-cli/brain`, with what is known about each kept
//! between runs.
//!
//! A transcript does not say where the session ran. Sessions started
//! from Tempest report it through their hooks; for the rest it is read
//! from the conversation's database.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tempest_core::config::PathResolver;
use tempest_core::time::iso8601;

use crate::antigravity::{
    conversation_id_from_transcript_path, is_conversation_id, parse_file, parse_line,
    transcript_paths_for,
};
use crate::claude_cache::{UNTITLED, file_stamp, read_head};
use crate::message::MessageKind;
use crate::provider::{
    HistoryProvider, ProviderId, Scope, SessionMessage, SessionSummary, edits_file,
    matching_first_prompt, newest_first,
};
use crate::ripgrep::{Options, Ripgrep};

/// How much of a transcript is read to find its first prompt.
const HEAD_BYTES: u64 = 256 * 1024;

/// The directory Tempest gives Antigravity its hooks from. It shows up
/// among a conversation's workspaces and is not the one that is wanted.
const INJECTION_DIR_MARKER: &str = "/tempest-agy/";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityCachedSession {
    pub conversation_id: String,
    pub file_path: String,
    pub file_mtime: u64,
    pub file_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
}

impl AntigravityCachedSession {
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

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheFile {
    #[serde(default)]
    sessions: BTreeMap<String, AntigravityCachedSession>,
    /// Conversation id to the workspace its hooks reported.
    #[serde(default)]
    hook_workspaces: BTreeMap<String, String>,
}

/// A transcript's first prompt and when it began.
fn prompt_and_time(text: &str) -> (Option<String>, Option<String>) {
    let mut created_at = None;
    for line in text.split('\n').filter(|line| !line.trim().is_empty()) {
        if created_at.is_none() {
            created_at = serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|step| step.get("created_at")?.as_str().map(str::to_owned));
        }
        if let Some(message) = parse_line(line)
            && message.kind == MessageKind::User
            && message.text_content.is_some()
        {
            return (message.text_content, created_at);
        }
    }
    (None, created_at)
}

/// The length written just before `end` as a protobuf varint of one or
/// two bytes. Longer ones are not paths.
fn varint_before(bytes: &[u8], end: usize) -> Option<usize> {
    let last = *bytes.get(end.checked_sub(1)?)?;
    if last >= 0x80 {
        return None;
    }
    if end >= 2 && bytes[end - 2] >= 0x80 {
        if end >= 3 && bytes[end - 3] >= 0x80 {
            return None;
        }
        return Some(usize::from(bytes[end - 2] & 0x7f) | (usize::from(last) << 7));
    }
    Some(usize::from(last))
}

/// A `file://` URI's path, with its escapes decoded.
fn path_of_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    // What comes before the first slash is a host name.
    let path = &rest[rest.find('/')?..];
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let mut bytes = Vec::with_capacity(path.len());
    let mut raw = path.bytes();
    while let Some(byte) = raw.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let digits = [raw.next()?, raw.next()?];
        let digits = std::str::from_utf8(&digits).ok()?;
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
    }
    String::from_utf8(bytes).ok()
}

/// The workspace in a conversation's metadata: the first length-prefixed
/// `file://` URI in the blob that is not Tempest's own hooks directory.
pub fn workspace_from_metadata_blob(blob: &[u8]) -> Option<String> {
    const PREFIX: &[u8] = b"file://";
    let mut from = 0;
    while let Some(found) = blob[from..].windows(PREFIX.len()).position(|window| window == PREFIX) {
        let start = from + found;
        from = start + 1;
        let Some(length) = varint_before(blob, start) else {
            continue;
        };
        if length <= PREFIX.len() || start + length > blob.len() {
            continue;
        }
        let Some(path) =
            std::str::from_utf8(&blob[start..start + length]).ok().and_then(path_of_file_uri)
        else {
            continue;
        };
        if !path.starts_with('/') || path.contains(INJECTION_DIR_MARKER) {
            continue;
        }
        let trimmed = if path.len() > 1 { path.trim_end_matches('/') } else { &path };
        return Some(trimmed.to_owned());
    }
    None
}

/// Reads a conversation's workspace from its database, with the
/// `sqlite3` command.
#[derive(Clone)]
pub struct MetadataDb {
    program: Option<PathBuf>,
}

impl MetadataDb {
    pub fn new(resolver: &PathResolver) -> Self {
        let system = Path::new("/usr/bin/sqlite3");
        let program = resolver
            .resolve("sqlite3", None)
            .ok()
            .or_else(|| system.exists().then(|| system.to_path_buf()));
        Self { program }
    }

    pub fn workspace(&self, db_path: &Path) -> Option<String> {
        let program = self.program.as_ref()?;
        if !db_path.exists() {
            return None;
        }
        // If the database cannot be opened as it is (Antigravity has it
        // locked, or its journal is missing), read the file as it stands.
        let escaped =
            db_path.to_string_lossy().replace('%', "%25").replace('?', "%3f").replace('#', "%23");
        let immutable = format!("file:{escaped}?immutable=1");
        [db_path.to_string_lossy().into_owned(), immutable].iter().find_map(|target| {
            let output = Command::new(program)
                .arg("-readonly")
                .arg(target)
                .arg("SELECT hex(data) FROM trajectory_metadata_blob WHERE id = 'main'")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let hex = String::from_utf8_lossy(&output.stdout);
            let hex = hex.trim().as_bytes();
            let blob: Option<Vec<u8>> = hex
                .chunks(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
                .collect();
            // A database that opened has the last word, workspace or not.
            Some(workspace_from_metadata_blob(&blob?))
        })?
    }
}

/// Immutable indexed snapshot of cached Antigravity conversations, built
/// outside locks and swapped in under a short write lock.
#[derive(Clone, Default)]
struct AntigravitySnapshot {
    entries: BTreeMap<String, AntigravityCachedSession>,
    by_path: HashMap<String, String>,
}

impl AntigravitySnapshot {
    fn from_entries(entries: BTreeMap<String, AntigravityCachedSession>) -> Arc<Self> {
        let by_path =
            entries.iter().map(|(id, entry)| (entry.file_path.clone(), id.clone())).collect();
        Arc::new(Self { entries, by_path })
    }

    fn entries(&self) -> &BTreeMap<String, AntigravityCachedSession> {
        &self.entries
    }

    fn apply_hook_workspaces(&mut self, hook_workspaces: &BTreeMap<String, String>) {
        for (id, ws) in hook_workspaces {
            if let Some(entry) = self.entries.get_mut(id) {
                entry.workspace_path = Some(ws.clone());
            }
        }
    }

    fn in_scope<'a>(
        &'a self,
        scope: Scope,
        workspace: Option<&'a str>,
    ) -> impl Iterator<Item = &'a AntigravityCachedSession> {
        self.entries.values().filter(move |entry| match scope {
            Scope::All => true,
            Scope::Project => workspace.is_some() && entry.workspace_path.as_deref() == workspace,
        })
    }

    fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        let mut sessions: Vec<SessionSummary> =
            self.in_scope(scope, workspace).map(AntigravityCachedSession::summary).collect();
        newest_first(&mut sessions);
        sessions
    }

    fn session_by_file_path(&self, path: &str) -> Option<&AntigravityCachedSession> {
        self.entries.get(self.by_path.get(path)?)
    }

    fn session_by_conversation_id(&self, id: &str) -> Option<&AntigravityCachedSession> {
        self.entries.get(&id.to_ascii_lowercase())
    }
}

pub struct AntigravityMetadataCache {
    brain_dir: PathBuf,
    conversations_dir: PathBuf,
    cache_file: PathBuf,
    db: MetadataDb,
    snapshot: Arc<AntigravitySnapshot>,
    hook_workspaces: Arc<BTreeMap<String, String>>,
    dirty: bool,
}

impl AntigravityMetadataCache {
    /// `cli_root` is `~/.gemini/antigravity-cli`.
    pub fn new(cli_root: &Path, cache_file: PathBuf, db: MetadataDb) -> Self {
        Self {
            brain_dir: cli_root.join("brain"),
            conversations_dir: cli_root.join("conversations"),
            cache_file,
            db,
            snapshot: Arc::default(),
            hook_workspaces: Arc::default(),
            dirty: false,
        }
    }

    pub fn brain_dir(&self) -> &Path {
        &self.brain_dir
    }

    pub fn load(&mut self) {
        if let Some(saved) = Self::load_file(&self.cache_file) {
            self.snapshot = AntigravitySnapshot::from_entries(saved.sessions);
            self.hook_workspaces = Arc::new(saved.hook_workspaces);
        }
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        Self::save_file(&self.cache_file, &self.snapshot.entries, &self.hook_workspaces)?;
        self.dirty = false;
        Ok(())
    }

    fn load_file(cache_file: &Path) -> Option<CacheFile> {
        std::fs::read(cache_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<CacheFile>(&bytes).ok())
    }

    fn save_file(
        cache_file: &Path,
        sessions: &BTreeMap<String, AntigravityCachedSession>,
        hook_workspaces: &BTreeMap<String, String>,
    ) -> std::io::Result<()> {
        let file =
            CacheFile { sessions: sessions.clone(), hook_workspaces: hook_workspaces.clone() };
        let text = serde_json::to_string_pretty(&file).map_err(std::io::Error::other)?;
        tempest_core::config::write_atomic(cache_file, text.as_bytes())
    }

    fn snapshot(&self) -> Arc<AntigravitySnapshot> {
        Arc::clone(&self.snapshot)
    }

    fn hook_workspaces(&self) -> Arc<BTreeMap<String, String>> {
        Arc::clone(&self.hook_workspaces)
    }

    fn swap_snapshot(&mut self, snapshot: Arc<AntigravitySnapshot>) -> Arc<AntigravitySnapshot> {
        std::mem::replace(&mut self.snapshot, snapshot)
    }

    /// Merge persisted hook workspaces without overwriting newer in-memory ones.
    /// Returns whether any new hook workspace was added.
    fn merge_disk_hook_workspaces(&mut self, disk_hooks: BTreeMap<String, String>) -> bool {
        let mut added = false;
        for (id, ws) in disk_hooks {
            if self.hook_workspaces.contains_key(&id) {
                continue;
            }
            if self.snapshot.entries.contains_key(&id) {
                let snapshot = Arc::make_mut(&mut self.snapshot);
                if let Some(entry) = snapshot.entries.get_mut(&id) {
                    entry.workspace_path = Some(ws.clone());
                }
            }
            Arc::make_mut(&mut self.hook_workspaces).insert(id, ws);
            added = true;
        }
        added
    }

    /// Whether something was recorded since the last save.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Note where a conversation ran, as its hooks reported it. Returns
    /// whether that was news.
    pub fn record_workspace(&mut self, conversation_id: &str, workspace_path: &str) -> bool {
        let id = conversation_id.to_ascii_lowercase();
        if !is_conversation_id(&id) || workspace_path.is_empty() {
            return false;
        }
        if self.hook_workspaces.get(&id).map(String::as_str) == Some(workspace_path) {
            return false;
        }
        Arc::make_mut(&mut self.hook_workspaces).insert(id.clone(), workspace_path.to_owned());
        if self.snapshot.entries.contains_key(&id) {
            let snapshot = Arc::make_mut(&mut self.snapshot);
            if let Some(entry) = snapshot.entries.get_mut(&id) {
                entry.workspace_path = Some(workspace_path.to_owned());
            }
        }
        self.dirty = true;
        true
    }

    /// Look for conversations with a transcript without mutating a cache.
    /// Returns `None` when `brain_dir` cannot be read.
    pub(crate) fn scan_entries(
        brain_dir: &Path,
        conversations_dir: &Path,
        db: &MetadataDb,
        known_entries: &BTreeMap<String, AntigravityCachedSession>,
        hook_workspaces: &BTreeMap<String, String>,
    ) -> Option<BTreeMap<String, AntigravityCachedSession>> {
        let names = std::fs::read_dir(brain_dir).ok()?;
        let mut found = BTreeMap::new();
        for name in names.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()) {
            if !is_conversation_id(&name) {
                continue;
            }
            let id = name.to_ascii_lowercase();
            let paths = transcript_paths_for(&name, brain_dir);
            // The whole transcript if there is one.
            let Some(path) = [&paths.full, &paths.truncated].into_iter().find(|path| path.exists())
            else {
                continue;
            };
            let Some((mtime, size)) = file_stamp(path) else {
                continue;
            };
            let file_path = path.to_string_lossy().into_owned();
            let hook_workspace = hook_workspaces.get(&id).cloned();
            let existing = known_entries.get(&id);
            let unchanged = existing.filter(|known| {
                known.file_path == file_path && known.file_mtime == mtime && known.file_size == size
            });
            let entry = match unchanged {
                Some(known) => AntigravityCachedSession {
                    workspace_path: hook_workspace.or_else(|| known.workspace_path.clone()),
                    ..known.clone()
                },
                None => {
                    // The short transcript starts the same way and is quicker to read.
                    let head_of = if paths.truncated.exists() { &paths.truncated } else { path };
                    let head = read_head(head_of, HEAD_BYTES).unwrap_or_default();
                    let (first_prompt, created_at) = prompt_and_time(&head);
                    let workspace_path = hook_workspace
                        .or_else(|| existing.and_then(|known| known.workspace_path.clone()))
                        .or_else(|| db.workspace(&conversations_dir.join(format!("{name}.db"))));
                    AntigravityCachedSession {
                        conversation_id: id.clone(),
                        file_path,
                        file_mtime: mtime,
                        file_size: size,
                        workspace_path,
                        first_prompt,
                        created_at,
                        modified_at: Some(iso8601(mtime)),
                    }
                }
            };
            found.insert(id, entry);
        }
        Some(found)
    }

    /// Look for conversations with a transcript. One whose transcript is
    /// as it was keeps what was known about it.
    pub fn scan(&mut self) {
        if let Some(found) = Self::scan_entries(
            &self.brain_dir,
            &self.conversations_dir,
            &self.db,
            &self.snapshot.entries,
            &self.hook_workspaces,
        ) {
            self.snapshot = AntigravitySnapshot::from_entries(found);
        }
    }

    /// Sessions, newest first. A project's are those that ran in it.
    pub fn sessions(&self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.snapshot.sessions(scope, workspace)
    }

    pub fn session_by_file_path(&self, path: &str) -> Option<&AntigravityCachedSession> {
        self.snapshot.session_by_file_path(path)
    }

    pub fn session_by_conversation_id(&self, id: &str) -> Option<&AntigravityCachedSession> {
        self.snapshot.session_by_conversation_id(id)
    }
}

struct AntigravityState {
    cache: AntigravityMetadataCache,
    initialized: bool,
    cache_loaded: bool,
    next_scan_seq: u64,
    applied_scan_seq: u64,
    hook_gen: u64,
    mutation_seq: u64,
}

pub struct AntigravityStore {
    brain_dir: PathBuf,
    conversations_dir: PathBuf,
    cache_file: PathBuf,
    db: MetadataDb,
    searcher: Ripgrep,
    init_lock: Mutex<()>,
    state: RwLock<AntigravityState>,
    save_lock: Mutex<()>,
}

impl AntigravityStore {
    /// `cli_root` is `~/.gemini/antigravity-cli`.
    pub fn new(cli_root: &Path, cache_file: PathBuf, resolver: &PathResolver) -> Self {
        let db = MetadataDb::new(resolver);
        let cache = AntigravityMetadataCache::new(cli_root, cache_file.clone(), db.clone());
        Self {
            brain_dir: cli_root.join("brain"),
            conversations_dir: cli_root.join("conversations"),
            cache_file,
            db,
            searcher: Ripgrep::new(resolver),
            init_lock: Mutex::new(()),
            state: RwLock::new(AntigravityState {
                cache,
                initialized: false,
                cache_loaded: false,
                next_scan_seq: 0,
                applied_scan_seq: 0,
                hook_gen: 0,
                mutation_seq: 0,
            }),
            save_lock: Mutex::new(()),
        }
    }

    /// Use this searcher, in place of the one found at construction.
    pub fn with_searcher(mut self, searcher: Ripgrep) -> Self {
        self.searcher = searcher;
        self
    }

    /// Note where a conversation ran, as its hooks reported it.
    pub fn record_workspace(&self, conversation_id: &str, workspace_path: &str) {
        let mut state = self.state.write();
        if state.cache.record_workspace(conversation_id, workspace_path) {
            state.hook_gen += 1;
            state.mutation_seq += 1;
        }
    }

    /// The id to give `agy --conversation` for a transcript.
    pub fn resolve_conversation_id(&self, file_path: &str) -> Option<String> {
        let snapshot = self.state.read().cache.snapshot();
        snapshot
            .session_by_file_path(file_path)
            .map(|session| session.conversation_id.clone())
            .or_else(|| conversation_id_from_transcript_path(file_path, &self.brain_dir))
    }

    fn save_latest(&self) {
        let _guard = self.save_lock.lock();
        let (snapshot, hooks, snap_mutation) = {
            let state = self.state.read();
            (state.cache.snapshot(), state.cache.hook_workspaces(), state.mutation_seq)
        };
        if AntigravityMetadataCache::save_file(&self.cache_file, snapshot.entries(), &hooks).is_ok()
        {
            let mut state = self.state.write();
            if state.mutation_seq == snap_mutation {
                state.cache.dirty = false;
            }
        }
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
        let (seq, start_hook_gen, load_from_disk, seed_snapshot, seed_hooks) = {
            let mut state = self.state.write();
            if for_init && state.initialized {
                return;
            }
            state.next_scan_seq += 1;
            (
                state.next_scan_seq,
                state.hook_gen,
                !state.cache_loaded,
                state.cache.snapshot(),
                state.cache.hook_workspaces(),
            )
        };

        let disk_file = if load_from_disk {
            AntigravityMetadataCache::load_file(&self.cache_file)
        } else {
            None
        };
        let (disk_sessions, disk_hooks, found_snapshot) = {
            let (disk_sessions, disk_hooks) = match disk_file {
                Some(saved) => (Some(saved.sessions), Some(saved.hook_workspaces)),
                None => (None, None),
            };
            let merged_entries = match &disk_sessions {
                Some(disk) if !seed_snapshot.entries().is_empty() => {
                    let mut merged = disk.clone();
                    merged.extend(
                        seed_snapshot.entries().iter().map(|(k, v)| (k.clone(), v.clone())),
                    );
                    Some(merged)
                }
                _ => None,
            };
            let merged_hooks = match &disk_hooks {
                Some(disk) if !seed_hooks.is_empty() => {
                    let mut merged = disk.clone();
                    merged.extend(seed_hooks.iter().map(|(k, v)| (k.clone(), v.clone())));
                    Some(merged)
                }
                _ => None,
            };
            let entries_ref = merged_entries
                .as_ref()
                .or(disk_sessions.as_ref())
                .unwrap_or_else(|| seed_snapshot.entries());
            let hooks_ref =
                merged_hooks.as_ref().or(disk_hooks.as_ref()).unwrap_or_else(|| &seed_hooks);
            let found = AntigravityMetadataCache::scan_entries(
                &self.brain_dir,
                &self.conversations_dir,
                &self.db,
                entries_ref,
                hooks_ref,
            )
            .map(AntigravitySnapshot::from_entries);
            (disk_sessions.map(AntigravitySnapshot::from_entries), disk_hooks, found)
        };
        drop(seed_snapshot);
        drop(seed_hooks);
        after_scan();

        let (should_save, displaced_snapshot) = {
            let mut state = self.state.write();
            let was_loaded = state.cache_loaded;
            if let Some(disk_hooks) = disk_hooks
                && state.cache.merge_disk_hook_workspaces(disk_hooks)
            {
                state.hook_gen += 1;
            }
            state.cache_loaded = true;
            state.initialized = true;
            match found_snapshot {
                Some(mut new_snapshot) if seq > state.applied_scan_seq => {
                    if state.hook_gen != start_hook_gen {
                        Arc::make_mut(&mut new_snapshot)
                            .apply_hook_workspaces(&state.cache.hook_workspaces);
                    }
                    let old = state.cache.swap_snapshot(new_snapshot);
                    state.applied_scan_seq = seq;
                    state.mutation_seq += 1;
                    (true, Some(old))
                }
                Some(stale) => (state.cache.is_dirty(), Some(stale)),
                None => {
                    let old = if !was_loaded && state.applied_scan_seq == 0 {
                        disk_sessions.as_ref().map(|disk| {
                            let mut disk = Arc::clone(disk);
                            if !state.cache.hook_workspaces.is_empty() {
                                Arc::make_mut(&mut disk)
                                    .apply_hook_workspaces(&state.cache.hook_workspaces);
                            }
                            state.cache.swap_snapshot(disk)
                        })
                    } else {
                        None
                    };
                    (state.cache.is_dirty(), old)
                }
            }
        };
        drop(displaced_snapshot);
        drop(disk_sessions);

        if should_save {
            self.save_latest();
        }
    }

    fn search_with_hook(
        &self,
        query: &str,
        scope: Scope,
        workspace: Option<&str>,
        after_ripgrep: impl FnOnce(),
    ) -> Vec<SessionSummary> {
        self.initialize();
        if !self.searcher.is_available() {
            let sessions = self.state.read().cache.snapshot().sessions(scope, workspace);
            return matching_first_prompt(sessions, query);
        }
        let brain = self.brain_dir.clone();
        let allowed: HashSet<String> = {
            let snapshot = self.state.read().cache.snapshot();
            snapshot.in_scope(scope, workspace).map(|s| s.conversation_id.clone()).collect()
        };
        let dirs: Vec<PathBuf> = match scope {
            Scope::All => vec![brain.clone()],
            Scope::Project => allowed.iter().map(|id| brain.join(id)).collect(),
        };
        // The transcripts are in a hidden directory.
        let options = Options {
            globs: &["transcript_full.jsonl", "transcript.jsonl"],
            hidden: true,
            search_zip: false,
        };
        let matches = self.searcher.search_in(query, &dirs, &options);
        after_ripgrep();
        let mut seen = HashSet::new();
        let snapshot = self.state.read().cache.snapshot();
        let mut found: Vec<SessionSummary> = matches
            .iter()
            .filter_map(|path| conversation_id_from_transcript_path(path, &brain))
            // A conversation's two transcripts both match; it is listed once.
            .filter(|id| allowed.contains(id.as_str()) && seen.insert(id.clone()))
            .filter_map(|id| snapshot.session_by_conversation_id(&id))
            // Recheck scope against the current snapshot in case `record_workspace`
            // moved the conversation to another workspace while ripgrep ran.
            .filter(|session| scope == Scope::All || session.workspace_path.as_deref() == workspace)
            .map(AntigravityCachedSession::summary)
            .collect();
        newest_first(&mut found);
        found
    }
}

impl HistoryProvider for AntigravityStore {
    fn id(&self) -> ProviderId {
        ProviderId::Antigravity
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
        self.search_with_hook(query, scope, workspace, || {})
    }

    fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
        let parsed = parse_file(Path::new(session_file)).unwrap_or_default();
        parsed.iter().map(SessionMessage::from).collect()
    }

    fn owns(&self, session_file: &str) -> bool {
        conversation_id_from_transcript_path(session_file, &self.brain_dir).is_some()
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
        self.resolve_conversation_id(session_file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ID_A: &str = "0199aabb-ccdd-7eef-8011-223344556677";
    const ID_B: &str = "0199aabb-ccdd-7eef-8011-2233445566aa";

    /// A protobuf string field: a tag, a length, the bytes.
    fn proto_string(value: &str, tag: u8) -> Vec<u8> {
        let bytes = value.as_bytes();
        let mut field = vec![tag];
        if bytes.len() < 0x80 {
            field.push(bytes.len() as u8);
        } else {
            field.extend([(bytes.len() & 0x7f) as u8 | 0x80, (bytes.len() >> 7) as u8]);
        }
        field.extend(bytes);
        field
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("antigravity-cli")
        }

        fn cache_file(&self) -> PathBuf {
            self.dir.path().join("data/antigravity-history-cache.json")
        }

        fn cache(&self) -> AntigravityMetadataCache {
            let db = MetadataDb::new(&PathResolver::default());
            AntigravityMetadataCache::new(&self.root(), self.cache_file(), db)
        }

        fn store(&self) -> AntigravityStore {
            AntigravityStore::new(&self.root(), self.cache_file(), &PathResolver::default())
        }

        /// Write a conversation's transcript and return its path.
        fn transcript(&self, id: &str, file: &str, steps: &[Value]) -> String {
            let dir = self.root().join("brain").join(id).join(".system_generated/logs");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(file);
            let lines: Vec<String> = steps.iter().map(Value::to_string).collect();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            path.to_string_lossy().into_owned()
        }

        /// Write a conversation's database holding this metadata. False
        /// if there is no `sqlite3` to write it with.
        fn metadata_db(&self, id: &str, blob: &[u8]) -> bool {
            let dir = self.root().join("conversations");
            std::fs::create_dir_all(&dir).unwrap();
            let hex: String = blob.iter().map(|byte| format!("{byte:02x}")).collect();
            let sql = format!(
                "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB); \
                 INSERT INTO trajectory_metadata_blob VALUES ('main', x'{hex}');"
            );
            Command::new("sqlite3")
                .arg(dir.join(format!("{id}.db")))
                .arg(sql)
                .status()
                .is_ok_and(|status| status.success())
        }
    }

    fn user(text: &str) -> Value {
        json!({"type": "USER_INPUT", "created_at": "2026-01-01T09:00:00Z", "content": format!("<USER_REQUEST>{text}</USER_REQUEST>")})
    }

    fn write(path: &str) -> Value {
        json!({"type": "PLANNER_RESPONSE", "tool_calls": [{"name": "write_to_file", "args": {"TargetFile": path, "CodeContent": "x"}}]})
    }

    fn prompts(sessions: &[SessionSummary]) -> Vec<&str> {
        let mut prompts: Vec<&str> = sessions.iter().map(|s| s.first_prompt.as_str()).collect();
        prompts.sort_unstable();
        prompts
    }

    #[test]
    fn the_workspace_is_the_first_file_uri_in_the_metadata() {
        let mut blob = proto_string("not a uri", 0x12);
        blob.extend(proto_string("file:///Users/me/my%20app/", 0x0a));
        blob.extend(proto_string("file:///Users/me/other", 0x0a));
        assert_eq!(workspace_from_metadata_blob(&blob).as_deref(), Some("/Users/me/my app"));

        // A length of two bytes.
        let long = format!("/Users/me/{}", "deep/".repeat(40));
        let blob = proto_string(&format!("file://{long}"), 0x0a);
        assert_eq!(
            workspace_from_metadata_blob(&blob).as_deref(),
            Some(long.trim_end_matches('/'))
        );

        // Tempest's own hooks directory is passed over.
        let mut blob = proto_string("file:///tmp/tempest-agy/abc/", 0x0a);
        blob.extend(proto_string("file:///Users/me/app", 0x0a));
        assert_eq!(workspace_from_metadata_blob(&blob).as_deref(), Some("/Users/me/app"));

        // A URI with no length before it, or a wrong one, is not a field.
        assert_eq!(workspace_from_metadata_blob(b"file:///loose"), None);
        assert_eq!(workspace_from_metadata_blob(b"\x0a\x7ffile:///short"), None);
        assert_eq!(workspace_from_metadata_blob(b""), None);
        assert_eq!(
            workspace_from_metadata_blob(&proto_string("file:///", 0x0a)).as_deref(),
            Some("/")
        );
        assert_eq!(path_of_file_uri("file://host/a%2Fb?x#y").as_deref(), Some("/a/b"));
        assert_eq!(path_of_file_uri("file:///bad%zz"), None);
    }

    #[test]
    fn a_scan_indexes_conversations_with_transcripts() {
        let fixture = Fixture::new();
        let full = fixture.transcript(
            ID_A,
            "transcript_full.jsonl",
            &[user("Fix the parser"), write("/ws/app/a.rs")],
        );
        fixture.transcript(ID_A, "transcript.jsonl", &[user("Fix the parser")]);
        let short = fixture.transcript(
            &ID_B.to_uppercase(),
            "transcript.jsonl",
            &[json!({"type": "TOOL_RESPONSE", "created_at": "2026-02-02T00:00:00Z"})],
        );
        fixture.transcript("not-a-conversation", "transcript.jsonl", &[user("ignored")]);
        std::fs::create_dir_all(
            fixture.root().join("brain").join("0199aabb-ccdd-7eef-8011-2233445566bb"),
        )
        .unwrap();
        let has_db = fixture.metadata_db(ID_A, &proto_string("file:///ws/app", 0x0a));

        let mut cache = fixture.cache();
        cache.scan();
        assert_eq!(cache.sessions(Scope::All, None).len(), 2);
        // The whole transcript is the session's file.
        let session = cache.session_by_file_path(&full).unwrap();
        assert_eq!(session.conversation_id, ID_A);
        assert_eq!(session.first_prompt.as_deref(), Some("Fix the parser"));
        assert_eq!(session.created_at.as_deref(), Some("2026-01-01T09:00:00Z"));
        assert!(session.modified_at.is_some());
        if has_db {
            assert_eq!(session.workspace_path.as_deref(), Some("/ws/app"));
            assert_eq!(
                prompts(&cache.sessions(Scope::Project, Some("/ws/app"))),
                ["Fix the parser"]
            );
        } else {
            eprintln!("skipped the database: sqlite3 is not installed");
        }
        // Ids are lower case whatever the directory's.
        let other = cache.session_by_conversation_id(ID_B).unwrap();
        assert_eq!(
            (other.file_path.as_str(), other.first_prompt.as_deref()),
            (short.as_str(), None)
        );
        assert_eq!(other.created_at.as_deref(), Some("2026-02-02T00:00:00Z"));
        assert_eq!(cache.session_by_file_path(&short).unwrap().summary().first_prompt, UNTITLED);
        assert!(cache.sessions(Scope::Project, None).is_empty());
    }

    #[test]
    fn what_hooks_report_wins_and_is_kept() {
        let fixture = Fixture::new();
        fixture.transcript(ID_A, "transcript.jsonl", &[user("Hooked")]);
        fixture.metadata_db(ID_A, &proto_string("file:///from/db", 0x0a));
        let mut cache = fixture.cache();
        cache.scan();
        assert!(cache.record_workspace(&ID_A.to_uppercase(), "/from/hook"));
        assert!(cache.is_dirty());
        assert!(!cache.record_workspace(ID_A, "/from/hook"), "nothing new");
        assert!(!cache.record_workspace("not-an-id", "/x"));
        assert!(!cache.record_workspace(ID_A, ""));
        assert_eq!(
            cache.session_by_conversation_id(ID_A).unwrap().workspace_path.as_deref(),
            Some("/from/hook")
        );
        // Reported before its transcript exists.
        assert!(cache.record_workspace(ID_B, "/early"));
        cache.save().unwrap();
        assert!(!cache.is_dirty());

        let mut restored = fixture.cache();
        restored.load();
        fixture.transcript(ID_B, "transcript.jsonl", &[user("Early")]);
        restored.scan();
        assert_eq!(
            restored.session_by_conversation_id(ID_A).unwrap().workspace_path.as_deref(),
            Some("/from/hook")
        );
        assert_eq!(prompts(&restored.sessions(Scope::Project, Some("/early"))), ["Early"]);
    }

    #[test]
    fn the_store_owns_reads_and_finds_edits() {
        let fixture = Fixture::new();
        let path = fixture.transcript(
            ID_A,
            "transcript_full.jsonl",
            &[user("Write a"), write("/ws/app/src/a.rs")],
        );
        fixture.transcript(ID_B, "transcript.jsonl", &[user("Write b"), write("/ws/other/b.rs")]);
        let store = fixture.store();
        store.record_workspace(ID_A, "/ws/app");
        store.record_workspace(ID_B, "/ws/other");
        assert_eq!(store.id(), ProviderId::Antigravity);
        assert_eq!(store.sessions(Scope::All, None).len(), 2);
        assert!(fixture.cache_file().exists());

        assert!(store.owns(&path));
        assert!(!store.owns("/elsewhere/transcript.jsonl"));
        assert!(
            !store.owns(&fixture.root().join("brain/notes/transcript.jsonl").to_string_lossy())
        );
        assert_eq!(store.resolve_conversation_id(&path).as_deref(), Some(ID_A));
        assert_eq!(store.resolve_conversation_id("/elsewhere/transcript.jsonl"), None);

        let messages = store.messages(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            (messages[1].tool_calls[0].tool.as_str(), messages[1].tool_calls[0].summary.as_str()),
            ("Write", "/ws/app/src/a.rs")
        );
        assert!(store.messages("/missing.jsonl").is_empty());

        assert_eq!(
            prompts(&store.sessions_touching_file("/ws/app/src/a.rs", Scope::All, None)),
            ["Write a"]
        );
        assert_eq!(
            prompts(&store.sessions_touching_file(
                "/ws/other/b.rs",
                Scope::Project,
                Some("/ws/other")
            )),
            ["Write b"]
        );
        assert!(
            store
                .sessions_touching_file("/ws/other/b.rs", Scope::Project, Some("/ws/app"))
                .is_empty()
        );
    }

    #[test]
    fn search_lists_each_conversation_once_within_scope() {
        let fixture = Fixture::new();
        // Both transcripts of one conversation match.
        fixture.transcript(
            ID_A,
            "transcript_full.jsonl",
            &[user("Fix the login"), write("/ws/app/auth.rs")],
        );
        fixture.transcript(
            ID_A,
            "transcript.jsonl",
            &[user("Fix the login"), write("/ws/app/auth.rs")],
        );
        fixture.transcript(
            ID_B,
            "transcript.jsonl",
            &[user("Tidy up"), write("/ws/other/auth.rs")],
        );
        let ready = |store: &AntigravityStore| {
            store.record_workspace(ID_A, "/ws/app");
            store.record_workspace(ID_B, "/ws/other");
        };

        let plain = fixture.store().with_searcher(Ripgrep::unavailable());
        ready(&plain);
        assert_eq!(prompts(&plain.search("LOGIN", Scope::All, None)), ["Fix the login"]);
        assert!(plain.search("auth.rs", Scope::All, None).is_empty());

        let store = fixture.store();
        ready(&store);
        if !store.search_available() {
            eprintln!("skipped: rg is not installed");
            return;
        }
        assert_eq!(
            prompts(&store.search("auth.rs", Scope::All, None)),
            ["Fix the login", "Tidy up"]
        );
        assert_eq!(
            prompts(&store.search("auth.rs", Scope::Project, Some("/ws/app"))),
            ["Fix the login"]
        );
        assert!(store.search("auth.rs", Scope::Project, Some("/ws/none")).is_empty());
        assert!(store.search("auth.rs", Scope::Project, None).is_empty());
    }

    #[test]
    fn incremental_updates_during_first_scan_and_newer_scans_are_never_overwritten() {
        use std::sync::Arc;
        use std::time::Duration;
        let fixture = Fixture::new();
        let path_a = fixture.transcript(ID_A, "transcript.jsonl", &[user("Old A")]);
        fixture.metadata_db(ID_A, &proto_string("file:///from/db", 0x0a));
        let store = Arc::new(fixture.store());

        // 1. Incremental `record_workspace` arrives while the first scan is paused
        //    mid-scan: it must not block and must win when the first scan commits.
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

        // Readers and incremental hook updates run without waiting for the scan.
        assert_eq!(store.messages(&path_a).len(), 1);
        assert_eq!(store.resume_id(&path_a).as_deref(), Some(ID_A));
        store.record_workspace(ID_A, "/from/hook");
        store.record_workspace(ID_B, "/early-hook");

        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(
            prompts(&store.sessions(Scope::Project, Some("/from/hook"))),
            ["Old A"],
            "hook workspace recorded during first scan must survive commit"
        );
        assert!(store.sessions(Scope::Project, Some("/from/db")).is_empty());

        // 2. A newer refresh commits while an older scan is paused: the older
        //    scan must not overwrite the newer entries, and ID_B's early hook
        //    workspace must still apply.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = store.clone();
        let handle = std::thread::spawn(move || {
            worker.scan_and_commit_inner(false, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("older refresh paused");

        fixture.transcript(ID_A, "transcript.jsonl", &[user("A much longer newer A")]);
        fixture.transcript(ID_B, "transcript.jsonl", &[user("Early B")]);
        store.refresh();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer A", "Early B"]
        );
        assert_eq!(prompts(&store.sessions(Scope::Project, Some("/early-hook"))), ["Early B"]);

        release_tx.send(()).unwrap();
        handle.join().unwrap();
        assert_eq!(
            prompts(&store.sessions(Scope::All, None)),
            ["A much longer newer A", "Early B"]
        );
        assert_eq!(
            prompts(&store.sessions(Scope::Project, Some("/from/hook"))),
            ["A much longer newer A"]
        );
        assert_eq!(prompts(&store.sessions(Scope::Project, Some("/early-hook"))), ["Early B"]);
        let mut reloaded = fixture.cache();
        reloaded.load();
        assert_eq!(
            prompts(&reloaded.sessions(Scope::All, None)),
            ["A much longer newer A", "Early B"]
        );
    }

    #[test]
    fn project_search_excludes_conversation_reassigned_during_ripgrep() {
        let fixture = Fixture::new();
        fixture.transcript(
            ID_A,
            "transcript.jsonl",
            &[user("Fix login"), write("/ws/app/auth.rs")],
        );
        let store = fixture.store();
        if !store.search_available() {
            eprintln!("skipped: rg is not installed");
            return;
        }
        store.record_workspace(ID_A, "/ws/app");
        let found = store.search_with_hook("auth.rs", Scope::Project, Some("/ws/app"), || {
            store.record_workspace(ID_A, "/ws/other");
        });
        assert!(
            found.is_empty(),
            "conversation moved to /ws/other during search must not be returned for /ws/app"
        );
    }
}
