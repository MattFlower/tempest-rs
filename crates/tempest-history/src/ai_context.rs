//! What agents did to a file: the sessions that edited or wrote it, each
//! change they made, and the conversation around it. This is what the
//! VCS view's AI Context panel shows.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use tempest_core::time::parse_iso8601;

use crate::provider::{Aggregator, Scope, SessionMessage, ToolCallInfo};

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

/// The sessions that changed a file, from every provider. With a
/// workspace, only that workspace's sessions are looked at. `None` if no
/// session changed it.
pub fn context_for_file(
    aggregator: &mut Aggregator,
    file_path: &str,
    workspace: Option<&str>,
) -> Option<FileContext> {
    let scope = if workspace.is_some() { Scope::Project } else { Scope::All };
    let mut seen = HashSet::new();
    let mut matching = Vec::new();
    for provider in aggregator.providers() {
        for session in provider.sessions_touching_file(file_path, scope, workspace) {
            if seen.insert(session.file_path.clone()) {
                matching.push(session);
            }
        }
    }
    let sessions: Vec<SessionContext> = matching
        .into_iter()
        .filter_map(|summary| {
            let messages = aggregator.messages(&summary.file_path);
            let file_changes = file_changes(&summary.file_path, &messages, file_path);
            let has_changes = !file_changes.is_empty();
            has_changes.then_some(SessionContext {
                id: summary.file_path,
                session_summary: summary.first_prompt,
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
/// would find something for, without building it. Each session is read
/// once however many of the files it changed.
pub fn files_with_context(
    aggregator: &mut Aggregator,
    file_paths: &[String],
    workspace: Option<&str>,
) -> HashSet<String> {
    let scope = if workspace.is_some() { Scope::Project } else { Scope::All };
    // By session, the files it is said to have touched.
    let mut by_session: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for file_path in file_paths {
        for provider in aggregator.providers() {
            for session in provider.sessions_touching_file(file_path, scope, workspace) {
                let files = by_session.entry(session.file_path).or_default();
                if !files.contains(&file_path) {
                    files.push(file_path);
                }
            }
        }
    }
    let mut found = HashSet::new();
    for (session, files) in by_session {
        if files.iter().all(|file| found.contains(*file)) {
            continue;
        }
        let messages = aggregator.messages(&session);
        for file in files {
            if !found.contains(file) && !file_changes(&session, &messages, file).is_empty() {
                found.insert(file.clone());
            }
        }
    }
    found
}

/// Every change to a file, oldest first.
pub fn timeline_for_file(
    aggregator: &mut Aggregator,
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
                    detail: change_detail(&session.messages, event, &context.file_path),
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
) -> Vec<FileChangeEvent> {
    let mut events = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        if message.kind != "assistant" {
            continue;
        }
        for (tool_call_index, call) in message.tool_calls.iter().enumerate() {
            if is_edit_tool(&call.tool) && tool_call_matches_file(call, file_path) {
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
) -> ChangeDetail {
    let Some(message) = messages.get(event.message_index) else {
        return ChangeDetail::Unknown { summary: "No message found".to_owned() };
    };
    let fits = |call: &&ToolCallInfo| {
        call.tool == event.tool_name && tool_call_matches_file(call, file_path)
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

/// The same path, or the same file name: agents do not always give the
/// path the way it is asked about here.
fn path_matches_file(candidate: &str, file_path: &str) -> bool {
    candidate == file_path || base_name(candidate) == base_name(file_path)
}

fn tool_call_matches_file(call: &ToolCallInfo, file_path: &str) -> bool {
    let input_path =
        call.input.as_deref().and_then(|input| serde_json::from_str::<Value>(input).ok()).and_then(
            |input| {
                let path = input.get("file_path").and_then(Value::as_str);
                path.or_else(|| input.get("path").and_then(Value::as_str)).map(str::to_owned)
            },
        );
    if input_path.is_some_and(|path| path_matches_file(&path, file_path)) {
        return true;
    }
    summary_matches_file(&call.summary, file_path)
}

/// Whether a summary names the file, as a whole or as one of its words.
fn summary_matches_file(summary: &str, file_path: &str) -> bool {
    let summary = summary.trim();
    if summary.is_empty() {
        return false;
    }
    if path_matches_file(summary, file_path) {
        return true;
    }
    summary
        .split_whitespace()
        .map(|token| {
            token.trim_start_matches(['"', '\'', '`', '(', '[', '{', '<']).trim_end_matches([
                ')', ']', '}', '>', '"', '\'', '`', '.', ',', ':', ';', '!', '?',
            ])
        })
        .any(|token| !token.is_empty() && path_matches_file(token, file_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_cache::tests::Fixture;
    use crate::claude_store::ClaudeStore;
    use crate::codex_store::CodexStore;
    use serde_json::json;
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
        let mut aggregator = aggregator(&fixture);
        assert_eq!(context_for_file(&mut aggregator, FILE, None), None);
        assert_eq!(timeline_for_file(&mut aggregator, FILE, None), None);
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
        let mut aggregator = aggregator(&fixture);

        let context = context_for_file(&mut aggregator, FILE, None).unwrap();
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
        let scoped = context_for_file(&mut aggregator, FILE, Some("/ws/app")).unwrap();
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
        let mut aggregator = aggregator(&fixture);
        let asked: Vec<String> = [
            FILE,
            "/ws/app/src/lib.rs",
            "/ws/app/README.md",
            "/ws/other/notes.txt",
            "/ws/app/x.rs",
        ]
        .map(str::to_owned)
        .into();
        let all = files_with_context(&mut aggregator, &asked, None);
        // Exactly the files `context_for_file` finds something for.
        for file in &asked {
            assert_eq!(
                all.contains(file),
                context_for_file(&mut aggregator, file, None).is_some(),
                "{file}"
            );
        }
        let mut sorted: Vec<&str> = all.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        assert_eq!(sorted, ["/ws/app/src/lib.rs", FILE, "/ws/other/notes.txt"]);
        // Within one workspace, another's sessions do not count.
        let scoped = files_with_context(&mut aggregator, &asked, Some("/ws/app"));
        assert_eq!(scoped.len(), 2);
        assert!(!scoped.contains("/ws/other/notes.txt"));
        assert!(files_with_context(&mut aggregator, &[], None).is_empty());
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
        let mut aggregator = aggregator(&fixture);
        let timeline = timeline_for_file(&mut aggregator, FILE, Some("/ws/app")).unwrap();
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

        let mut aggregator = aggregator(&fixture);
        let context = context_for_file(&mut aggregator, FILE, Some("/ws/app")).unwrap();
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
    fn summaries_name_files_as_whole_words() {
        assert!(summary_matches_file(FILE, FILE));
        assert!(summary_matches_file("  src/main.rs ", FILE));
        assert!(summary_matches_file("Updated (main.rs), then tests.", FILE));
        assert!(summary_matches_file("wrote `src/main.rs`.", FILE));
        assert!(!summary_matches_file("not_main.rs", FILE));
        assert!(!summary_matches_file("main.rs.bak", FILE));
        assert!(!summary_matches_file("   ", FILE));
        let call = |input: Value| ToolCallInfo {
            tool: "Edit".into(),
            summary: "an edit".into(),
            input: Some(input.to_string()),
            input_param_count: 1,
        };
        assert!(tool_call_matches_file(&call(json!({"path": "/elsewhere/main.rs"})), FILE));
        assert!(!tool_call_matches_file(&call(json!({"file_path": "/ws/app/src/lib.rs"})), FILE));
        assert!(!tool_call_matches_file(&call(json!(["main.rs"])), FILE));
    }
}
