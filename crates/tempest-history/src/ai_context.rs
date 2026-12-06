//! What agents did to a file: the sessions that edited or wrote it, each
//! change they made, and the conversation around it. This is what the
//! VCS view's AI Context panel shows.

use std::collections::HashSet;

use serde_json::Value;
use tempest_core::time::parse_iso8601;

use crate::provider::{Aggregator, Scope, SessionMessage, SessionSummary, ToolCallInfo};

/// One edit or write of the file, by where it is in its session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChangeEvent {
    pub id: String,
    pub message_index: usize,
    pub tool_call_index: usize,
    pub tool_name: String,
    pub input_summary: String,
    pub timestamp: Option<String>,
}

/// A session that changed the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionContext {
    /// The session's file.
    pub id: String,
    /// Its first prompt.
    pub session_summary: String,
    /// The folder the agent ran in, when known: relative paths in its
    /// tool calls are of files there.
    pub cwd: Option<String>,
    pub messages: Vec<SessionMessage>,
    pub file_changes: Vec<FileChangeEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileContext {
    pub file_path: String,
    pub sessions: Vec<SessionContext>,
    pub total_changes: usize,
}

/// What a change did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeDetail {
    Edit { old_string: String, new_string: String },
    Write { full_content: String },
    Unknown { summary: String },
}

/// One change in the file's history across every session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionChange {
    pub id: String,
    pub event_id: String,
    /// Its place in the timeline, from 0.
    pub index: usize,
    pub timestamp: Option<String>,
    pub session_id: String,
    pub tool_name: String,
    pub detail: ChangeDetail,
    /// What was said just before and after.
    pub conversation_context: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timeline {
    pub file_path: String,
    pub changes: Vec<VersionChange>,
}

/// Every provider's sessions, each once: all of them, or with a
/// workspace only that workspace's. No session is read to list them.
fn sessions_in(aggregator: &Aggregator, workspace: Option<&str>) -> Vec<SessionSummary> {
    let scope = if workspace.is_some() { Scope::Project } else { Scope::All };
    let mut seen = HashSet::new();
    let mut sessions = Vec::new();
    for provider in aggregator.providers() {
        for mut session in provider.sessions(scope, workspace) {
            // A workspace's sessions ran in it, when they do not say.
            if session.cwd.is_none() {
                session.cwd = workspace.map(str::to_owned);
            }
            if seen.insert(session.file_path.clone()) {
                sessions.push(session);
            }
        }
    }
    sessions
}

/// The sessions that changed a file, from every provider. With a
/// workspace, only that workspace's sessions are looked at. `None` if no
/// session changed it. Each session is read once at most.
pub fn context_for_file(
    aggregator: &Aggregator,
    file_path: &str,
    workspace: Option<&str>,
) -> Option<FileContext> {
    let asked = [file_path.to_owned()];
    let sessions: Vec<SessionContext> = sessions_in(aggregator, workspace)
        .into_iter()
        .filter_map(|summary| {
            let messages = aggregator.messages_if_edited(&summary.file_path, &asked)?;
            let cwd = summary.cwd.as_deref();
            let file_changes = file_changes(&summary.file_path, &messages, file_path, cwd);
            let has_changes = !file_changes.is_empty();
            has_changes.then_some(SessionContext {
                id: summary.file_path,
                session_summary: summary.first_prompt,
                cwd: summary.cwd,
                messages,
                file_changes,
            })
        })
        .collect();
    let total_changes = sessions.iter().map(|session| session.file_changes.len()).sum();
    (!sessions.is_empty()).then(|| FileContext {
        file_path: file_path.to_owned(),
        sessions,
        total_changes,
    })
}

/// Which of these files some agent changed: what `context_for_file`
/// would find something for, without building it.
///
/// Providers scan and read transcripts without holding a shared lock, so
/// other readers (History, the Session panel) are never blocked while
/// this runs. Each session is read once at most, however many files are
/// asked about, and none once every file is accounted for.
pub fn files_with_context(
    aggregator: &Aggregator,
    file_paths: &[String],
    workspace: Option<&str>,
) -> HashSet<String> {
    let mut found = HashSet::new();
    if file_paths.is_empty() {
        return found;
    }
    let sessions = sessions_in(aggregator, workspace);
    let mut wanted: Vec<String> = file_paths.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    for session in sessions {
        if wanted.is_empty() {
            break;
        }
        let Some(messages) = aggregator.messages_if_edited(&session.file_path, &wanted) else {
            continue;
        };
        let edits = edit_targets(&messages);
        let cwd = session.cwd.as_deref();
        wanted.retain(|file| {
            let changed = edits.iter().any(|edit| edit.is_of(file, cwd));
            if changed {
                found.insert(file.clone());
            }
            !changed
        });
    }
    found
}

/// Every change to a file, oldest first.
pub fn timeline_for_file(
    aggregator: &Aggregator,
    file_path: &str,
    workspace: Option<&str>,
) -> Option<Timeline> {
    let context = context_for_file(aggregator, file_path, workspace)?;
    Some(timeline_of(&context))
}

