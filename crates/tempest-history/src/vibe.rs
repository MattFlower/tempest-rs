//! Mistral Vibe's session logs on disk:
//!
//! - Vibe 3.x unified harness: `<vibe_home>/logs/session/unified/<uuid>/`
//!   containing `meta.json`, optional `listing-summary.json`, `generations/*/checkpoint.json`,
//!   and `journal/*.jsonl`.
//! - Vibe 2.x legacy layout: `<vibe_home>/logs/session/session_<ts>_<id>/`
//!   containing `meta.json` and `messages.jsonl`.
//!
//! Messages are normalized into the same [`ParsedMessage`] shape Claude, Codex,
//! Pi, and Antigravity use.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::message::{
    MessageKind, ParsedMessage, ToolCall, pretty_input, searchable_text, string_field,
};
use crate::stream::{self, Budget};

/// Session metadata extracted from `meta.json` (and `listing-summary.json` when present).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VibeSessionMeta {
    pub session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    pub created_at: Option<String>,
    pub modified_at: Option<String>,
}

/// Read session metadata from a Vibe session directory (`meta.json` and, for
/// Vibe 3.x unified sessions, `listing-summary.json`).
pub fn read_session_meta(session_dir: &Path) -> VibeSessionMeta {
    let mut meta = VibeSessionMeta::default();

    if let Ok(text) = std::fs::read_to_string(session_dir.join("meta.json"))
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
    {
        meta.session_id = string_field(&obj, "session_id");
        meta.parent_session_id = string_field(&obj, "parent_session_id");
        meta.git_branch = string_field(&obj, "git_branch");
        meta.title = string_field(&obj, "title");
        meta.first_prompt = string_field(&obj, "first_prompt_preview");
        meta.created_at = string_field(&obj, "start_time");
        meta.modified_at =
            string_field(&obj, "end_time").or_else(|| string_field(&obj, "bumped_at"));
        meta.cwd = obj
            .get("environment")
            .and_then(Value::as_object)
            .and_then(|env| string_field(env, "working_directory"))
            .or_else(|| string_field(&obj, "origin_directory"));
    }

    if let Ok(text) = std::fs::read_to_string(session_dir.join("listing-summary.json"))
        && let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text)
        && let Some(entry) = root.get("entry").and_then(Value::as_object)
    {
        if meta.session_id.is_none() {
            meta.session_id = string_field(entry, "session_id");
        }
        if let Some(session) = entry.get("session").and_then(Value::as_object) {
            if meta.parent_session_id.is_none() {
                meta.parent_session_id = string_field(session, "parentSessionId");
            }
            if meta.title.is_none() {
                meta.title = string_field(session, "title");
            }
            if meta.first_prompt.is_none() {
                meta.first_prompt = string_field(session, "preview");
            }
        }
        if let Some(md) = entry.get("metadata").and_then(Value::as_object)
            && meta.cwd.is_none()
        {
            meta.cwd = string_field(md, "cwd").or_else(|| string_field(md, "origin_cwd"));
        }
    }

    meta
}

