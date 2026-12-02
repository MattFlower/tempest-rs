//! Claude Code's session files: one JSON record per line.

use std::path::Path;

use serde_json::{Map, Value};

use crate::message::{
    MessageKind, ParsedMessage, ToolCall, pretty_input, searchable_text, string_field,
};
use crate::stream::{self, Budget};

/// Records that are bookkeeping, not conversation.
const SKIP_TYPES: [&str; 3] = ["queue-operation", "progress", "file-history-snapshot"];

/// Read one line. `None` for a blank or malformed line, a record that is
/// bookkeeping, or a kind of record this does not know.
pub fn parse_line(line: &str) -> Option<ParsedMessage> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let object = value.as_object()?;
    let kind = object.get("type")?.as_str()?;
    if SKIP_TYPES.contains(&kind) {
        return None;
    }
    let (kind, text_content, tool_calls) = match kind {
        "user" => (MessageKind::User, user_content(object), Vec::new()),
        "assistant" => {
            let (text, tool_calls) = assistant_content(object);
            (MessageKind::Assistant, text, tool_calls)
        }
        "system" => (MessageKind::System, string_field(object, "content"), Vec::new()),
        _ => return None,
    };
    let searchable_text = match kind {
        MessageKind::System => None,
        _ => searchable_text(text_content.as_deref(), &tool_calls),
    };
    Some(ParsedMessage {
        kind,
        uuid: string_field(object, "uuid"),
        timestamp: string_field(object, "timestamp"),
        session_id: string_field(object, "sessionId"),
        git_branch: string_field(object, "gitBranch"),
        cwd: string_field(object, "cwd"),
        text_content,
        tool_calls,
        searchable_text,
    })
}

/// Read every message in the text of a session file.
pub fn parse_text(text: &str) -> Vec<ParsedMessage> {
    text.lines().filter_map(parse_line).collect()
}

/// Read every message in a session file. Bytes that are not UTF-8 are
/// replaced, so one bad character does not lose the session. The file is
/// read a line at a time, as far as [`Budget::WHOLE`] goes.
pub fn parse_file(path: &Path) -> std::io::Result<Vec<ParsedMessage>> {
    parse_file_within(path, Budget::WHOLE)
}

/// [`parse_file`] within another budget.
pub fn parse_file_within(path: &Path, budget: Budget) -> std::io::Result<Vec<ParsedMessage>> {
    stream::collect_file(path, budget, parse_line)
}

/// The one thing worth showing about a tool call.
pub fn tool_summary(name: &str, input: &Map<String, Value>) -> String {
    let key = match name {
        "Bash" => Some("command"),
        "Read" | "Edit" | "Write" => Some("file_path"),
        "Grep" | "Glob" => Some("pattern"),
        "Skill" => Some("skill"),
        "Agent" => Some("description"),
        "TaskCreate" => Some("subject"),
        "TaskUpdate" => Some("taskId"),
        _ => None,
    };
    if let Some(text) = key.and_then(|key| input.get(key)).and_then(Value::as_str) {
        return text.to_owned();
    }
    // Nothing better: the tool's name and what it was given.
    let mut keys: Vec<&str> = input.keys().map(String::as_str).collect();
    keys.sort_unstable();
    format!("{name} {}", keys.join(" "))
}

fn user_content(object: &Map<String, Value>) -> Option<String> {
    string_field(object.get("message")?.as_object()?, "content")
}

