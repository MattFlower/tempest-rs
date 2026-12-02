//! Antigravity's transcripts: one JSON step per line, in
//! `~/.gemini/antigravity-cli/brain/<conversation>/.system_generated/logs`.
//!
//! Messages come out in the same shape as Claude's, with tool names and
//! edit inputs spelled as Claude spells them.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::codex::apply_patch_tool_calls;
use crate::message::{MessageKind, ParsedMessage, ToolCall, pretty_input, searchable_text};
use crate::stream::{self, Budget};

/// Whether this is a conversation's id: a UUID.
pub fn is_conversation_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(index, c)| match index {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// A conversation's transcripts: the whole one, and the shortened one
/// Antigravity always writes.
pub struct TranscriptPaths {
    pub full: PathBuf,
    pub truncated: PathBuf,
}

pub fn transcript_paths_for(conversation_id: &str, brain_dir: &Path) -> TranscriptPaths {
    // The id names one directory of the brain, and nothing outside it.
    let one_name = !conversation_id.is_empty()
        && !matches!(conversation_id, "." | "..")
        && !conversation_id.contains(['/', '\\', '\0']);
    let id = if one_name { conversation_id } else { "invalid-conversation-id" };
    let logs = brain_dir.join(id).join(".system_generated").join("logs");
    TranscriptPaths {
        full: logs.join("transcript_full.jsonl"),
        truncated: logs.join("transcript.jsonl"),
    }
}

/// The conversation a transcript under the brain directory belongs to.
pub fn conversation_id_from_transcript_path(file_path: &str, brain_dir: &Path) -> Option<String> {
    let below = Path::new(file_path).strip_prefix(brain_dir).ok()?;
    let id = below.components().next()?.as_os_str().to_str()?;
    is_conversation_id(id).then(|| id.to_ascii_lowercase())
}

/// Whether Antigravity still has the conversation, so that it can be resumed.
pub fn conversation_exists(conversation_id: &str, cli_root: &Path) -> bool {
    if !is_conversation_id(conversation_id) {
        return false;
    }
    let conversations = cli_root.join("conversations");
    conversations.join(format!("{conversation_id}.db")).exists()
        || conversations.join(format!("{conversation_id}.pb")).exists()
        || cli_root.join("brain").join(conversation_id).exists()
}

fn message(
    kind: MessageKind,
    timestamp: Option<String>,
    text_content: Option<String>,
    tool_calls: Vec<ToolCall>,
) -> ParsedMessage {
    let searchable_text = searchable_text(text_content.as_deref(), &tool_calls);
    ParsedMessage {
        kind,
        uuid: None,
        timestamp,
        session_id: None,
        git_branch: None,
        cwd: None,
        text_content,
        tool_calls,
        searchable_text,
    }
}

/// Read one step. `None` for tool output, injected context and noise.
pub fn parse_line(line: &str) -> Option<ParsedMessage> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let object = value.as_object()?;
    let timestamp = object.get("created_at").and_then(Value::as_str).map(str::to_owned);
    match object.get("type")?.as_str()? {
        "USER_INPUT" => {
            let text = user_request(object.get("content")?.as_str()?);
            (!text.is_empty())
                .then(|| message(MessageKind::User, timestamp, Some(text), Vec::new()))
        }
        "PLANNER_RESPONSE" => {
            let text = object
                .get("content")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            let tool_calls: Vec<ToolCall> = object
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|calls| calls.iter().flat_map(tool_calls_of).collect())
                .unwrap_or_default();
            (text.is_some() || !tool_calls.is_empty())
                .then(|| message(MessageKind::Assistant, timestamp, text, tool_calls))
        }
        "ERROR_MESSAGE" => {
            let text = object.get("error")?.as_str().filter(|text| !text.is_empty())?;
            Some(message(MessageKind::System, timestamp, Some(text.to_owned()), Vec::new()))
        }
        _ => None,
    }
}

/// Every message in the text of a transcript.
pub fn parse_text(text: &str) -> Vec<ParsedMessage> {
    text.lines().filter_map(parse_line).collect()
}

/// Every message in a transcript file, read a line at a time as far as
/// [`Budget::WHOLE`] goes.
pub fn parse_file(path: &Path) -> std::io::Result<Vec<ParsedMessage>> {
    parse_file_within(path, Budget::WHOLE)
}

