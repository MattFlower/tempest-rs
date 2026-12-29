//! Codex's session rollouts: one JSON record per line, in
//! `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<uuid>.jsonl`, which newer
//! versions compress in place to `.jsonl.zst`.
//!
//! Messages come out in the same shape as Claude's, with tool names
//! spelled as Claude spells them (`shell` is `Bash`, `apply_patch` is
//! `Edit`) so that what reads them need not know which agent it was.

use std::io::{BufReader, Read};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::message::{
    MessageKind, ParsedMessage, ToolCall, pretty_input, searchable_text, string_field,
};
use crate::stream::{self, Budget, ZstdFrames};

const PLAIN_SUFFIX: &str = ".jsonl";
const ZSTD_SUFFIX: &str = ".jsonl.zst";

/// A ripgrep glob for rollouts, compressed or not.
pub const ROLLOUT_GLOB: &str = "rollout-*.jsonl*";

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn is_compressed_rollout(path: &str) -> bool {
    path.ends_with(ZSTD_SUFFIX)
}

/// Whether a file name or path is a rollout's.
pub fn is_rollout_file(path: &str) -> bool {
    let name = file_name(path);
    name.starts_with("rollout-") && (name.ends_with(PLAIN_SUFFIX) || name.ends_with(ZSTD_SUFFIX))
}

/// The file name without `.jsonl` or `.jsonl.zst`.
pub fn rollout_stem(path: &str) -> &str {
    let name = file_name(path);
    name.strip_suffix(ZSTD_SUFFIX).or_else(|| name.strip_suffix(PLAIN_SUFFIX)).unwrap_or(name)
}

/// A rollout's text, decompressed as it is read if need be. Fails at
/// once if a compressed rollout is not zstd.
pub fn open_rollout(path: &Path) -> std::io::Result<Box<dyn Read + Send>> {
    let file = std::fs::File::open(path)?;
    Ok(if is_compressed_rollout(&path.to_string_lossy()) {
        Box::new(ZstdFrames::new(BufReader::new(file))?)
    } else {
        Box::new(file)
    })
}

/// The text of a compressed rollout.
pub(crate) fn open_compressed(bytes: Vec<u8>) -> std::io::Result<Box<dyn Read + Send>> {
    Ok(Box::new(ZstdFrames::new(BufReader::new(std::io::Cursor::new(bytes)))?))
}

/// The first `limit` bytes of a rollout's text, cut at a line end.
pub fn read_rollout_head(path: &Path, limit: u64) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    open_rollout(path)?.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 == limit
        && let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n')
    {
        bytes.truncate(end);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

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

fn message(
    kind: MessageKind,
    uuid: Option<String>,
    timestamp: Option<String>,
    text_content: Option<String>,
    tool_calls: Vec<ToolCall>,
) -> ParsedMessage {
    let searchable_text = searchable_text(text_content.as_deref(), &tool_calls);
    ParsedMessage {
        kind,
        uuid,
        timestamp,
        session_id: None,
        git_branch: None,
        cwd: None,
        text_content,
        tool_calls,
        searchable_text,
    }
}

/// Read one line of a rollout. `None` for anything that is neither a
/// message nor the session's header: reasoning, events, noise.
pub fn parse_line(line: &str) -> Option<Parsed> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let object = value.as_object()?;
    let envelope = object.get("type")?.as_str()?;
    let payload = object.get("payload").and_then(Value::as_object);
    if envelope == "session_meta" {
        // The fields are in the record itself or under "payload".
        let source = payload.unwrap_or(object);
        return Some(Parsed::Header(SessionHeader {
            cwd: string_field(source, "cwd"),
            timestamp: string_field(object, "timestamp")
                .or_else(|| string_field(source, "timestamp")),
            id: string_field(source, "id"),
        }));
    }
    if envelope != "response_item" {
        return None;
    }
    let timestamp = string_field(object, "timestamp");
    let item = object.get("item").and_then(Value::as_object).or(payload)?;
    let item_type = item.get("type")?.as_str()?;

    // A tool call becomes an assistant message of its own. Built-in tools
    // are `function_call`; the harness's, such as apply_patch, are
    // `custom_tool_call`.
    if item_type == "function_call" || item_type == "custom_tool_call" {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("unknown");
        let raw = item.get(if item_type == "function_call" { "arguments" } else { "input" });
        let input = tool_input(raw);
        let uuid = string_field(item, "id").or_else(|| string_field(item, "call_id"));
        // One apply_patch can edit several files: one Edit call for each.
        let patched = (name == "apply_patch")
            .then(|| input.get("input").and_then(Value::as_str))
            .flatten()
            .and_then(apply_patch_tool_calls);
        let tool_calls = patched.unwrap_or_else(|| vec![generic_tool_call(name, &input)]);
        return Some(Parsed::Message(message(
            MessageKind::Assistant,
            uuid,
            timestamp,
            None,
            tool_calls,
        )));
    }
    if item_type != "message" {
        return None;
    }
    let kind = match item.get("role").and_then(Value::as_str) {
        Some("user") => MessageKind::User,
        Some("assistant") => MessageKind::Assistant,
        _ => return None,
    };
    Some(Parsed::Message(message(
        kind,
        string_field(item, "id"),
        timestamp,
        message_text(item),
        Vec::new(),
    )))
}

