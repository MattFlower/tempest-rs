//! Claude Code's past sessions: listing, searching and reading them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// A session's parsed messages, as of a modification time.
type Parsed = (u64, Arc<Vec<ParsedMessage>>);

/// The files a session edited or wrote, as of a modification time.
struct EditIndex {
    mtime: u64,
    full_paths: HashSet<String>,
    base_names: HashSet<String>,
    summaries: Vec<String>,
}

impl EditIndex {
    fn build(mtime: u64, messages: &[ParsedMessage]) -> Self {
        let mut index = Self {
            mtime,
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

pub struct ClaudeStore {
    projects_root: PathBuf,
    cache: MetadataCache,
    searcher: Ripgrep,
    initialized: bool,
    parsed: Lru<Parsed>,
    edit_indexes: Lru<Arc<EditIndex>>,
}

impl ClaudeStore {
    /// `claude_dir` is `~/.claude`; `cache_file` is where metadata is kept
    /// between runs.
    pub fn new(claude_dir: PathBuf, cache_file: PathBuf, resolver: &PathResolver) -> Self {
        Self {
            projects_root: claude_dir.join("projects"),
            cache: MetadataCache::new(claude_dir, cache_file),
            searcher: Ripgrep::new(resolver),
            initialized: false,
            parsed: Lru::new(MAX_PARSED_SESSIONS),
            edit_indexes: Lru::new(MAX_EDIT_INDEXES),
        }
    }

    /// Use this searcher, in place of the one found at construction.
    pub fn with_searcher(mut self, searcher: Ripgrep) -> Self {
        self.searcher = searcher;
        self
    }

    /// Forget what was derived from sessions that are gone.
    fn prune_derived(&mut self) {
        let live: HashSet<&str> = self.cache.file_paths().collect();
        self.parsed.retain(|path| live.contains(path));
        self.edit_indexes.retain(|path| live.contains(path));
    }

    fn parsed(&mut self, session: &CachedSession) -> Arc<Vec<ParsedMessage>> {
        if let Some((mtime, messages)) = self.parsed.get(&session.file_path)
            && *mtime == session.file_mtime
        {
            return messages.clone();
        }
        let messages = Arc::new(parse_file(Path::new(&session.file_path)).unwrap_or_default());
        self.parsed.insert(session.file_path.clone(), (session.file_mtime, messages.clone()));
        messages
    }

    fn edit_index(&mut self, session: &CachedSession) -> Arc<EditIndex> {
        if let Some(index) = self.edit_indexes.get(&session.file_path)
            && index.mtime == session.file_mtime
        {
            return index.clone();
        }
        let messages = self.parsed(session);
        let index = Arc::new(EditIndex::build(session.file_mtime, &messages));
        self.edit_indexes.insert(session.file_path.clone(), index.clone());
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

    fn initialize(&mut self) {
        if self.initialized {
            return;
        }
        self.cache.load();
        self.refresh();
        self.initialized = true;
    }

    fn sessions(&mut self, scope: Scope, workspace: Option<&str>) -> Vec<SessionSummary> {
        self.initialize();
        self.cache.sessions(scope, workspace)
    }

    fn search(
        &mut self,
        query: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary> {
        self.initialize();
        if !self.searcher.is_available() {
            // Without ripgrep, only the first prompts can be searched.
            let query = query.to_lowercase();
            return self
                .cache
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
        let mut found: Vec<SessionSummary> = self
            .searcher
            .search(query, &dir, "*.jsonl")
            .iter()
            .filter_map(|path| self.cache.session_by_file_path(path))
            .map(CachedSession::summary)
            .collect();
        newest_first(&mut found);
        found
    }

    fn messages(&mut self, session_file: &str) -> Vec<SessionMessage> {
        let parsed = match self.cache.session_by_file_path(session_file).cloned() {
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
        &mut self,
        file_path: &str,
        scope: Scope,
        workspace: Option<&str>,
    ) -> Vec<SessionSummary> {
        self.initialize();
        let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
        // Already newest first.
        self.cache
            .sessions(scope, workspace)
            .into_iter()
            .filter(|summary| {
                let Some(session) = self.cache.session_by_file_path(&summary.file_path).cloned()
                else {
                    return false;
                };
                self.edit_index(&session).touches(file_path, file_name)
            })
            .collect()
    }

    fn may_have_edited(&mut self, session_file: &str, file_paths: &[String]) -> bool {
        let Some(session) = self.cache.session_by_file_path(session_file).cloned() else {
            return false;
        };
        let index = self.edit_index(&session);
        file_paths.iter().any(|file_path| {
            index.touches(file_path, file_path.rsplit('/').next().unwrap_or(file_path))
        })
    }

    fn refresh(&mut self) {
        self.cache.scan();
        self.prune_derived();
        // The cache is a convenience: failing to save it loses nothing.
        let _ = self.cache.save();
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
        let mut store = store(&fixture);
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
        let mut store = store(&fixture);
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
        let mut plain = store(&fixture).with_searcher(Ripgrep::unavailable());
        assert!(!plain.search_available());
        assert_eq!(prompts(&plain.search("LOGIN", Scope::All, None)), ["Fix the login"]);
        assert!(plain.search("session.rs", Scope::All, None).is_empty());

        let mut store = store(&fixture);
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
        let mut store = store(&fixture);
        assert_eq!(store.sessions_touching_file("/a.rs", Scope::All, None).len(), 2);
        assert!(store.parsed.contains(&kept) && store.parsed.contains(&gone));
        assert_eq!(store.edit_indexes.len(), 2);

        std::fs::remove_file(&gone).unwrap();
        store.refresh();
        assert!(store.parsed.contains(&kept) && !store.parsed.contains(&gone));
        assert!(store.edit_indexes.contains(&kept) && !store.edit_indexes.contains(&gone));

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
}