fn assistant_content(object: &Map<String, Value>) -> (Option<String>, Vec<ToolCall>) {
    let blocks = object
        .get("message")
        .and_then(Value::as_object)
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array);
    let Some(blocks) = blocks else {
        return (None, Vec::new());
    };
    let mut text_parts: Vec<&str> = Vec::new();
    let mut tool_calls = Vec::new();
    let empty = Map::new();
    for block in blocks.iter().filter_map(Value::as_object) {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    text_parts.push(text);
                }
            }
            Some("tool_use") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("Unknown");
                let input = block.get("input").and_then(Value::as_object).unwrap_or(&empty);
                tool_calls.push(ToolCall {
                    name: name.to_owned(),
                    input_summary: tool_summary(name, input),
                    full_input: pretty_input(input),
                    input_param_count: input.len(),
                });
            }
            _ => {}
        }
    }
    ((!text_parts.is_empty()).then(|| text_parts.join("\n")), tool_calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Option<ParsedMessage> {
        parse_line(&value.to_string())
    }

    fn input(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn what_is_not_a_message_is_skipped() {
        for line in ["", "   \t ", "{not json", "\"text\"", "42", "null", "[1, 2]"] {
            assert_eq!(parse_line(line), None, "{line:?}");
        }
        assert_eq!(parse(json!({"uuid": "x"})), None, "no type");
        assert_eq!(parse(json!({"type": 7})), None, "type is not a string");
        for kind in ["queue-operation", "progress", "file-history-snapshot", "summary"] {
            assert_eq!(parse(json!({"type": kind, "uuid": "x"})), None, "{kind}");
        }
    }

    #[test]
    fn user_messages_carry_their_text() {
        let message =
            parse(json!({"type": "user", "message": {"content": "Fix the bug"}})).unwrap();
        assert_eq!(message.kind, MessageKind::User);
        assert_eq!(message.text_content.as_deref(), Some("Fix the bug"));
        assert_eq!(message.searchable_text.as_deref(), Some("Fix the bug"));
        assert!(message.tool_calls.is_empty());

        // A missing or oddly shaped message has no text, and is still a message.
        for value in [
            json!({"type": "user"}),
            json!({"type": "user", "message": "text"}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}}),
        ] {
            let message = parse(value).unwrap();
            assert_eq!((message.text_content, message.searchable_text), (None, None));
        }
        // Text that looks like markup is text all the same.
        let xml = parse(
            json!({"type": "user", "message": {"content": "<command-name>/x</command-name>"}}),
        );
        assert_eq!(xml.unwrap().text_content.as_deref(), Some("<command-name>/x</command-name>"));
    }

    #[test]
    fn assistant_messages_carry_text_and_tool_calls() {
        let message = parse(json!({
            "type": "assistant",
            "message": {"content": [
                {"type": "text", "text": "Let me look."},
                "not a block",
                {"type": "text", "text": ""},
                {"type": "tool_use", "name": "Bash", "input": {"command": "ls -la", "timeout": 5}},
                {"type": "text", "text": "Done."},
                {"type": "tool_use", "input": {"zeta": {"b": 1, "a": [{"d": 1, "c": 2}]}, "alpha": true}},
                {"type": "tool_use", "name": "Read"},
                {"type": "thinking", "thinking": "hm"},
            ]},
        }))
        .unwrap();
        assert_eq!(message.kind, MessageKind::Assistant);
        assert_eq!(message.text_content.as_deref(), Some("Let me look.\nDone."));
        let calls = &message.tool_calls;
        assert_eq!(calls.len(), 3);
        assert_eq!((calls[0].name.as_str(), calls[0].input_summary.as_str()), ("Bash", "ls -la"));
        assert_eq!(calls[0].input_param_count, 2);
        assert_eq!(
            calls[0].full_input.as_deref(),
            Some("{\n  \"command\": \"ls -la\",\n  \"timeout\": 5\n}")
        );
        // No name: "Unknown". Keys are sorted at every depth.
        assert_eq!(
            (calls[1].name.as_str(), calls[1].input_summary.as_str()),
            ("Unknown", "Unknown alpha zeta")
        );
        assert_eq!(
            calls[1].full_input.as_deref(),
            Some(
                "{\n  \"alpha\": true,\n  \"zeta\": {\n    \"a\": [\n      {\n        \"c\": 2,\n        \"d\": 1\n      }\n    ],\n    \"b\": 1\n  }\n}"
            )
        );
        // No input: an empty one.
        assert_eq!((calls[2].input_summary.as_str(), calls[2].input_param_count), ("Read ", 0));
        assert_eq!(calls[2].full_input.as_deref(), Some("{}"));
        assert_eq!(
            message.searchable_text.as_deref(),
            Some("Let me look.\nDone. Bash ls -la Unknown Unknown alpha zeta Read Read ")
        );

        for value in [
            json!({"type": "assistant"}),
            json!({"type": "assistant", "message": {"content": "text"}}),
            json!({"type": "assistant", "message": {"content": []}}),
        ] {
            let message = parse(value).unwrap();
            assert_eq!((message.text_content, message.searchable_text), (None, None));
            assert!(message.tool_calls.is_empty());
        }
    }

    #[test]
    fn system_messages_are_not_searched() {
        let message = parse(json!({"type": "system", "content": "Compacted"})).unwrap();
        assert_eq!(message.kind, MessageKind::System);
        assert_eq!(message.text_content.as_deref(), Some("Compacted"));
        assert_eq!(message.searchable_text, None);
        assert_eq!(parse(json!({"type": "system", "content": 3})).unwrap().text_content, None);
    }

    #[test]
    fn metadata_comes_from_the_record() {
        let message = parse(json!({
            "type": "user",
            "uuid": "u-1",
            "timestamp": "2026-01-02T03:04:05Z",
            "sessionId": "s-1",
            "gitBranch": "main",
            "message": {"content": "hi"},
        }))
        .unwrap();
        assert_eq!(message.uuid.as_deref(), Some("u-1"));
        assert_eq!(message.timestamp.as_deref(), Some("2026-01-02T03:04:05Z"));
        assert_eq!(message.session_id.as_deref(), Some("s-1"));
        assert_eq!(message.git_branch.as_deref(), Some("main"));
        // Fields of the wrong type are left out.
        let odd = parse(
            json!({"type": "user", "uuid": 1, "timestamp": true, "sessionId": [], "gitBranch": {}}),
        );
        let odd = odd.unwrap();
        assert_eq!(
            (odd.uuid, odd.timestamp, odd.session_id, odd.git_branch),
            (None, None, None, None)
        );
    }

    #[test]
    fn tool_summaries_show_what_matters() {
        let summary = |name: &str, value: Value| tool_summary(name, &input(value));
        assert_eq!(summary("Bash", json!({"command": "npm test"})), "npm test");
        assert_eq!(summary("Read", json!({"file_path": "/a.ts"})), "/a.ts");
        assert_eq!(summary("Edit", json!({"file_path": "/b.ts", "old_string": "x"})), "/b.ts");
        assert_eq!(summary("Write", json!({"file_path": "/c.ts", "content": "x"})), "/c.ts");
        assert_eq!(summary("Grep", json!({"pattern": "TODO"})), "TODO");
        assert_eq!(summary("Glob", json!({"pattern": "**/*.rs"})), "**/*.rs");
        assert_eq!(summary("Skill", json!({"skill": "commit"})), "commit");
        assert_eq!(summary("Agent", json!({"description": "Explore", "prompt": "…"})), "Explore");
        assert_eq!(summary("TaskCreate", json!({"subject": "Fix it"})), "Fix it");
        assert_eq!(summary("TaskUpdate", json!({"taskId": "7", "status": "done"})), "7");
        // Anything else: the name and the keys, sorted.
        assert_eq!(summary("WebFetch", json!({"url": "u", "prompt": "p"})), "WebFetch prompt url");
        assert_eq!(summary("Bash", json!({"description": "d"})), "Bash description");
        assert_eq!(summary("Read", json!({"file_path": 42})), "Read file_path");
        assert_eq!(summary("Mystery", json!({})), "Mystery ");
    }

    #[test]
    fn files_are_read_line_by_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let lines = [
            json!({"type": "user", "uuid": "1", "message": {"content": "Hello"}}).to_string(),
            String::new(),
            "{broken".to_owned(),
            json!({"type": "progress"}).to_string(),
            json!({"type": "assistant", "uuid": "2", "message": {"content": [
                {"type": "text", "text": "Hi"},
                {"type": "tool_use", "name": "Read", "input": {"file_path": "/x"}},
            ]}})
            .to_string(),
            json!({"type": "system", "uuid": "3", "content": "note"}).to_string(),
            "   ".to_owned(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let messages = parse_file(&path).unwrap();
        let kinds: Vec<&str> = messages.iter().map(|message| message.kind.as_str()).collect();
        assert_eq!(kinds, ["user", "assistant", "system"]);
        assert_eq!(messages[1].tool_calls[0].input_summary, "/x");

        std::fs::write(&path, "\n\n  \n").unwrap();
        assert!(parse_file(&path).unwrap().is_empty());
        assert!(parse_file(&dir.path().join("missing.jsonl")).is_err());
    }

    #[test]
    fn a_file_over_the_budget_is_read_as_far_as_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let user = |text: &str| json!({"type": "user", "message": {"content": text}}).to_string();
        let long = user(&"x".repeat(500));
        let lines = [user("one"), long, user("two"), user("three")];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let texts = |budget| -> Vec<String> {
            parse_file_within(&path, budget)
                .unwrap()
                .into_iter()
                .filter_map(|message| message.text_content)
                .collect()
        };
        // Under the budget, all of it; the long line is passed over.
        assert_eq!(texts(Budget { bytes: 10_000, line: 200 }), ["one", "two", "three"]);
        // Over it, the lines that fit.
        let fits = (lines[0].len() + lines[1].len() + lines[2].len() + 3) as u64;
        assert_eq!(texts(Budget { bytes: fits + 5, line: 200 }), ["one", "two"]);
        assert_eq!(parse_file(&path).unwrap().len(), 4);
    }
}