/// Every message in the text of a rollout.
pub fn parse_text(text: &str) -> Vec<ParsedMessage> {
    text.lines().filter_map(messages()).collect()
}

/// Every message in a rollout file, read a line at a time as far as
/// [`Budget::WHOLE`] goes.
pub fn parse_file(path: &Path) -> std::io::Result<Vec<ParsedMessage>> {
    parse_file_within(path, Budget::WHOLE)
}

/// [`parse_file`] within another budget.
pub fn parse_file_within(path: &Path, budget: Budget) -> std::io::Result<Vec<ParsedMessage>> {
    stream::collect(open_rollout(path)?, budget, messages())
}

/// What makes the messages of a rollout's lines, read in order: each
/// is given the folder of the turn it is in, which a turn's context can
/// change from the one the session started in.
fn messages() -> impl FnMut(&str) -> Option<ParsedMessage> {
    let mut cwd: Option<String> = None;
    move |line| {
        if line.contains("\"turn_context\"")
            && let Some(turn) = turn_cwd(line)
        {
            cwd = Some(turn);
            return None;
        }
        match parse_line(line)? {
            Parsed::Message(mut message) => {
                message.cwd = cwd.clone();
                Some(message)
            }
            Parsed::Header(header) => {
                if cwd.is_none() {
                    cwd = header.cwd;
                }
                None
            }
        }
    }
}

/// The folder a `turn_context` record says the turn runs in.
fn turn_cwd(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    if value.get("type")?.as_str()? != "turn_context" {
        return None;
    }
    let payload = value.get("payload").unwrap_or(&value);
    payload.get("cwd")?.as_str().map(str::to_owned)
}

/// The session header, if this line is one.
pub fn parse_session_header(line: &str) -> Option<SessionHeader> {
    match parse_line(line)? {
        Parsed::Header(header) => Some(header),
        Parsed::Message(_) => None,
    }
}