/// [`parse_file`] within another budget.
pub fn parse_file_within(path: &Path, budget: Budget) -> std::io::Result<Vec<ParsedMessage>> {
    stream::collect_file(path, budget, parse_line)
}

/// What the person typed: the inside of the `<USER_REQUEST>` block when
/// there is one, otherwise everything.
pub fn user_request(content: &str) -> String {
    let inside = content
        .split_once("<USER_REQUEST>")
        .and_then(|(_, after)| after.split_once("</USER_REQUEST>").map(|(inside, _)| inside));
    inside.unwrap_or(content).trim().to_owned()
}

/// An Antigravity tool's name as Claude would call it.
pub fn normalize_tool_name(name: &str) -> String {
    let known = match name {
        "run_command" => "Bash",
        "read_file" | "view_file" => "Read",
        "write_file" | "write_to_file" | "create_file" => "Write",
        "edit_file" | "replace_file_content" | "multi_replace_file_content" | "apply_patch" => {
            "Edit"
        }
        "grep_search" => "Grep",
        "find_by_name" => "Glob",
        "list_dir" => "LS",
        _ => {
            let mut chars = name.chars();
            return match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            };
        }
    };
    known.to_owned()
}

/// A tool call's arguments as an object. In `transcript.jsonl` they are
/// a JSON string whose values are themselves JSON-encoded
/// (`{"Path":"\"/a/b\""}`); in the full transcript they are an object.
pub fn parse_tool_args(raw: Option<&Value>) -> Map<String, Value> {
    match raw {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(object)) => object
                .into_iter()
                .map(|(key, value)| {
                    let decoded = value.as_str().and_then(|inner| serde_json::from_str(inner).ok());
                    (key, decoded.unwrap_or(value))
                })
                .collect(),
            Ok(_) => Map::new(),
            Err(_) => json!({"input": text}).as_object().cloned().unwrap_or_default(),
        },
        _ => Map::new(),
    }
}

/// The first of these keys that holds a string with something in it.
fn first_string<'a>(args: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| args.get(*key)?.as_str().filter(|text| !text.is_empty()))
}

const PATH_KEYS: [&str; 7] =
    ["Path", "TargetFile", "AbsolutePath", "FilePath", "File", "path", "file_path"];
const CONTENT_KEYS: [&str; 3] = ["Content", "CodeContent", "content"];
const OLD_KEYS: [&str; 4] = ["TargetContent", "OldString", "OldContent", "old_string"];
const NEW_KEYS: [&str; 4] = ["ReplacementContent", "NewString", "NewContent", "new_string"];

/// A call in Claude's own shape for the tool.
fn shaped_call(name: &str, file_path: &str, input: Value) -> ToolCall {
    let input = input.as_object().cloned().unwrap_or_default();
    ToolCall {
        name: name.to_owned(),
        input_summary: file_path.to_owned(),
        full_input: pretty_input(&input),
        input_param_count: input.len(),
    }
}

fn summarize(raw_name: &str, args: &Map<String, Value>, file_path: Option<&str>) -> String {
    let command = (raw_name == "run_command")
        .then(|| first_string(args, &["CommandLine", "Command", "command"]))
        .flatten();
    let query =
        || first_string(args, &["Query", "Pattern", "SearchPath", "DirectoryPath", "Url", "query"]);
    if let Some(found) = command.or(file_path).or_else(query) {
        return found.to_owned();
    }
    let mut keys: Vec<&str> = args.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys.is_empty() { raw_name.to_owned() } else { format!("{raw_name} {}", keys.join(" ")) }
}

