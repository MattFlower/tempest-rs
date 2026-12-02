//! Pi's session files: one JSON record per line, the first a header
//! that says where the session ran.
//!
//! Messages come out in the same shape as Claude's, with tool names
//! spelled as Claude spells them.

use std::path::Path;

use serde_json::{Map, Value};

use crate::message::{
    MessageKind, ParsedMessage, ToolCall, pretty_input, searchable_text, string_field,
};
use crate::stream::{self, Budget};

/// What a session's first record says about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionHeader {
    pub cwd: Option<String>,
    pub timestamp: Option<String>,
    pub id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Message(ParsedMessage),
    Header(SessionHeader),
}

/// Read one line. `None` for anything that is neither a user or
/// assistant message nor the header: tool results, other records, noise.
pub fn parse_line(line: &str) -> Option<Parsed> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let object = value.as_object()?;
    match object.get("type")?.as_str()? {
        "session" => Some(Parsed::Header(SessionHeader {
            cwd: string_field(object, "cwd"),
            timestamp: string_field(object, "timestamp"),
            id: string_field(object, "id"),
        })),
        "message" => {
            let inner = object.get("message")?.as_object()?;
            let kind = match inner.get("role")?.as_str()? {
                "user" => MessageKind::User,
                "assistant" => MessageKind::Assistant,
                _ => return None,
            };
            let (text_content, tool_calls) = content(inner);
            let searchable_text = searchable_text(text_content.as_deref(), &tool_calls);
            Some(Parsed::Message(ParsedMessage {
                kind,
                uuid: string_field(object, "id"),
                timestamp: string_field(object, "timestamp"),
                session_id: None,
                git_branch: None,
                cwd: None,
                text_content,
                tool_calls,
                searchable_text,
            }))
        }
        _ => None,
    }
}

/// Every message in the text of a session file.
pub fn parse_text(text: &str) -> Vec<ParsedMessage> {
    text.lines().filter_map(message_of).collect()
}

/// Every message in a session file, read a line at a time as far as
/// [`Budget::WHOLE`] goes.
pub fn parse_file(path: &Path) -> std::io::Result<Vec<ParsedMessage>> {
    parse_file_within(path, Budget::WHOLE)
}

/// [`parse_file`] within another budget.
pub fn parse_file_within(path: &Path, budget: Budget) -> std::io::Result<Vec<ParsedMessage>> {
    stream::collect_file(path, budget, message_of)
}

fn message_of(line: &str) -> Option<ParsedMessage> {
    match parse_line(line)? {
        Parsed::Message(message) => Some(message),
        Parsed::Header(_) => None,
    }
}

/// The session header, if this line is one.
pub fn parse_session_header(line: &str) -> Option<SessionHeader> {
    match parse_line(line)? {
        Parsed::Header(header) => Some(header),
        Parsed::Message(_) => None,
    }
}

/// The one thing worth showing about a tool call, by Pi's own tool and
/// argument names.
pub fn tool_summary(name: &str, input: &Map<String, Value>) -> String {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let found = match name {
        "bash" => text("command"),
        "read" | "edit" | "write" => text("path").or(text("file_path")),
        _ => None,
    };
    match found {
        Some(found) => found.to_owned(),
        None => {
            let mut keys: Vec<&str> = input.keys().map(String::as_str).collect();
            keys.sort_unstable();
            format!("{name} {}", keys.join(" "))
        }
    }
}