/// The one thing worth showing about a tool call, by Codex's own tool
/// and argument names.
pub fn tool_summary(name: &str, input: &Map<String, Value>) -> String {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let found = match name {
        "shell" => match input.get("command") {
            Some(Value::Array(parts)) => Some(
                parts
                    .iter()
                    .map(|part| match part {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Some(Value::String(command)) => Some(command.clone()),
            _ => None,
        },
        "read_file" | "view" => text("path").or(text("file_path")).map(str::to_owned),
        "write_file" | "apply_patch" | "edit" => {
            text("path").or(text("file_path")).map(str::to_owned).or_else(|| {
                let patch = text("input")?;
                patch_path(patch)
                    .or_else(|| patch.split('\n').find(|line| !line.trim().is_empty()))
                    .map(str::to_owned)
            })
        }
        _ => None,
    };
    found.unwrap_or_else(|| {
        let mut keys: Vec<&str> = input.keys().map(String::as_str).collect();
        keys.sort_unstable();
        format!("{name} {}", keys.join(" "))
    })
}

/// A Codex tool's name as Claude would call it.
pub fn normalize_tool_name(name: &str) -> String {
    match name {
        "shell" => "Bash".to_owned(),
        "read_file" | "view" => "Read".to_owned(),
        "write_file" => "Write".to_owned(),
        "apply_patch" | "edit" => "Edit".to_owned(),
        _ => {
            let mut chars = name.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

fn generic_tool_call(name: &str, input: &Map<String, Value>) -> ToolCall {
    ToolCall {
        name: normalize_tool_name(name),
        input_summary: tool_summary(name, input),
        full_input: pretty_input(input),
        input_param_count: input.len(),
    }
}

/// One file's part of an apply_patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchSection {
    pub op: PatchOp,
    pub file_path: String,
    pub old_string: String,
    pub new_string: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchOp {
    Add,
    Update,
    Delete,
}

/// The op and path of a `*** Add File: path` line.
fn file_header(line: &str) -> Option<(PatchOp, &str)> {
    let rest = line.trim().strip_prefix("*** ")?;
    let (op, path) = rest.split_once(" File: ")?;
    let op = match op {
        "Add" => PatchOp::Add,
        "Update" => PatchOp::Update,
        "Delete" => PatchOp::Delete,
        _ => return None,
    };
    (!path.is_empty()).then_some((op, path))
}

fn patch_path(patch: &str) -> Option<&str> {
    patch.split('\n').find_map(|line| file_header(line).map(|(_, path)| path))
}

/// Split an apply_patch into its files:
///
/// ```text
/// *** Begin Patch
/// *** Update File: path/to/file
/// @@ hunk header
/// -removed line
/// +added line
///  context line
/// *** Add File: new/file
/// +added
/// *** Delete File: old/file
/// *** End Patch
/// ```
///
/// Removed lines make up the old text, added lines the new, and context
/// lines both. A file's hunks run together, which loses where each one
/// was but is enough to show what changed.
pub fn parse_apply_patch(patch: &str) -> Vec<PatchSection> {
    let mut sections: Vec<PatchSection> = Vec::new();
    for raw in patch.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed == "*** Begin Patch" || trimmed == "*** End Patch" {
            continue;
        }
        if let Some((op, path)) = file_header(line) {
            sections.push(PatchSection {
                op,
                file_path: path.trim().to_owned(),
                old_string: String::new(),
                new_string: String::new(),
            });
            continue;
        }
        let Some(current) = sections.last_mut() else {
            continue;
        };
        // Hunk headers say where, not what.
        if line.starts_with("@@") {
            continue;
        }
        let push = |text: &mut String, line: &str| {
            text.push_str(&line[1..]);
            text.push('\n');
        };
        match (current.op, line.chars().next()) {
            (PatchOp::Delete | PatchOp::Update, Some('-')) => push(&mut current.old_string, line),
            (PatchOp::Add | PatchOp::Update, Some('+')) => push(&mut current.new_string, line),
            (PatchOp::Update, Some(' ')) => {
                push(&mut current.old_string, line);
                push(&mut current.new_string, line);
            }
            _ => {}
        }
    }
    sections.retain(|section| !section.file_path.is_empty());
    sections
}

/// An apply_patch as one Edit call per file, each with Claude's
/// `file_path`, `old_string` and `new_string`. `None` if no file is named.
pub fn apply_patch_tool_calls(patch: &str) -> Option<Vec<ToolCall>> {
    let sections = parse_apply_patch(patch);
    if sections.is_empty() {
        return None;
    }
    Some(
        sections
            .into_iter()
            .map(|section| {
                let input = json!({
                    "file_path": section.file_path,
                    "old_string": section.old_string,
                    "new_string": section.new_string,
                });
                let input = input.as_object().cloned().unwrap_or_default();
                ToolCall {
                    name: "Edit".to_owned(),
                    input_summary: section.file_path,
                    full_input: pretty_input(&input),
                    input_param_count: input.len(),
                }
            })
            .collect(),
    )
}

/// A tool call's arguments: an object, or a string holding one, or (for
/// the likes of apply_patch) a string that is the input itself.
fn tool_input(raw: Option<&Value>) -> Map<String, Value> {
    match raw {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(object)) => object,
            _ => json!({"input": text}).as_object().cloned().unwrap_or_default(),
        },
        _ => Map::new(),
    }
}

/// A message's text: a string, or the text blocks of a list.
fn message_text(item: &Map<String, Value>) -> Option<String> {
    match item.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(Value::as_object)
                .filter(|block| {
                    // Reasoning blocks are encrypted; only text is kept.
                    matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("text" | "input_text" | "output_text")
                    )
                })
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .filter(|text| !text.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A zstd-compressed rollout: a header (id `abc`, cwd `/ws/app`) and
    /// one user message, "Compressed hello".
    pub(crate) const COMPRESSED: &[u8] = &[
        0x28, 0xb5, 0x2f, 0xfd, 0x04, 0x68, 0xe5, 0x04, 0x00, 0xa2, 0x8a, 0x20, 0x19, 0x50, 0xb5,
        0x0e, 0xc3, 0x46, 0x83, 0xdf, 0xd2, 0x9d, 0x81, 0x68, 0x28, 0x1d, 0x3b, 0xcf, 0xf5, 0xda,
        0xed, 0xea, 0x1d, 0x72, 0x66, 0xca, 0xcd, 0x1a, 0xc0, 0xb6, 0x35, 0xdb, 0x2b, 0x45, 0xf1,
        0x14, 0x44, 0xdc, 0xcd, 0x95, 0x9d, 0x35, 0x39, 0xbc, 0xfb, 0xc5, 0xf8, 0x3a, 0xd7, 0xb2,
        0x54, 0x32, 0xf0, 0x97, 0xf2, 0xa5, 0xb5, 0xe2, 0xb6, 0xa8, 0x5a, 0xdd, 0x9d, 0xa5, 0xd8,
        0xcd, 0x73, 0xf2, 0x95, 0x0e, 0x37, 0xad, 0xb6, 0xb9, 0x02, 0xb6, 0x2f, 0xc8, 0x83, 0xc7,
        0x83, 0xc6, 0x53, 0x8a, 0x27, 0x10, 0x4f, 0x40, 0x88, 0x47, 0x1c, 0xde, 0xce, 0x78, 0x9b,
        0xa7, 0xbc, 0x77, 0xdb, 0xad, 0x8d, 0x43, 0x5f, 0xc3, 0x05, 0xdd, 0x1d, 0x7a, 0xe2, 0xe1,
        0x23, 0x79, 0x0d, 0x3e, 0x8a, 0x95, 0xca, 0xa2, 0xbd, 0x7b, 0xbc, 0x3c, 0x1d, 0x5a, 0x65,
        0x37, 0xf7, 0xe1, 0xd9, 0x66, 0xf7, 0x5a, 0x08, 0x00, 0x2a, 0xe2, 0x3b, 0xad, 0xa3, 0x87,
        0x20, 0x68, 0x86, 0x2f, 0x5a, 0x04, 0x66, 0xf0, 0xef, 0x32, 0x54, 0x81, 0x07, 0x65, 0x0f,
        0x53, 0xf8, 0x9a, 0xc6,
    ];

    fn parse(value: Value) -> Option<Parsed> {
        parse_line(&value.to_string())
    }

    fn message_of(value: Value) -> ParsedMessage {
        match parse(value) {
            Some(Parsed::Message(message)) => message,
            other => panic!("not a message: {other:?}"),
        }
    }

    fn input(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn the_header_is_read_from_either_layout() {
        let flat = json!({"type": "session_meta", "id": "abc", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/ws"});
        let header = parse_session_header(&flat.to_string()).unwrap();
        assert_eq!(
            (header.id.as_deref(), header.timestamp.as_deref(), header.cwd.as_deref()),
            (Some("abc"), Some("2026-01-01T00:00:00Z"), Some("/ws"))
        );
        let nested = json!({"type": "session_meta", "payload": {"id": "def", "cwd": "/x", "timestamp": "inner"}});
        let header = parse_session_header(&nested.to_string()).unwrap();
        assert_eq!(
            (header.id.as_deref(), header.timestamp.as_deref(), header.cwd.as_deref()),
            (Some("def"), Some("inner"), Some("/x"))
        );
        let user = json!({"type": "response_item", "item": {"type": "message", "role": "user", "content": "hi"}});
        assert_eq!(parse_session_header(&user.to_string()), None);
    }

    #[test]
    fn messages_carry_their_text() {
        let user = message_of(json!({
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:01Z",
            "item": {"type": "message", "role": "user", "id": "m1", "content": "Fix the bug"},
        }));
        assert_eq!(user.kind, MessageKind::User);
        assert_eq!(user.text_content.as_deref(), Some("Fix the bug"));
        assert_eq!(user.uuid.as_deref(), Some("m1"));
        assert_eq!(user.timestamp.as_deref(), Some("2026-01-01T00:00:01Z"));
        assert_eq!(user.searchable_text.as_deref(), Some("Fix the bug"));

        // The item may sit under "payload", and its text in blocks.
        let assistant = message_of(json!({
            "type": "response_item",
            "payload": {"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": "Looking."},
                {"type": "reasoning", "text": "secret"},
                {"type": "text", "text": ""},
                {"type": "input_text", "text": "Done."},
                "stray",
            ]},
        }));
        assert_eq!(assistant.kind, MessageKind::Assistant);
        assert_eq!(assistant.text_content.as_deref(), Some("Looking.\nDone."));
    }

    #[test]
    fn what_is_not_conversation_is_skipped() {
        for value in [
            json!({"type": "event_msg", "payload": {"type": "token_count"}}),
            json!({"type": "response_item", "item": {"type": "reasoning", "summary": []}}),
            json!({"type": "response_item", "item": {"type": "function_call_output", "output": "x"}}),
            json!({"type": "response_item", "item": {"type": "message", "role": "developer", "content": "x"}}),
            json!({"type": "response_item"}),
            json!({"type": "response_item", "item": {"role": "user"}}),
            json!({"kind": "none"}),
            json!([1]),
        ] {
            assert_eq!(parse(value.clone()), None, "{value}");
        }
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("{broken"), None);
    }

    #[test]
    fn tool_calls_are_named_as_claude_names_them() {
        let shell = message_of(json!({
            "type": "response_item",
            "timestamp": "t",
            "item": {"type": "function_call", "name": "shell", "call_id": "c1",
                     "arguments": "{\"command\": [\"bash\", \"-lc\", \"ls\"], \"workdir\": \"/ws\"}"},
        }));
        assert_eq!(shell.kind, MessageKind::Assistant);
        assert_eq!(shell.uuid.as_deref(), Some("c1"));
        assert_eq!(shell.text_content, None);
        let call = &shell.tool_calls[0];
        assert_eq!((call.name.as_str(), call.input_summary.as_str()), ("Bash", "bash -lc ls"));
        assert_eq!(call.input_param_count, 2);
        assert!(call.full_input.as_deref().unwrap().starts_with("{\n  \"command\": ["));
        assert_eq!(shell.searchable_text.as_deref(), Some("Bash bash -lc ls"));

        assert_eq!(normalize_tool_name("apply_patch"), "Edit");
        assert_eq!(normalize_tool_name("edit"), "Edit");
        assert_eq!(normalize_tool_name("read_file"), "Read");
        assert_eq!(normalize_tool_name("view"), "Read");
        assert_eq!(normalize_tool_name("write_file"), "Write");
        assert_eq!(normalize_tool_name("update_plan"), "Update_plan");
        assert_eq!(normalize_tool_name(""), "");

        // Arguments given as an object, and a call with none.
        let read = message_of(json!({
            "type": "response_item",
            "item": {"type": "function_call", "name": "read_file", "id": "f1", "arguments": {"path": "/a.rs"}},
        }));
        assert_eq!(read.uuid.as_deref(), Some("f1"));
        assert_eq!(
            (read.tool_calls[0].name.as_str(), read.tool_calls[0].input_summary.as_str()),
            ("Read", "/a.rs")
        );
        let bare = message_of(json!({"type": "response_item", "item": {"type": "function_call"}}));
        assert_eq!(
            (bare.tool_calls[0].name.as_str(), bare.tool_calls[0].input_summary.as_str()),
            ("Unknown", "unknown ")
        );
    }

    #[test]
    fn tool_summaries_show_what_matters() {
        let summary = |name: &str, value: Value| tool_summary(name, &input(value));
        assert_eq!(summary("shell", json!({"command": "npm test"})), "npm test");
        assert_eq!(summary("shell", json!({"command": ["git", "status"]})), "git status");
        assert_eq!(summary("shell", json!({"cmd": "x"})), "shell cmd");
        assert_eq!(summary("view", json!({"file_path": "/v.rs"})), "/v.rs");
        assert_eq!(summary("write_file", json!({"path": "/w.rs", "content": "x"})), "/w.rs");
        assert_eq!(
            summary(
                "apply_patch",
                json!({"input": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n"})
            ),
            "src/a.rs"
        );
        assert_eq!(
            summary("apply_patch", json!({"input": "\n  \nnot a patch\nmore"})),
            "not a patch"
        );
        assert_eq!(summary("mystery", json!({"b": 1, "a": 2})), "mystery a b");
    }

    #[test]
    fn a_patch_becomes_an_edit_for_each_file() {
        let patch = "*** Begin Patch\r\n*** Update File: src/a.rs\r\n@@ fn main\r\n context\r\n-old line\r\n+new line\r\n+another\r\nunmarked\r\n*** Add File: src/new.rs\n+fn new() {}\n ignored\n*** Delete File: src/gone.rs\n-fn gone() {}\n+ignored\n*** End Patch\n";
        let sections = parse_apply_patch(patch);
        assert_eq!(sections.len(), 3);
        assert_eq!(
            sections[0],
            PatchSection {
                op: PatchOp::Update,
                file_path: "src/a.rs".into(),
                old_string: "context\nold line\n".into(),
                new_string: "context\nnew line\nanother\n".into(),
            }
        );
        assert_eq!(
            (sections[1].op, sections[1].old_string.as_str(), sections[1].new_string.as_str()),
            (PatchOp::Add, "", "fn new() {}\n")
        );
        assert_eq!(
            (sections[2].op, sections[2].old_string.as_str(), sections[2].new_string.as_str()),
            (PatchOp::Delete, "fn gone() {}\n", "")
        );
        assert!(parse_apply_patch("just text\n+added\n").is_empty());
        assert_eq!(apply_patch_tool_calls("nothing here"), None);

        // In a transcript: one Edit call per file, in Claude's shape.
        let message = message_of(json!({
            "type": "response_item",
            "payload": {"type": "custom_tool_call", "name": "apply_patch", "call_id": "p1", "input": patch},
        }));
        let names: Vec<(&str, &str)> = message
            .tool_calls
            .iter()
            .map(|c| (c.name.as_str(), c.input_summary.as_str()))
            .collect();
        assert_eq!(names, [("Edit", "src/a.rs"), ("Edit", "src/new.rs"), ("Edit", "src/gone.rs")]);
        let first: Value =
            serde_json::from_str(message.tool_calls[0].full_input.as_deref().unwrap()).unwrap();
        assert_eq!(
            first,
            json!({"file_path": "src/a.rs", "old_string": "context\nold line\n", "new_string": "context\nnew line\nanother\n"})
        );
        assert_eq!(message.tool_calls[0].input_param_count, 3);

        // A patch that names no file stays one call, with the raw input.
        let odd = message_of(json!({
            "type": "response_item",
            "payload": {"type": "custom_tool_call", "name": "apply_patch", "input": "garbled"},
        }));
        assert_eq!(odd.tool_calls.len(), 1);
        assert_eq!(
            (odd.tool_calls[0].name.as_str(), odd.tool_calls[0].input_summary.as_str()),
            ("Edit", "garbled")
        );
    }

    #[test]
    fn rollouts_are_read_plain_or_compressed() {
        assert!(is_rollout_file("/a/b/rollout-2026-01-01-abc.jsonl"));
        assert!(is_rollout_file("rollout-2026-01-01-abc.jsonl.zst"));
        assert!(!is_rollout_file("/a/rollout-x.json"));
        assert!(!is_rollout_file("/a/session.jsonl"));
        assert_eq!(rollout_stem("/a/rollout-1-abc.jsonl.zst"), "rollout-1-abc");
        assert_eq!(rollout_stem("rollout-1-abc.jsonl"), "rollout-1-abc");
        assert_eq!(rollout_stem("other.txt"), "other.txt");

        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("rollout-1-plain.jsonl");
        let lines = [
            json!({"type": "session_meta", "id": "plain", "cwd": "/ws"}).to_string(),
            json!({"type": "response_item", "item": {"type": "message", "role": "user", "content": "Plain hello"}}).to_string(),
            json!({"type": "event_msg"}).to_string(),
        ];
        std::fs::write(&plain, lines.join("\n") + "\n").unwrap();
        let messages = parse_file(&plain).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text_content.as_deref(), Some("Plain hello"));
        // A head stops at a line end.
        let head = read_rollout_head(&plain, 60).unwrap();
        assert_eq!(head, lines[0]);

        let packed = dir.path().join("rollout-2-packed.jsonl.zst");
        std::fs::write(&packed, COMPRESSED).unwrap();
        let messages = parse_file(&packed).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text_content.as_deref(), Some("Compressed hello"));
        let head = read_rollout_head(&packed, 1 << 20).unwrap();
        assert_eq!(
            parse_session_header(head.lines().next().unwrap()).unwrap().cwd.as_deref(),
            Some("/ws/app")
        );
        // Cut short, it still ends at a line end.
        let first_line = read_rollout_head(&packed, 120).unwrap();
        assert!(first_line.ends_with("Z\"}") && !first_line.contains('\n'));

        std::fs::write(&packed, b"not zstd").unwrap();
        assert!(parse_file(&packed).is_err());
        assert!(parse_file(&dir.path().join("rollout-missing.jsonl")).is_err());
    }

    #[test]
    fn a_compressed_rollout_is_expanded_only_as_far_as_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let packed = dir.path().join("rollout-3-big.jsonl.zst");
        let line = |text: &str| {
            json!({"type": "response_item", "item": {"type": "message", "role": "user", "content": text}})
                .to_string()
                + "\n"
        };
        // Some 30 MB of text, of which only the start is read.
        let filler = line(&"z".repeat(1000)).repeat(30_000);
        let text = line("first") + &filler + &line("last");
        let compressed = ruzstd::encoding::compress_to_vec(
            text.as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        std::fs::write(&packed, compressed).unwrap();
        let messages = parse_file_within(&packed, Budget { bytes: 64 * 1024, line: 4096 }).unwrap();
        assert_eq!(messages[0].text_content.as_deref(), Some("first"));
        assert!(messages.len() < 100);
        // Under the default budget, all of it.
        let messages = parse_file(&packed).unwrap();
        assert_eq!(messages.len(), 30_002);
        assert_eq!(messages.last().unwrap().text_content.as_deref(), Some("last"));
    }
}