/// The timeline of a context that has already been gathered.
pub fn timeline_of(context: &FileContext) -> Timeline {
    let mut changes: Vec<(Option<i64>, VersionChange)> = context
        .sessions
        .iter()
        .flat_map(|session| {
            session.file_changes.iter().map(|event| {
                let change = VersionChange {
                    id: format!("change:{}", event.id),
                    event_id: event.id.clone(),
                    index: 0,
                    timestamp: event.timestamp.clone(),
                    session_id: session.id.clone(),
                    tool_name: event.tool_name.clone(),
                    detail: change_detail(
                        &session.messages,
                        event,
                        &context.file_path,
                        session.cwd.as_deref(),
                    ),
                    conversation_context: conversation_context(
                        &session.messages,
                        event.message_index,
                    ),
                };
                (event.timestamp.as_deref().and_then(parse_iso8601), change)
            })
        })
        .collect();
    // By time; changes without one go last, in the order they were found.
    changes.sort_by(|(a, _), (b, _)| match (a, b) {
        (Some(a), Some(b)) => a.cmp(b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    let changes = changes
        .into_iter()
        .enumerate()
        .map(|(index, (_, change))| VersionChange { index, ..change })
        .collect();
    Timeline { file_path: context.file_path.clone(), changes }
}

fn is_edit_tool(name: &str) -> bool {
    name == "Edit" || name == "Write"
}

fn file_changes(
    session: &str,
    messages: &[SessionMessage],
    file_path: &str,
    cwd: Option<&str>,
) -> Vec<FileChangeEvent> {
    let mut events = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        if message.kind != "assistant" {
            continue;
        }
        // Where the agent was by then, if it moved from where it began.
        let cwd = message.cwd.as_deref().or(cwd);
        for (tool_call_index, call) in message.tool_calls.iter().enumerate() {
            if is_edit_tool(&call.tool) && tool_call_matches_file(call, file_path, cwd) {
                events.push(FileChangeEvent {
                    id: format!("{session}#{message_index}.{tool_call_index}"),
                    message_index,
                    tool_call_index,
                    tool_name: call.tool.clone(),
                    input_summary: call.summary.clone(),
                    timestamp: message.timestamp.clone(),
                });
            }
        }
    }
    events
}

fn change_detail(
    messages: &[SessionMessage],
    event: &FileChangeEvent,
    file_path: &str,
    cwd: Option<&str>,
) -> ChangeDetail {
    let Some(message) = messages.get(event.message_index) else {
        return ChangeDetail::Unknown { summary: "No message found".to_owned() };
    };
    let cwd = message.cwd.as_deref().or(cwd);
    let fits = |call: &&ToolCallInfo| {
        call.tool == event.tool_name && tool_call_matches_file(call, file_path, cwd)
    };
    let call = message
        .tool_calls
        .get(event.tool_call_index)
        .filter(fits)
        .or_else(|| message.tool_calls.iter().find(fits));
    match call {
        Some(call) => to_change_detail(call),
        None => ChangeDetail::Unknown { summary: "No matching tool call found".to_owned() },
    }
}

fn to_change_detail(call: &ToolCallInfo) -> ChangeDetail {
    let input = call.input.as_deref().and_then(|input| serde_json::from_str::<Value>(input).ok());
    let text = |key: &str| {
        input.as_ref().and_then(|input| input.get(key)?.as_str()).unwrap_or_default().to_owned()
    };
    match (call.tool.as_str(), &input) {
        ("Edit", Some(_)) => {
            ChangeDetail::Edit { old_string: text("old_string"), new_string: text("new_string") }
        }
        ("Write", Some(_)) => ChangeDetail::Write { full_content: text("content") },
        _ => ChangeDetail::Unknown { summary: call.summary.clone() },
    }
}

/// The two messages before a change and the one after, shortened.
fn conversation_context(messages: &[SessionMessage], message_index: usize) -> String {
    let start = message_index.saturating_sub(2);
    let end = (message_index + 1).min(messages.len().saturating_sub(1));
    let parts: Vec<String> = messages
        .get(start..=end)
        .unwrap_or_default()
        .iter()
        .filter(|message| !message.text.is_empty())
        .map(|message| {
            let who = if message.kind == "user" { "You" } else { "Assistant" };
            let mut text: String = message.text.chars().take(200).collect();
            if message.text.chars().count() > 200 {
                text.push_str("...");
            }
            format!("{who}: {text}")
        })
        .collect();
    parts.join("\n")
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether a path an agent gave is this file, which is asked about by
/// its full path. A full path is the file or it is not. A relative one
/// is of a file in the folder the agent ran in, `cwd`, when that is known.
/// When it is not, a path with directories in it is taken from somewhere
/// above the file: the file's path must end with it; and a bare name,
/// which then says nothing more, is matched as a name. Either way
/// `api/mod.rs` is not `ui/mod.rs`.
fn path_matches_file(candidate: &str, file_path: &str, cwd: Option<&str>) -> bool {
    if candidate == file_path {
        return true;
    }
    if candidate.starts_with('/') {
        return normalized(candidate).is_some_and(|path| path == file_path);
    }
    if let Some(cwd) = cwd.filter(|cwd| cwd.starts_with('/')) {
        return normalized(&format!("{}/{candidate}", cwd.trim_end_matches('/')))
            .is_some_and(|path| path == file_path);
    }
    let candidate = candidate.strip_prefix("./").unwrap_or(candidate);
    if candidate.contains('/') {
        return file_path.strip_suffix(candidate).is_some_and(|above| above.ends_with('/'));
    }
    candidate == base_name(file_path)
}

/// An absolute path with its `.` and `..` worked out and its doubled
/// slashes made one, as written: links are not followed. `None` if it
/// climbs above the root.
fn normalized(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// What an edit or a write says it changed.
struct EditTarget<'a> {
    /// The path in its input, when it has one.
    path: Option<String>,
    summary: &'a str,
    /// The folder its message says the agent was in, if it says.
    cwd: Option<&'a str>,
}

impl<'a> EditTarget<'a> {
    fn of(call: &'a ToolCallInfo) -> Self {
        let path = call
            .input
            .as_deref()
            .and_then(|input| serde_json::from_str::<Value>(input).ok())
            .and_then(|input| {
                let path = input.get("file_path").and_then(Value::as_str);
                path.or_else(|| input.get("path").and_then(Value::as_str)).map(str::to_owned)
            });
        Self { path, summary: &call.summary, cwd: None }
    }

    /// Whether it is this file that was changed. The path decides when
    /// one was given; the summary is all there is to go by otherwise.
    fn is_of(&self, file_path: &str, cwd: Option<&str>) -> bool {
        let cwd = self.cwd.or(cwd);
        match &self.path {
            Some(path) => path_matches_file(path, file_path, cwd),
            None => summary_matches_file(self.summary, file_path, cwd),
        }
    }
}

/// What each edit and write in a session says it changed, worked out
/// once for however many files are asked about.
fn edit_targets(messages: &[SessionMessage]) -> Vec<EditTarget<'_>> {
    messages
        .iter()
        .filter(|message| message.kind == "assistant")
        .flat_map(|message| message.tool_calls.iter().map(move |call| (message, call)))
        .filter(|(_, call)| is_edit_tool(&call.tool))
        .map(|(message, call)| EditTarget { cwd: message.cwd.as_deref(), ..EditTarget::of(call) })
        .collect()
}

fn tool_call_matches_file(call: &ToolCallInfo, file_path: &str, cwd: Option<&str>) -> bool {
    EditTarget::of(call).is_of(file_path, cwd)
}

/// Whether a summary names the file, as a whole or as one of its words.
fn summary_matches_file(summary: &str, file_path: &str, cwd: Option<&str>) -> bool {
    let summary = summary.trim();
    if summary.is_empty() {
        return false;
    }
    if path_matches_file(summary, file_path, cwd) {
        return true;
    }
    summary
        .split_whitespace()
        .map(|token| {
            token.trim_start_matches(['"', '\'', '`', '(', '[', '{', '<']).trim_end_matches([
                ')', ']', '}', '>', '"', '\'', '`', '.', ',', ':', ';', '!', '?',
            ])
        })
        .any(|token| !token.is_empty() && path_matches_file(token, file_path, cwd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_cache::tests::Fixture;
    use crate::claude_store::ClaudeStore;
    use crate::codex_store::CodexStore;
    use crate::provider::{HistoryProvider, ProviderId};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempest_core::config::PathResolver;

    const FILE: &str = "/ws/app/src/main.rs";

    fn user(text: &str, time: &str) -> Value {
        json!({"type": "user", "timestamp": time, "message": {"content": text}})
    }

    fn assistant(text: &str, time: Option<&str>, calls: &[Value]) -> Value {
        let mut content = vec![json!({"type": "text", "text": text})];
        content.extend(calls.iter().cloned());
        let mut record = json!({"type": "assistant", "message": {"content": content}});
        if let Some(time) = time {
            record["timestamp"] = json!(time);
        }
        record
    }

    fn edit(path: &str, old: &str, new: &str) -> Value {
        json!({"type": "tool_use", "name": "Edit", "input": {"file_path": path, "old_string": old, "new_string": new}})
    }

    fn write(path: &str, content: &str) -> Value {
        json!({"type": "tool_use", "name": "Write", "input": {"file_path": path, "content": content}})
    }

    fn aggregator(fixture: &Fixture) -> Aggregator {
        let resolver = PathResolver::default();
        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(ClaudeStore::new(
            fixture.claude_dir(),
            fixture.cache_file(),
            &resolver,
        )));
        aggregator.register(Box::new(CodexStore::new(
            fixture.dir.path().join("codex/sessions"),
            fixture.dir.path().join("data/codex-cache.json"),
            &resolver,
        )));
        aggregator
    }

    #[test]
    fn a_file_nobody_changed_has_no_context() {
        let fixture = Fixture::new();
        fixture.session(
            "-ws-app",
            "reads",
            &[
                user("Look at main", "2026-01-01T10:00:00Z"),
                assistant(
                    "Reading.",
                    None,
                    &[json!({"type": "tool_use", "name": "Read", "input": {"file_path": FILE}})],
                ),
                // A different file whose name merely contains this one's.
                assistant(
                    "Editing.",
                    None,
                    &[
                        edit("/ws/app/src/not_main.rs", "a", "b"),
                        edit("/ws/app/src/main.rs.bak", "a", "b"),
                    ],
                ),
            ],
        );
        let aggregator = aggregator(&fixture);
        assert_eq!(context_for_file(&aggregator, FILE, None), None);
        assert_eq!(timeline_for_file(&aggregator, FILE, None), None);
    }

    #[test]
    fn edits_and_writes_are_gathered_by_session() {
        let fixture = Fixture::new();
        let session = fixture.session(
            "-ws-app",
            "s1",
            &[
                user("Fix main", "2026-01-01T10:00:00Z"),
                assistant("Editing.", Some("2026-01-01T10:01:00Z"), &[edit(FILE, "old", "new")]),
                assistant(
                    "Rewriting.",
                    Some("2026-01-01T10:02:00Z"),
                    &[write("src/main.rs", "fn main() {}")],
                ),
                assistant(
                    "Elsewhere.",
                    Some("2026-01-01T10:03:00Z"),
                    &[edit("/ws/app/src/lib.rs", "x", "y")],
                ),
            ],
        );
        fixture.session(
            "-ws-other",
            "s2",
            &[
                user("Other", "2026-01-01T11:00:00Z"),
                assistant("Editing.", None, &[edit(FILE, "p", "q")]),
            ],
        );
        let aggregator = aggregator(&fixture);

        let context = context_for_file(&aggregator, FILE, None).unwrap();
        assert_eq!((context.sessions.len(), context.total_changes), (2, 3));
        let first = context.sessions.iter().find(|s| s.id == session).unwrap();
        assert_eq!(first.session_summary, "Fix main");
        assert_eq!(first.messages.len(), 4);
        let events: Vec<(usize, usize, &str, &str)> = first
            .file_changes
            .iter()
            .map(|e| {
                (e.message_index, e.tool_call_index, e.tool_name.as_str(), e.input_summary.as_str())
            })
            .collect();
        // The write gave a relative path: the file name is what matches.
        assert_eq!(events, [(1, 0, "Edit", FILE), (2, 0, "Write", "src/main.rs")]);
        assert_eq!(first.file_changes[0].timestamp.as_deref(), Some("2026-01-01T10:01:00Z"));

        // Within one workspace.
        let scoped = context_for_file(&aggregator, FILE, Some("/ws/app")).unwrap();
        assert_eq!((scoped.sessions.len(), scoped.total_changes), (1, 2));
    }

    #[test]
    fn the_files_agents_changed_are_picked_out_of_a_list() {
        let fixture = Fixture::new();
        fixture.session(
            "-ws-app",
            "s1",
            &[
                user("Fix main", "2026-01-01T10:00:00Z"),
                assistant(
                    "Editing.",
                    None,
                    &[
                        edit(FILE, "old", "new"),
                        write("/ws/app/src/lib.rs", "pub fn lib() {}"),
                        json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/ws/app/README.md"}}),
                    ],
                ),
            ],
        );
        fixture.session(
            "-ws-other",
            "s2",
            &[
                user("Other", "2026-01-01T11:00:00Z"),
                assistant("Editing.", None, &[edit("/ws/other/notes.txt", "p", "q")]),
            ],
        );
        let aggregator = aggregator(&fixture);
        let asked: Vec<String> = [
            FILE,
            "/ws/app/src/lib.rs",
            "/ws/app/README.md",
            "/ws/other/notes.txt",
            "/ws/app/x.rs",
        ]
        .map(str::to_owned)
        .into();
        let all = files_with_context(&aggregator, &asked, None);
        // Exactly the files `context_for_file` finds something for.
        for file in &asked {
            assert_eq!(
                all.contains(file),
                context_for_file(&aggregator, file, None).is_some(),
                "{file}"
            );
        }
        let mut sorted: Vec<&str> = all.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        assert_eq!(sorted, ["/ws/app/src/lib.rs", FILE, "/ws/other/notes.txt"]);
        // Within one workspace, another's sessions do not count.
        let scoped = files_with_context(&aggregator, &asked, Some("/ws/app"));
        assert_eq!(scoped.len(), 2);
        assert!(!scoped.contains("/ws/other/notes.txt"));
        assert!(files_with_context(&aggregator, &[], None).is_empty());
    }

    /// A provider without a record of what its sessions edited, as
    /// Codex, Pi and Antigravity are, that counts how often each of its
    /// sessions is read.
    struct Counting {
        sessions: Vec<(String, Vec<SessionMessage>)>,
        reads: Arc<AtomicUsize>,
    }

    impl HistoryProvider for Counting {
        fn id(&self) -> ProviderId {
            ProviderId::Codex
        }
        fn search_available(&self) -> bool {
            false
        }
        fn initialize(&self) {}
        fn sessions(&self, _: Scope, _: Option<&str>) -> Vec<SessionSummary> {
            let summary = |(file, _): &(String, Vec<SessionMessage>)| SessionSummary {
                file_path: file.clone(),
                first_prompt: "A prompt".to_owned(),
                created_at: None,
                modified_at: None,
                git_branch: None,
                cwd: None,
            };
            self.sessions.iter().map(summary).collect()
        }
        fn search(&self, _: &str, _: Scope, _: Option<&str>) -> Vec<SessionSummary> {
            Vec::new()
        }
        fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let found = self.sessions.iter().find(|(file, _)| file == session_file);
            found.map(|(_, messages)| messages.clone()).unwrap_or_default()
        }
        fn owns(&self, session_file: &str) -> bool {
            session_file.starts_with("/counting/")
        }
        fn sessions_touching_file(
            &self,
            _: &str,
            _: Scope,
            _: Option<&str>,
        ) -> Vec<SessionSummary> {
            panic!("a session is not read once for every file asked about")
        }
        fn refresh(&self) {}
        fn resume_id(&self, _: &str) -> Option<String> {
            None
        }
    }

    fn edits_of(paths: &[String]) -> Vec<SessionMessage> {
        let calls = paths
            .iter()
            .map(|path| ToolCallInfo {
                tool: "Edit".into(),
                summary: path.clone(),
                input: Some(json!({ "file_path": path }).to_string()),
                input_param_count: 1,
            })
            .collect();
        vec![SessionMessage {
            cwd: None,
            kind: "assistant".into(),
            text: "Editing.".into(),
            tool_calls: calls,
            timestamp: None,
        }]
    }

    #[test]
    fn a_long_list_of_files_reads_each_session_once() {
        let files: Vec<String> = (0..100).map(|n| format!("/ws/app/src/file{n}.rs")).collect();
        // Fifty sessions; between them they edited the first forty files.
        let sessions: Vec<(String, Vec<SessionMessage>)> = (0..50)
            .map(|n| (format!("/counting/s{n}.jsonl"), edits_of(&files[n % 40..n % 40 + 1])))
            .collect();
        let reads = Arc::new(AtomicUsize::new(0));
        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(Counting { sessions, reads: reads.clone() }));

        let found = files_with_context(&aggregator, &files, Some("/ws/app"));
        assert_eq!(found.len(), 40);
        assert!(found.contains(&files[0]) && found.contains(&files[39]));
        assert!(!found.contains(&files[40]));
        // Fifty sessions, read once each: not once for each of 100 files.
        assert_eq!(reads.load(Ordering::SeqCst), 50);

        // Once every file is accounted for, the rest are not read.
        reads.store(0, Ordering::SeqCst);
        let found = files_with_context(&aggregator, &files[..3], None);
        assert_eq!(found.len(), 3);
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        // And one file's context reads each session once too.
        reads.store(0, Ordering::SeqCst);
        let context = context_for_file(&aggregator, &files[0], None).unwrap();
        assert_eq!((context.sessions.len(), context.total_changes), (2, 2));
        assert_eq!(reads.load(Ordering::SeqCst), 50);
    }

    #[test]
    fn an_edit_is_credited_to_the_file_its_path_names() {
        let (api, ui) = ("/ws/app/src/api/mod.rs", "/ws/app/src/ui/mod.rs");
        let call = |input: Value, summary: &str| ToolCallInfo {
            tool: "Edit".into(),
            summary: summary.into(),
            input: Some(input.to_string()),
            input_param_count: 1,
        };
        // A full path is that file and no other, whatever the summary says.
        let full = call(json!({"file_path": api}), api);
        assert!(tool_call_matches_file(&full, api, None));
        assert!(!tool_call_matches_file(&full, ui, None));
        assert!(!tool_call_matches_file(&call(json!({"file_path": api}), "mod.rs"), ui, None));
        // So is a path from the workspace, or from further down.
        for relative in ["src/api/mod.rs", "./src/api/mod.rs", "api/mod.rs"] {
            let relative = call(json!({"path": relative}), "an edit");
            assert!(tool_call_matches_file(&relative, api, None));
            assert!(!tool_call_matches_file(&relative, ui, None));
        }
        // Not a path that merely ends the same way.
        assert!(!tool_call_matches_file(&call(json!({"path": "pi/mod.rs"}), ""), api, None));
        // A bare name says no more than that, and is matched as one.
        let bare = call(json!({"file_path": "mod.rs"}), "mod.rs");
        assert!(
            tool_call_matches_file(&bare, api, None) && tool_call_matches_file(&bare, ui, None)
        );
        // Without a path, the summary is gone by, the same way.
        let said = |summary: &str| call(json!({}), summary);
        assert!(tool_call_matches_file(&said("Updated src/api/mod.rs."), api, None));
        assert!(!tool_call_matches_file(&said("Updated src/api/mod.rs."), ui, None));
        assert!(tool_call_matches_file(&said("Updated (mod.rs)"), ui, None));

        // Where the agent ran is known: a relative path is of a file
        // there, and of no other that ends the same way.
        let cwd = Some("/ws/app");
        for relative in ["src/api/mod.rs", "./src/api/mod.rs", "src/ui/../api/mod.rs"] {
            let relative = call(json!({"path": relative}), "an edit");
            assert!(tool_call_matches_file(&relative, api, cwd));
            assert!(!tool_call_matches_file(&relative, ui, cwd));
        }
        assert!(!tool_call_matches_file(&call(json!({"path": "api/mod.rs"}), ""), api, cwd));
        assert!(tool_call_matches_file(
            &call(json!({"path": "api/mod.rs"}), ""),
            api,
            Some("/ws/app/src/")
        ));
        assert!(!tool_call_matches_file(&bare, api, cwd));
        assert!(tool_call_matches_file(&bare, "/ws/app/mod.rs", cwd));
        assert!(tool_call_matches_file(&said("Updated src/api/mod.rs."), api, cwd));
        assert!(!tool_call_matches_file(&said("Updated api/mod.rs."), api, cwd));
        // A full path is worked out too, but stays what it says.
        assert!(tool_call_matches_file(
            &call(json!({"file_path": "/ws/app/src/./api/mod.rs"}), ""),
            api,
            cwd
        ));
        assert!(!tool_call_matches_file(
            &call(json!({"file_path": "/ws/app/src/api/mod.rs"}), ""),
            ui,
            cwd
        ));
        // One that climbs above the root is no file.
        assert!(!tool_call_matches_file(
            &call(json!({"path": "../../../../mod.rs"}), ""),
            "/mod.rs",
            cwd
        ));

        // And so the marks beside a list of files.
        let mut aggregator = Aggregator::default();
        let sessions = vec![("/counting/s.jsonl".to_owned(), edits_of(&[api.to_owned()]))];
        aggregator.register(Box::new(Counting { sessions, reads: Arc::default() }));
        let asked = [api.to_owned(), ui.to_owned()];
        let found = files_with_context(&aggregator, &asked, None);
        assert_eq!(found, HashSet::from([api.to_owned()]));
        assert_eq!(context_for_file(&aggregator, ui, None), None);
    }

    #[test]
    fn the_timeline_orders_changes_and_says_what_each_did() {
        let fixture = Fixture::new();
        let long = "x".repeat(250);
        fixture.session(
            "-ws-app",
            "late",
            &[
                user("Second session", "2026-01-02T10:00:00Z"),
                assistant("No time on this one.", None, &[edit(FILE, "untimed", "edit")]),
                assistant(
                    "Two in one.",
                    Some("2026-01-02T10:05:00Z"),
                    &[
                        edit("/ws/app/src/lib.rs", "other", "file"),
                        edit(FILE, "c", "d"),
                        edit(FILE, "e", "f"),
                    ],
                ),
            ],
        );
        fixture.session(
            "-ws-app",
            "early",
            &[
                user("Earlier still", "2026-01-01T09:00:00Z"),
                user(&long, "2026-01-01T09:01:00Z"),
                assistant(
                    "Writing it.",
                    Some("2026-01-01T09:02:00+00:00"),
                    &[write(FILE, "fn main() {}")],
                ),
                user("Thanks", "2026-01-01T09:03:00Z"),
                user("Not shown", "2026-01-01T09:04:00Z"),
            ],
        );
        let aggregator = aggregator(&fixture);
        let timeline = timeline_for_file(&aggregator, FILE, Some("/ws/app")).unwrap();
        let details: Vec<&ChangeDetail> =
            timeline.changes.iter().map(|change| &change.detail).collect();
        assert_eq!(
            details,
            [
                &ChangeDetail::Write { full_content: "fn main() {}".into() },
                // Each edit keeps its own text, though the message holds two for the file.
                &ChangeDetail::Edit { old_string: "c".into(), new_string: "d".into() },
                &ChangeDetail::Edit { old_string: "e".into(), new_string: "f".into() },
                &ChangeDetail::Edit { old_string: "untimed".into(), new_string: "edit".into() },
            ]
        );
        let indices: Vec<usize> = timeline.changes.iter().map(|change| change.index).collect();
        assert_eq!(indices, [0, 1, 2, 3]);
        let ids: HashSet<&str> = timeline.changes.iter().map(|change| change.id.as_str()).collect();
        assert_eq!(ids.len(), 4, "every change has its own id");
        assert!(timeline.changes[0].session_id.ends_with("early.jsonl"));
        assert_eq!(timeline.changes[0].tool_name, "Write");

        // Two messages before and one after, the long one cut short.
        let context = &timeline.changes[0].conversation_context;
        let lines: Vec<&str> = context.split('\n').collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "You: Earlier still");
        assert_eq!(lines[1], format!("You: {}...", "x".repeat(200)));
        assert_eq!(lines[2], "Assistant: Writing it.");
        assert_eq!(lines[3], "You: Thanks");
    }

    #[test]
    fn every_provider_is_asked() {
        let fixture = Fixture::new();
        fixture.session(
            "-ws-app",
            "claude",
            &[
                user("Claude's turn", "2026-01-01T10:00:00Z"),
                assistant("Editing.", Some("2026-01-01T10:01:00Z"), &[edit(FILE, "a", "b")]),
            ],
        );
        let dir = fixture.dir.path().join("codex/sessions/2026/01/02");
        std::fs::create_dir_all(&dir).unwrap();
        let rollout = [
            json!({"type": "session_meta", "payload": {"id": "c1", "cwd": "/ws/app"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": "Codex's turn"}}),
            json!({"type": "response_item", "timestamp": "2026-01-02T10:00:00Z", "payload": {"type": "custom_tool_call", "name": "apply_patch",
                   "input": "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-b\n+c\n*** End Patch"}}),
        ];
        let lines: Vec<String> = rollout.iter().map(Value::to_string).collect();
        std::fs::write(dir.join("rollout-1-x.jsonl"), lines.join("\n")).unwrap();

        let aggregator = aggregator(&fixture);
        let context = context_for_file(&aggregator, FILE, Some("/ws/app")).unwrap();
        let mut summaries: Vec<&str> =
            context.sessions.iter().map(|s| s.session_summary.as_str()).collect();
        summaries.sort_unstable();
        assert_eq!(summaries, ["Claude's turn", "Codex's turn"]);
        let timeline = timeline_of(&context);
        assert_eq!(
            timeline.changes.iter().map(|change| &change.detail).collect::<Vec<_>>(),
            [
                &ChangeDetail::Edit { old_string: "a".into(), new_string: "b".into() },
                &ChangeDetail::Edit { old_string: "b\n".into(), new_string: "c\n".into() },
            ]
        );
    }

    #[test]
    fn a_relative_path_is_of_the_folder_the_session_ran_in() {
        let fixture = Fixture::new();
        // Claude, run in another checkout, edits `src/main.rs` there; its
        // folder is in its lines.
        let mut elsewhere = user("Claude elsewhere", "2026-01-01T10:00:00Z");
        elsewhere["cwd"] = json!("/ws/copy");
        fixture.session(
            "-ws-copy",
            "claude",
            &[elsewhere, assistant("Editing.", None, &[edit("src/main.rs", "a", "b")])],
        );
        let codex = |name: &str, cwd: &str, prompt: &str| {
            let dir = fixture.dir.path().join("codex/sessions/2026/01/02");
            std::fs::create_dir_all(&dir).unwrap();
            let rollout = [
                json!({"type": "session_meta", "payload": {"id": name, "cwd": cwd}}),
                json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": prompt}}),
                json!({"type": "response_item", "timestamp": "2026-01-02T10:00:00Z", "payload": {"type": "custom_tool_call", "name": "apply_patch",
                       "input": "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-b\n+c\n*** End Patch"}}),
            ];
            let lines: Vec<String> = rollout.iter().map(Value::to_string).collect();
            std::fs::write(dir.join(format!("rollout-{name}.jsonl")), lines.join("\n")).unwrap();
        };
        codex("c1", "/ws/app", "Codex here");
        codex("c2", "/ws/other", "Codex elsewhere");
        // A session begun elsewhere whose turn moves to /ws/app before the
        // patch: it is the folder of the turn that counts.
        let dir = fixture.dir.path().join("codex/sessions/2026/01/02");
        let moved = [
            json!({"type": "session_meta", "payload": {"id": "c3", "cwd": "/ws/start"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": "Codex moved"}}),
            json!({"type": "turn_context", "payload": {"cwd": "/ws/app/src", "model": "m"}}),
            json!({"type": "response_item", "timestamp": "2026-01-02T11:00:00Z", "payload": {"type": "custom_tool_call", "name": "apply_patch",
                   "input": "*** Begin Patch\n*** Update File: main.rs\n@@\n-c\n+d\n*** End Patch"}}),
        ];
        let lines: Vec<String> = moved.iter().map(Value::to_string).collect();
        std::fs::write(dir.join("rollout-c3.jsonl"), lines.join("\n")).unwrap();

        // Asked about every session: only the one that ran in /ws/app
        // changed /ws/app/src/main.rs, though all three name `src/main.rs`.
        let aggregator = aggregator(&fixture);
        let context = context_for_file(&aggregator, FILE, None).unwrap();
        let mut summaries: Vec<&str> =
            context.sessions.iter().map(|s| s.session_summary.as_str()).collect();
        summaries.sort_unstable();
        assert_eq!(summaries, ["Codex here", "Codex moved"]);
        let here = context.sessions.iter().find(|s| s.session_summary == "Codex here").unwrap();
        assert_eq!(here.cwd.as_deref(), Some("/ws/app"));
        let timeline = timeline_of(&context);
        assert!(
            timeline
                .changes
                .iter()
                .all(|change| !matches!(change.detail, ChangeDetail::Unknown { .. }))
        );
        let other = "/ws/other/src/main.rs";
        let copy = "/ws/copy/src/main.rs";
        let asked =
            [FILE.to_owned(), other.to_owned(), copy.to_owned(), "/ws/x/src/main.rs".into()];
        let found = files_with_context(&aggregator, &asked, None);
        assert_eq!(found, HashSet::from([FILE.to_owned(), other.to_owned(), copy.to_owned()]));
    }

    #[test]
    fn summaries_name_files_as_whole_words() {
        assert!(summary_matches_file(FILE, FILE, None));
        assert!(summary_matches_file("  src/main.rs ", FILE, None));
        assert!(summary_matches_file("Updated (main.rs), then tests.", FILE, None));
        assert!(summary_matches_file("wrote `src/main.rs`.", FILE, None));
        assert!(!summary_matches_file("not_main.rs", FILE, None));
        assert!(!summary_matches_file("main.rs.bak", FILE, None));
        assert!(!summary_matches_file("   ", FILE, None));
        let call = |input: Value| ToolCallInfo {
            tool: "Edit".into(),
            summary: "an edit".into(),
            input: Some(input.to_string()),
            input_param_count: 1,
        };
        assert!(tool_call_matches_file(&call(json!({"path": "main.rs"})), FILE, None));
        // A full path to another file of the same name is another file.
        assert!(!tool_call_matches_file(&call(json!({"path": "/elsewhere/main.rs"})), FILE, None));
        assert!(!tool_call_matches_file(
            &call(json!({"file_path": "/ws/app/src/lib.rs"})),
            FILE,
            None
        ));
        assert!(!tool_call_matches_file(&call(json!(["main.rs"])), FILE, None));
    }

    /// A provider whose first scan pauses on channels so a test can verify
    /// that other readers on the same `Aggregator` are never blocked.
    struct BlockingProvider {
        sessions: Vec<(String, Vec<SessionMessage>)>,
        entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl HistoryProvider for BlockingProvider {
        fn id(&self) -> ProviderId {
            ProviderId::Codex
        }
        fn search_available(&self) -> bool {
            false
        }
        fn initialize(&self) {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
            }
        }
        fn sessions(&self, _: Scope, _: Option<&str>) -> Vec<SessionSummary> {
            self.initialize();
            self.sessions
                .iter()
                .map(|(file, _)| SessionSummary {
                    file_path: file.clone(),
                    first_prompt: "Slow provider".to_owned(),
                    created_at: None,
                    modified_at: None,
                    git_branch: None,
                    cwd: Some("/ws/app".to_owned()),
                })
                .collect()
        }
        fn search(&self, _: &str, _: Scope, _: Option<&str>) -> Vec<SessionSummary> {
            Vec::new()
        }
        fn messages(&self, session_file: &str) -> Vec<SessionMessage> {
            self.sessions
                .iter()
                .find(|(file, _)| file == session_file)
                .map(|(_, messages)| messages.clone())
                .unwrap_or_default()
        }
        fn owns(&self, session_file: &str) -> bool {
            session_file.starts_with("/blocking/")
        }
        fn sessions_touching_file(
            &self,
            _: &str,
            _: Scope,
            _: Option<&str>,
        ) -> Vec<SessionSummary> {
            Vec::new()
        }
        fn refresh(&self) {}
        fn resume_id(&self, session_file: &str) -> Option<String> {
            Some(format!("resume:{session_file}"))
        }
    }

    #[test]
    fn readers_are_not_blocked_while_a_providers_first_scan_runs() {
        let fixture = Fixture::new();
        let claude_path = fixture.session(
            "-ws-app",
            "s1",
            &[
                user("Claude edit", "2026-01-01T10:00:00Z"),
                assistant("Editing.", None, &[edit(FILE, "a", "b")]),
            ],
        );
        let slow_file = "/ws/app/src/slow.rs".to_owned();
        let slow_session = "/blocking/s1.jsonl".to_owned();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let mut aggregator = Aggregator::default();
        aggregator.register(Box::new(ClaudeStore::new(
            fixture.claude_dir(),
            fixture.cache_file(),
            &PathResolver::default(),
        )));
        aggregator.register(Box::new(BlockingProvider {
            sessions: vec![(slow_session.clone(), edits_of(std::slice::from_ref(&slow_file)))],
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
        }));
        let aggregator = Arc::new(aggregator);

        let asked = vec![FILE.to_owned(), slow_file.clone()];
        let worker_agg = aggregator.clone();
        let worker_asked = asked.clone();
        let handle = std::thread::spawn(move || {
            files_with_context(&worker_agg, &worker_asked, Some("/ws/app"))
        });

        // Wait until `files_with_context` is inside the slow provider's first scan.
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("slow provider entered its first scan");

        // Concurrent readers on the aggregator must complete immediately while
        // the first scan is still blocked.
        let claude_sessions = aggregator
            .provider(ProviderId::Claude)
            .unwrap()
            .sessions(Scope::Project, Some("/ws/app"));
        assert_eq!(claude_sessions.len(), 1);
        assert_eq!(aggregator.messages(&claude_path).len(), 2);
        assert_eq!(aggregator.messages(&slow_session).len(), 1);
        assert_eq!(
            aggregator.provider(ProviderId::Codex).unwrap().resume_id(&slow_session).as_deref(),
            Some("resume:/blocking/s1.jsonl")
        );

        release_tx.send(()).unwrap();
        let found = handle.join().unwrap();
        assert_eq!(found, HashSet::from([FILE.to_owned(), slow_file]));
    }
}