/// A Pi tool's name as Claude would call it: capitalized.
pub fn normalize_tool_name(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A message's text and tool calls: a string, or a list of blocks.
fn content(inner: &Map<String, Value>) -> (Option<String>, Vec<ToolCall>) {
    let blocks = match inner.get("content") {
        Some(Value::String(text)) => return (Some(text.clone()), Vec::new()),
        Some(Value::Array(blocks)) => blocks,
        _ => return (None, Vec::new()),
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
            Some("toolCall") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("unknown");
                let input = block.get("arguments").and_then(Value::as_object).unwrap_or(&empty);
                tool_calls.push(ToolCall {
                    name: normalize_tool_name(name),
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

    fn parse(value: Value) -> Option<Parsed> {
        parse_line(&value.to_string())
    }

    fn message_of(value: Value) -> ParsedMessage {
        match parse(value) {
            Some(Parsed::Message(message)) => message,
            other => panic!("not a message: {other:?}"),
        }
    }

    #[test]
    fn the_header_says_where_the_session_ran() {
        let line = json!({"type": "session", "id": "s1", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/ws/app"});
        let header = parse_session_header(&line.to_string()).unwrap();
        assert_eq!(
            header,
            SessionHeader {
                cwd: Some("/ws/app".into()),
                timestamp: Some("2026-01-01T00:00:00Z".into()),
                id: Some("s1".into()),
            }
        );
        assert_eq!(
            parse_session_header(&json!({"type": "session", "cwd": 3}).to_string()),
            Some(SessionHeader::default())
        );
        let message = json!({"type": "message", "message": {"role": "user", "content": "hi"}});
        assert_eq!(parse_session_header(&message.to_string()), None);
    }

    #[test]
    fn messages_carry_text_and_tool_calls() {
        let user = message_of(json!({
            "type": "message", "id": "m1", "timestamp": "2026-01-01T00:00:01Z",
            "message": {"role": "user", "content": "Fix the bug"},
        }));
        assert_eq!(user.kind, MessageKind::User);
        assert_eq!(user.text_content.as_deref(), Some("Fix the bug"));
        assert_eq!(
            (user.uuid.as_deref(), user.timestamp.as_deref()),
            (Some("m1"), Some("2026-01-01T00:00:01Z"))
        );

        let assistant = message_of(json!({
            "type": "message",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": "Looking."},
                {"type": "thinking", "thinking": "hm"},
                {"type": "text", "text": ""},
                {"type": "toolCall", "name": "bash", "arguments": {"command": "ls", "timeout": 5}},
                {"type": "toolCall", "name": "edit", "arguments": {"path": "/a.rs", "oldText": "x", "newText": "y"}},
                {"type": "toolCall", "arguments": "not an object"},
                {"type": "text", "text": "Done."},
                7,
            ]},
        }));
        assert_eq!(assistant.kind, MessageKind::Assistant);
        assert_eq!(assistant.text_content.as_deref(), Some("Looking.\nDone."));
        let calls: Vec<(&str, &str, usize)> = assistant
            .tool_calls
            .iter()
            .map(|call| (call.name.as_str(), call.input_summary.as_str(), call.input_param_count))
            .collect();
        assert_eq!(calls, [("Bash", "ls", 2), ("Edit", "/a.rs", 3), ("Unknown", "unknown ", 0)]);
        assert_eq!(
            assistant.tool_calls[1].full_input.as_deref(),
            Some("{\n  \"newText\": \"y\",\n  \"oldText\": \"x\",\n  \"path\": \"/a.rs\"\n}")
        );
        assert_eq!(
            assistant.searchable_text.as_deref(),
            Some("Looking.\nDone. Bash ls Edit /a.rs Unknown unknown ")
        );
    }

    #[test]
    fn what_is_not_conversation_is_skipped() {
        for value in [
            json!({"type": "message", "message": {"role": "toolResult", "content": "x"}}),
            json!({"type": "message", "message": {"role": "system", "content": "x"}}),
            json!({"type": "message", "message": {"content": "x"}}),
            json!({"type": "message", "message": "text"}),
            json!({"type": "model_change"}),
            json!({"role": "user"}),
            json!("text"),
        ] {
            assert_eq!(parse(value.clone()), None, "{value}");
        }
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("{broken"), None);
        // A message with nothing to say is still a message.
        let empty =
            message_of(json!({"type": "message", "message": {"role": "user", "content": 5}}));
        assert_eq!((empty.text_content, empty.searchable_text), (None, None));
    }

    #[test]
    fn tool_names_and_summaries() {
        let input = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(tool_summary("bash", &input(json!({"command": "npm test"}))), "npm test");
        assert_eq!(tool_summary("read", &input(json!({"path": "/r.rs"}))), "/r.rs");
        assert_eq!(
            tool_summary("write", &input(json!({"file_path": "/w.rs", "content": "x"}))),
            "/w.rs"
        );
        assert_eq!(tool_summary("edit", &input(json!({"edits": []}))), "edit edits");
        assert_eq!(
            tool_summary("grep", &input(json!({"pattern": "x", "glob": "*.rs"}))),
            "grep glob pattern"
        );
        assert_eq!(normalize_tool_name("bash"), "Bash");
        assert_eq!(normalize_tool_name("multiEdit"), "MultiEdit");
        assert_eq!(normalize_tool_name(""), "");
    }

    #[test]
    fn files_are_read_line_by_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let lines = [
            json!({"type": "session", "cwd": "/ws"}).to_string(),
            json!({"type": "message", "message": {"role": "user", "content": "Hello"}}).to_string(),
            "{broken".to_owned(),
            json!({"type": "message", "message": {"role": "toolResult", "content": "x"}}).to_string(),
            json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": "Hi"}]}}).to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let kinds: Vec<&str> = parse_file(&path).unwrap().iter().map(|m| m.kind.as_str()).collect();
        assert_eq!(kinds, ["user", "assistant"]);
        assert!(parse_file(&dir.path().join("missing.jsonl")).is_err());
    }

    #[test]
    fn a_file_over_the_budget_is_read_as_far_as_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let user = |text: &str| {
            json!({"type": "message", "message": {"role": "user", "content": text}}).to_string()
        };
        let lines = [user("one"), user(&"x".repeat(500)), user("two"), user("three")];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let budget = Budget {
            bytes: (lines[0].len() + lines[1].len() + lines[2].len() + 4) as u64,
            line: 200,
        };
        let texts: Vec<String> = parse_file_within(&path, budget)
            .unwrap()
            .into_iter()
            .filter_map(|message| message.text_content)
            .collect();
        assert_eq!(texts, ["one", "two"]);
    }
}