/// The tool calls one step's call stands for: an edit of several chunks
/// becomes an Edit for each.
fn tool_calls_of(call: &Value) -> Vec<ToolCall> {
    let Some(call) = call.as_object() else {
        return Vec::new();
    };
    let Some(raw_name) = call.get("name").and_then(Value::as_str).filter(|name| !name.is_empty())
    else {
        return Vec::new();
    };
    let args = parse_tool_args(call.get("args"));
    let name = normalize_tool_name(raw_name);
    let file_path = first_string(&args, &PATH_KEYS);

    if name == "Write"
        && let Some(file_path) = file_path
    {
        let content = first_string(&args, &CONTENT_KEYS).unwrap_or_default();
        return vec![shaped_call(
            "Write",
            file_path,
            json!({"file_path": file_path, "content": content}),
        )];
    }
    if name == "Edit" {
        let patch = (raw_name == "apply_patch")
            .then(|| first_string(&args, &["input", "Patch", "patch"]))
            .flatten();
        if let Some(calls) = patch.and_then(apply_patch_tool_calls) {
            return calls;
        }
        if let Some(file_path) = file_path {
            let whole = [Value::Object(args.clone())];
            let chunks = args
                .get("ReplacementChunks")
                .and_then(Value::as_array)
                .map_or(&whole[..], Vec::as_slice);
            let edits: Vec<ToolCall> = chunks
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|chunk| {
                    let old = first_string(chunk, &OLD_KEYS);
                    let new = first_string(chunk, &NEW_KEYS);
                    (old.is_some() || new.is_some()).then(|| {
                        shaped_call(
                            "Edit",
                            file_path,
                            json!({
                                "file_path": file_path,
                                "old_string": old.unwrap_or_default(),
                                "new_string": new.unwrap_or_default(),
                            }),
                        )
                    })
                })
                .collect();
            if !edits.is_empty() {
                return edits;
            }
        }
    }
    // As it came, with the file named the way Claude names it.
    let mut input = args.clone();
    if let Some(file_path) = file_path
        && !input.contains_key("file_path")
    {
        input.insert("file_path".to_owned(), Value::String(file_path.to_owned()));
    }
    vec![ToolCall {
        name,
        input_summary: summarize(raw_name, &args, file_path),
        full_input: pretty_input(&input),
        input_param_count: args.len(),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0199aabb-ccdd-7eef-8011-223344556677";

    fn parse(value: Value) -> Option<ParsedMessage> {
        parse_line(&value.to_string())
    }

    fn planner(calls: Value) -> ParsedMessage {
        parse(json!({"type": "PLANNER_RESPONSE", "tool_calls": calls})).unwrap()
    }

    fn input_of(call: &ToolCall) -> Value {
        serde_json::from_str(call.full_input.as_deref().unwrap()).unwrap()
    }

    #[test]
    fn conversations_are_found_by_their_ids() {
        assert!(is_conversation_id(ID));
        assert!(is_conversation_id(&ID.to_uppercase()));
        assert!(!is_conversation_id("not-an-id"));
        assert!(!is_conversation_id(&format!("{ID}x")));
        let brain = Path::new("/home/.gemini/antigravity-cli/brain");
        let paths = transcript_paths_for(ID, brain);
        assert_eq!(paths.full, brain.join(ID).join(".system_generated/logs/transcript_full.jsonl"));
        assert_eq!(paths.truncated, brain.join(ID).join(".system_generated/logs/transcript.jsonl"));
        let upper = brain.join(ID.to_uppercase()).join(".system_generated/logs/transcript.jsonl");
        assert_eq!(
            conversation_id_from_transcript_path(&upper.to_string_lossy(), brain).as_deref(),
            Some(ID)
        );
        assert_eq!(
            conversation_id_from_transcript_path("/elsewhere/x/transcript.jsonl", brain),
            None
        );
        assert_eq!(
            conversation_id_from_transcript_path(
                &brain.join("notes/x.jsonl").to_string_lossy(),
                brain
            ),
            None
        );

        let root = tempfile::tempdir().unwrap();
        assert!(!conversation_exists(ID, root.path()));
        std::fs::create_dir_all(root.path().join("conversations")).unwrap();
        std::fs::write(root.path().join("conversations").join(format!("{ID}.pb")), "").unwrap();
        assert!(conversation_exists(ID, root.path()));
        assert!(!conversation_exists("../etc", root.path()));
    }

    #[test]
    fn the_request_is_what_the_person_typed() {
        let wrapped = "<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>\n<USER_REQUEST>\n  Fix the bug\n</USER_REQUEST>\n";
        assert_eq!(user_request(wrapped), "Fix the bug");
        assert_eq!(user_request("  plain text \n"), "plain text");
        assert_eq!(user_request("<USER_REQUEST>unclosed"), "<USER_REQUEST>unclosed");
    }

    #[test]
    fn arguments_come_as_an_object_or_doubly_encoded() {
        let object = json!({"Path": "/a/b", "Lines": 3});
        assert_eq!(Value::Object(parse_tool_args(Some(&object))), object);
        let encoded =
            json!("{\"Path\":\"\\\"/a/b\\\"\",\"Lines\":\"3\",\"Raw\":\"plain\",\"Flag\":true}");
        assert_eq!(
            Value::Object(parse_tool_args(Some(&encoded))),
            json!({"Path": "/a/b", "Lines": 3, "Raw": "plain", "Flag": true})
        );
        assert_eq!(
            Value::Object(parse_tool_args(Some(&json!("not json")))),
            json!({"input": "not json"})
        );
        assert!(parse_tool_args(Some(&json!("[1]"))).is_empty());
        assert!(parse_tool_args(Some(&json!(7))).is_empty());
        assert!(parse_tool_args(None).is_empty());
    }

    #[test]
    fn steps_become_messages() {
        let user = parse(json!({"type": "USER_INPUT", "created_at": "2026-01-01T00:00:00Z",
                                "content": "<USER_REQUEST>Fix it</USER_REQUEST>"}))
        .unwrap();
        assert_eq!(user.kind, MessageKind::User);
        assert_eq!(user.text_content.as_deref(), Some("Fix it"));
        assert_eq!(user.timestamp.as_deref(), Some("2026-01-01T00:00:00Z"));

        let assistant = parse(json!({
            "type": "PLANNER_RESPONSE", "created_at": "t", "content": "Running the tests.",
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": "npm test", "Cwd": "/ws"}}, {"args": {}}, 5],
        }))
        .unwrap();
        assert_eq!(assistant.kind, MessageKind::Assistant);
        assert_eq!(assistant.text_content.as_deref(), Some("Running the tests."));
        assert_eq!(assistant.tool_calls.len(), 1);
        let call = &assistant.tool_calls[0];
        assert_eq!(
            (call.name.as_str(), call.input_summary.as_str(), call.input_param_count),
            ("Bash", "npm test", 2)
        );
        assert_eq!(assistant.searchable_text.as_deref(), Some("Running the tests. Bash npm test"));

        let error = parse(json!({"type": "ERROR_MESSAGE", "error": "quota exceeded"})).unwrap();
        assert_eq!(
            (error.kind, error.text_content.as_deref()),
            (MessageKind::System, Some("quota exceeded"))
        );

        // Tool output, injected context and empty steps are left out.
        for value in [
            json!({"type": "TOOL_RESPONSE", "content": "output"}),
            json!({"type": "EPHEMERAL_MESSAGE", "content": "context"}),
            json!({"type": "USER_INPUT", "content": "  "}),
            json!({"type": "USER_INPUT", "content": 3}),
            json!({"type": "PLANNER_RESPONSE", "content": "  ", "tool_calls": []}),
            json!({"type": "ERROR_MESSAGE"}),
            json!({"content": "untyped"}),
        ] {
            assert_eq!(parse(value.clone()), None, "{value}");
        }
        assert_eq!(parse_line("{broken"), None);
    }

    #[test]
    fn writes_and_edits_take_claudes_shape() {
        let write = planner(
            json!([{"name": "write_to_file", "args": {"TargetFile": "/ws/a.rs", "CodeContent": "fn a() {}", "Overwrite": true}}]),
        );
        let call = &write.tool_calls[0];
        assert_eq!(
            (call.name.as_str(), call.input_summary.as_str(), call.input_param_count),
            ("Write", "/ws/a.rs", 2)
        );
        assert_eq!(input_of(call), json!({"file_path": "/ws/a.rs", "content": "fn a() {}"}));

        // Each replacement chunk is an Edit of its own.
        let edits = planner(json!([{"name": "multi_replace_file_content", "args": {
            "TargetFile": "/ws/b.rs",
            "ReplacementChunks": [
                {"TargetContent": "old one", "ReplacementContent": "new one"},
                {"TargetContent": "old two", "ReplacementContent": ""},
                {"StartLine": 4},
                "stray",
            ],
        }}]));
        let shown: Vec<Value> = edits.tool_calls.iter().map(input_of).collect();
        assert_eq!(
            shown,
            [
                json!({"file_path": "/ws/b.rs", "old_string": "old one", "new_string": "new one"}),
                json!({"file_path": "/ws/b.rs", "old_string": "old two", "new_string": ""}),
            ]
        );
        assert!(
            edits
                .tool_calls
                .iter()
                .all(|call| call.name == "Edit" && call.input_summary == "/ws/b.rs")
        );

        // One replacement, given in the arguments themselves and doubly encoded.
        let single = planner(json!([{"name": "replace_file_content", "args":
            "{\"TargetFile\":\"\\\"/ws/c.rs\\\"\",\"TargetContent\":\"\\\"x\\\"\",\"ReplacementContent\":\"\\\"y\\\"\"}"}]));
        assert_eq!(
            input_of(&single.tool_calls[0]),
            json!({"file_path": "/ws/c.rs", "old_string": "x", "new_string": "y"})
        );

        // A patch, as Codex writes them.
        let patched = planner(
            json!([{"name": "apply_patch", "args": {"input": "*** Begin Patch\n*** Add File: d.rs\n+fn d() {}\n*** End Patch"}}]),
        );
        assert_eq!(
            input_of(&patched.tool_calls[0]),
            json!({"file_path": "d.rs", "old_string": "", "new_string": "fn d() {}\n"})
        );

        // An edit this does not understand still names its file.
        let odd = planner(
            json!([{"name": "edit_file", "args": {"Path": "/ws/e.rs", "Instruction": "tidy"}}]),
        );
        let call = &odd.tool_calls[0];
        assert_eq!(
            (call.name.as_str(), call.input_summary.as_str(), call.input_param_count),
            ("Edit", "/ws/e.rs", 2)
        );
        assert_eq!(
            input_of(call),
            json!({"file_path": "/ws/e.rs", "Path": "/ws/e.rs", "Instruction": "tidy"})
        );
    }

    #[test]
    fn other_tools_are_named_and_summarized() {
        let names: Vec<String> = [
            "run_command",
            "view_file",
            "create_file",
            "grep_search",
            "find_by_name",
            "list_dir",
            "browser_subagent",
            "",
        ]
        .iter()
        .map(|name| normalize_tool_name(name))
        .collect();
        assert_eq!(names, ["Bash", "Read", "Write", "Grep", "Glob", "LS", "Browser_subagent", ""]);
        let calls = planner(json!([
            {"name": "view_file", "args": {"AbsolutePath": "/ws/a.rs"}},
            {"name": "grep_search", "args": {"Query": "TODO", "SearchPath": "/ws"}},
            {"name": "list_dir", "args": {"DirectoryPath": "/ws/src"}},
            {"name": "task_boundary", "args": {"Mode": 1, "Status": 2}},
            {"name": "notify_user"},
            {"name": "write_to_file", "args": {"CodeContent": "no path"}},
        ]));
        let shown: Vec<(&str, &str)> =
            calls.tool_calls.iter().map(|c| (c.name.as_str(), c.input_summary.as_str())).collect();
        assert_eq!(
            shown,
            [
                ("Read", "/ws/a.rs"),
                ("Grep", "TODO"),
                ("LS", "/ws/src"),
                ("Task_boundary", "task_boundary Mode Status"),
                ("Notify_user", "notify_user"),
                ("Write", "write_to_file CodeContent"),
            ]
        );
    }

    #[test]
    fn a_transcript_keeps_its_order() {
        let lines = [
            json!({"type": "USER_INPUT", "content": "One"}).to_string(),
            json!({"type": "TOOL_RESPONSE", "content": "skipped"}).to_string(),
            String::new(),
            json!({"type": "PLANNER_RESPONSE", "content": "Two"}).to_string(),
            json!({"type": "ERROR_MESSAGE", "error": "Three"}).to_string(),
        ];
        let texts: Vec<String> =
            parse_text(&lines.join("\n")).into_iter().filter_map(|m| m.text_content).collect();
        assert_eq!(texts, ["One", "Two", "Three"]);
    }

    #[test]
    fn a_file_over_the_budget_is_read_as_far_as_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let user = |text: &str| json!({"type": "USER_INPUT", "content": text}).to_string();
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
        assert_eq!(parse_file(&path).unwrap().len(), 4);
    }
}