/// Normalize a Mistral Vibe tool name into the Claude-style names expected by
/// the history viewer and file-edit detector.
pub fn normalize_tool_name(name: &str) -> String {
    match name {
        "bash" | "git_bash" | "powershell" => "Bash".to_owned(),
        "read_file" => "Read".to_owned(),
        "write_file" => "Write".to_owned(),
        "edit" | "search_replace" => "Edit".to_owned(),
        "grep" => "Grep".to_owned(),
        "web_fetch" => "WebFetch".to_owned(),
        "web_search" => "WebSearch".to_owned(),
        "todo" => "TodoWrite".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

/// One-line summary of a Vibe tool call from its raw tool name and input map.
pub fn tool_summary(name: &str, input: &Map<String, Value>) -> String {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let found = match name {
        "bash" | "git_bash" | "powershell" => text("command"),
        "read_file" | "write_file" | "edit" | "search_replace" => {
            text("path").or_else(|| text("file_path"))
        }
        "grep" => text("pattern"),
        "web_fetch" => text("url"),
        "web_search" => text("query"),
        _ => None,
    };
    match found {
        Some(found) => found.to_owned(),
        None => {
            let mut keys: Vec<&str> = input.keys().map(String::as_str).collect();
            keys.sort_unstable();
            if keys.is_empty() { name.to_owned() } else { format!("{name} {}", keys.join(" ")) }
        }
    }
}

/// Parse a chat-style message object (`role`, `content`, optional `tool_calls`).
pub fn parse_message_object(obj: &Map<String, Value>) -> Option<ParsedMessage> {
    let kind = match obj.get("role")?.as_str()? {
        "user" => MessageKind::User,
        "assistant" => MessageKind::Assistant,
        _ => return None,
    };

    let mut texts = Vec::new();
    let mut tool_calls = Vec::new();

    match obj.get("content") {
        Some(Value::String(s)) if !s.trim().is_empty() => texts.push(s.clone()),
        Some(Value::Array(items)) => {
            for item in items {
                let Some(block) = item.as_object() else {
                    continue;
                };
                match block.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            texts.push(text.to_owned());
                        }
                    }
                    Some("tool_use") | Some("tool_call") => {
                        if let Some(call) = parse_tool_call_block(block) {
                            tool_calls.push(call);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(block) = call.as_object()
                && let Some(parsed) = parse_tool_call_block(block)
            {
                tool_calls.push(parsed);
            }
        }
    }

    let text_content = (!texts.is_empty()).then(|| texts.join("\n"));
    if text_content.is_none() && tool_calls.is_empty() {
        return None;
    }

    let searchable_text = searchable_text(text_content.as_deref(), &tool_calls);
    Some(ParsedMessage {
        kind,
        uuid: string_field(obj, "id").or_else(|| string_field(obj, "message_id")),
        timestamp: string_field(obj, "timestamp").or_else(|| string_field(obj, "created_at")),
        session_id: string_field(obj, "session_id"),
        git_branch: None,
        cwd: None,
        text_content,
        tool_calls,
        searchable_text,
    })
}

fn parse_tool_call_block(block: &Map<String, Value>) -> Option<ToolCall> {
    let (raw_name, raw_args) = if let Some(func) = block.get("function").and_then(Value::as_object)
    {
        (func.get("name")?.as_str()?, func.get("arguments"))
    } else {
        (block.get("name")?.as_str()?, block.get("input").or_else(|| block.get("arguments")))
    };
    let input_map: Map<String, Value> = match raw_args {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    };
    let input_summary = tool_summary(raw_name, &input_map);
    let input_param_count = input_map.len();
    let full_input = (!input_map.is_empty()).then(|| pretty_input(&input_map)).flatten();
    Some(ToolCall {
        name: normalize_tool_name(raw_name),
        input_summary,
        full_input,
        input_param_count,
    })
}

/// Parse one line from a legacy `messages.jsonl` transcript.
pub fn parse_legacy_line(line: &str) -> Option<ParsedMessage> {
    let Value::Object(obj) = serde_json::from_str::<Value>(line.trim()).ok()? else {
        return None;
    };
    parse_message_object(&obj)
}

/// Parse one line from a unified `journal/*.jsonl` segment for user prompts
/// recorded before or after the latest checkpoint.
fn parse_journal_line(line: &str) -> Option<ParsedMessage> {
    let Value::Object(obj) = serde_json::from_str::<Value>(line.trim()).ok()? else {
        return None;
    };
    let record_type = obj.get("type").and_then(Value::as_str)?;
    let payload = obj.get("payload").and_then(Value::as_object)?;
    match record_type {
        "command_reserved"
            if payload.get("method").and_then(Value::as_str) == Some("turn/start") =>
        {
            let params = payload.get("params").and_then(Value::as_object)?;
            let mut texts = Vec::new();
            match params.get("message") {
                Some(Value::String(s)) if !s.trim().is_empty() => texts.push(s.clone()),
                Some(Value::Array(items)) => {
                    for item in items {
                        if let Some(t) = item.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            texts.push(t.to_owned());
                        }
                    }
                }
                _ => {}
            }
            if texts.is_empty() {
                return None;
            }
            let text = texts.join("\n");
            let searchable_text = searchable_text(Some(&text), &[]);
            Some(ParsedMessage {
                kind: MessageKind::User,
                uuid: string_field(params, "clientUserMessageId"),
                timestamp: None,
                session_id: string_field(params, "sessionId"),
                git_branch: None,
                cwd: None,
                text_content: Some(text),
                tool_calls: Vec::new(),
                searchable_text,
            })
        }
        _ => None,
    }
}

/// Parse messages from either a session directory (unified or legacy) or a
/// direct `messages.jsonl` file path.
pub fn parse_session_path(path: &Path) -> Vec<ParsedMessage> {
    if path.is_file() {
        return stream::collect_file(path, Budget::WHOLE, parse_legacy_line).unwrap_or_default();
    }
    if !path.is_dir() {
        return Vec::new();
    }

    // Legacy layout: `<dir>/messages.jsonl`.
    let legacy = path.join("messages.jsonl");
    if legacy.is_file() {
        return stream::collect_file(&legacy, Budget::WHOLE, parse_legacy_line).unwrap_or_default();
    }

    // Unified layout: read the newest generation's `checkpoint.json` first.
    let mut messages = read_latest_checkpoint_messages(path);
    if messages.is_empty() {
        messages = read_journal_messages(path);
    }
    messages
}

fn read_latest_checkpoint_messages(session_dir: &Path) -> Vec<ParsedMessage> {
    let generations_dir = session_dir.join("generations");
    let Ok(entries) = std::fs::read_dir(&generations_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> =
        entries.flatten().map(|entry| entry.path()).filter(|path| path.is_dir()).collect();
    dirs.sort();
    for dir in dirs.into_iter().rev() {
        let checkpoint = dir.join("checkpoint.json");
        let Ok(text) = std::fs::read_to_string(&checkpoint) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(raw_messages) =
            value.get("context").and_then(|c| c.get("messages")).and_then(Value::as_array)
        else {
            continue;
        };
        let parsed: Vec<ParsedMessage> = raw_messages
            .iter()
            .filter_map(|m| m.as_object().and_then(parse_message_object))
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    Vec::new()
}

fn read_journal_messages(session_dir: &Path) -> Vec<ParsedMessage> {
    let journal_dir = session_dir.join("journal");
    let Ok(entries) = std::fs::read_dir(&journal_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for file in files {
        if let Ok(mut part) = stream::collect_file(&file, Budget::WHOLE, parse_journal_line) {
            out.append(&mut part);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_legacy_messages_and_normalizes_tools() {
        let dir = tempfile::tempdir().unwrap();
        let meta = json!({
            "session_id": "abc-123",
            "parent_session_id": null,
            "start_time": "2026-12-19T10:00:00Z",
            "end_time": "2026-12-19T10:05:00Z",
            "git_branch": "feat/vibe",
            "environment": { "working_directory": "/ws/app" },
            "title": "Fix bug"
        });
        std::fs::write(dir.path().join("meta.json"), meta.to_string()).unwrap();
        let messages = [
            json!({ "role": "user", "content": "Please fix main.rs" }).to_string(),
            json!({
                "role": "assistant",
                "content": "Editing main.rs now.",
                "tool_calls": [{
                    "function": {
                        "name": "edit",
                        "arguments": "{\"path\":\"src/main.rs\",\"old_string\":\"a\",\"new_string\":\"b\"}"
                    }
                }]
            })
            .to_string(),
        ]
        .join("\n");
        std::fs::write(dir.path().join("messages.jsonl"), messages).unwrap();

        let parsed_meta = read_session_meta(dir.path());
        assert_eq!(parsed_meta.session_id.as_deref(), Some("abc-123"));
        assert_eq!(parsed_meta.cwd.as_deref(), Some("/ws/app"));
        assert_eq!(parsed_meta.git_branch.as_deref(), Some("feat/vibe"));

        let parsed = parse_session_path(dir.path());
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].kind, MessageKind::User);
        assert_eq!(parsed[0].text_content.as_deref(), Some("Please fix main.rs"));
        assert_eq!(parsed[1].kind, MessageKind::Assistant);
        assert_eq!(parsed[1].tool_calls.len(), 1);
        assert_eq!(parsed[1].tool_calls[0].name, "Edit");
        assert_eq!(parsed[1].tool_calls[0].input_summary, "src/main.rs");
    }

    #[test]
    fn parses_unified_checkpoint_and_falls_back_to_journal() {
        let dir = tempfile::tempdir().unwrap();
        let gen0 = dir.path().join("generations/0000000000000000");
        let journal = dir.path().join("journal");
        std::fs::create_dir_all(&gen0).unwrap();
        std::fs::create_dir_all(&journal).unwrap();
        std::fs::write(
            gen0.join("checkpoint.json"),
            json!({ "context": { "messages": [] } }).to_string(),
        )
        .unwrap();
        std::fs::write(
            journal.join("0000000000000001.jsonl"),
            json!({
                "type": "command_reserved",
                "payload": {
                    "method": "turn/start",
                    "params": {
                        "clientUserMessageId": "m1",
                        "sessionId": "s1",
                        "message": [{ "type": "text", "text": "hello from journal" }]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let from_journal = parse_session_path(dir.path());
        assert_eq!(from_journal.len(), 1);
        assert_eq!(from_journal[0].text_content.as_deref(), Some("hello from journal"));

        // Newer generation checkpoint takes precedence once populated.
        let gen1 = dir.path().join("generations/0000000000000001");
        std::fs::create_dir_all(&gen1).unwrap();
        std::fs::write(
            gen1.join("checkpoint.json"),
            json!({
                "context": {
                    "messages": [
                        { "role": "user", "content": "hello from checkpoint" },
                        { "role": "assistant", "content": "hi there" }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let from_checkpoint = parse_session_path(dir.path());
        assert_eq!(from_checkpoint.len(), 2);
        assert_eq!(from_checkpoint[0].text_content.as_deref(), Some("hello from checkpoint"));
        assert_eq!(from_checkpoint[1].text_content.as_deref(), Some("hi there"));
    }
}
